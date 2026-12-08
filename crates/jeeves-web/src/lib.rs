//! The dashboard and HTTP API served by `jeeves serve`.
//!
//! - `GET /` asks and jobs, `GET /jobs/{id}` one job, `GET /audit` tool calls
//! - `POST /api/ask` `{"prompt": "..."}` -> `{"job_id", "kind", "status", "text"}`
//! - `GET /api/jobs/{id}` job as JSON
//! - `GET /api/confirmations` pending confirmations
//! - `POST /api/confirmations/{id}` `{"allow": true}` -> the job's next step
//!
//! `/api/ask` and answering a confirmation return the same shape: `status` is
//! a job status, `running` (still going after `web.api_wait_secs`), or
//! `needs_confirmation` with a `confirmation` {id, tool, class, summary}.
//!
//! Every page needs the dashboard password (session cookie); the API takes it
//! or an API token (`GET /tokens`) as a bearer token. Pages carry a strict Content-Security-Policy and no
//! scripts.

pub mod auth;
pub mod confirm;
pub mod markdown;
pub mod views;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use jeeves_core::{Ask, Config, Dispatcher, JobKind, SchedulePatch, Scheduler, Store};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{Password, require_auth};
use crate::confirm::{WebConfirmations, WebConfirmer};
use crate::views::JobListItem;

/// Conversation ids: the dashboard and the API keep separate histories.
const WEB_CONVERSATION: &str = "web";
const API_CONVERSATION: &str = "api";
const JOB_LIST_LIMIT: usize = 30;
const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);

pub struct AppState {
    pub dispatcher: Arc<Dispatcher>,
    pub store: Arc<Store>,
    pub config: Arc<Config>,
    pub confirmations: Arc<WebConfirmations>,
    pub password: Password,
    /// `None` when the scheduler is off.
    pub scheduler: Option<Arc<Scheduler>>,
}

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
        .route("/", get(home))
        .route("/ask", post(ask_form))
        .route("/jobs/{id}", get(job_page))
        .route("/confirm/{id}", post(confirm))
        .route("/schedules/{id}/{action}", post(schedule_action))
        .route("/audit", get(audit_page))
        .route("/logout", post(logout))
        .route("/api/ask", post(api_ask))
        .route("/api/jobs/{id}", get(api_job))
        .route("/api/confirmations", get(api_confirmations))
        .route("/api/confirmations/{id}", post(api_confirm))
        .route("/tokens", get(tokens_page).post(create_token))
        .route("/tokens/{id}/revoke", post(revoke_token))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/login", get(login_page).post(login))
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
    axum::serve(listener, router(state))
        .await
        .context("web server stopped")
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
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
        views::message("Something went wrong", &format!("{e:#}")),
    )
        .into_response()
}

// ---- login ----

