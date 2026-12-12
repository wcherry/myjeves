//! The dashboard and HTTP API served by `jeeves serve`.
//!
//! - `GET /` asks and jobs, `GET /jobs/{id}` one job, `GET /audit` tool calls
//! - `POST /api/ask` `{"prompt": "..."}` -> `{"job_id", "kind", "status", "text"}`
//! - `GET /api/jobs?limit=30&conversation=ios&full=true` recent jobs, newest first
//! - `GET /api/jobs/{id}` job as JSON
//! - `GET /api/confirmations` pending confirmations
//! - `POST /api/confirmations/{id}` `{"allow": true}` -> the job's next step
//! - `POST /api/devices` `{"apns_token", "name", "environment"}` registers a
//!   phone for push notifications (API tokens only); `DELETE
//!   /api/devices/{apns_token}` removes it
//!
//! `/api/ask` and answering a confirmation return the same shape: `status` is
//! a job status, `running` (still going after `web.api_wait_secs`), or
//! `needs_confirmation` with a `confirmation` {id, tool, class, summary}.
//!
//! Accounts (see [`auth`]): users log in with a username and password (session
//! cookie); the API takes one of their API tokens (`GET /tokens`) as a bearer
//! token. Everything a user sees is theirs: jobs, schedules, confirmations,
//! tokens, devices, settings. The admin account only manages accounts
//! (`/admin`). Public: `/login`, `/request-access`, `/invite/{token}`.
//! Pages carry a strict Content-Security-Policy and one hash-pinned script.

pub mod auth;
pub mod confirm;
pub mod markdown;
pub mod mcp;
pub mod views;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use jeeves_core::{
    Ask, Config, Dispatcher, EmailCreds, JobKind, NeutrinoCreds, NewUser, SchedulePatch, Scheduler,
    Secrets, Store, UserRow, accounts,
};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{ApiCaller, CurrentUser, RateLimiter, require_auth};
use crate::confirm::{WebConfirmations, WebConfirmer};
use crate::views::{JobListItem, Nav, chat_url};

/// Conversation ids: the dashboard and the API keep separate histories.
const API_CONVERSATION: &str = "api";
const JOB_LIST_LIMIT: usize = 30;
const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);
/// How long invite and reset links work.
const LINK_DAYS: i64 = 7;
/// Most access requests waiting at once (sign-up spam).
const MAX_PENDING: usize = 20;

/// Tries credentials before they are saved (Neutrino, IMAP). Supplied by
/// the binary, which has the clients; `None` skips the check.
#[async_trait]
pub trait SettingsCheck: Send + Sync {
    /// A short description of what the token sees, e.g. "2 calendars".
    async fn neutrino(&self, creds: &NeutrinoCreds) -> Result<String>;
    /// e.g. "INBOX: 1234 messages".
    async fn email(&self, creds: &EmailCreds) -> Result<String>;
}

pub struct AppState {
    pub dispatcher: Arc<Dispatcher>,
    pub store: Arc<Store>,
    pub config: Arc<Config>,
    pub confirmations: Arc<WebConfirmations>,
    /// `None` when the scheduler is off.
    pub scheduler: Option<Arc<Scheduler>>,
    /// `None` without Home Assistant or with rules off.
    pub rules: Option<Arc<jeeves_core::HomeRules>>,
    pub secrets: Arc<Secrets>,
    pub checker: Option<Arc<dyn SettingsCheck>>,
    pub limiter: RateLimiter,
    /// Microsoft sign-ins waiting for the user to enter their code, by user id.
    pub outlook_pending: OutlookSignIns,
}

/// A Microsoft sign-in in progress (Outlook email).
pub struct OutlookSignIn {
    pub name: String,
    pub username: String,
    pub mailboxes: Vec<String>,
    pub code: jeeves_email::oauth::DeviceCode,
    pub expires: std::time::Instant,
}

pub type OutlookSignIns = std::sync::Mutex<std::collections::HashMap<String, OutlookSignIn>>;

impl AppState {
    pub fn confirmer(&self) -> Arc<WebConfirmer> {
        Arc::new(WebConfirmer {
            confirmations: self.confirmations.clone(),
            timeout: Duration::from_secs(self.config.chat.confirm_timeout_secs),
        })
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/admin", get(admin_page))
        .route("/admin/invite", post(admin_invite))
        .route("/admin/users/{id}/{action}", post(admin_user_action))
        .route("/settings", get(settings_page))
        .route("/settings/location", post(save_location))
        .route("/settings/quiet", post(save_quiet_hours))
        .route("/settings/neutrino", post(save_neutrino))
        .route("/settings/neutrino/remove", post(remove_neutrino))
        .route("/settings/email", post(add_email))
        .route("/settings/email/outlook/start", post(outlook_start))
        .route("/settings/email/outlook/finish", post(outlook_finish))
        .route("/settings/email/outlook/cancel", post(outlook_cancel))
        .route("/settings/email/{name}/remove", post(remove_email))
        .route("/api/me", get(api_me))
        .route("/mcp", get(mcp::no_stream).post(mcp::handle))
        .route("/", get(home))
        .route("/activity", get(activity_page))
        .route("/c/{conversation}", get(chat_page))
        .route("/ask", post(ask_form))
        .route("/jobs/{id}", get(job_page))
        .route("/confirm/{id}", post(confirm))
        .route("/schedules/{id}/{action}", post(schedule_action))
        .route("/rules/{id}/{action}", post(rule_action))
        .route("/audit", get(audit_page))
        .route("/logout", post(logout))
        .route("/api/ask", post(api_ask))
        .route("/api/jobs", get(api_jobs))
        .route("/api/jobs/{id}", get(api_job))
        .route("/api/devices", post(api_register_device))
        .route(
            "/api/devices/{apns_token}",
            axum::routing::delete(api_forget_device),
        )
        .route("/api/confirmations", get(api_confirmations))
        .route("/api/confirmations/{id}", post(api_confirm))
        .route("/tokens", get(tokens_page).post(create_token))
        .route("/tokens/{id}/revoke", post(revoke_token))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    let public = Router::new()
        .route("/login", get(login_page).post(login))
        .route(
            "/request-access",
            get(request_access_page).post(request_access),
        )
        .route("/invite/{token}", get(invite_page).post(redeem_invite))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::limit_posts,
        ));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(public)
        .merge(protected)
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Binds `listen` and serves until the future is dropped.
pub async fn serve(state: Arc<AppState>, listen: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    tracing::info!(address = listen, "dashboard listening");
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .context("web server stopped")
}

/// No scripts except `views::PAGE_SCRIPT`, pinned by its hash.
fn content_security_policy() -> &'static HeaderValue {
    static CSP: std::sync::LazyLock<HeaderValue> = std::sync::LazyLock::new(|| {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let hash = base64::engine::general_purpose::STANDARD
            .encode(Sha256::digest(views::PAGE_SCRIPT.as_bytes()));
        HeaderValue::from_str(&format!(
            "default-src 'none'; script-src 'sha256-{hash}'; style-src 'unsafe-inline'; \
             form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
        ))
        .expect("valid header")
    });
    &CSP
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        content_security_policy().clone(),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        // Not no-referrer: Chrome then sends `Origin: null` on same-origin
        // form posts, which the cross-site check refuses.
        HeaderValue::from_static("same-origin"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn internal_error(e: anyhow::Error) -> Response {
    tracing::error!(error = %format!("{e:#}"), "request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        views::message(Nav::Public, "Something went wrong", &format!("{e:#}")),
    )
        .into_response()
}

fn nav(user: &CurrentUser) -> Nav<'_> {
    if user.0.is_admin() {
        Nav::Admin
    } else {
        Nav::User(&user.0.display_name)
    }
}

fn not_found(user: &CurrentUser, what: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        views::message(
            nav(user),
            "Not found",
            &format!("There is no {what} with that id."),
        ),
    )
        .into_response()
}

