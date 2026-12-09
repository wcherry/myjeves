//! Jeeves as an MCP server, for Claude Code and other MCP clients: the
//! Streamable HTTP transport at `/mcp`, answering each JSON-RPC request
//! with plain JSON (no event streams, no sessions). Callers authenticate
//! with an API token and act as its user.
//!
//! Confirmations are deliberately not exposed: an action that needs the
//! user's OK waits for a person on the phone or dashboard, never for
//! another agent.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use jeeves_core::{Ask, JobKind};
use serde_json::{Value, json};

use crate::auth::{CurrentUser, origin_ok};
use crate::{AppState, api_conversation, job_json, next_step, own_job};

/// Protocol versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Jobs asked through MCP share this conversation (`api:mcp`).
const CONVERSATION: &str = "mcp";

const INSTRUCTIONS: &str = "Jeeves is the user's personal assistant at home. It knows their \
    calendar and tasks (Neutrino), email, schedules and, if allowed, their Home Assistant devices. \
    Use `ask` for anything about those, or to have Jeeves do something (turn off the lights, \
    add a task, watch for news). Long research runs in the background: `get_job` fetches the \
    result later. Actions that need the user's OK wait for them on their phone or the Jeeves \
    dashboard; you can't approve them.";

fn tools() -> Value {
    json!([
        {
            "name": "ask",
            "description": "Ask Jeeves something or have it do something, as the user. Quick \
                requests are answered directly; reports and plans start a background job (use \
                get_job for the result). Give the request in full: Jeeves sees only recent \
                requests made through this connection, not your conversation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "The request, in plain language."},
                    "reply_to": {"type": "string", "description": "Optional job id to reply to (e.g. a scheduled check-in); the reply joins that job's conversation."}
                },
                "required": ["prompt"],
                "additionalProperties": false
            },
            "annotations": {"title": "Ask Jeeves", "readOnlyHint": false, "openWorldHint": true}
        },
        {
            "name": "get_job",
            "description": "A Jeeves job's status and full answer (or error), by job id.",
            "inputSchema": {
                "type": "object",
                "properties": {"job_id": {"type": "string"}},
                "required": ["job_id"],
                "additionalProperties": false
            },
            "annotations": {"title": "Get a Jeeves job", "readOnlyHint": true}
        },
        {
            "name": "list_jobs",
            "description": "The user's recent Jeeves jobs from every interface (dashboard, phone, \
                voice, schedules), newest first, with short previews of the answers.",
            "inputSchema": {
                "type": "object",
                "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10."}},
                "additionalProperties": false
            },
            "annotations": {"title": "List Jeeves jobs", "readOnlyHint": true}
        },
        {
            "name": "list_schedules",
            "description": "The user's Jeeves schedules: recurring jobs, watchers and check-ins, \
                with timing, next run and last result. Ask Jeeves (the ask tool) to create or \
                change them.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": {"title": "List Jeeves schedules", "readOnlyHint": true}
        }
    ])
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// POST /mcp: one JSON-RPC message.
pub async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Browsers can't add the token header cross-site without a preflight
    // we never answer, but refuse foreign pages outright (DNS rebinding).
    if !origin_ok(&headers) {
        return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(rpc_error(&Value::Null, -32700, "parse error")),
        )
            .into_response();
    };
    if !message.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(rpc_error(
                &Value::Null,
                -32600,
                "send one JSON-RPC message per request",
            )),
        )
            .into_response();
    }
    let method = message["method"].as_str().unwrap_or_default();
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        // Notifications (initialized, cancelled) and responses: nothing to say.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let reply = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&VERSIONS[0]);
            rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "jeeves", "title": "Jeeves", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => rpc_result(&id, json!({"tools": tools()})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(&state, &user, name, &args).await {
                Some(result) => rpc_result(&id, result),
                None => rpc_error(&id, -32602, &format!("unknown tool: {name}")),
            }
        }
        _ => rpc_error(&id, -32601, &format!("method not found: {method}")),
    };
    Json(reply).into_response()
}

