//! One shared password. Browsers log in once and get a session cookie (only
//! a hash of it is stored); API clients send the password, or better an API
//! token made on the dashboard (revocable, API only), as a bearer token.

use std::sync::Arc;

use anyhow::{Result, bail};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use sha2::{Digest, Sha256};

use crate::AppState;

pub const COOKIE: &str = "jeeves_session";
pub const MIN_PASSWORD_LEN: usize = 12;

/// The dashboard password, kept only as a hash.
pub struct Password {
    hash: [u8; 32],
}

impl Password {
    pub fn new(password: &str) -> Result<Self> {
        if password.chars().count() < MIN_PASSWORD_LEN {
            bail!("the dashboard password must be at least {MIN_PASSWORD_LEN} characters");
        }
        Ok(Self {
            hash: sha256(password.as_bytes()),
        })
    }

    pub fn matches(&self, candidate: &str) -> bool {
        constant_time_eq(&self.hash, &sha256(candidate.as_bytes()))
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new random session token and the hash stored for it.
pub fn new_session_token() -> Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let token = hex(&bytes);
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

/// Whether a bearer value is a live API token (records its use).
/// The id of the unrevoked API token `bearer`, if it is one.
fn api_token_id(state: &AppState, bearer: &str) -> Option<String> {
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

/// Who made an API request: the API token's id, or `None` for the
/// password. Handlers read it as an extension.
#[derive(Debug, Clone)]
pub struct ApiCaller {
    pub token_id: Option<String>,
}

pub fn token_hash(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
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
fn origin_ok(headers: &HeaderMap) -> bool {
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

fn session_valid(state: &AppState, headers: &HeaderMap) -> bool {
    cookie_token(headers).is_some_and(|token| {
        state
            .store
            .web_session_valid(&token_hash(token))
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "session lookup failed");
                false
            })
    })
}

/// Lets a request through if it has a valid session (browsers) or the
/// password or an API token as a bearer token (API only). Otherwise browsers are sent to the
/// login page and API calls get 401.
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let mut request = request;
    let is_api = request.uri().path().starts_with("/api/");

    // The API takes the password or an API token as a bearer token.
    if is_api && let Some(b) = bearer(request.headers()) {
        let caller = if state.password.matches(b) {
            Some(ApiCaller { token_id: None })
        } else {
            api_token_id(&state, b).map(|id| ApiCaller { token_id: Some(id) })
        };
        if let Some(caller) = caller {
            request.extensions_mut().insert(caller);
            return next.run(request).await;
        }
    }
    let headers = request.headers();
    if session_valid(&state, headers) {
        if request.method() != Method::GET && !origin_ok(headers) {
            return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
        }
        return next.run(request).await;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn password_rules() {
        assert!(Password::new("short").is_err());
        let p = Password::new("correct horse battery").unwrap();
        assert!(p.matches("correct horse battery"));
        assert!(!p.matches("correct horse batter"));
        assert!(!p.matches(""));
    }

    #[test]
    fn tokens_are_random_and_hashed() {
        let (a, hash_a) = new_session_token().unwrap();
        let (b, _) = new_session_token().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
        assert_eq!(hash_a, token_hash(&a));
        assert_ne!(hash_a, a);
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