/// Hashing is slow on purpose; keep it off the async workers.
async fn hash_password(password: String) -> Result<String> {
    tokio::task::spawn_blocking(move || accounts::hash_password(&password))
        .await
        .context("hashing task")?
}

async fn verify_password(password: String, hash: Option<String>) -> bool {
    // Without an account, check against a dummy hash anyway, so the answer
    // takes as long either way and doesn't reveal which usernames exist.
    static DUMMY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        accounts::hash_password("not anybody's password").unwrap_or_default()
    });
    tokio::task::spawn_blocking(move || {
        let ok = accounts::verify_password(&password, hash.as_deref().unwrap_or(&DUMMY));
        ok && hash.is_some()
    })
    .await
    .unwrap_or(false)
}

/// `http(s)://host` as this server was reached (`Host`, and
/// `X-Forwarded-Proto` behind `tailscale serve`).
fn base_url(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|p| *p == "https")
        .unwrap_or("http");
    Some(format!("{proto}://{host}"))
}

// ---- login, access requests, links ----

async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match auth::session_user(&state, &headers) {
        Some(u) if u.is_admin() => Redirect::to("/admin").into_response(),
        Some(_) => Redirect::to("/").into_response(),
        None => views::login(None).into_response(),
    }
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

/// Starts a session for `user` and sends them to their start page.
fn start_session(state: &AppState, user: &UserRow) -> Response {
    let days = state.config.web.session_days;
    let created = auth::new_session_token().and_then(|(token, hash)| {
        let expires = chrono::Utc::now() + chrono::Duration::days(i64::from(days));
        state
            .store
            .create_web_session(&user.id, &hash, &expires.to_rfc3339())?;
        Ok(token)
    });
    let home = if user.is_admin() { "/admin" } else { "/" };
    match created {
        Ok(token) => (
            [(
                header::SET_COOKIE,
                auth::session_cookie(&token, u64::from(days) * 86_400),
            )],
            Redirect::to(home),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

async fn login(State(state): State<Arc<AppState>>, Form(form): Form<LoginForm>) -> Response {
    let username = form.username.trim().to_ascii_lowercase();
    let user = match state.store.user_by_name(&username) {
        Ok(u) => u,
        Err(e) => return internal_error(e),
    };
    let hash = user.as_ref().and_then(|u| u.password_hash.clone());
    if !verify_password(form.password, hash).await {
        tracing::warn!(username, "failed login");
        tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        return (
            StatusCode::UNAUTHORIZED,
            views::login(Some("Wrong username or password.")),
        )
            .into_response();
    }
    let user = user.expect("verified");
    match user.status.as_str() {
        "active" => start_session(&state, &user),
        "pending" => (
            StatusCode::FORBIDDEN,
            views::login(Some("Your request is waiting for the admin's approval.")),
        )
            .into_response(),
        _ => (
            StatusCode::FORBIDDEN,
            views::login(Some("This account is disabled.")),
        )
            .into_response(),
    }
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = auth::cookie_token(&headers)
        && let Err(e) = state.store.delete_web_session(&auth::token_hash(token))
    {
        return internal_error(e);
    }
    (
        [(header::SET_COOKIE, auth::clear_cookie())],
        Redirect::to("/login"),
    )
        .into_response()
}

async fn request_access_page() -> Response {
    views::request_access(&views::AccessRequest::default(), None).into_response()
}

#[derive(Deserialize)]
struct AccessForm {
    username: String,
    display_name: String,
    password: String,
    #[serde(default)]
    note: String,
}

async fn request_access(
    State(state): State<Arc<AppState>>,
    Form(form): Form<AccessForm>,
) -> Response {
    let values = views::AccessRequest {
        username: form.username.trim().to_ascii_lowercase(),
        display_name: form.display_name.trim().chars().take(60).collect(),
        note: form.note.trim().chars().take(200).collect(),
    };
    let refuse = |msg: &str| {
        (
            StatusCode::BAD_REQUEST,
            views::request_access(&values, Some(msg)),
        )
            .into_response()
    };
    if let Err(e) = accounts::check_username(&values.username) {
        return refuse(&e.to_string());
    }
    if values.display_name.is_empty() {
        return refuse("Please give your name.");
    }
    if let Err(e) = accounts::check_password(&form.password) {
        return refuse(&e.to_string());
    }
    let pending = match state.store.users() {
        Ok(users) => users.iter().filter(|u| u.status == "pending").count(),
        Err(e) => return internal_error(e),
    };
    if pending >= MAX_PENDING {
        return refuse("There are too many open requests right now. Try again later.");
    }
    let hash = match hash_password(form.password).await {
        Ok(h) => h,
        Err(e) => return internal_error(e),
    };
    let created = state.store.create_user(&NewUser {
        username: &values.username,
        display_name: &values.display_name,
        password_hash: Some(&hash),
        role: jeeves_core::store::ROLE_USER,
        status: "pending",
        ha_allowed: false,
        note: Some(&values.note)
            .filter(|n| !n.is_empty())
            .map(|n| n.as_str()),
    });
    match created {
        Ok(_) => {
            tracing::info!(username = values.username, "access requested");
            views::request_sent().into_response()
        }
        Err(e) if e.to_string().contains("taken") => refuse("That username is taken."),
        Err(e) => internal_error(e),
    }
}

fn link_gone() -> Response {
    (
        StatusCode::NOT_FOUND,
        views::message(
            Nav::Public,
            "Link not valid",
            "This link was already used or has expired. Ask the admin for a new one.",
        ),
    )
        .into_response()
}

async fn invite_page(State(state): State<Arc<AppState>>, Path(token): Path<String>) -> Response {
    match state.store.invite(&auth::token_hash(&token)) {
        Ok(Some(inv)) => views::set_password(&inv.user.username, &inv.kind, None).into_response(),
        Ok(None) => link_gone(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct SetPasswordForm {
    password: String,
    password2: String,
}

async fn redeem_invite(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    Form(form): Form<SetPasswordForm>,
) -> Response {
    let hash = auth::token_hash(&token);
    let invite = match state.store.invite(&hash) {
        Ok(Some(i)) => i,
        Ok(None) => return link_gone(),
        Err(e) => return internal_error(e),
    };
    let problem = if form.password != form.password2 {
        Some("The two passwords differ.".to_string())
    } else {
        accounts::check_password(&form.password)
            .err()
            .map(|e| e.to_string())
    };
    if let Some(p) = problem {
        return (
            StatusCode::BAD_REQUEST,
            views::set_password(&invite.user.username, &invite.kind, Some(&p)),
        )
            .into_response();
    }
    let password_hash = match hash_password(form.password).await {
        Ok(h) => h,
        Err(e) => return internal_error(e),
    };
    match state.store.redeem_invite(&hash, &password_hash) {
        Ok(true) => {}
        Ok(false) => return link_gone(),
        Err(e) => return internal_error(e),
    }
    tracing::info!(
        username = invite.user.username,
        kind = invite.kind,
        "link used"
    );
    match state.store.user(&invite.user.id) {
        Ok(Some(user)) if user.is_active() => start_session(&state, &user),
        Ok(_) => Redirect::to("/login").into_response(),
        Err(e) => internal_error(e),
    }
}

// ---- pages ----

/// Conversations shown in the list.
const CONVERSATION_LIST_LIMIT: usize = 40;
/// Most exchanges shown on a chat page (the newest).
const CHAT_PAGE_LIMIT: usize = 100;

/// Where a user's Drive files open in Neutrino, if Drive is set up.
fn drive_link(state: &AppState, user_id: &str) -> Option<(String, String)> {
    let n = state.secrets.load(user_id).ok()?.neutrino?;
    let folder = n.drive?.folder_id;
    Some((n.url.trim_end_matches('/').to_string(), folder))
}

fn file_link(
    drive: &Option<(String, String)>,
    f: jeeves_core::store::CreatedFile,
) -> views::FileLink {
    let url = drive.as_ref().map(|(url, folder)| {
        format!(
            "{url}/drive?folder={}&preview={}",
            url_component(folder),
            url_component(&f.id)
        )
    });
    views::FileLink {
        label: f.label,
        url,
        job_id: f.job_id,
    }
}

fn url_component(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What a conversation is called in the list: a chat by its first request,
/// others by where they come from.
fn conversation_label(
    state: &AppState,
    user_id: &str,
    row: &jeeves_core::store::ConversationRow,
) -> (String, Option<&'static str>) {
    let c = row.conversation.as_str();
    let first = || row.first_prompt.clone();
    if c.starts_with(jeeves_core::CHAT_PREFIX) {
        return (first(), None);
    }
    if let Some(id) = c.strip_prefix("schedule:") {
        let title = state
            .scheduler
            .as_ref()
            .and_then(|s| s.schedules().get(user_id, id).ok().flatten())
            .map(|s| s.row.title)
            .unwrap_or_else(first);
        return (title, Some("Scheduled"));
    }
    if let Some(id) = c.strip_prefix("rule:") {
        let title = state
            .rules
            .as_ref()
            .and_then(|r| r.get(user_id, id).ok().flatten())
            .map(|r| r.row.title)
            .unwrap_or_else(first);
        return (title, Some("Home rule"));
    }
    match c {
        "api:ios" => ("iPhone chat".into(), Some("iPhone")),
        "api:assist" => ("Voice (Home Assistant)".into(), Some("Voice")),
        "api:siri" => ("Siri".into(), Some("Siri")),
        "api:mcp" | "mcp" => ("Claude Code and other MCP clients".into(), Some("MCP")),
        "web" => (first(), None),
        _ if c.starts_with("matrix:") => ("Matrix".into(), Some("Matrix")),
        _ => (first(), Some("API")),
    }
}

fn conversation_items(state: &AppState, user_id: &str) -> Result<Vec<views::ConversationItem>> {
    let drive = drive_link(state, user_id);
    state
        .store
        .conversations(user_id, CONVERSATION_LIST_LIMIT)?
        .into_iter()
        .map(|row| {
            let files = state
                .store
                .conversation_files(user_id, &row.conversation)?
                .into_iter()
                .map(|f| file_link(&drive, f))
                .collect();
            let (title, badge) = conversation_label(state, user_id, &row);
            Ok(views::ConversationItem {
                conversation: row.conversation,
                title,
                badge,
                last_at: row.last_at,
                running: row.running,
                files,
            })
        })
        .collect()
}

/// Home: the conversation list and a box for a new chat.
async fn home(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    match conversation_items(&state, user.id()) {
        Ok(items) => views::home(
            nav(&user),
            &user.0.display_name,
            &state.confirmations.list(user.id()),
            &items,
        )
        .into_response(),
        Err(e) => internal_error(e),
    }
}

/// One conversation as a chat.
async fn chat_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(conversation): Path<String>,
) -> Response {
    let uid = user.id();
    let build = || -> Result<Option<_>> {
        let mut jobs = state
            .store
            .recent_conversation_jobs(uid, &conversation, CHAT_PAGE_LIMIT)?;
        if jobs.is_empty() {
            return Ok(None);
        }
        jobs.reverse();
        let drive = drive_link(&state, uid);
        let mut files: Vec<views::FileLink> = state
            .store
            .conversation_files(uid, &conversation)?
            .into_iter()
            .map(|f| file_link(&drive, f))
            .collect();
        let pending = state.confirmations.list(uid);
        let messages: Vec<views::ChatMessage> = jobs
            .into_iter()
            .map(|job| {
                let (mine, rest): (Vec<_>, Vec<_>) =
                    files.drain(..).partition(|f| f.job_id == job.id);
                files = rest;
                views::ChatMessage {
                    pending: pending
                        .iter()
                        .filter(|p| p.job_id == job.id)
                        .cloned()
                        .collect(),
                    files: mine,
                    job,
                }
            })
            .collect();
        let items = conversation_items(&state, uid)?;
        let title = items
            .iter()
            .find(|i| i.conversation == conversation)
            .map(|i| i.title.clone())
            .unwrap_or_else(|| messages[0].job.prompt.clone());
        Ok(Some(views::chat(
            nav(&user),
            &title,
            &items,
            &conversation,
            &messages,
        )))
    };
    match build() {
        Ok(Some(page)) => page.into_response(),
        Ok(None) => not_found(&user, "conversation"),
        Err(e) => internal_error(e),
    }
}

async fn activity_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let uid = user.id();
    let build = || -> Result<_> {
        let jobs = state
            .store
            .recent_jobs(uid, JOB_LIST_LIMIT)?
            .into_iter()
            .map(|job| {
                let usage = state.store.usage_totals(Some(&job.id), None)?;
                Ok(JobListItem { job, usage })
            })
            .collect::<Result<Vec<_>>>()?;
        let month_start = month_start();
        let month = state
            .store
            .user_usage_totals(uid, Some(&month_start.to_rfc3339()))?;
        let label = format!("since {}", month_start.format("%b %-d"));
        let schedules = match &state.scheduler {
            Some(s) => s.schedules().list(uid)?,
            None => Vec::new(),
        };
        // Shown only to accounts that may use Home Assistant.
        let rules = match &state.rules {
            Some(r) if state.store.user(uid)?.is_some_and(|u| u.ha_allowed) => Some(r.list(uid)?),
            _ => None,
        };
        Ok(views::activity(
            nav(&user),
            &state.confirmations.list(uid),
            &schedules,
            rules.as_deref(),
            &jobs,
            &month,
            &label,
        ))
    };
    match build() {
        Ok(page) => page.into_response(),
        Err(e) => internal_error(e),
    }
}

fn month_start() -> chrono::DateTime<chrono::Utc> {
    use chrono::Datelike;
    let now = chrono::Utc::now();
    now.date_naive()
        .with_day(1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
        .unwrap_or(now)
}

/// One of `user`'s jobs.
pub(crate) fn own_job(
    state: &AppState,
    user: &CurrentUser,
    id: &str,
) -> Result<Option<jeeves_core::store::JobRow>> {
    Ok(state.store.job(id)?.filter(|j| j.user_id == user.id()))
}

async fn job_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Response {
    let build = || -> Result<Option<_>> {
        let Some(job) = own_job(&state, &user, &id)? else {
            return Ok(None);
        };
        let usage = state.store.usage_totals(Some(&id), None)?;
        let mut audit = state.store.audit_entries(None, Some(&id), 100)?;
        audit.reverse();
        let schedule = match (&job.schedule_id, &state.scheduler) {
            (Some(sid), Some(s)) => s.schedules().get(user.id(), sid)?,
            _ => None,
        };
        Ok(Some(views::job(
            nav(&user),
            &job,
            schedule.as_ref(),
            &usage,
            &state.confirmations.for_job(&id),
            &audit,
        )))
    };
    match build() {
        Ok(Some(page)) => page.into_response(),
        Ok(None) => not_found(&user, "job"),
        Err(e) => internal_error(e),
    }
}

async fn audit_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    match state.store.audit_entries(Some(user.id()), None, 200) {
        Ok(rows) => views::audit(nav(&user), &rows).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct AskForm {
    prompt: String,
    /// A job to reply to: the reply joins its conversation (a schedule's
    /// check-ins, for one).
    #[serde(default)]
    reply_to: Option<String>,
}

/// The conversation a reply to `job_id` joins; `None` if the job isn't the
/// user's (or has no conversation).
fn reply_conversation(
    state: &AppState,
    user: &CurrentUser,
    job_id: &str,
) -> Result<Option<String>> {
    Ok(own_job(state, user, job_id)?.map(|j| jeeves_core::reply_conversation(&j)))
}

async fn ask_form(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<AskForm>,
) -> Response {
    let prompt = form.prompt.trim();
    if prompt.is_empty() {
        return Redirect::to("/").into_response();
    }
    let reply_to = form.reply_to.as_deref().filter(|r| !r.is_empty());
    // A new question starts a chat; a follow-up joins its job's.
    let conversation = match reply_to {
        None => jeeves_core::new_chat(),
        Some(job) => match reply_conversation(&state, &user, job) {
            Ok(Some(c)) => c,
            Ok(None) => return not_found(&user, "job"),
            Err(e) => return internal_error(e),
        },
    };
    let ask = Ask {
        user_id: user.id().to_string(),
        prompt: prompt.to_string(),
        source: "web".into(),
        conversation: conversation.clone(),
    };
    // The job runs on; the chat shows progress and any confirmation.
    match state.dispatcher.dispatch(ask, state.confirmer()).await {
        Ok(_) => Redirect::to(&format!("{}#end", chat_url(&conversation))).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct ConfirmForm {
    decision: String,
}

async fn confirm(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<u64>,
    Form(form): Form<ConfirmForm>,
) -> Response {
    let allow = form.decision == "allow";
    match state.confirmations.answer(user.id(), id, allow) {
        Some(job_id) => {
            // Back where it was asked: the job's conversation, else the job.
            let conversation = own_job(&state, &user, &job_id)
                .ok()
                .flatten()
                .and_then(|j| j.conversation);
            match conversation {
                Some(c) => Redirect::to(&format!("{}#end", chat_url(&c))).into_response(),
                None => Redirect::to(&format!("/jobs/{job_id}")).into_response(),
            }
        }
        None => views::message(
            nav(&user),
            "Already answered",
            "That confirmation was already answered or has expired (unanswered requests are declined).",
        )
        .into_response(),
    }
}

async fn rule_action(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let uid = user.id();
    let Some(rules) = &state.rules else {
        return not_found(&user, "rule");
    };
    let result = match action.as_str() {
        "pause" | "resume" => rules
            .update(
                uid,
                &id,
                jeeves_core::RulePatch {
                    enabled: Some(action == "resume"),
                    ..Default::default()
                },
            )
            .map(|_| ()),
        "delete" => match rules.delete(uid, &id) {
            Ok(false) => return not_found(&user, "rule"),
            r => r.map(|_| ()),
        },
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match result {
        Ok(()) => Redirect::to("/activity#rules").into_response(),
        Err(e) => views::message(nav(&user), "Couldn't do that", &format!("{e:#}")).into_response(),
    }
}

async fn schedule_action(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let uid = user.id();
    let Some(scheduler) = &state.scheduler else {
        return views::message(
            nav(&user),
            "Scheduler off",
            "The scheduler is turned off in the configuration.",
        )
        .into_response();
    };
    let schedules = scheduler.schedules();
    let result = match action.as_str() {
        "pause" | "resume" => schedules
            .update(
                uid,
                &id,
                SchedulePatch {
                    enabled: Some(action == "resume"),
                    ..Default::default()
                },
            )
            .await
            .map(|_| None),
        "run" => scheduler.run_now(uid, &id).map(Some),
        "delete" => match schedules.delete(uid, &id) {
            Ok(false) => return not_found(&user, "schedule"),
            r => r.map(|_| None),
        },
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match result {
        Ok(Some(job_id)) => Redirect::to(&format!("/jobs/{job_id}")).into_response(),
        Ok(None) => Redirect::to("/activity#schedules").into_response(),
        Err(e) => views::message(nav(&user), "Couldn't do that", &format!("{e:#}")).into_response(),
    }
}

// ---- API ----

#[derive(Deserialize)]
struct ApiAsk {
    prompt: String,
    /// Separate history per caller if wanted; defaults to "api".
    conversation: Option<String>,
    /// The answer will be spoken (Siri, HA Assist): ask for short plain speech.
    #[serde(default)]
    voice: bool,
    /// A job to reply to (e.g. a coach check-in): the reply joins that
    /// job's conversation instead of `conversation`.
    #[serde(default)]
    reply_to: Option<String>,
}

/// Starts a job. Interactive answers are awaited (up to `web.api_wait_secs`);
/// research jobs return at once. `text` is always something a voice
/// assistant can read out.
async fn api_ask(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<ApiAsk>,
) -> Response {
    let prompt = body.prompt.trim();
    if prompt.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "prompt is empty"})),
        )
            .into_response();
    }
    let conversation = match body.reply_to.as_deref().filter(|r| !r.is_empty()) {
        None => api_conversation(body.conversation),
        Some(job) => match reply_conversation(&state, &user, job) {
            Ok(Some(c)) => c,
            Ok(None) => {
                return (StatusCode::NOT_FOUND, Json(json!({"error": "no such job"})))
                    .into_response();
            }
            Err(e) => return internal_error(e),
        },
    };
    let ask = Ask {
        user_id: user.id().to_string(),
        prompt: prompt.to_string(),
        source: if body.voice {
            jeeves_core::VOICE_SOURCE
        } else {
            "api"
        }
        .into(),
        conversation,
        // The app's chat and Siri keep their running context.
    };
    let job = match state.dispatcher.dispatch(ask, state.confirmer()).await {
        Ok(job) => job,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "api ask failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("{e:#}")})),
            )
                .into_response();
        }
    };
    match job.kind {
        JobKind::Research | JobKind::Watch => Json(json!({
            "job_id": job.job_id,
            "kind": JobKind::Research.as_str(),
            "status": "running",
            "text": format!("Started “{}”. The result will be on the dashboard.", job.title),
        }))
        .into_response(),
        JobKind::Interactive => Json(next_step(&state, &job.job_id).await).into_response(),
    }
}

/// The stored conversation id for an API caller's conversation name.
pub(crate) fn api_conversation(name: Option<String>) -> String {
    name.filter(|c| !c.trim().is_empty())
        .map(|c| format!("{API_CONVERSATION}:{}", c.trim()))
        .unwrap_or_else(|| API_CONVERSATION.into())
}

/// How often `next_step` looks at the job.
const STEP_POLL: Duration = Duration::from_millis(200);

/// Waits (up to `web.api_wait_secs`) until the job finishes or asks for a
/// confirmation, and says which, in words a voice assistant can read out.
pub(crate) async fn next_step(state: &AppState, job_id: &str) -> serde_json::Value {
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(state.config.web.api_wait_secs);
    loop {
        if let Some(p) = state.confirmations.for_job(job_id).into_iter().next() {
            return json!({
                "job_id": job_id,
                "kind": JobKind::Interactive.as_str(),
                "status": "needs_confirmation",
                "text": format!("I need your OK to {}. Allow it?", p.summary),
                "confirmation": {"id": p.id, "tool": p.tool, "class": p.class, "summary": p.summary},
            });
        }
        match state.store.job(job_id) {
            Ok(Some(job)) if job.status != "running" => {
                let text = match (job.result, job.error) {
                    (Some(r), _) if !r.trim().is_empty() => r,
                    (_, Some(e)) => format!("Sorry, that failed: {e}"),
                    _ => format!("The job ended: {}.", job.status),
                };
                return json!({"job_id": job_id, "kind": job.kind, "status": job.status, "text": text});
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %format!("{e:#}"), "job lookup failed"),
        }
        if tokio::time::Instant::now() >= deadline {
            return json!({
                "job_id": job_id,
                "kind": JobKind::Interactive.as_str(),
                "status": "running",
                "text": "Still working on it. The answer will be on the dashboard.",
            });
        }
        tokio::time::sleep(STEP_POLL).await;
    }
}

async fn api_confirmations(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let pending: Vec<_> = state
        .confirmations
        .list(user.id())
        .iter()
        .map(confirmation_json)
        .collect();
    Json(json!({"confirmations": pending})).into_response()
}

#[derive(Deserialize)]
struct ApiConfirm {
    allow: bool,
}

/// Answers a confirmation, then waits for the job's next step.
async fn api_confirm(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<u64>,
    Json(body): Json<ApiConfirm>,
) -> Response {
    match state.confirmations.answer(user.id(), id, body.allow) {
        Some(job_id) => Json(next_step(&state, &job_id).await).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": "no such confirmation",
                "text": "That confirmation was already answered or has expired.",
            })),
        )
            .into_response(),
    }
}

// ---- API tokens ----

async fn tokens_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    match state.store.api_tokens(user.id()) {
        Ok(tokens) => views::tokens(nav(&user), &tokens, None).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
}

/// `jeeves://connect?url=…&token=…` for the iOS app, as this server was
/// reached (`Host`, and `X-Forwarded-Proto` behind `tailscale serve`).
fn connect_url(headers: &HeaderMap, token: &str) -> Option<String> {
    let base = base_url(headers)?;
    let mut url = url::Url::parse("jeeves://connect").ok()?;
    url.query_pairs_mut()
        .append_pair("url", &base)
        .append_pair("token", token);
    Some(url.into())
}

/// The QR code as inline SVG (no external resources, so the CSP allows it).
fn qr_svg(data: &str) -> Option<String> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let svg = code
        .render::<qrcode::render::svg::Color<'_>>()
        .min_dimensions(200, 200)
        .quiet_zone(false)
        .build();
    // Drop the XML declaration; the <svg> element goes inline.
    svg.find("<svg")
        .map(|i| svg[i..].replacen("<svg", "<svg width=\"100%\" height=\"100%\"", 1))
}

