use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request as HttpRequest};
use jeeves_core::{
    Agent, DenyAll, NewSchedule, Router as JobRouter, Schedules, Spec, Tool, ToolClass,
    ToolContext, ToolRegistry,
};
use jeeves_llm::{LlmBackend, LlmError, MessagesRequest, MessagesResponse};
use serde_json::Value;
use tower::ServiceExt;

use super::*;

const PASSWORD: &str = "correct horse battery staple";
const ADMIN_PASSWORD: &str = "admin horse battery staple";
/// Ann's API token.
const TOKEN: &str = "jvs_ann_phone";
const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<Value>>,
    /// Every request, as JSON.
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl LlmBackend for ScriptedLlm {
    async fn create(&self, req: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
        self.seen
            .lock()
            .unwrap()
            .push(serde_json::to_string(req).unwrap());
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("no scripted response left");
        Ok(serde_json::from_value(next).unwrap())
    }
}

fn route(kind: &str) -> Value {
    json!({
        "id": "r", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": json!({"kind": kind, "title": "Malta trip"}).to_string()}],
        "usage": {"input_tokens": 100, "output_tokens": 10}
    })
}

fn answer(text: &str) -> Value {
    json!({
        "id": "a", "model": "claude-sonnet-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": text}],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

fn unlock_call() -> Value {
    json!({
        "id": "t", "model": "claude-sonnet-5-5", "stop_reason": "tool_use",
        "content": [{"type": "tool_use", "id": "tu1", "name": "unlock", "input": {"door": "front"}}],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

struct Unlock(AtomicUsize);

#[async_trait]
impl Tool for Unlock {
    fn name(&self) -> &str {
        "unlock"
    }
    fn description(&self) -> &str {
        "unlock a door"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn class(&self) -> ToolClass {
        ToolClass::Sensitive
    }
    async fn call(&self, _: Value, _: &ToolContext) -> anyhow::Result<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("unlocked".into())
    }
}

struct App {
    router: Router,
    state: Arc<AppState>,
    unlock: Arc<Unlock>,
    llm: Arc<ScriptedLlm>,
    /// Ann, the user most tests act as.
    user: String,
}

fn add_user(store: &Store, username: &str, password: &str, role: &str) -> String {
    let hash = jeeves_core::accounts::hash_password(password).unwrap();
    store
        .create_user(&jeeves_core::NewUser {
            username,
            display_name: &username.to_uppercase(),
            password_hash: Some(&hash),
            role,
            status: "active",
            ..Default::default()
        })
        .unwrap()
}

fn app(responses: Vec<Value>) -> App {
    app_with(responses, Config::default())
}

fn app_with(responses: Vec<Value>, config: Config) -> App {
    let config = Arc::new(config);
    let llm = Arc::new(ScriptedLlm {
        responses: Mutex::new(responses.into()),
        ..Default::default()
    });
    let scripted = llm.clone();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let unlock = Arc::new(Unlock(AtomicUsize::new(0)));
    let mut tools = ToolRegistry::new();
    tools.register(unlock.clone()).unwrap();
    let agent = Arc::new(Agent::new(
        llm.clone(),
        Arc::new(tools),
        store.clone(),
        config.clone(),
        Arc::new(DenyAll),
    ));
    let router = JobRouter::new(llm, store.clone(), config.clone());
    let dispatcher = Arc::new(Dispatcher::new(
        agent,
        router,
        store.clone(),
        config.clone(),
    ));
    let schedules = Arc::new(Schedules::new(store.clone(), config.clone(), None));
    let scheduler = Arc::new(Scheduler::new(
        schedules,
        dispatcher.clone(),
        Arc::new(DenyAll),
    ));
    let user = add_user(&store, "ann", PASSWORD, "user");
    add_user(&store, "root", ADMIN_PASSWORD, "admin");
    store
        .create_api_token(&user, "phone", &auth::token_hash(TOKEN))
        .unwrap();
    let secrets = Arc::new(jeeves_core::Secrets::new(
        store.clone(),
        Some(jeeves_core::SecretBox::new(KEY).unwrap()),
    ));
    let rules = Arc::new(jeeves_core::HomeRules::new(store.clone(), config.clone()));
    let state = Arc::new(AppState {
        dispatcher,
        store,
        config,
        confirmations: Arc::default(),
        scheduler: Some(scheduler),
        rules: Some(rules),
        secrets,
        checker: None,
        limiter: auth::RateLimiter::default(),
        outlook_pending: Default::default(),
    });
    App {
        router: super::router(state.clone()),
        state,
        unlock,
        llm: scripted,
        user,
    }
}

impl App {
    async fn send(&self, request: HttpRequest<Body>) -> Response {
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn login(&self) -> String {
        self.login_as("ann", PASSWORD).await
    }

    async fn login_as(&self, username: &str, password: &str) -> String {
        let resp = self
            .send(form(
                Method::POST,
                "/login",
                None,
                &format!(
                    "username={username}&password={}",
                    password.replace(' ', "+")
                ),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "login as {username}");
        cookie_of(&resp)
    }

    /// The job Ann's ask started: its redirect goes to the chat, where it is
    /// the newest.
    fn asked_job(&self, resp: &axum::response::Response) -> String {
        let url = location(resp);
        let conversation = url
            .strip_prefix("/c/")
            .and_then(|c| c.strip_suffix("#end"))
            .unwrap_or_else(|| panic!("not a chat: {url}"))
            .replace("%3A", ":");
        self.state
            .store
            .recent_conversation_jobs(&self.user, &conversation, 1)
            .unwrap()
            .first()
            .unwrap_or_else(|| panic!("no job in {conversation}"))
            .id
            .clone()
    }

    async fn wait_for_job(&self, id: &str) -> jeeves_core::store::JobRow {
        for _ in 0..200 {
            let job = self.state.store.job(id).unwrap().unwrap();
            if job.status != "running" {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} did not finish");
    }

    async fn wait_for_confirmation(&self) -> u64 {
        for _ in 0..200 {
            if let Some(p) = self.state.confirmations.list(&self.user).first() {
                return p.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no confirmation appeared");
    }
}

fn form(method: Method, uri: &str, cookie: Option<&str>, body: &str) -> HttpRequest<Body> {
    let mut b = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "jeeves.lan:8080")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn get_req(uri: &str, cookie: Option<&str>) -> HttpRequest<Body> {
    let mut b = HttpRequest::builder()
        .uri(uri)
        .header(header::HOST, "jeeves.lan:8080");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

fn api(uri: &str, token: Option<&str>, body: Value) -> HttpRequest<Body> {
    let mut b = HttpRequest::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn text(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn cookie_of(resp: &Response) -> String {
    let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
    cookie.split(';').next().unwrap().to_string()
}

fn location(resp: &Response) -> String {
    resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn everything_but_health_and_login_needs_auth() {
    let app = app(vec![]);
    assert_eq!(
        app.send(get_req("/healthz", None)).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        app.send(get_req("/login", None)).await.status(),
        StatusCode::OK
    );

    for path in ["/", "/audit", "/jobs/x"] {
        let resp = app.send(get_req(path, None)).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
        assert_eq!(location(&resp), "/login");
    }
    let resp = app
        .send(form(Method::POST, "/ask", None, "prompt=hi"))
        .await;
    assert_eq!(location(&resp), "/login");

    let resp = app
        .send(api("/api/ask", None, json!({"prompt": "hi"})))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = app
        .send(api(
            "/api/ask",
            Some("wrong password!!"),
            json!({"prompt": "hi"}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = app.send(get_req("/", Some("jeeves_session=forged"))).await;
    assert_eq!(location(&resp), "/login");
}

#[tokio::test]
async fn login_logout_and_headers() {
    let app = app(vec![]);
    let resp = app
        .send(form(
            Method::POST,
            "/login",
            None,
            "username=ann&password=nope",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(text(resp).await.contains("Wrong username or password"));
    let resp = app
        .send(form(
            Method::POST,
            "/login",
            None,
            "username=nobody&password=whatever+it+is",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let cookie = app.login().await;
    let resp = app.send(get_req("/", Some(&cookie))).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'none'"));
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(text(resp).await.contains("Ask Jeeves anything"));

    let resp = app
        .send(form(Method::POST, "/logout", Some(&cookie), ""))
        .await;
    assert!(
        resp.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let resp = app.send(get_req("/", Some(&cookie))).await;
    assert_eq!(location(&resp), "/login", "session is gone server-side");
}

#[tokio::test]
async fn cross_site_posts_are_refused() {
    let app = app(vec![]);
    let cookie = app.login().await;
    let mut req = form(
        Method::POST,
        "/ask",
        Some(&cookie),
        "prompt=unlock+the+door",
    );
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("https://evil.example"),
    );
    assert_eq!(app.send(req).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ask_runs_a_job_and_shows_safe_markdown() {
    let app = app(vec![
        route("interactive"),
        answer("**Valletta** is the capital. <script>alert(1)</script> [x](javascript:alert(1))"),
    ]);
    let cookie = app.login().await;
    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&cookie),
            "prompt=Capital+of+Malta%3F",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let chat = location(&resp);
    let job_id = &app.asked_job(&resp);
    let job_url = format!("/jobs/{job_id}");

    let job = app.wait_for_job(job_id).await;
    assert_eq!(
        (job.status.as_str(), job.source.as_str()),
        ("completed", "web")
    );
    assert!(job.conversation.as_deref().unwrap().starts_with("chat:"));
    let page = text(
        app.send(get_req(chat.trim_end_matches("#end"), Some(&cookie)))
            .await,
    )
    .await;
    assert!(page.contains("<strong>Valletta</strong>") && page.contains("Capital of Malta?"));

    let page = text(app.send(get_req(&job_url, Some(&cookie))).await).await;
    assert!(page.contains("<strong>Valletta</strong>"));
    assert!(!page.contains("<script>alert"));
    assert!(!page.contains("javascript:"));
    assert!(page.contains("Capital of Malta?"));
    assert!(
        !page.contains("http-equiv=\"refresh\""),
        "finished jobs don't refresh"
    );

    // Home lists the conversation.
    let home = text(app.send(get_req("/", Some(&cookie))).await).await;
    assert!(home.contains(chat.trim_end_matches("#end")) && home.contains("Capital of Malta?"));
}

#[tokio::test]
async fn confirmations_are_answered_on_the_page() {
    let app = app(vec![
        route("interactive"),
        unlock_call(),
        answer("The front door is unlocked."),
    ]);
    let cookie = app.login().await;
    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&cookie),
            "prompt=unlock+the+front+door",
        ))
        .await;
    let chat = location(&resp);
    let job_id = app.asked_job(&resp);
    let id = app.wait_for_confirmation().await;

    // The chat asks for the OK inline, and refreshes while the job runs.
    let page = text(
        app.send(get_req(chat.trim_end_matches("#end"), Some(&cookie)))
            .await,
    )
    .await;
    assert!(page.contains(&format!("action=\"/confirm/{id}\"")));
    // It reloads to a new address: a refresh to the same `…#end` address
    // would only scroll, and the answer would never appear.
    let chat_path = chat.trim_end_matches("#end");
    assert!(
        page.contains(&format!(
            r#"http-equiv="refresh" content="3;url={chat_path}?r="#
        )),
        "running chats reload: {page}"
    );
    assert!(page.contains(r##"#end">"##));
    assert_eq!(
        app.send(get_req(&format!("{chat_path}?r=1"), Some(&cookie)))
            .await
            .status(),
        StatusCode::OK
    );
    let home = text(app.send(get_req("/", Some(&cookie))).await).await;
    assert!(home.contains("Waiting for you"));

    let resp = app
        .send(form(
            Method::POST,
            &format!("/confirm/{id}"),
            Some(&cookie),
            "decision=allow",
        ))
        .await;
    assert_eq!(location(&resp), chat, "back to the chat");
    let job = app.wait_for_job(&job_id).await;
    assert_eq!(job.result.as_deref(), Some("The front door is unlocked."));
    assert_eq!(app.unlock.0.load(Ordering::SeqCst), 1);

    // Answering twice does nothing.
    let resp = app
        .send(form(
            Method::POST,
            &format!("/confirm/{id}"),
            Some(&cookie),
            "decision=allow",
        ))
        .await;
    assert!(text(resp).await.contains("Already answered"));
}

#[tokio::test]
async fn api_ask_interactive_and_research() {
    let app = app(vec![
        route("interactive"),
        answer("It's 8:22."),
        route("research"),
        answer("# Malta report"),
    ]);
    let resp = app
        .send(api(
            "/api/ask",
            Some(TOKEN),
            json!({"prompt": "What time is it?"}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["kind"], "interactive");
    assert_eq!(body["text"], "It's 8:22.");

    let resp = app
        .send(api(
            "/api/ask",
            Some(TOKEN),
            json!({"prompt": "Plan Malta", "conversation": "siri"}),
        ))
        .await;
    let body: Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(
        (body["kind"].as_str(), body["status"].as_str()),
        (Some("research"), Some("running"))
    );
    assert!(
        body["text"]
            .as_str()
            .unwrap()
            .starts_with("Started “Malta trip”")
    );
    let id = body["job_id"].as_str().unwrap().to_string();

    let job = app.wait_for_job(&id).await;
    assert_eq!(job.conversation.as_deref(), Some("api:siri"));
    let mut req = get_req(&format!("/api/jobs/{id}"), None);
    req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    let body: Value = serde_json::from_str(&text(app.send(req).await).await).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["text"], "# Malta report");

    let resp = app
        .send(api("/api/ask", Some(TOKEN), json!({"prompt": "  "})))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn schedules_are_listed_and_managed() {
    let app = app(vec![answer("Printer idle.")]);
    let cookie = app.login().await;
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains("None yet."), "empty state");

    let schedules = app.state.scheduler.as_ref().unwrap().schedules().clone();
    let id = schedules
        .create(
            &app.user,
            NewSchedule {
                title: "Morning <digest>".into(),
                prompt: "Summarise the printer".into(),
                kind: JobKind::Interactive,
                spec: Spec::Cron {
                    cron: "0 7 * * *".into(),
                },
                catch_up: true,
                created_by_job: None,
            },
        )
        .await
        .unwrap()
        .row
        .id;
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains("Morning &lt;digest&gt;"), "escaped title");
    assert!(page.contains("(cron 0 7 * * *)"));
    assert!(page.contains(&format!("/schedules/{id}/pause")));

    let resp = app
        .send(form(
            Method::POST,
            &format!("/schedules/{id}/pause"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(!schedules.get(&app.user, &id).unwrap().unwrap().row.enabled);
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains("paused") && page.contains(&format!("/schedules/{id}/resume")));

    // Run now: a job linked to the schedule, shown on its page.
    let resp = app
        .send(form(
            Method::POST,
            &format!("/schedules/{id}/run"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    let job_id = location.trim_start_matches("/jobs/").to_string();
    let job = app.wait_for_job(&job_id).await;
    assert_eq!(job.schedule_id.as_deref(), Some(id.as_str()));
    let page = text(app.send(get_req(&location, Some(&cookie))).await).await;
    assert!(page.contains("From schedule") && page.contains("Morning &lt;digest&gt;"));

    let resp = app
        .send(form(
            Method::POST,
            &format!("/schedules/{id}/delete"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(schedules.list(&app.user).unwrap().is_empty());
    let resp = app
        .send(form(
            Method::POST,
            &format!("/schedules/{id}/explode"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

fn bearer_req(mut req: HttpRequest<Body>, token: &str) -> HttpRequest<Body> {
    req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    req
}

async fn json_body(resp: Response) -> Value {
    serde_json::from_str(&text(resp).await).unwrap()
}

#[tokio::test]
async fn api_tokens_work_for_the_api_only_and_can_be_revoked() {
    let app = app(vec![route("interactive"), answer("Hello.")]);
    let cookie = app.login().await;
    let page = text(
        app.send(form(
            Method::POST,
            "/tokens",
            Some(&cookie),
            "name=iPhone+Shortcut",
        ))
        .await,
    )
    .await;
    let token = page
        .split("<pre>")
        .nth(1)
        .and_then(|s| s.split("</pre>").next())
        .unwrap()
        .to_string();
    assert!(token.starts_with("jvs_") && token.len() == 68, "{token}");
    assert!(page.contains("iPhone Shortcut"));
    let listing = text(app.send(get_req("/tokens", Some(&cookie))).await).await;
    assert!(!listing.contains(&token), "shown only once");

    let resp = app
        .send(api("/api/ask", Some(&token), json!({"prompt": "hi"})))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_body(resp).await["text"], "Hello.");
    let resp = app.send(bearer_req(get_req("/", None), &token)).await;
    assert_eq!(location(&resp), "/login", "tokens don't open pages");
    let mine = app.state.store.api_tokens(&app.user).unwrap();
    let made = mine.iter().find(|t| t.name == "iPhone Shortcut").unwrap();
    assert!(made.last_used_at.is_some());
    let id = made.id.clone();
    let resp = app
        .send(form(
            Method::POST,
            &format!("/tokens/{id}/revoke"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(location(&resp), "/tokens");
    let resp = app
        .send(api("/api/ask", Some(&token), json!({"prompt": "hi"})))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = app
        .send(api("/api/ask", Some("jvs_forged"), json!({"prompt": "hi"})))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn confirmations_can_be_answered_through_the_api() {
    for allow in [true, false] {
        let reply = if allow {
            "Front door unlocked."
        } else {
            "OK, I left it locked."
        };
        let app = app(vec![route("interactive"), unlock_call(), answer(reply)]);
        let resp = app
            .send(api(
                "/api/ask",
                Some(TOKEN),
                json!({"prompt": "Unlock the front door"}),
            ))
            .await;
        let body = json_body(resp).await;
        assert_eq!(body["status"], "needs_confirmation");
        assert_eq!(body["confirmation"]["summary"], "unlock (door: front)");
        assert_eq!(
            body["text"],
            "I need your OK to unlock (door: front). Allow it?"
        );
        let id = body["confirmation"]["id"].as_u64().unwrap();

        let listed = json_body(
            app.send(bearer_req(get_req("/api/confirmations", None), TOKEN))
                .await,
        )
        .await;
        assert_eq!(listed["confirmations"][0]["id"], id);

        let uri = format!("/api/confirmations/{id}");
        let body = json_body(
            app.send(api(&uri, Some(TOKEN), json!({"allow": allow})))
                .await,
        )
        .await;
        assert_eq!(body["status"], "completed");
        assert_eq!(body["text"], reply);
        assert_eq!(app.unlock.0.load(Ordering::SeqCst), usize::from(allow));

        let resp = app
            .send(api(&uri, Some(TOKEN), json!({"allow": true})))
            .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "answered once");
    }
}

fn delete_req(uri: &str, token: &str) -> HttpRequest<Body> {
    bearer_req(
        HttpRequest::builder()
            .method(Method::DELETE)
            .uri(uri)
            .body(Body::empty())
            .unwrap(),
        token,
    )
}

#[derive(Default)]
struct Recorder(Mutex<Vec<jeeves_core::Notice>>);

impl jeeves_core::Notifier for Recorder {
    fn notify(&self, notice: jeeves_core::Notice) {
        self.0.lock().unwrap().push(notice);
    }
}

#[tokio::test]
async fn token_page_offers_a_setup_qr_code() {
    let app = app(vec![]);
    let cookie = app.login().await;
    let page = text(
        app.send(form(Method::POST, "/tokens", Some(&cookie), "name=iPhone"))
            .await,
    )
    .await;
    assert!(page.contains("<svg width=\"100%\""), "inline QR code");
    assert!(!page.contains("<?xml"));

    let mut h = HeaderMap::new();
    h.insert(header::HOST, HeaderValue::from_static("10.0.0.184:8100"));
    assert_eq!(
        connect_url(&h, "jvs_abc").unwrap(),
        "jeeves://connect?url=http%3A%2F%2F10.0.0.184%3A8100&token=jvs_abc"
    );
    h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    assert!(connect_url(&h, "t").unwrap().contains("url=https%3A%2F%2F"));
}

#[tokio::test]
async fn devices_register_with_an_api_token() {
    let app = app(vec![]);
    let token_id = app
        .state
        .store
        .create_api_token(&app.user, "iPhone", &auth::token_hash("jvs_phone"))
        .unwrap();
    let apns = "ab".repeat(32);
    let body =
        json!({"apns_token": apns.to_uppercase(), "name": "My iPhone", "environment": "sandbox"});

    let cookie = app.login().await;
    let mut req = api("/api/devices", None, body.clone());
    req.headers_mut()
        .insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let resp = app.send(req).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "browser sessions have no token to tie it to"
    );
    let resp = app
        .send(api(
            "/api/devices",
            Some("jvs_phone"),
            json!({"apns_token": "zz", "name": "x", "environment": "sandbox"}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app
        .send(api(
            "/api/devices",
            Some("jvs_phone"),
            json!({"apns_token": apns, "name": "x", "environment": "prod"}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app.send(api("/api/devices", Some("jvs_phone"), body)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let devices = app.state.store.push_devices(&app.user).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].apns_token, apns, "stored lower-case");
    assert_eq!(devices[0].environment, "sandbox");

    let resp = app
        .send(delete_req(&format!("/api/devices/{apns}"), "jvs_phone"))
        .await;
    assert_eq!(json_body(resp).await["removed"], true);
    assert!(app.state.store.push_devices(&app.user).unwrap().is_empty());
    let _ = token_id;
}

#[tokio::test]
async fn jobs_are_listed_per_conversation() {
    let app = app(vec![
        route("interactive"),
        answer(&"A long answer. ".repeat(40)),
        route("interactive"),
        answer("Elsewhere."),
    ]);
    let body = json_body(
        app.send(api(
            "/api/ask",
            Some(TOKEN),
            json!({"prompt": "first", "conversation": "ios"}),
        ))
        .await,
    )
    .await;
    assert_eq!(body["status"], "completed");
    app.send(api("/api/ask", Some(TOKEN), json!({"prompt": "second"})))
        .await;

    let all = json_body(
        app.send(bearer_req(get_req("/api/jobs", None), TOKEN))
            .await,
    )
    .await;
    assert_eq!(all["jobs"].as_array().unwrap().len(), 2);
    assert_eq!(all["jobs"][0]["prompt"], "second", "newest first");
    let preview = all["jobs"][1]["text"].as_str().unwrap();
    assert!(
        preview.ends_with('…') && preview.chars().count() == 241,
        "{preview}"
    );

    let ios = json_body(
        app.send(bearer_req(
            get_req("/api/jobs?conversation=ios&full=true&limit=5", None),
            TOKEN,
        ))
        .await,
    )
    .await;
    let jobs = ios["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["prompt"], "first");
    assert_eq!(jobs[0]["source"], "api");
    assert!(
        !jobs[0]["text"].as_str().unwrap().ends_with('…'),
        "full text"
    );
    assert_eq!(jobs[0]["confirmations"], json!([]));
}

#[tokio::test]
async fn new_confirmations_are_announced() {
    let app = app(vec![
        route("interactive"),
        unlock_call(),
        answer("Unlocked."),
    ]);
    let recorder = Arc::new(Recorder::default());
    app.state.confirmations.set_notifier(recorder.clone());
    app.send(api(
        "/api/ask",
        Some(TOKEN),
        json!({"prompt": "Unlock the front door"}),
    ))
    .await;
    let notices = recorder.0.lock().unwrap().clone();
    assert!(
        matches!(
            &notices[..],
            [jeeves_core::Notice::Confirmation { tool, summary, .. }]
                if tool == "unlock" && summary == "unlock (door: front)"
        ),
        "{notices:?}"
    );
}

#[tokio::test]
async fn ask_boxes_are_not_restored_by_the_browser() {
    let app = app(vec![]);
    let cookie = app.login().await;
    let page = text(app.send(get_req("/", Some(&cookie))).await).await;
    assert!(
        page.contains(r#"<form id="ask" method="post" action="/ask" autocomplete="off">"#),
        "{page}"
    );
    assert!(page.contains(r#"autocomplete="off" autofocus required></textarea>"#));
    // The back-forward cache restores typed text anyway: one hash-pinned
    // script clears it, and the policy allows nothing else.
    assert!(page.contains(views::PAGE_SCRIPT));
    let resp = app.send(get_req("/", Some(&cookie))).await;
    let csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    // The hash must be of the script exactly as served.
    let served = page
        .split("<script>")
        .nth(1)
        .and_then(|s| s.split("</script>").next())
        .unwrap();
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(served.as_bytes()));
    assert!(
        csp.contains(&format!("script-src 'sha256-{hash}';")),
        "{csp}"
    );
    assert_eq!(page.matches("<script").count(), 1);
}

// ---- accounts ----

fn link_from(page: &str) -> String {
    let url = page
        .split("<pre>")
        .nth(1)
        .and_then(|s| s.split("</pre>").next())
        .unwrap();
    url.strip_prefix("http://jeeves.lan:8080")
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn users_only_see_their_own_things() {
    let app = app(vec![
        route("interactive"),
        unlock_call(),
        answer("Unlocked."),
    ]);
    let bob_id = add_user(&app.state.store, "bob", "bob's long password", "user");
    let ann = app.login().await;
    let bob = app.login_as("bob", "bob's long password").await;

    // Ann asks; her job waits for her OK.
    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&ann),
            "prompt=unlock+the+door",
        ))
        .await;
    let chat = location(&resp).trim_end_matches("#end").to_string();
    let job_id = app.asked_job(&resp);
    let job_url = format!("/jobs/{job_id}");
    let confirmation = app.wait_for_confirmation().await;

    // Bob sees none of it, on pages or the API.
    for url in [&job_url, &chat] {
        assert_eq!(
            app.send(get_req(url, Some(&bob))).await.status(),
            StatusCode::NOT_FOUND,
            "{url}"
        );
    }
    let home = text(app.send(get_req("/", Some(&bob))).await).await;
    assert!(!home.contains(&job_id) && !home.contains("Waiting for you"));
    let audit = text(app.send(get_req("/audit", Some(&bob))).await).await;
    assert!(!audit.contains(&job_id));
    let bob_token = "jvs_bob_phone";
    app.state
        .store
        .create_api_token(&bob_id, "phone", &auth::token_hash(bob_token))
        .unwrap();
    let resp = app
        .send(bearer_req(
            get_req(&format!("/api/jobs/{job_id}"), None),
            bob_token,
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let jobs = json_body(
        app.send(bearer_req(get_req("/api/jobs", None), bob_token))
            .await,
    )
    .await;
    assert_eq!(jobs["jobs"], json!([]));
    let listed = json_body(
        app.send(bearer_req(get_req("/api/confirmations", None), bob_token))
            .await,
    )
    .await;
    assert_eq!(listed["confirmations"], json!([]));

    // Bob can't answer Ann's confirmation.
    let resp = app
        .send(api(
            &format!("/api/confirmations/{confirmation}"),
            Some(bob_token),
            json!({"allow": true}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let page = text(
        app.send(form(
            Method::POST,
            &format!("/confirm/{confirmation}"),
            Some(&bob),
            "decision=allow",
        ))
        .await,
    )
    .await;
    assert!(page.contains("Already answered"));
    assert_eq!(app.unlock.0.load(Ordering::SeqCst), 0);

    // Nor revoke Ann's tokens.
    let ann_token = app.state.store.api_tokens(&app.user).unwrap()[0].id.clone();
    app.send(form(
        Method::POST,
        &format!("/tokens/{ann_token}/revoke"),
        Some(&bob),
        "",
    ))
    .await;
    assert!(
        app.state.store.api_tokens(&app.user).unwrap()[0]
            .revoked_at
            .is_none()
    );

    // Ann answers; the job is hers.
    app.send(form(
        Method::POST,
        &format!("/confirm/{confirmation}"),
        Some(&ann),
        "decision=allow",
    ))
    .await;
    let job = app.wait_for_job(&job_id).await;
    assert_eq!(job.user_id, app.user);
    assert_eq!(app.unlock.0.load(Ordering::SeqCst), 1);

    let me = json_body(
        app.send(bearer_req(get_req("/api/me", None), bob_token))
            .await,
    )
    .await;
    assert_eq!(me["username"], "bob");
}

#[tokio::test]
async fn home_rules_are_listed_and_managed_by_their_owner() {
    let app = app(vec![]);
    let cookie = app.login().await;
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(
        !page.contains("Home rules"),
        "only with Home Assistant access"
    );

    app.state.store.set_ha_allowed(&app.user, true).unwrap();
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains("Home rules") && page.contains("tell me when the printer finishes"));

    let rules = app.state.rules.clone().unwrap();
    let id = rules
        .create(
            &app.user,
            jeeves_core::NewRule {
                title: "Garage <left> open".into(),
                trigger: jeeves_core::Trigger::from_value(&json!({
                    "entity_id": "cover.garage_door", "state": "open", "for_minutes": 10,
                    "between": {"from": "22:00", "to": "06:00"}
                }))
                .unwrap(),
                action: jeeves_core::RuleAction::Notify("{name} is still open".into()),
                cooldown_minutes: None,
                created_by_job: None,
            },
        )
        .unwrap()
        .row
        .id;
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains("Garage &lt;left&gt; open"), "escaped title");
    assert!(page.contains("cover.garage_door is open for 10 min, between 22:00 and 06:00"));
    assert!(page.contains("{name} is still open") && page.contains("never"));

    // Someone else can't touch it.
    add_user(&app.state.store, "bob", "bob's long password", "user");
    let bob = app.login_as("bob", "bob's long password").await;
    for action in ["pause", "delete"] {
        let resp = app
            .send(form(
                Method::POST,
                &format!("/rules/{id}/{action}"),
                Some(&bob),
                "",
            ))
            .await;
        assert_ne!(resp.status(), StatusCode::SEE_OTHER, "{action}");
    }
    assert!(rules.get(&app.user, &id).unwrap().unwrap().row.enabled);

    let resp = app
        .send(form(
            Method::POST,
            &format!("/rules/{id}/pause"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(!rules.get(&app.user, &id).unwrap().unwrap().row.enabled);
    let page = text(app.send(get_req("/activity", Some(&cookie))).await).await;
    assert!(page.contains(&format!("/rules/{id}/resume")));

    let resp = app
        .send(form(
            Method::POST,
            &format!("/rules/{id}/delete"),
            Some(&cookie),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(rules.list(&app.user).unwrap().is_empty());
}

#[tokio::test]
async fn schedules_belong_to_their_owner() {
    let app = app(vec![]);
    add_user(&app.state.store, "bob", "bob's long password", "user");
    let bob = app.login_as("bob", "bob's long password").await;
    let schedules = app.state.scheduler.as_ref().unwrap().schedules().clone();
    let id = schedules
        .create(
            &app.user,
            NewSchedule {
                title: "Ann's digest".into(),
                prompt: "x".into(),
                kind: JobKind::Interactive,
                spec: Spec::Every { minutes: 120 },
                catch_up: true,
                created_by_job: None,
            },
        )
        .await
        .unwrap()
        .row
        .id;
    let page = text(app.send(get_req("/activity", Some(&bob))).await).await;
    assert!(!page.contains("Ann's digest"));
    for action in ["pause", "run", "delete"] {
        let resp = app
            .send(form(
                Method::POST,
                &format!("/schedules/{id}/{action}"),
                Some(&bob),
                "",
            ))
            .await;
        assert_ne!(resp.status(), StatusCode::SEE_OTHER, "{action}");
    }
    let row = schedules.get(&app.user, &id).unwrap().unwrap().row;
    assert!(row.enabled && row.last_job_id.is_none());
}

#[tokio::test]
async fn the_admin_only_manages_accounts() {
    let app = app(vec![]);
    let admin = app.login_as("root", ADMIN_PASSWORD).await;
    let ann = app.login().await;

    // The admin lands on /admin and can't use the user side.
    let resp = app.send(get_req("/", Some(&admin))).await;
    assert_eq!(location(&resp), "/admin");
    for path in ["/audit", "/settings", "/tokens", "/api/jobs"] {
        let resp = app.send(get_req(path, Some(&admin))).await;
        assert!(
            resp.status() == StatusCode::SEE_OTHER || resp.status() == StatusCode::FORBIDDEN,
            "{path}: {}",
            resp.status()
        );
    }
    let resp = app
        .send(form(Method::POST, "/ask", Some(&admin), "prompt=hi"))
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Users can't open the admin pages.
    assert_eq!(
        app.send(get_req("/admin", Some(&ann))).await.status(),
        StatusCode::NOT_FOUND
    );
    let resp = app
        .send(form(
            Method::POST,
            &format!("/admin/users/{}/ha-on", app.user),
            Some(&ann),
            "",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Ann's credentials never reach the admin's pages.
    app.state
        .secrets
        .update(&app.user, |s| {
            s.neutrino = Some(jeeves_core::NeutrinoCreds {
                url: "https://n.example".into(),
                token: "ntp_TOPSECRET".into(),
                drive: None,
            })
        })
        .unwrap();
    let page = text(app.send(get_req("/admin", Some(&admin))).await).await;
    assert!(page.contains("ann") && !page.contains("ntp_TOPSECRET") && !page.contains("n.example"));

    // Switching Home Assistant on and off.
    app.send(form(
        Method::POST,
        &format!("/admin/users/{}/ha-on", app.user),
        Some(&admin),
        "",
    ))
    .await;
    assert!(app.state.store.user(&app.user).unwrap().unwrap().ha_allowed);

    // Disabling signs Ann out and stops her token.
    app.send(form(
        Method::POST,
        &format!("/admin/users/{}/disable", app.user),
        Some(&admin),
        "",
    ))
    .await;
    assert_eq!(
        location(&app.send(get_req("/", Some(&ann))).await),
        "/login"
    );
    let resp = app
        .send(api("/api/ask", Some(TOKEN), json!({"prompt": "hi"})))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = app
        .send(form(
            Method::POST,
            "/login",
            None,
            &format!("username=ann&password={}", PASSWORD.replace(' ', "+")),
        ))
        .await;
    assert!(text(resp).await.contains("disabled"));
}

#[tokio::test]
async fn invites_and_resets() {
    let app = app(vec![]);
    let admin = app.login_as("root", ADMIN_PASSWORD).await;
    let page = text(
        app.send(form(
            Method::POST,
            "/admin/invite",
            Some(&admin),
            "username=carol&display_name=Carol&ha=on",
        ))
        .await,
    )
    .await;
    let link = link_from(&page);
    assert!(link.starts_with("/invite/"));
    let carol = app.state.store.user_by_name("carol").unwrap().unwrap();
    assert_eq!((carol.status.as_str(), carol.ha_allowed), ("invited", true));

    let page = text(app.send(get_req(&link, None)).await).await;
    assert!(page.contains("carol") && page.contains("Choose a password"));
    let resp = app
        .send(form(
            Method::POST,
            &link,
            None,
            "password=long+enough+pass&password2=different+password",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app
        .send(form(
            Method::POST,
            &link,
            None,
            "password=carol+long+password&password2=carol+long+password",
        ))
        .await;
    assert_eq!(location(&resp), "/", "logged straight in");
    let carol_cookie = cookie_of(&resp);
    assert_eq!(
        app.send(get_req("/", Some(&carol_cookie))).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        app.send(get_req(&link, None)).await.status(),
        StatusCode::NOT_FOUND,
        "used once"
    );
    app.login_as("carol", "carol long password").await;

    // A reset link sets a new password and ends old sessions.
    let page = text(
        app.send(form(
            Method::POST,
            &format!("/admin/users/{}/reset", carol.id),
            Some(&admin),
            "",
        ))
        .await,
    )
    .await;
    let reset = link_from(&page);
    assert!(
        text(app.send(get_req(&reset, None)).await)
            .await
            .contains("new password")
    );
    app.send(form(
        Method::POST,
        &reset,
        None,
        "password=carol+newer+password&password2=carol+newer+password",
    ))
    .await;
    assert_eq!(
        location(&app.send(get_req("/", Some(&carol_cookie))).await),
        "/login"
    );
    app.login_as("carol", "carol newer password").await;
}

#[tokio::test]
async fn access_requests_wait_for_approval() {
    let app = app(vec![]);
    let resp = app
        .send(form(
            Method::POST,
            "/request-access",
            None,
            "username=Dave&display_name=Dave&password=short&note=hi",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app
        .send(form(
            Method::POST,
            "/request-access",
            None,
            "username=ann&display_name=Ann+2&password=another+long+one",
        ))
        .await;
    assert!(text(resp).await.contains("taken"));
    let resp = app
        .send(form(
            Method::POST,
            "/request-access",
            None,
            "username=Dave&display_name=Dave+%3Cb%3E&password=dave+long+password&note=from+book+club",
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let dave = app.state.store.user_by_name("dave").unwrap().unwrap();
    assert_eq!(dave.status, "pending");

    let resp = app
        .send(form(
            Method::POST,
            "/login",
            None,
            "username=dave&password=dave+long+password",
        ))
        .await;
    assert!(text(resp).await.contains("waiting for the admin"));

    let admin = app.login_as("root", ADMIN_PASSWORD).await;
    let page = text(app.send(get_req("/admin", Some(&admin))).await).await;
    assert!(page.contains("Asking for access") && page.contains("from book club"));
    assert!(page.contains("Dave &lt;b&gt;"), "escaped");
    app.send(form(
        Method::POST,
        &format!("/admin/users/{}/approve", dave.id),
        Some(&admin),
        "",
    ))
    .await;
    app.login_as("dave", "dave long password").await;

    // Refusing deletes the request.
    app.send(form(
        Method::POST,
        "/request-access",
        None,
        "username=eve&display_name=Eve&password=eve+long+password",
    ))
    .await;
    let eve = app.state.store.user_by_name("eve").unwrap().unwrap();
    app.send(form(
        Method::POST,
        &format!("/admin/users/{}/refuse", eve.id),
        Some(&admin),
        "",
    ))
    .await;
    assert!(app.state.store.user_by_name("eve").unwrap().is_none());
}

#[tokio::test]
async fn too_many_public_posts_are_refused() {
    let app = app(vec![]);
    // Bad requests count too (and are quick: failed logins sleep).
    let bad = "username=X&display_name=x&password=short";
    for _ in 0..20 {
        let resp = app
            .send(form(Method::POST, "/request-access", None, bad))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    for path in ["/request-access", "/login"] {
        let resp = app.send(form(Method::POST, path, None, bad)).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
    }
    // Pages still load.
    assert_eq!(
        app.send(get_req("/login", None)).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn settings_store_credentials_without_showing_them() {
    let app = app(vec![]);
    let ann = app.login().await;
    let page = text(app.send(get_req("/settings", Some(&ann))).await).await;
    assert!(page.contains("Off. The admin decides"));

    let page = text(
        app.send(form(
            Method::POST,
            "/settings/neutrino",
            Some(&ann),
            "url=https%3A%2F%2Fn.example%2F&token=ntp_TOPSECRET",
        ))
        .await,
    )
    .await;
    assert!(page.contains("Neutrino saved") && page.contains("https://n.example"));
    assert!(!page.contains("ntp_TOPSECRET"));

    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "name=gmail&host=imap.gmail.com&port=&username=ann%40gmail.com&password=abcd+efgh+ijkl+mnop&mailboxes=",
        ))
        .await,
    )
    .await;
    assert!(page.contains("gmail saved") && page.contains("ann@gmail.com"));
    assert!(!page.contains("abcd") && !page.contains("abcdefghijklmnop"));
    let page = text(app.send(get_req("/settings", Some(&ann))).await).await;
    assert!(!page.contains("TOPSECRET") && !page.contains("abcdefghijklmnop"));

    let stored = app.state.secrets.load(&app.user).unwrap();
    assert_eq!(
        stored.email[0].password, "abcdefghijklmnop",
        "spaces dropped"
    );
    assert_eq!(stored.email[0].mailboxes, ["INBOX"]);
    assert_eq!(stored.email[0].port, 993);
    let (blob, _) = app.state.store.user_secret(&app.user).unwrap().unwrap();
    assert!(!String::from_utf8_lossy(&blob).contains("TOPSECRET"));

    // Bad input isn't saved; a duplicate name is refused.
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "name=gmail&host=imap.gmail.com&username=x&password=y",
        ))
        .await,
    )
    .await;
    assert!(page.contains("already an account named gmail"));
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "name=work&host=evil%20host&username=x&password=y",
        ))
        .await,
    )
    .await;
    assert!(page.contains("IMAP server"));

    app.send(form(
        Method::POST,
        "/settings/email/gmail/remove",
        Some(&ann),
        "",
    ))
    .await;
    app.send(form(
        Method::POST,
        "/settings/neutrino/remove",
        Some(&ann),
        "",
    ))
    .await;
    assert_eq!(
        app.state.secrets.load(&app.user).unwrap(),
        jeeves_core::UserSecrets::default()
    );
}

// ---- check-ins, location, quiet hours ----

#[tokio::test]
async fn scheduled_runs_can_be_replied_to() {
    let app = app(vec![
        answer("Today: fold every hand except pocket pairs. How did yesterday go?"),
        route("interactive"),
        answer("Nice. Tomorrow gets harder."),
        route("interactive"),
        answer("Later."),
    ]);
    let ann = app.login().await;
    let schedules = app.state.scheduler.as_ref().unwrap().schedules().clone();
    let id = schedules
        .create(
            &app.user,
            NewSchedule {
                title: "Hold'em coach".into(),
                prompt: "Today's exercise from the Hold'em plan list".into(),
                kind: JobKind::Interactive,
                spec: Spec::Cron {
                    cron: "0 8 * * *".into(),
                },
                catch_up: true,
                created_by_job: None,
            },
        )
        .await
        .unwrap()
        .row
        .id;
    let run = app
        .state
        .scheduler
        .as_ref()
        .unwrap()
        .run_now(&app.user, &id)
        .unwrap();
    app.wait_for_job(&run).await;
    let page = text(app.send(get_req(&format!("/jobs/{run}"), Some(&ann))).await).await;
    assert!(
        page.contains(&format!(r#"name="reply_to" value="{run}""#)),
        "reply box"
    );

    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&ann),
            &format!("prompt=done%2C+too+easy&reply_to={run}"),
        ))
        .await;
    assert_eq!(location(&resp), format!("/c/schedule:{id}#end"));
    let reply = app.asked_job(&resp);
    let job = app.wait_for_job(&reply).await;
    assert_eq!(job.conversation, Some(format!("schedule:{id}")));
    assert_eq!(job.result.as_deref(), Some("Nice. Tomorrow gets harder."));

    // The API too; another user's job can't be replied to.
    let body = json_body(
        app.send(api(
            "/api/ask",
            Some(TOKEN),
            json!({"prompt": "skip tomorrow", "reply_to": run}),
        ))
        .await,
    )
    .await;
    let job = app.wait_for_job(body["job_id"].as_str().unwrap()).await;
    assert_eq!(job.conversation, Some(format!("schedule:{id}")));
    let bob = add_user(&app.state.store, "bob", "bob's long password", "user");
    app.state
        .store
        .create_api_token(&bob, "p", &auth::token_hash("jvs_bob"))
        .unwrap();
    let resp = app
        .send(api(
            "/api/ask",
            Some("jvs_bob"),
            json!({"prompt": "hi", "reply_to": run}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn location_and_quiet_hours_are_saved() {
    let app = app(vec![]);
    let ann = app.login().await;
    let post = |path: &'static str, body: &'static str| {
        let ann = ann.clone();
        let app = &app;
        async move { text(app.send(form(Method::POST, path, Some(&ann), body)).await).await }
    };
    let page = post(
        "/settings/location",
        "city=Austin&region=Texas&country=us&timezone=America%2FChicago",
    )
    .await;
    assert!(page.contains("Home location saved") && page.contains(r#"value="Austin""#));
    let prefs = app.state.store.user_prefs(&app.user).unwrap();
    let loc = prefs.location.unwrap();
    assert_eq!(
        (loc.city.as_deref(), loc.country.as_deref()),
        (Some("Austin"), Some("US"))
    );

    assert!(
        post("/settings/location", "country=USA")
            .await
            .contains("two-letter")
    );
    assert!(
        post("/settings/location", "timezone=%3Cscript%3E")
            .await
            .contains("Time zone")
    );
    assert!(
        post("/settings/location", "city=&region=&country=&timezone=")
            .await
            .contains("cleared")
    );
    assert!(
        app.state
            .store
            .user_prefs(&app.user)
            .unwrap()
            .location
            .is_none()
    );

    assert!(
        post("/settings/quiet", "from=22%3A00&to=07%3A00")
            .await
            .contains("Quiet from 22:00 to 07:00")
    );
    assert_eq!(
        app.state.store.user_prefs(&app.user).unwrap().quiet_hours,
        Some(("22:00".into(), "07:00".into()))
    );
    assert!(
        post("/settings/quiet", "from=22%3A00&to=")
            .await
            .contains("two different times")
    );
    assert!(
        post("/settings/quiet", "from=&to=")
            .await
            .contains("No quiet hours")
    );
    assert!(
        app.state
            .store
            .user_prefs(&app.user)
            .unwrap()
            .quiet_hours
            .is_none()
    );
}

// ---- MCP ----

fn mcp(token: Option<&str>, body: Value) -> HttpRequest<Body> {
    let mut req = api("/mcp", token, body);
    req.headers_mut().insert(
        header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    req
}

async fn rpc(app: &App, method: &str, params: Value) -> Value {
    let resp = app
        .send(mcp(
            Some(TOKEN),
            json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "{method}");
    let body = json_body(resp).await;
    assert_eq!(body["id"], 7);
    body
}

async fn call_tool(app: &App, name: &str, args: Value) -> (String, bool) {
    let body = rpc(app, "tools/call", json!({"name": name, "arguments": args})).await;
    let result = &body["result"];
    (
        result["content"][0]["text"].as_str().unwrap().to_string(),
        result["isError"].as_bool().unwrap(),
    )
}

#[tokio::test]
async fn mcp_handshake_and_tools() {
    let app = app(vec![]);
    let init = rpc(
        &app,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "jeeves");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    let newer = rpc(&app, "initialize", json!({"protocolVersion": "2099-01-01"})).await;
    assert_eq!(
        newer["result"]["protocolVersion"], "2025-11-25",
        "our newest"
    );

    let resp = app
        .send(mcp(
            Some(TOKEN),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let list = rpc(&app, "tools/list", json!({})).await;
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["ask", "get_job", "list_jobs", "list_schedules"]);
    assert!(
        !names.iter().any(|n| n.contains("confirm")),
        "no approving from agents"
    );

    assert_eq!(rpc(&app, "ping", json!({})).await["result"], json!({}));
    assert_eq!(
        rpc(&app, "resources/list", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(
        rpc(&app, "tools/call", json!({"name": "unlock_everything"})).await["error"]["code"],
        -32602
    );
    let resp = app.send(bearer_req(get_req("/mcp", None), TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    let mut bad = HttpRequest::builder()
        .method(Method::POST)
        .uri("/mcp")
        .body(Body::from("{not json"))
        .unwrap();
    bad.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    assert_eq!(app.send(bad).await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn mcp_needs_a_users_api_token() {
    let app = app(vec![]);
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    assert_eq!(
        app.send(mcp(None, init.clone())).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.send(mcp(Some("jvs_nope"), init.clone())).await.status(),
        StatusCode::UNAUTHORIZED
    );
    // A browser session is not enough.
    let cookie = app.login().await;
    let mut req = mcp(None, init.clone());
    req.headers_mut()
        .insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    assert_eq!(app.send(req).await.status(), StatusCode::UNAUTHORIZED);
    // Nor are pages from elsewhere, even with a token.
    let mut req = mcp(Some(TOKEN), init);
    req.headers_mut()
        .insert(header::HOST, HeaderValue::from_static("jeeves.lan:8080"));
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("https://evil.example"),
    );
    assert_eq!(app.send(req).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn mcp_asks_as_the_tokens_user() {
    let app = app(vec![
        route("interactive"),
        answer("Your next event is the dentist at 10."),
        route("research"),
        answer("# Malta report"),
        route("interactive"),
        unlock_call(),
        answer("Unlocked."),
    ]);
    let (text, err) = call_tool(
        &app,
        "ask",
        json!({"prompt": "What's next on my calendar?"}),
    )
    .await;
    assert_eq!(
        (text.as_str(), err),
        ("Your next event is the dentist at 10.", false)
    );
    let jobs = app.state.store.recent_jobs(&app.user, 5).unwrap();
    assert_eq!(jobs[0].source, "mcp");
    assert_eq!(jobs[0].conversation.as_deref(), Some("api:mcp"));

    let (text, _) = call_tool(&app, "ask", json!({"prompt": "Plan Malta"})).await;
    assert!(
        text.starts_with("Started a background job, “Malta trip”"),
        "{text}"
    );
    let id = text
        .split("job id ")
        .nth(1)
        .unwrap()
        .split(')')
        .next()
        .unwrap()
        .to_string();
    app.wait_for_job(&id).await;
    let (job, err) = call_tool(&app, "get_job", json!({"job_id": id})).await;
    let job: Value = serde_json::from_str(&job).unwrap();
    assert!(!err);
    assert_eq!(
        (job["status"].as_str(), job["text"].as_str()),
        (Some("completed"), Some("# Malta report"))
    );

    let (text, err) = call_tool(&app, "ask", json!({"prompt": "Unlock the front door"})).await;
    assert!(!err);
    assert!(
        text.contains("I need your OK to unlock (door: front)")
            && text.contains("you can't approve it"),
        "{text}"
    );
    assert_eq!(app.unlock.0.load(Ordering::SeqCst), 0, "waits for a person");

    let (list, _) = call_tool(&app, "list_jobs", json!({"limit": 2})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&list).unwrap()["jobs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (schedules, _) = call_tool(&app, "list_schedules", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&schedules).unwrap()["schedules"],
        json!([])
    );

    // Another user's job is out of reach.
    let bob = add_user(&app.state.store, "bob", "bob's long password", "user");
    app.state
        .store
        .create_api_token(&bob, "p", &auth::token_hash("jvs_bob"))
        .unwrap();
    let resp = app
        .send(mcp(
            Some("jvs_bob"),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "get_job", "arguments": {"job_id": id}}}),
        ))
        .await;
    let body = json_body(resp).await;
    assert_eq!(body["result"]["isError"], true);
    assert!(!body.to_string().contains("Malta report"));
    let (text, err) = call_tool(&app, "ask", json!({"prompt": " "})).await;
    assert!(err && text.contains("required"));
}

// ---- email providers ----

#[tokio::test]
async fn email_providers_and_what_the_admin_must_set_up() {
    let app = app(vec![]);
    let ann = app.login().await;
    let page = text(app.send(get_req("/settings", Some(&ann))).await).await;
    assert!(page.contains(r#"<select id="e_provider">"#));
    for label in [
        "Gmail",
        "Outlook.com / Hotmail",
        "Yahoo Mail",
        "Proton Mail",
        "Other (IMAP)",
    ] {
        assert!(page.contains(label), "{label}");
    }
    // Without Bridge or a Microsoft app, those two only say to ask the admin.
    assert!(page.contains("Contact the admin to use Proton."));
    assert!(page.contains("Contact the admin to use Outlook."));
    assert!(!page.contains("Bridge password"));
    // The script-free switch: CSS shows the chosen provider's form.
    assert!(page.contains(r#".providers:has(option[value="yahoo"]:checked) .p-yahoo"#));

    // The server refuses them too.
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "provider=proton&username=ann%40proton.me&password=bridgepw",
        ))
        .await,
    )
    .await;
    assert!(page.contains("Contact the admin to use Proton."));
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email/outlook/start",
            Some(&ann),
            "username=ann%40outlook.com",
        ))
        .await,
    )
    .await;
    assert!(page.contains("Contact the admin to use Outlook."));
    assert!(app.state.secrets.load(&app.user).unwrap().email.is_empty());

    // Yahoo fills in its own server; the name defaults to the provider.
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "provider=yahoo&name=&username=ann%40yahoo.com&password=abcd+efgh&mailboxes=",
        ))
        .await,
    )
    .await;
    assert!(page.contains("yahoo saved"), "{page}");
    let stored = app.state.secrets.load(&app.user).unwrap().email;
    assert_eq!(
        (
            stored[0].name.as_str(),
            stored[0].host.as_str(),
            stored[0].port,
            stored[0].provider.as_str()
        ),
        ("yahoo", "imap.mail.yahoo.com", 993, "yahoo")
    );
    assert!(
        page.contains("Yahoo Mail</td>"),
        "the table names the provider"
    );
}

/// A stand-in for Microsoft's sign-in: the user hasn't finished, then has.
async fn fake_microsoft() -> String {
    use axum::routing::post;
    let polls = Arc::new(AtomicUsize::new(0));
    let router = axum::Router::new()
        .route(
            "/consumers/oauth2/v2.0/devicecode",
            post(|body: String| async move {
                assert!(body.contains("client_id=app-1") && body.contains("IMAP.AccessAsUser.All"));
                axum::Json(json!({"device_code": "dc-secret", "user_code": "ABCD-1234",
                    "verification_uri": "https://microsoft.com/devicelogin", "expires_in": 900, "interval": 5}))
            }),
        )
        .route(
            "/consumers/oauth2/v2.0/token",
            post(move |body: String| {
                let polls = polls.clone();
                async move {
                    assert!(body.contains("device_code=dc-secret"));
                    if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                        (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "authorization_pending"})))
                    } else {
                        (StatusCode::OK, axum::Json(json!({"access_token": "at", "refresh_token": "rt-secret",
                            "expires_in": 3600, "token_type": "Bearer"})))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn outlook_signs_in_with_a_code_and_proton_uses_the_bridge() {
    let dir = std::env::temp_dir().join(format!("jeeves-bridge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert = dir.join("bridge.pem");
    std::fs::write(
        &cert,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let mut config = Config::default();
    config.email.outlook = Some(jeeves_core::config::OutlookApp {
        client_id: "app-1".into(),
        tenant: "consumers".into(),
        authority: fake_microsoft().await,
    });
    config.email.proton = Some(jeeves_core::config::ProtonBridge {
        host: "protonbridge".into(),
        port: 143,
        security: jeeves_core::config::ImapSecurity::Starttls,
        certificate: cert,
    });
    let app = app_with(vec![], config);
    let ann = app.login().await;
    let page = text(app.send(get_req("/settings", Some(&ann))).await).await;
    assert!(!page.contains("Contact the admin"));
    assert!(page.contains("Bridge password") && page.contains("Sign in with Microsoft"));

    // Proton: the address and Bridge password; the server is the admin's Bridge.
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email",
            Some(&ann),
            "provider=proton&username=ann%40proton.me&password=bridgepw",
        ))
        .await,
    )
    .await;
    assert!(page.contains("proton saved"), "{page}");
    let stored = app.state.secrets.load(&app.user).unwrap().email;
    assert_eq!(
        (stored[0].host.as_str(), stored[0].port),
        ("protonbridge", 143)
    );
    assert_eq!(
        stored[0].security,
        jeeves_core::config::ImapSecurity::Starttls
    );

    // Outlook: a code to enter at Microsoft, then "I've signed in".
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email/outlook/start",
            Some(&ann),
            "name=&username=ann%40outlook.com&mailboxes=",
        ))
        .await,
    )
    .await;
    assert!(page.contains("ABCD-1234") && page.contains("https://microsoft.com/devicelogin"));
    assert!(
        !page.contains("dc-secret"),
        "the device code stays on the server"
    );
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email/outlook/finish",
            Some(&ann),
            "",
        ))
        .await,
    )
    .await;
    assert!(page.contains("isn't finished yet") && page.contains("ABCD-1234"));
    let page = text(
        app.send(form(
            Method::POST,
            "/settings/email/outlook/finish",
            Some(&ann),
            "",
        ))
        .await,
    )
    .await;
    assert!(page.contains("outlook saved"), "{page}");
    assert!(!page.contains("rt-secret") && !page.contains("ABCD-1234"));
    let stored = app.state.secrets.load(&app.user).unwrap().email;
    let outlook = stored.iter().find(|a| a.name == "outlook").unwrap();
    assert_eq!(outlook.oauth_refresh.as_deref(), Some("rt-secret"));
    assert_eq!(
        (outlook.host.as_str(), outlook.password.as_str()),
        ("outlook.office365.com", "")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- follow-ups ----

#[tokio::test]
async fn a_follow_up_continues_its_own_exchange_not_the_latest_one() {
    let app = app(vec![
        route("interactive"),
        answer("Comedy this month: three shows."),
        route("interactive"),
        answer("Flights to Las Vegas: from $89."),
        route("interactive"),
        answer("Watching for new comedy shows."),
        route("interactive"),
        answer("Weekly it is."),
    ]);
    let ann = app.login().await;
    let ask = |prompt: &str, reply_to: Option<&str>| {
        let body = match reply_to {
            Some(r) => format!("prompt={prompt}&reply_to={r}"),
            None => format!("prompt={prompt}"),
        };
        form(Method::POST, "/ask", Some(&ann), &body)
    };
    let comedy = app.asked_job(&app.send(ask("upcoming+comedy+shows", None)).await);
    app.wait_for_job(&comedy).await;
    let vegas = app.asked_job(&app.send(ask("flights+to+Las+Vegas", None)).await);
    app.wait_for_job(&vegas).await;
    // The ask box starts afresh: the Vegas question didn't see the comedy one.
    let seen = app.llm.seen.lock().unwrap().clone();
    assert!(!seen.last().unwrap().contains("Comedy this month"));
    // The answer's Follow up box continues that job.
    let page = text(
        app.send(get_req(&format!("/jobs/{comedy}"), Some(&ann)))
            .await,
    )
    .await;
    assert!(
        page.contains(&format!(r#"name="reply_to" value="{comedy}""#)),
        "follow-up box"
    );

    // Replying to the older comedy answer.
    let reply = app.asked_job(&app.send(ask("add+a+watch+for+these", Some(&comedy))).await);
    let job = app.wait_for_job(&reply).await;
    let comedy_chat = app.state.store.job(&comedy).unwrap().unwrap().conversation;
    assert_eq!(
        job.conversation, comedy_chat,
        "the follow-up joins its chat"
    );
    let seen = app.llm.seen.lock().unwrap().clone();
    let request = seen.last().unwrap();
    assert!(
        request.contains("Comedy this month"),
        "the exchange replied to"
    );
    assert!(
        !request.contains("Las Vegas"),
        "not the latest chat: {request}"
    );

    // Replying again stays in the thread and sees both turns.
    let again = app.asked_job(&app.send(ask("weekly", Some(&reply))).await);
    let job = app.wait_for_job(&again).await;
    assert_eq!(job.conversation, comedy_chat);
    let seen = app.llm.seen.lock().unwrap().clone();
    let request = seen.last().unwrap();
    assert!(
        request.contains("Comedy this month") && request.contains("Watching for new comedy shows")
    );
    assert!(!request.contains("Las Vegas"));
}

// ---- conversations ----

#[tokio::test]
async fn home_lists_conversations_with_their_files_and_chats_read_like_a_chat() {
    let app = app(vec![
        route("interactive"),
        answer("Three comedy shows this month."),
        route("interactive"),
        answer("Saved."),
    ]);
    let ann = app.login().await;
    let home = text(app.send(get_req("/", Some(&ann))).await).await;
    assert!(home.contains("None yet. Ask something to start one."));
    assert!(home.contains(r#"href="/#ask""#) && home.contains("New chat"));
    assert!(home.contains(r#"<a class="brand" href="/""#));

    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&ann),
            "prompt=comedy+shows",
        ))
        .await;
    let chat = location(&resp).trim_end_matches("#end").to_string();
    let first = app.asked_job(&resp);
    app.wait_for_job(&first).await;
    let resp = app
        .send(form(
            Method::POST,
            "/ask",
            Some(&ann),
            &format!("prompt=save+that&reply_to={first}"),
        ))
        .await;
    assert_eq!(
        location(&resp),
        format!("{chat}#end"),
        "the follow-up stays in the chat"
    );
    let second = app.asked_job(&resp);
    app.wait_for_job(&second).await;
    // A Drive file the follow-up saved, with Neutrino set up for links.
    app.state
        .store
        .record_created_named(
            &app.user,
            "neutrino",
            "drive_file",
            "file-9",
            Some(&second),
            "2026-12-10 Comedy.md",
        )
        .unwrap();
    app.state
        .secrets
        .update(&app.user, |s| {
            s.neutrino = Some(jeeves_core::NeutrinoCreds {
                url: "https://n.example".into(),
                token: "ntp_x".into(),
                drive: Some(jeeves_core::DriveAccess {
                    folder_id: "fold".into(),
                    key_subject: "pat:1".into(),
                    public_key: String::new(),
                    secret_key: String::new(),
                }),
            })
        })
        .unwrap();

    // Home: one conversation, titled by its first request, with the file.
    let home = text(app.send(get_req("/", Some(&ann))).await).await;
    assert_eq!(home.matches(r#"class="conv""#).count(), 1, "grouped");
    assert!(home.contains(&chat) && home.contains("comedy shows"));
    assert!(home.contains(r#"href="https://n.example/drive?folder=fold&amp;preview=file-9""#));
    assert!(home.contains("2026-12-10 Comedy.md"));

    // The chat: both exchanges in order, the file under its answer, and a
    // follow-up box that continues it.
    let page = text(app.send(get_req(&chat, Some(&ann))).await).await;
    let a = page.find("Three comedy shows this month.").unwrap();
    let b = page.find("save that").unwrap();
    assert!(a < b, "oldest first");
    assert!(page.contains("2026-12-10 Comedy.md"));
    assert!(page.contains(&format!(r#"name="reply_to" value="{second}""#)));
    assert!(page.contains(r#"class="conv current""#));
    assert_eq!(
        app.send(get_req("/c/chat:nope", Some(&ann))).await.status(),
        StatusCode::NOT_FOUND
    );
}