/// GET /mcp: this server offers no event stream.
pub async fn no_stream() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn call(state: &AppState, user: &CurrentUser, name: &str, args: &Value) -> Option<Value> {
    let str_arg = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    Some(match name {
        "ask" => {
            let Some(prompt) = str_arg("prompt") else {
                return Some(text_result("prompt is required".into(), true));
            };
            ask(state, user, prompt, str_arg("reply_to")).await
        }
        "get_job" => match str_arg("job_id").map(|id| own_job(state, user, id)) {
            None => text_result("job_id is required".into(), true),
            Some(Ok(Some(job))) => match job_json(state, job, true) {
                Ok(v) => text_result(v.to_string(), false),
                Err(e) => text_result(format!("{e:#}"), true),
            },
            Some(Ok(None)) => text_result("No job with that id.".into(), true),
            Some(Err(e)) => text_result(format!("{e:#}"), true),
        },
        "list_jobs" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .clamp(1, 50) as usize;
            let jobs = state.store.recent_jobs(user.id(), limit).and_then(|jobs| {
                jobs.into_iter()
                    .map(|j| job_json(state, j, false))
                    .collect::<anyhow::Result<Vec<_>>>()
            });
            match jobs {
                Ok(jobs) => text_result(json!({"jobs": jobs}).to_string(), false),
                Err(e) => text_result(format!("{e:#}"), true),
            }
        }
        "list_schedules" => {
            let Some(scheduler) = &state.scheduler else {
                return Some(text_result(
                    "Schedules are turned off on this server.".into(),
                    false,
                ));
            };
            match scheduler.schedules().list(user.id()) {
                Ok(list) => {
                    let list: Vec<Value> = list
                        .iter()
                        .map(|v| {
                            json!({
                                "id": v.row.id,
                                "title": v.row.title,
                                "kind": if v.kind == JobKind::Interactive { "task" } else { v.kind.as_str() },
                                "when": v.describe(),
                                "enabled": v.row.enabled,
                                "next_run_at": v.row.next_run_at,
                                "last_status": v.row.last_status,
                                "last_job_id": v.row.last_job_id,
                                "prompt": v.row.prompt,
                            })
                        })
                        .collect();
                    text_result(json!({"schedules": list}).to_string(), false)
                }
                Err(e) => text_result(format!("{e:#}"), true),
            }
        }
        _ => return None,
    })
}

async fn ask(state: &AppState, user: &CurrentUser, prompt: &str, reply_to: Option<&str>) -> Value {
    let conversation = match reply_to {
        None => api_conversation(Some(CONVERSATION.into())),
        Some(job) => match own_job(state, user, job) {
            Ok(Some(j)) => j
                .conversation
                .unwrap_or_else(|| api_conversation(Some(CONVERSATION.into()))),
            Ok(None) => return text_result("No job with that id to reply to.".into(), true),
            Err(e) => return text_result(format!("{e:#}"), true),
        },
    };
    let ask = Ask {
        user_id: user.id().to_string(),
        prompt: prompt.to_string(),
        source: "mcp".into(),
        conversation,
    };
    let job = match state.dispatcher.dispatch(ask, state.confirmer()).await {
        Ok(job) => job,
        Err(e) => return text_result(format!("Jeeves couldn't start that: {e:#}"), true),
    };
    if job.kind != JobKind::Interactive {
        return text_result(
            format!(
                "Started a background job, “{}” (job id {}). It may take several minutes; \
                 call get_job with that id for the result.",
                job.title, job.job_id
            ),
            false,
        );
    }
    let step = next_step(state, &job.job_id).await;
    let text = step["text"].as_str().unwrap_or_default();
    let id = &job.job_id;
    let text = match step["status"].as_str() {
        Some("needs_confirmation") => format!(
            "{text}\n\nJeeves is waiting for the user to approve this on their phone or the \
             Jeeves dashboard; you can't approve it. Check get_job (job id {id}) afterwards."
        ),
        Some("running") => format!("Still working on it (job id {id}): call get_job later."),
        _ => text.to_string(),
    };
    let failed = matches!(step["status"].as_str(), Some("failed"));
    text_result(text, failed)
}