async fn create_token(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let uid = user.id();
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return views::message(
            nav(&user),
            "Name needed",
            "Give the token a name of up to 60 characters.",
        )
        .into_response();
    }
    let created = auth::new_api_token().and_then(|(token, hash)| {
        state.store.create_api_token(uid, name, &hash)?;
        Ok(token)
    });
    match created.and_then(|token| Ok((token, state.store.api_tokens(uid)?))) {
        Ok((token, tokens)) => {
            tracing::info!(name, user = user.0.username, "api token created");
            let qr = connect_url(&headers, &token).and_then(|u| qr_svg(&u));
            views::tokens(nav(&user), &tokens, Some((name, &token, qr.as_deref()))).into_response()
        }
        Err(e) => internal_error(e),
    }
}

async fn revoke_token(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Response {
    match state.store.revoke_api_token(user.id(), &id) {
        Ok(_) => Redirect::to("/tokens").into_response(),
        Err(e) => internal_error(e),
    }
}

fn confirmation_json(p: &confirm::PendingView) -> serde_json::Value {
    json!({"id": p.id, "job_id": p.job_id, "tool": p.tool, "class": p.class,
           "summary": p.summary, "input": p.input, "asked_at": p.asked_at.to_rfc3339()})
}

/// A job for the API. `full`: the whole answer, else a preview.
pub(crate) fn job_json(
    state: &AppState,
    job: jeeves_core::store::JobRow,
    full: bool,
) -> Result<serde_json::Value> {
    const PREVIEW_CHARS: usize = 240;
    let usage = state.store.usage_totals(Some(&job.id), None)?;
    let text = job.result.map(|t| {
        if full || t.chars().count() <= PREVIEW_CHARS {
            t
        } else {
            format!("{}…", t.chars().take(PREVIEW_CHARS).collect::<String>())
        }
    });
    let confirmations: Vec<_> = state
        .confirmations
        .for_job(&job.id)
        .iter()
        .map(confirmation_json)
        .collect();
    Ok(json!({
        "job_id": job.id,
        "kind": job.kind,
        "status": job.status,
        "source": job.source,
        "prompt": job.prompt,
        "text": text,
        "error": job.error,
        "created_at": job.created_at,
        "finished_at": job.finished_at,
        "scheduled": job.schedule_id.is_some(),
        "cost_usd": (usage.unpriced_calls == 0).then_some(usage.cost_usd),
        "pending_confirmations": confirmations.len(),
        "confirmations": confirmations,
    }))
}

#[derive(Deserialize)]
struct JobsQuery {
    limit: Option<usize>,
    /// The API conversation name (as sent to `/api/ask`); all jobs if absent.
    conversation: Option<String>,
    #[serde(default)]
    full: bool,
}

async fn api_jobs(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<JobsQuery>,
) -> Response {
    let uid = user.id();
    let limit = q.limit.unwrap_or(JOB_LIST_LIMIT).clamp(1, 100);
    let build = || -> Result<serde_json::Value> {
        let jobs = match q.conversation {
            Some(c) => {
                state
                    .store
                    .recent_conversation_jobs(uid, &api_conversation(Some(c)), limit)?
            }
            None => state.store.recent_jobs(uid, limit)?,
        };
        let jobs = jobs
            .into_iter()
            .map(|j| job_json(&state, j, q.full))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"jobs": jobs}))
    };
    match build() {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn api_job(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Response {
    let build = || -> Result<Option<serde_json::Value>> {
        match own_job(&state, &user, &id)? {
            Some(job) => Ok(Some(job_json(&state, job, true)?)),
            None => Ok(None),
        }
    };
    match build() {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "no such job"}))).into_response(),
        Err(e) => internal_error(e),
    }
}

