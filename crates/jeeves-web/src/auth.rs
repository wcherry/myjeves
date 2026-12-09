//! Accounts. Browsers log in with a username and password and get a session
//! cookie (only its hash is stored); the API takes an API token (made on the
//! dashboard, revocable) as a bearer token. The admin account manages users
//! and nothing else: it can't open users' pages or the API, and users can't
//! open the admin pages.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use jeeves_core::UserRow;
use sha2::{Digest, Sha256};

use crate::AppState;

pub const COOKIE: &str = "jeeves_session";

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new random token and the hash stored for it.
pub fn new_session_token() -> Result<(String, String)> {
    let token = jeeves_core::accounts::random_token()?;
    let hash = token_hash(&token);
    Ok((token, hash))
}

/// Prefix of API tokens, so they are recognisable (and never a password).
pub const API_TOKEN_PREFIX: &str = "jvs_";

/// A new API token for scripts and Shortcuts, and the hash stored for it.
pub fn new_api_token() -> Result<(String, String)> {
    let (raw, _) = new_session_token()?;
    let token = format!("{API_TOKEN_PREFIX}{raw}");
    let hash = token_hash(&token);
    Ok((token, hash))
}

pub fn token_hash(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

/// The signed-in account, set by [`require_auth`] for handlers to read.
#[derive(Debug, Clone)]
pub struct CurrentUser(pub Arc<UserRow>);

impl CurrentUser {
    pub fn id(&self) -> &str {
        &self.0.id
    }
}

/// How an API request authenticated: the API token's id, or `None` for a
/// browser session.
#[derive(Debug, Clone)]
pub struct ApiCaller {
    pub token_id: Option<String>,
}

pub fn session_cookie(token: &str, max_age_secs: u64) -> String {
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}")
}

pub fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

pub fn cookie_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(&format!("{COOKIE}=")[..]))
        .filter(|t| !t.is_empty())
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// A cross-site POST would carry an Origin that isn't this host. SameSite
/// cookies already stop it; this is a second line of defence.
pub fn origin_ok(headers: &HeaderMap) -> bool {
    // Set by the browser itself; pages can't forge it.
    match headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        Some("same-origin") => return true,
        Some("cross-site" | "same-site") => return false,
        _ => {}
    }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(_, rest)| rest == host)
}

/// The active user of the request's session cookie.
pub fn session_user(state: &AppState, headers: &HeaderMap) -> Option<UserRow> {
    let token = cookie_token(headers)?;
    state
        .store
        .web_session_user(&token_hash(token))
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "session lookup failed");
            None
        })
}

fn api_token_user(state: &AppState, bearer: &str) -> Option<(String, UserRow)> {
    if !bearer.starts_with(API_TOKEN_PREFIX) {
        return None;
    }
    state
        .store
        .use_api_token(&token_hash(bearer))
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "api token lookup failed");
            None
        })
}

fn unauthorized(is_api: bool) -> Response {
    if is_api {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            axum::Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

/// Lets a request through with a valid session (browsers) or API token
/// (API only), and only to the side of the app its role may use: admins get
/// `/admin…`, users everything else. `/logout` is for both.
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let mut request = request;
    let path = request.uri().path().to_string();
    // The MCP endpoint is an API too, for API tokens only (no cookies).
    let is_mcp = path == "/mcp";
    let is_api = path.starts_with("/api/") || is_mcp;
    if is_mcp && bearer(request.headers()).is_none() {
        return unauthorized(true);
    }

    let (user, caller) = match is_api.then(|| bearer(request.headers())).flatten() {
        Some(b) => match api_token_user(&state, b) {
            Some((token_id, user)) => (
                user,
                ApiCaller {
                    token_id: Some(token_id),
                },
            ),
            None => return unauthorized(true),
        },
        None => {
            let Some(user) = session_user(&state, request.headers()) else {
                return unauthorized(is_api);
            };
            if request.method() != Method::GET && !origin_ok(request.headers()) {
                return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
            }
            (user, ApiCaller { token_id: None })
        }
    };

    let admin_path = path == "/admin" || path.starts_with("/admin/");
    if path != "/logout" && admin_path != user.is_admin() {
        return if user.is_admin() && !is_api && request.method() == Method::GET {
            Redirect::to("/admin").into_response()
        } else if !user.is_admin() && admin_path {
            (StatusCode::NOT_FOUND, "not found").into_response()
        } else {
            (
                StatusCode::FORBIDDEN,
                "the admin account only manages users",
            )
                .into_response()
        };
    }

    request.extensions_mut().insert(CurrentUser(Arc::new(user)));
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// Counts attempts per client address in a sliding window, to slow down
/// password guessing and sign-up spam on the public forms.
pub struct RateLimiter {
    max: u32,
    window: Duration,
    seen: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    pub fn new(max: u32, window: Duration) -> Self {
        Self {
            max,
            window,
            seen: Mutex::default(),
        }
    }

    /// Records an attempt; `false` when the key is over the limit.
    pub fn allow(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        let entry = seen.entry(key.to_string()).or_insert((now, 0));
        entry.1 += 1;
        entry.1 <= self.max
    }
}

impl Default for RateLimiter {
    /// 20 attempts per address per 10 minutes.
    fn default() -> Self {
        Self::new(20, Duration::from_secs(600))
    }
}

/// Applies [`RateLimiter`] to POSTs (logins, access requests, links).
pub async fn limit_posts(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() == Method::POST {
        let key = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip().to_string())
            .unwrap_or_else(|| "unknown".into());
        if !state.limiter.allow(&key) {
            tracing::warn!(client = key, "too many attempts");
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Wait a few minutes and try again.",
            )
                .into_response();
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn tokens_are_random_and_hashed() {
        let (a, hash_a) = new_session_token().unwrap();
        let (b, _) = new_session_token().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert_eq!(hash_a, token_hash(&a));
        assert_ne!(hash_a, a);
        assert!(new_api_token().unwrap().0.starts_with(API_TOKEN_PREFIX));
    }

    #[test]
    fn rate_limits() {
        let l = RateLimiter::new(2, Duration::from_secs(60));
        assert!(l.allow("a") && l.allow("a"));
        assert!(!l.allow("a"));
        assert!(l.allow("b"));
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; jeeves_session=abc123; x=y"),
        );
        assert_eq!(cookie_token(&h), Some("abc123"));
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("other_jeeves_session=zzz"),
        );
        assert_eq!(cookie_token(&h), None);
        assert!(session_cookie("t", 60).contains("HttpOnly; SameSite=Strict"));
    }

    #[test]
    fn origin_checks() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("jeeves.lan:8080"));
        assert!(
            origin_ok(&h),
            "no Origin header (same-origin form posts may omit it)"
        );
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://jeeves.lan:8080"),
        );
        assert!(origin_ok(&h));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!origin_ok(&h));
        h.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(!origin_ok(&h));
        // Chrome under a strict referrer policy: Origin null, but Fetch
        // Metadata says same-origin.
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(origin_ok(&h));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://jeeves.lan:8080"),
        );
        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!origin_ok(&h), "Fetch Metadata wins over a matching Origin");
    }
}
