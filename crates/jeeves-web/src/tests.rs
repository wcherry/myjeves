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

#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<Value>>,
}

#[async_trait]
impl LlmBackend for ScriptedLlm {
    async fn create(&self, _: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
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
}

fn app(responses: Vec<Value>) -> App {
    let config = Arc::new(Config::default());
    let llm = Arc::new(ScriptedLlm {
        responses: Mutex::new(responses.into()),
    });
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
    let state = Arc::new(AppState {
        dispatcher,
        store,
        config,
        confirmations: Arc::default(),
        password: Password::new(PASSWORD).unwrap(),
        scheduler: Some(scheduler),
    });
    App {
        router: super::router(state.clone()),
        state,
        unlock,
    }
}

impl App {
    async fn send(&self, request: HttpRequest<Body>) -> Response {
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn login(&self) -> String {
        let resp = self
            .send(form(
                Method::POST,
                "/login",
                None,
                &format!("password={}", PASSWORD.replace(' ', "+")),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
        cookie.split(';').next().unwrap().to_string()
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
            if let Some(p) = self.state.confirmations.list().first() {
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
        .send(form(Method::POST, "/login", None, "password=nope"))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(text(resp).await.contains("Wrong password"));

    let cookie = app.login().await;
    let resp = app.send(get_req("/", Some(&cookie))).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'none'"));
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(text(resp).await.contains("Ask Jeeves something"));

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
    let job_url = location(&resp);
    let job_id = job_url.strip_prefix("/jobs/").unwrap();

    let job = app.wait_for_job(job_id).await;
    assert_eq!(
        (job.status.as_str(), job.source.as_str()),
        ("completed", "web")
    );
    assert_eq!(job.conversation.as_deref(), Some("web"));

    let page = text(app.send(get_req(&job_url, Some(&cookie))).await).await;
    assert!(page.contains("<strong>Valletta</strong>"));
    assert!(!page.contains("<script>alert"));
    assert!(!page.contains("javascript:"));
    assert!(page.contains("Capital of Malta?"));
    assert!(
        !page.contains("http-equiv=\"refresh\""),
        "finished jobs don't refresh"
    );

    let home = text(app.send(get_req("/", Some(&cookie))).await).await;
    assert!(home.contains(&job_url));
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
    let job_url = location(&resp);
    let id = app.wait_for_confirmation().await;

    let page = text(app.send(get_req(&job_url, Some(&cookie))).await).await;
    assert!(page.contains(&format!("action=\"/confirm/{id}\"")));
    assert!(
        page.contains("http-equiv=\"refresh\""),
        "running jobs refresh"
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
    assert_eq!(location(&resp), job_url);
    let job = app
        .wait_for_job(job_url.strip_prefix("/jobs/").unwrap())
        .await;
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
            Some(PASSWORD),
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
            Some(PASSWORD),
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
        HeaderValue::from_str(&format!("Bearer {PASSWORD}")).unwrap(),
    );
    let body: Value = serde_json::from_str(&text(app.send(req).await).await).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["text"], "# Malta report");

    let resp = app
        .send(api("/api/ask", Some(PASSWORD), json!({"prompt": "  "})))
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn schedules_are_listed_and_managed() {
    let app = app(vec![answer("Printer idle.")]);
    let cookie = app.login().await;
    let page = text(app.send(get_req("/", Some(&cookie))).await).await;
    assert!(page.contains("None yet."), "empty state");

    let schedules = app.state.scheduler.as_ref().unwrap().schedules().clone();
    let id = schedules
        .create(NewSchedule {
            title: "Morning <digest>".into(),
            prompt: "Summarise the printer".into(),
            kind: JobKind::Interactive,
            spec: Spec::Cron {
                cron: "0 7 * * *".into(),
            },
            catch_up: true,
            created_by_job: None,
        })
        .await
        .unwrap()
        .row
        .id;
    let page = text(app.send(get_req("/", Some(&cookie))).await).await;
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
    assert!(!schedules.get(&id).unwrap().unwrap().row.enabled);
    let page = text(app.send(get_req("/", Some(&cookie))).await).await;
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
    assert!(schedules.list().unwrap().is_empty());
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
    assert!(
        app.state.store.api_tokens().unwrap()[0]
            .last_used_at
            .is_some()
    );

    let id = app.state.store.api_tokens().unwrap()[0].id.clone();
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
                Some(PASSWORD),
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
            app.send(bearer_req(get_req("/api/confirmations", None), PASSWORD))
                .await,
        )
        .await;
        assert_eq!(listed["confirmations"][0]["id"], id);

        let uri = format!("/api/confirmations/{id}");
        let body = json_body(
            app.send(api(&uri, Some(PASSWORD), json!({"allow": allow})))
                .await,
        )
        .await;
        assert_eq!(body["status"], "completed");
        assert_eq!(body["text"], reply);
        assert_eq!(app.unlock.0.load(Ordering::SeqCst), usize::from(allow));

        let resp = app
            .send(api(&uri, Some(PASSWORD), json!({"allow": true})))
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
        .create_api_token("iPhone", &auth::token_hash("jvs_phone"))
        .unwrap();
    let apns = "ab".repeat(32);
    let body =
        json!({"apns_token": apns.to_uppercase(), "name": "My iPhone", "environment": "sandbox"});

    let resp = app
        .send(api("/api/devices", Some(PASSWORD), body.clone()))
        .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "password callers have no token to tie it to"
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
    let devices = app.state.store.push_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].apns_token, apns, "stored lower-case");
    assert_eq!(devices[0].environment, "sandbox");

    let resp = app
        .send(delete_req(&format!("/api/devices/{apns}"), "jvs_phone"))
        .await;
    assert_eq!(json_body(resp).await["removed"], true);
    assert!(app.state.store.push_devices().unwrap().is_empty());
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
            Some(PASSWORD),
            json!({"prompt": "first", "conversation": "ios"}),
        ))
        .await,
    )
    .await;
    assert_eq!(body["status"], "completed");
    app.send(api("/api/ask", Some(PASSWORD), json!({"prompt": "second"})))
        .await;

    let all = json_body(
        app.send(bearer_req(get_req("/api/jobs", None), PASSWORD))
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
            PASSWORD,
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
        Some(PASSWORD),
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
        page.contains(r#"<form method="post" action="/ask" autocomplete="off">"#),
        "{page}"
    );
    assert!(page.contains(r#"autocomplete="off" required></textarea>"#));
    // The back-forward cache restores typed text anyway: one hash-pinned
    // script clears it, and the policy allows nothing else.
    assert!(page.contains(views::CLEAR_ASK_SCRIPT));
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