// ---- push devices ----

#[derive(Deserialize)]
struct DeviceBody {
    apns_token: String,
    name: String,
    environment: String,
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn valid_apns_token(t: &str) -> bool {
    (32..=200).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn api_register_device(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<ApiCaller>,
    Json(body): Json<DeviceBody>,
) -> Response {
    let Some(token_id) = caller.token_id else {
        return api_error(
            StatusCode::FORBIDDEN,
            "register devices with an API token, not the password",
        );
    };
    let apns_token = body.apns_token.trim().to_ascii_lowercase();
    if !valid_apns_token(&apns_token) {
        return api_error(StatusCode::BAD_REQUEST, "apns_token must be hex");
    }
    if !matches!(body.environment.as_str(), "production" | "sandbox") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "environment must be production or sandbox",
        );
    }
    let name: String = body.name.trim().chars().take(60).collect();
    let device = jeeves_core::PushDevice {
        apns_token,
        name: if name.is_empty() {
            "iPhone".into()
        } else {
            name
        },
        environment: body.environment,
    };
    match state.store.upsert_push_device(&token_id, &device) {
        Ok(()) => {
            tracing::info!(
                name = device.name,
                environment = device.environment,
                "push device registered"
            );
            Json(json!({"registered": true})).into_response()
        }
        Err(e) => internal_error(e),
    }
}