async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let logged_in = auth::cookie_token(&headers).is_some_and(|t| {
        state
            .store
            .web_session_valid(&auth::token_hash(t))
            .unwrap_or(false)
    });
    if logged_in {
        return Redirect::to("/").into_response();
    }
    views::login(false).into_response()
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(State(state): State<Arc<AppState>>, Form(form): Form<LoginForm>) -> Response {
    if !state.password.matches(&form.password) {
        tracing::warn!("failed dashboard login");
        tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        return (StatusCode::UNAUTHORIZED, views::login(true)).into_response();
    }
    let days = state.config.web.session_days;
    let created = auth::new_session_token().and_then(|(token, hash)| {
        let expires = chrono::Utc::now() + chrono::Duration::days(i64::from(days));
        state
            .store
            .create_web_session(&hash, &expires.to_rfc3339())?;
        Ok(token)
    });
    match created {
        Ok(token) => (
            [(
                header::SET_COOKIE,
                auth::session_cookie(&token, u64::from(days) * 86_400),
            )],
            Redirect::to("/"),
        )
            .into_response(),
        Err(e) => internal_error(e),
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

// ---- pages ----

async fn home(State(state): State<Arc<AppState>>) -> Response {
    let build = || -> Result<_> {
        let jobs = state
            .store
            .recent_jobs(JOB_LIST_LIMIT)?
            .into_iter()
            .map(|job| {
                let usage = state.store.usage_totals(Some(&job.id), None)?;
                Ok(JobListItem { job, usage })
            })
            .collect::<Result<Vec<_>>>()?;
        let month_start = month_start();
        let month = state
            .store
            .usage_totals(None, Some(&month_start.to_rfc3339()))?;
        let label = format!("since {}", month_start.format("%b %-d"));
        let schedules = match &state.scheduler {
            Some(s) => s.schedules().list()?,
            None => Vec::new(),
        };
        Ok(views::home(
            &state.confirmations.list(),
            &schedules,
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

async fn job_page(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let build = || -> Result<Option<_>> {
        let Some(job) = state.store.job(&id)? else {
            return Ok(None);
        };
        let usage = state.store.usage_totals(Some(&id), None)?;
        let mut audit = state.store.audit_entries(Some(&id), 100)?;
        audit.reverse();
        let schedule = match (&job.schedule_id, &state.scheduler) {
            (Some(sid), Some(s)) => s.schedules().get(sid)?,
            _ => None,
        };
        Ok(Some(views::job(
            &job,
            schedule.as_ref(),
            &usage,
            &state.confirmations.for_job(&id),
            &audit,
        )))
    };
    match build() {
        Ok(Some(page)) => page.into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            views::message("Not found", "There is no job with that id."),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

async fn audit_page(State(state): State<Arc<AppState>>) -> Response {
    match state.store.audit_entries(None, 200) {
        Ok(rows) => views::audit(&rows).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct AskForm {
    prompt: String,
}

async fn ask_form(State(state): State<Arc<AppState>>, Form(form): Form<AskForm>) -> Response {
    let prompt = form.prompt.trim();
    if prompt.is_empty() {
        return Redirect::to("/").into_response();
    }
    let ask = Ask {
        prompt: prompt.to_string(),
        source: "web".into(),
        conversation: WEB_CONVERSATION.into(),
    };
    // The job runs on; its page shows progress and any confirmation.
    match state.dispatcher.dispatch(ask, state.confirmer()).await {
        Ok(job) => Redirect::to(&format!("/jobs/{}", job.job_id)).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct ConfirmForm {
    decision: String,
}

async fn confirm(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Form(form): Form<ConfirmForm>,
) -> Response {
    let allow = form.decision == "allow";
    match state.confirmations.answer(id, allow) {
        Some(job_id) => Redirect::to(&format!("/jobs/{job_id}")).into_response(),
        None => views::message(
            "Already answered",
            "That confirmation was already answered or has expired (unanswered requests are declined).",
        )
        .into_response(),
    }
}

async fn schedule_action(
    State(state): State<Arc<AppState>>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let Some(scheduler) = &state.scheduler else {
        return views::message(
            "Scheduler off",
            "The scheduler is turned off in the configuration.",
        )
        .into_response();
    };
    let schedules = scheduler.schedules();
    let result = match action.as_str() {
        "pause" | "resume" => schedules
            .update(
                &id,
                SchedulePatch {
                    enabled: Some(action == "resume"),
                    ..Default::default()
                },
            )
            .await
            .map(|_| None),
        "run" => scheduler.run_now(&id).map(Some),
        "delete" => schedules.delete(&id).map(|_| None),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match result {
        Ok(Some(job_id)) => Redirect::to(&format!("/jobs/{job_id}")).into_response(),
        Ok(None) => Redirect::to("/#schedules").into_response(),
        Err(e) => views::message("Couldn't do that", &format!("{e:#}")).into_response(),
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
}

/// Starts a job. Interactive answers are awaited (up to `web.api_wait_secs`);
/// research jobs return at once. `text` is always something a voice
/// assistant can read out.
async fn api_ask(State(state): State<Arc<AppState>>, Json(body): Json<ApiAsk>) -> Response {
    let prompt = body.prompt.trim();
    if prompt.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "prompt is empty"})),
        )
            .into_response();
    }
    let conversation = body
        .conversation
        .filter(|c| !c.trim().is_empty())
        .map(|c| format!("{API_CONVERSATION}:{c}"))
        .unwrap_or_else(|| API_CONVERSATION.into());
    let ask = Ask {
        prompt: prompt.to_string(),
        source: if body.voice {
            jeeves_core::VOICE_SOURCE
        } else {
            "api"
        }
        .into(),
        conversation,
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
        JobKind::Research => Json(json!({
            "job_id": job.job_id,
            "kind": JobKind::Research.as_str(),
            "status": "running",
            "text": format!("Started “{}”. The result will be on the dashboard.", job.title),
        }))
        .into_response(),
        JobKind::Interactive => Json(next_step(&state, &job.job_id).await).into_response(),
    }
}

/// How often `next_step` looks at the job.
const STEP_POLL: Duration = Duration::from_millis(200);

/// Waits (up to `web.api_wait_secs`) until the job finishes or asks for a
/// confirmation, and says which, in words a voice assistant can read out.
async fn next_step(state: &AppState, job_id: &str) -> serde_json::Value {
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

async fn api_confirmations(State(state): State<Arc<AppState>>) -> Response {
    let pending: Vec<_> = state
        .confirmations
        .list()
        .into_iter()
        .map(|p| {
            json!({"id": p.id, "job_id": p.job_id, "tool": p.tool, "class": p.class,
                   "summary": p.summary, "input": p.input, "asked_at": p.asked_at.to_rfc3339()})
        })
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
    Path(id): Path<u64>,
    Json(body): Json<ApiConfirm>,
) -> Response {
    match state.confirmations.answer(id, body.allow) {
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

async fn tokens_page(State(state): State<Arc<AppState>>) -> Response {
    match state.store.api_tokens() {
        Ok(tokens) => views::tokens(&tokens, None).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
}

async fn create_token(State(state): State<Arc<AppState>>, Form(form): Form<TokenForm>) -> Response {
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return views::message(
            "Name needed",
            "Give the token a name of up to 60 characters.",
        )
        .into_response();
    }
    let created = auth::new_api_token().and_then(|(token, hash)| {
        state.store.create_api_token(name, &hash)?;
        Ok(token)
    });
    match created.and_then(|token| Ok((token, state.store.api_tokens()?))) {
        Ok((token, tokens)) => {
            tracing::info!(name, "api token created");
            views::tokens(&tokens, Some((name, &token))).into_response()
        }
        Err(e) => internal_error(e),
    }
}

async fn revoke_token(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.store.revoke_api_token(&id) {
        Ok(_) => Redirect::to("/tokens").into_response(),
        Err(e) => internal_error(e),
    }
}

async fn api_job(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let build = || -> Result<Option<serde_json::Value>> {
        let Some(job) = state.store.job(&id)? else {
            return Ok(None);
        };
        let usage = state.store.usage_totals(Some(&id), None)?;
        Ok(Some(json!({
            "job_id": job.id,
            "kind": job.kind,
            "status": job.status,
            "prompt": job.prompt,
            "text": job.result,
            "error": job.error,
            "created_at": job.created_at,
            "finished_at": job.finished_at,
            "cost_usd": (usage.unpriced_calls == 0).then_some(usage.cost_usd),
            "pending_confirmations": state.confirmations.for_job(&id).len(),
        })))
    };
    match build() {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "no such job"}))).into_response(),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests;