async fn api_forget_device(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<ApiCaller>,
    Path(apns_token): Path<String>,
) -> Response {
    let Some(token_id) = caller.token_id else {
        return api_error(
            StatusCode::FORBIDDEN,
            "use the API token the device registered with",
        );
    };
    match state
        .store
        .delete_push_device(&token_id, &apns_token.to_ascii_lowercase())
    {
        Ok(removed) => Json(json!({"removed": removed})).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn api_me(Extension(user): Extension<CurrentUser>) -> Response {
    Json(json!({"username": user.0.username, "display_name": user.0.display_name})).into_response()
}

// ---- settings (the user's own credentials) ----

fn settings_view(state: &AppState, user: &CurrentUser, note: Option<(bool, String)>) -> Response {
    settings_view_open(state, user, note, None)
}

/// Settings, with one email provider's form open (after a failed attempt).
fn settings_view_open(
    state: &AppState,
    user: &CurrentUser,
    note: Option<(bool, String)>,
    provider: Option<&str>,
) -> Response {
    use jeeves_email::providers::Provider;
    let pending = {
        let mut map = state.outlook_pending.lock().unwrap();
        map.retain(|_, p| p.expires > std::time::Instant::now());
        map.get(user.id()).map(|p| {
            (
                p.name.clone(),
                p.username.clone(),
                p.code.user_code.clone(),
                p.code.verification_uri.clone(),
            )
        })
    };
    let choices = views::EmailChoices {
        proton_unavailable: Provider::Proton.unavailable(&state.config.email),
        outlook_unavailable: Provider::Outlook.unavailable(&state.config.email),
        outlook_pending: pending
            .as_ref()
            .map(|(n, u, c, uri)| (n.as_str(), u.as_str(), c.as_str(), uri.as_str())),
        selected: provider,
    };
    let secrets = if state.secrets.enabled() {
        match state.secrets.load(user.id()) {
            Ok(s) => Some(s),
            Err(e) => return internal_error(e),
        }
    } else {
        None
    };
    let prefs = match state.store.user_prefs(user.id()) {
        Ok(p) => p,
        Err(e) => return internal_error(e),
    };
    views::settings(
        nav(user),
        secrets.as_ref(),
        &prefs,
        user.0.ha_allowed,
        &choices,
        note.as_ref().map(|(ok, t)| (*ok, t.as_str())),
    )
    .into_response()
}

async fn settings_page(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    settings_view(&state, &user, None)
}

#[derive(Deserialize)]
struct NeutrinoForm {
    #[serde(default)]
    url: String,
    token: String,
}

#[derive(Deserialize)]
struct LocationForm {
    #[serde(default)]
    city: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    timezone: String,
}

/// Checks the location form: `Ok(None)` when it is all empty.
fn parse_location(form: &LocationForm) -> Result<Option<jeeves_core::UserLocation>, &'static str> {
    let field = |s: &str| {
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        (!s.is_empty()).then_some(s)
    };
    let loc = jeeves_core::UserLocation {
        city: field(&form.city),
        region: field(&form.region),
        country: field(&form.country).map(|c| c.to_uppercase()),
        timezone: field(&form.timezone),
    };
    if [&loc.city, &loc.region, &loc.timezone]
        .iter()
        .any(|f| f.as_ref().is_some_and(|f| f.chars().count() > 64))
    {
        return Err("Keep each field under 64 characters.");
    }
    if loc
        .country
        .as_ref()
        .is_some_and(|c| c.len() != 2 || !c.chars().all(|ch| ch.is_ascii_alphabetic()))
    {
        return Err("Country is a two-letter code, like US or GB.");
    }
    if loc.timezone.as_ref().is_some_and(|t| {
        !t.contains('/')
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
    }) {
        return Err("Time zone looks like America/Los_Angeles.");
    }
    Ok((loc != jeeves_core::UserLocation::default()).then_some(loc))
}

async fn save_location(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<LocationForm>,
) -> Response {
    let note = match parse_location(&form) {
        Err(why) => (false, why.to_string()),
        Ok(loc) => match state.store.set_user_location(user.id(), loc.as_ref()) {
            Ok(()) if loc.is_some() => (true, "Home location saved.".into()),
            Ok(()) => (true, "Home location cleared.".into()),
            Err(e) => return internal_error(e),
        },
    };
    settings_view(&state, &user, Some(note))
}

#[derive(Deserialize)]
struct QuietForm {
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
}

async fn save_quiet_hours(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<QuietForm>,
) -> Response {
    let parse = |t: &str| {
        chrono::NaiveTime::parse_from_str(t.trim(), "%H:%M")
            .ok()
            .map(|t| t.format("%H:%M").to_string())
    };
    let note = match (form.from.trim(), form.to.trim()) {
        ("", "") => match state.store.set_quiet_hours(user.id(), None) {
            Ok(()) => (true, "No quiet hours.".to_string()),
            Err(e) => return internal_error(e),
        },
        (from, to) => match (parse(from), parse(to)) {
            (Some(f), Some(t)) if f != t => {
                match state.store.set_quiet_hours(user.id(), Some((&f, &t))) {
                    Ok(()) => (true, format!("Quiet from {f} to {t}.")),
                    Err(e) => return internal_error(e),
                }
            }
            _ => (
                false,
                "Give two different times, like 22:00 and 07:00.".into(),
            ),
        },
    };
    settings_view(&state, &user, Some(note))
}

async fn save_neutrino(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<NeutrinoForm>,
) -> Response {
    // A connection string from Neutrino carries the address, the token and,
    // for Drive, the folder and agent key.
    let creds = if form
        .token
        .trim()
        .starts_with(jeeves_neutrino::drive::CONNECTION_PREFIX)
    {
        match jeeves_neutrino::drive::parse_connection(form.token.trim()) {
            Ok(c) => NeutrinoCreds {
                url: c.url,
                token: c.token,
                drive: c.drive,
            },
            Err(e) => {
                return settings_view(&state, &user, Some((false, format!("Not saved: {e:#}"))));
            }
        }
    } else {
        NeutrinoCreds {
            url: form.url.trim().trim_end_matches('/').to_string(),
            token: form.token.trim().to_string(),
            drive: None,
        }
    };
    if !(creds.url.starts_with("https://") || creds.url.starts_with("http://"))
        || creds.token.is_empty()
    {
        return settings_view(
            &state,
            &user,
            Some((
                false,
                "Give a connection string, or the Neutrino address (https://…) and a token.".into(),
            )),
        );
    }
    let checked = match &state.checker {
        Some(c) => match c.neutrino(&creds).await {
            Ok(what) => format!("Neutrino connected: {what}."),
            Err(e) => {
                return settings_view(
                    &state,
                    &user,
                    Some((false, format!("Not saved: Neutrino said {e:#}"))),
                );
            }
        },
        None => "Neutrino saved.".into(),
    };
    match state
        .secrets
        .update(user.id(), |s| s.neutrino = Some(creds))
    {
        Ok(()) => {
            tracing::info!(user = user.0.username, "neutrino credentials saved");
            settings_view(&state, &user, Some((true, checked)))
        }
        Err(e) => settings_view(&state, &user, Some((false, format!("{e:#}")))),
    }
}

async fn remove_neutrino(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    match state.secrets.update(user.id(), |s| s.neutrino = None) {
        Ok(()) => settings_view(&state, &user, Some((true, "Neutrino removed.".into()))),
        Err(e) => settings_view(&state, &user, Some((false, format!("{e:#}")))),
    }
}

#[derive(Deserialize)]
struct EmailForm {
    /// gmail, yahoo, proton or other (Outlook signs in instead).
    #[serde(default)]
    provider: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    host: String,
    port: Option<String>,
    #[serde(default)]
    security: String,
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    mailboxes: String,
}

fn parse_mailboxes(text: &str) -> Vec<String> {
    let boxes: Vec<String> = text
        .split(',')
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    if boxes.is_empty() {
        vec!["INBOX".into()]
    } else {
        boxes
    }
}

/// The account name: as typed, else the provider's id.
fn account_name(typed: &str, provider: &str) -> String {
    let typed = typed.trim().to_ascii_lowercase();
    if typed.is_empty() {
        provider.to_string()
    } else {
        typed
    }
}

/// Whether the user may add an account called `name`.
fn check_new_account(state: &AppState, user: &CurrentUser, name: &str) -> Result<(), String> {
    if accounts::check_username(name).is_err() {
        return Err("Name the account with a short lower-case word, e.g. gmail.".into());
    }
    let current = state
        .secrets
        .load(user.id())
        .map_err(|e| format!("{e:#}"))?;
    if current.email.iter().any(|a| a.name == name) {
        return Err(format!(
            "There is already an account named {name}; remove it first or pick another name."
        ));
    }
    if current.email.len() >= MAX_EMAIL_ACCOUNTS {
        return Err(format!("At most {MAX_EMAIL_ACCOUNTS} email accounts."));
    }
    Ok(())
}

/// Checks the account by logging in, then stores it.
async fn save_email_account(state: &AppState, user: &CurrentUser, creds: EmailCreds) -> Response {
    let name = creds.name.clone();
    let provider = creds.provider.clone();
    let fail = |msg: String| settings_view_open(state, user, Some((false, msg)), Some(&provider));
    let checked = match &state.checker {
        Some(c) => match c.email(&creds).await {
            Ok(what) => format!("{name} connected: {what}."),
            Err(e) => {
                let raw = format!("{e:#}");
                let provider = jeeves_email::providers::Provider::from_id(&provider);
                return fail(
                    match jeeves_email::providers::login_refused(provider, &raw) {
                        Some(why) => format!("Not saved: {why}"),
                        None => format!("Not saved: {raw}"),
                    },
                );
            }
        },
        None => format!("{name} saved."),
    };
    // Checked again: another tab may have added one meanwhile.
    if let Err(msg) = check_new_account(state, user, &name) {
        return fail(msg);
    }
    match state.secrets.update(user.id(), |s| s.email.push(creds)) {
        Ok(()) => {
            tracing::info!(
                user = user.0.username,
                account = name,
                provider,
                "email account saved"
            );
            settings_view(state, user, Some((true, checked)))
        }
        Err(e) => fail(format!("{e:#}")),
    }
}

/// Most email accounts per user.
const MAX_EMAIL_ACCOUNTS: usize = 5;

async fn add_email(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<EmailForm>,
) -> Response {
    use jeeves_email::providers::Provider;
    let provider = Provider::from_id(form.provider.trim());
    let fail =
        |msg: String| settings_view_open(&state, &user, Some((false, msg)), Some(provider.id()));
    if provider == Provider::Outlook {
        return fail("Outlook accounts are added by signing in with Microsoft.".into());
    }
    if let Some(why) = provider.unavailable(&state.config.email) {
        return fail(why.into());
    }
    let name = account_name(&form.name, provider.id());
    if provider == Provider::Other && form.name.trim().is_empty() {
        return fail("Name the account with a short lower-case word, e.g. work.".into());
    }
    let (host, port, security) = match provider.server() {
        Some((host, port, security)) => (host.to_string(), port, security),
        None if provider == Provider::Proton => {
            // Where Bridge is comes from the server's settings at each use.
            let bridge = state.config.email.proton.as_ref().expect("checked above");
            (bridge.host.clone(), bridge.port, bridge.security)
        }
        None => {
            let security = if form.security == "starttls" {
                jeeves_core::config::ImapSecurity::Starttls
            } else {
                jeeves_core::config::ImapSecurity::Tls
            };
            let default_port = match security {
                jeeves_core::config::ImapSecurity::Tls => 993,
                jeeves_core::config::ImapSecurity::Starttls => 143,
            };
            let port = match form
                .port
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                None => default_port,
                Some(p) => p.parse::<u16>().unwrap_or(0),
            };
            let host = form.host.trim().to_ascii_lowercase();
            if port == 0
                || host.is_empty()
                || !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            {
                return fail("Give the IMAP server (e.g. imap.example.com) and port.".into());
            }
            (host, port, security)
        }
    };
    let creds = EmailCreds {
        name: name.clone(),
        host,
        port,
        username: form.username.trim().to_string(),
        // App passwords are often shown with spaces ("abcd efgh ...").
        password: form.password.split_whitespace().collect(),
        mailboxes: parse_mailboxes(&form.mailboxes),
        provider: provider.id().to_string(),
        security,
        oauth_refresh: None,
    };
    if creds.username.is_empty() || creds.password.is_empty() {
        return fail("Give the account's address and password.".into());
    }
    if let Err(msg) = check_new_account(&state, &user, &name) {
        return fail(msg);
    }
    save_email_account(&state, &user, creds).await
}

#[derive(Deserialize)]
struct OutlookForm {
    #[serde(default)]
    name: String,
    username: String,
    #[serde(default)]
    mailboxes: String,
}

/// Starts a Microsoft sign-in: shows the user a code to enter.
async fn outlook_start(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<OutlookForm>,
) -> Response {
    use jeeves_email::providers::Provider;
    let fail = |msg: String| settings_view_open(&state, &user, Some((false, msg)), Some("outlook"));
    let Some(app) = state.config.email.outlook.clone() else {
        return fail(
            Provider::Outlook
                .unavailable(&state.config.email)
                .unwrap_or_default()
                .into(),
        );
    };
    let name = account_name(&form.name, "outlook");
    let username = form.username.trim().to_string();
    if !username.contains('@') {
        return fail("Give your Outlook address.".into());
    }
    if let Err(msg) = check_new_account(&state, &user, &name) {
        return fail(msg);
    }
    let code = match jeeves_email::oauth::start(&app).await {
        Ok(c) => c,
        Err(e) => return fail(format!("{e:#}")),
    };
    let expires = std::time::Instant::now() + Duration::from_secs(code.expires_in.min(1800));
    state.outlook_pending.lock().unwrap().insert(
        user.id().to_string(),
        OutlookSignIn {
            name,
            username,
            mailboxes: parse_mailboxes(&form.mailboxes),
            code,
            expires,
        },
    );
    settings_view_open(&state, &user, None, Some("outlook"))
}

/// Asks Microsoft whether the user finished signing in; saves the account if so.
async fn outlook_finish(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let fail = |msg: String| settings_view_open(&state, &user, Some((false, msg)), Some("outlook"));
    let (Some(app), Some((device_code, name, username, mailboxes))) = (
        state.config.email.outlook.clone(),
        state
            .outlook_pending
            .lock()
            .unwrap()
            .get(user.id())
            .map(|p| {
                (
                    p.code.device_code.clone(),
                    p.name.clone(),
                    p.username.clone(),
                    p.mailboxes.clone(),
                )
            }),
    ) else {
        return fail("No Microsoft sign-in is waiting; start again.".into());
    };
    let refresh_token = match jeeves_email::oauth::poll(&app, &device_code).await {
        Ok(jeeves_email::oauth::Poll::Pending) => {
            return fail("Microsoft says the sign-in isn't finished yet. Enter the code, accept, then press the button again.".into());
        }
        Ok(jeeves_email::oauth::Poll::Done { refresh_token }) => refresh_token,
        Err(e) => {
            state.outlook_pending.lock().unwrap().remove(user.id());
            return fail(format!("{e:#}"));
        }
    };
    state.outlook_pending.lock().unwrap().remove(user.id());
    let creds = EmailCreds {
        name,
        host: jeeves_email::oauth::HOST.into(),
        port: 993,
        username,
        password: String::new(),
        mailboxes,
        provider: "outlook".into(),
        security: jeeves_core::config::ImapSecurity::Tls,
        oauth_refresh: Some(refresh_token),
    };
    save_email_account(&state, &user, creds).await
}

async fn outlook_cancel(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    state.outlook_pending.lock().unwrap().remove(user.id());
    settings_view(&state, &user, None)
}

async fn remove_email(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
) -> Response {
    match state
        .secrets
        .update(user.id(), |s| s.email.retain(|a| a.name != name))
    {
        Ok(()) => settings_view(&state, &user, Some((true, format!("{name} removed.")))),
        Err(e) => settings_view(&state, &user, Some((false, format!("{e:#}")))),
    }
}

// ---- admin: accounts only ----

fn admin_view(state: &AppState, link: Option<(&str, &str, &str)>, status: StatusCode) -> Response {
    let month_start = month_start();
    let build = || -> Result<_> {
        let users = state
            .store
            .users()?
            .into_iter()
            .map(|user| {
                let month = state
                    .store
                    .user_usage_totals(&user.id, Some(&month_start.to_rfc3339()))?;
                Ok(views::AdminUser { user, month })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(views::admin(
            &users,
            &format!("since {}", month_start.format("%b %-d")),
            link,
        ))
    };
    match build() {
        Ok(page) => (status, page).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn admin_page(State(state): State<Arc<AppState>>) -> Response {
    admin_view(&state, None, StatusCode::OK)
}

/// Makes a one-time link for `user_id` and shows it on the admin page.
fn make_link(state: &AppState, headers: &HeaderMap, user: &UserRow, kind: &str) -> Response {
    let made = auth::new_session_token().and_then(|(token, hash)| {
        let expires = chrono::Utc::now() + chrono::Duration::days(LINK_DAYS);
        state
            .store
            .create_invite(&user.id, kind, &hash, &expires.to_rfc3339())?;
        Ok(token)
    });
    match made {
        Ok(token) => {
            let base = base_url(headers).unwrap_or_default();
            let url = format!("{base}/invite/{token}");
            tracing::info!(username = user.username, kind, "link made");
            admin_view(state, Some((&user.username, kind, &url)), StatusCode::OK)
        }
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct InviteForm {
    username: String,
    display_name: String,
    #[serde(default)]
    ha: Option<String>,
}

async fn admin_invite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<InviteForm>,
) -> Response {
    let username = form.username.trim().to_ascii_lowercase();
    let display_name: String = form.display_name.trim().chars().take(60).collect();
    let refuse = |msg: &str| {
        (
            StatusCode::BAD_REQUEST,
            views::message(Nav::Admin, "Couldn't invite", msg),
        )
            .into_response()
    };
    if let Err(e) = accounts::check_username(&username) {
        return refuse(&e.to_string());
    }
    if display_name.is_empty() {
        return refuse("Give their name.");
    }
    let created = state.store.create_user(&NewUser {
        username: &username,
        display_name: &display_name,
        password_hash: None,
        role: jeeves_core::store::ROLE_USER,
        status: "invited",
        ha_allowed: form.ha.is_some(),
        note: None,
    });
    let user = match created.and_then(|id| state.store.user(&id)) {
        Ok(Some(u)) => u,
        Ok(None) => return internal_error(anyhow::anyhow!("new user vanished")),
        Err(e) => return refuse(&format!("{e:#}")),
    };
    make_link(&state, &headers, &user, "invite")
}

async fn admin_user_action(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let user = match state.store.user(&id) {
        Ok(Some(u)) if !u.is_admin() => u,
        Ok(_) => {
            return (
                StatusCode::NOT_FOUND,
                views::message(Nav::Admin, "Not found", "There is no such user."),
            )
                .into_response();
        }
        Err(e) => return internal_error(e),
    };
    let store = &state.store;
    let result = match action.as_str() {
        "approve" if user.status == "pending" => store.set_user_status(&id, "active").map(|_| ()),
        "refuse" if matches!(user.status.as_str(), "pending" | "invited") => {
            store.delete_unused_user(&id).map(|_| ())
        }
        "disable" => store.set_user_status(&id, "disabled").map(|_| ()),
        "enable" if user.status == "disabled" => store
            .set_user_status(
                &id,
                if user.password_hash.is_some() || user.approved_at.is_some() {
                    "active"
                } else {
                    "invited"
                },
            )
            .map(|_| ()),
        "reset" if matches!(user.status.as_str(), "active" | "invited") => {
            let kind = if user.status == "invited" {
                "invite"
            } else {
                "reset"
            };
            return make_link(&state, &headers, &user, kind);
        }
        "ha-on" => store.set_ha_allowed(&id, true).map(|_| ()),
        "ha-off" => store.set_ha_allowed(&id, false).map(|_| ()),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                views::message(
                    Nav::Admin,
                    "Can't do that",
                    "That action doesn't apply to this user.",
                ),
            )
                .into_response();
        }
    };
    match result {
        Ok(()) => {
            tracing::info!(username = user.username, action, "user changed by admin");
            Redirect::to("/admin").into_response()
        }
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests;
