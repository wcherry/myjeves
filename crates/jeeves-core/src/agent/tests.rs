use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jeeves_llm::{LlmError, MessagesResponse, Role};
use serde_json::json;

use super::*;
use crate::policy::{DenyAll, ToolClass};
use crate::tool::Tool;

/// Replays scripted responses and records every request it receives.
#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<MessagesRequest>>,
}

impl ScriptedLlm {
    fn new(responses: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            ..Default::default()
        })
    }

    fn requests(&self) -> Vec<MessagesRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmBackend for ScriptedLlm {
    async fn create(&self, request: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
        self.requests.lock().unwrap().push(request.clone());
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("no scripted response left");
        Ok(serde_json::from_value(next).unwrap())
    }
}

fn response(stop_reason: &str, content: Value) -> Value {
    json!({
        "id": "msg", "model": "claude-sonnet-5-5", "content": content, "stop_reason": stop_reason,
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

/// A tool of a given class that counts its calls.
struct CountingTool {
    name: &'static str,
    class: ToolClass,
    calls: AtomicUsize,
    fail: bool,
    private: bool,
}

impl CountingTool {
    fn new(name: &'static str, class: ToolClass) -> Arc<Self> {
        Arc::new(Self {
            name,
            class,
            calls: AtomicUsize::new(0),
            fail: false,
            private: false,
        })
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "test tool"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn class(&self) -> ToolClass {
        self.class
    }
    fn reads_private_data(&self) -> bool {
        self.private
    }
    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            bail!("device offline");
        }
        Ok(format!("{} ok", self.name))
    }
}

struct AllowAll;

#[async_trait]
impl Confirmer for AllowAll {
    async fn confirm(&self, _request: &ConfirmRequest) -> bool {
        true
    }
}

struct Harness {
    agent: Agent,
    llm: Arc<ScriptedLlm>,
    store: Arc<Store>,
}

fn harness(
    responses: Vec<Value>,
    tools: Vec<Arc<dyn Tool>>,
    confirmer: Arc<dyn Confirmer>,
) -> Harness {
    harness_with(Config::default(), responses, tools, confirmer)
}

fn harness_with(
    config: Config,
    responses: Vec<Value>,
    tools: Vec<Arc<dyn Tool>>,
    confirmer: Arc<dyn Confirmer>,
) -> Harness {
    let llm = ScriptedLlm::new(responses);
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut registry = ToolRegistry::new();
    for t in tools {
        registry.register(t).unwrap();
    }
    let agent = Agent::new(
        llm.clone(),
        Arc::new(registry),
        store.clone(),
        Arc::new(config),
        confirmer,
    );
    Harness { agent, llm, store }
}

fn ask(prompt: &str) -> RunRequest {
    RunRequest {
        role: "assistant".into(),
        prompt: prompt.into(),
        source: "test".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn plain_answer() {
    let h = harness(
        vec![response(
            "end_turn",
            json!([{"type": "text", "text": "Hi there"}]),
        )],
        vec![],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("hello")).await.unwrap();
    assert_eq!(out.status, JobStatus::Completed);
    assert_eq!(out.text, "Hi there");
    assert_eq!(out.model_calls, 1);

    let job = h.store.job(&out.job_id).unwrap().unwrap();
    assert_eq!(job.status, "completed");
    assert_eq!(h.store.messages(&out.job_id).unwrap().len(), 2);
    assert_eq!(
        h.store.usage_totals(Some(&out.job_id), None).unwrap().calls,
        1
    );
}

#[tokio::test]
async fn request_shape() {
    let h = harness(
        vec![response("end_turn", json!([]))],
        vec![
            CountingTool::new("zeta", ToolClass::Read),
            CountingTool::new("alpha", ToolClass::Read),
        ],
        Arc::new(DenyAll),
    );
    h.agent.run(ask("hello")).await.unwrap();
    let req = &h.llm.requests()[0];
    let body = serde_json::to_value(req).unwrap();

    assert_eq!(body["model"], "claude-sonnet-5-5");
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"], json!({"effort": "medium"}));
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["fallbacks"], "default");
    assert_eq!(req.betas, vec![FALLBACK_BETA.to_string()]);
    assert!(body.get("temperature").is_none());

    let names: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["alpha", "zeta", "web_search", "web_fetch"],
        "client tools sorted, then server tools"
    );

    let first = body["messages"][0]["content"][0]["text"].as_str().unwrap();
    assert!(first.starts_with("<context>\nCurrent time: "));
    assert!(first.ends_with("</context>\n\nhello"));
    assert!(
        !body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Current time"),
        "system prompt stays static"
    );
}

#[tokio::test]
async fn triage_role_has_no_fallbacks() {
    let h = harness(
        vec![response("end_turn", json!([]))],
        vec![],
        Arc::new(DenyAll),
    );
    h.agent
        .run(RunRequest {
            role: "triage".into(),
            ..ask("x")
        })
        .await
        .unwrap();
    let req = &h.llm.requests()[0];
    assert_eq!(req.model, "claude-haiku-5-5");
    assert!(req.fallbacks.is_none());
    assert!(req.betas.is_empty());
}

#[tokio::test]
async fn read_tool_runs_without_confirmation() {
    let echo = CountingTool::new("echo", ToolClass::Read);
    let h = harness(
        vec![
            response(
                "tool_use",
                json!([
                    {"type": "thinking", "thinking": "", "signature": "sig"},
                    {"type": "tool_use", "id": "tu_1", "name": "echo", "input": {}},
                    {"type": "tool_use", "id": "tu_2", "name": "echo", "input": {}}
                ]),
            ),
            response("end_turn", json!([{"type": "text", "text": "done"}])),
        ],
        vec![echo.clone()],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("go")).await.unwrap();
    assert_eq!(
        (out.status, out.text.as_str(), out.model_calls),
        (JobStatus::Completed, "done", 2)
    );
    assert_eq!(echo.calls.load(Ordering::SeqCst), 2);
    assert_eq!(out.usage.input_tokens, 20);

    let second = &h.llm.requests()[1].messages;
    assert_eq!(second.len(), 3);
    assert_eq!(
        second[1].content[0]["signature"], "sig",
        "assistant content replayed unchanged"
    );
    assert_eq!(second[2].role, Role::User);
    assert_eq!(
        second[2].content,
        vec![
            json!({"type": "tool_result", "tool_use_id": "tu_1", "content": "echo ok"}),
            json!({"type": "tool_result", "tool_use_id": "tu_2", "content": "echo ok"}),
        ],
        "both results in one user message"
    );

    let audit = h.store.audit_entries(None, Some(&out.job_id), 10).unwrap();
    assert_eq!(audit.len(), 2);
    assert!(
        audit
            .iter()
            .all(|a| a.entry.decision.as_deref() == Some("allow") && !a.entry.is_error)
    );
    assert_eq!(h.store.messages(&out.job_id).unwrap().len(), 4);
}

fn unlock_script() -> Vec<Value> {
    vec![
        response(
            "tool_use",
            json!([{"type": "tool_use", "id": "tu_1", "name": "unlock", "input": {"door": "front"}}]),
        ),
        response("end_turn", json!([{"type": "text", "text": "ok"}])),
    ]
}

#[tokio::test]
async fn sensitive_tool_declined_is_not_run() {
    let unlock = CountingTool::new("unlock", ToolClass::Sensitive);
    let h = harness(unlock_script(), vec![unlock.clone()], Arc::new(DenyAll));
    let out = h.agent.run(ask("unlock the front door")).await.unwrap();
    assert_eq!(unlock.calls.load(Ordering::SeqCst), 0);

    let result = &h.llm.requests()[1].messages[2].content[0];
    assert_eq!(result["is_error"], true);
    assert_eq!(result["content"], "The user declined this action.");

    let audit = &h.store.audit_entries(None, Some(&out.job_id), 10).unwrap()[0].entry;
    assert_eq!(audit.decision.as_deref(), Some("declined"));
    assert_eq!(audit.class.as_deref(), Some("sensitive"));
    assert_eq!(audit.input.as_deref(), Some(r#"{"door":"front"}"#));
}

#[tokio::test]
async fn sensitive_tool_confirmed_runs() {
    let unlock = CountingTool::new("unlock", ToolClass::Sensitive);
    let h = harness(unlock_script(), vec![unlock.clone()], Arc::new(AllowAll));
    let out = h.agent.run(ask("unlock the front door")).await.unwrap();
    assert_eq!(unlock.calls.load(Ordering::SeqCst), 1);
    let audit = &h.store.audit_entries(None, Some(&out.job_id), 10).unwrap()[0].entry;
    assert_eq!(audit.decision.as_deref(), Some("confirmed"));
}

#[tokio::test]
async fn denied_class_never_asks() {
    let mut config = Config::default();
    config.policy.sensitive = Decision::Deny;
    let unlock = CountingTool::new("unlock", ToolClass::Sensitive);
    let h = harness_with(
        config,
        unlock_script(),
        vec![unlock.clone()],
        Arc::new(AllowAll),
    );
    h.agent.run(ask("unlock")).await.unwrap();
    assert_eq!(unlock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        h.llm.requests()[1].messages[2].content[0]["content"],
        "This action is not permitted by policy."
    );
}

#[tokio::test]
async fn tool_errors_and_unknown_tools_go_back_to_the_model() {
    let broken = Arc::new(CountingTool {
        name: "lamp",
        class: ToolClass::ReversibleWrite,
        calls: AtomicUsize::new(0),
        fail: true,
        private: false,
    });
    let h = harness(
        vec![
            response(
                "tool_use",
                json!([
                    {"type": "tool_use", "id": "a", "name": "lamp", "input": {}},
                    {"type": "tool_use", "id": "b", "name": "nope", "input": {}}
                ]),
            ),
            response(
                "end_turn",
                json!([{"type": "text", "text": "The lamp is offline."}]),
            ),
        ],
        vec![broken],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("lamp on")).await.unwrap();
    assert_eq!(out.status, JobStatus::Completed);
    let results = &h.llm.requests()[1].messages[2].content;
    assert_eq!(results[0]["content"], "Tool error: device offline");
    assert_eq!(results[0]["is_error"], true);
    assert_eq!(results[1]["content"], "Unknown tool: nope");
}

#[tokio::test]
async fn pause_turn_resumes_with_container() {
    let mut paused = response(
        "pause_turn",
        json!([{"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {"query": "malta"}}]),
    );
    paused["container"] = json!({"id": "ctr_1"});
    let h = harness(
        vec![
            paused,
            response("end_turn", json!([{"type": "text", "text": "Found it"}])),
        ],
        vec![],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("search")).await.unwrap();
    assert_eq!(out.text, "Found it");

    let reqs = h.llm.requests();
    assert_eq!(reqs[0].container, None);
    assert_eq!(reqs[1].container.as_deref(), Some("ctr_1"));
    let last = reqs[1].messages.last().unwrap();
    assert_eq!(
        last.role,
        Role::Assistant,
        "resume without adding a user message"
    );
}

#[tokio::test]
async fn too_many_pauses_fails_the_job() {
    let mut config = Config::default();
    config.agent.max_pause_resumes = 1;
    let pause = || response("pause_turn", json!([]));
    let h = harness_with(config, vec![pause(), pause()], vec![], Arc::new(DenyAll));
    let err = h.agent.run(ask("x")).await.unwrap_err();
    assert!(format!("{err:#}").contains("still paused"));
    let job = &h.store.recent_jobs("", 1).unwrap()[0];
    assert_eq!(job.status, "failed");
    assert!(job.error.as_deref().unwrap().contains("still paused"));
}

#[tokio::test]
async fn iteration_limit() {
    let mut config = Config::default();
    config.agent.max_iterations = 2;
    let echo = CountingTool::new("echo", ToolClass::Read);
    let call = || {
        response(
            "tool_use",
            json!([{"type": "tool_use", "id": "t", "name": "echo", "input": {}}]),
        )
    };
    let h = harness_with(config, vec![call(), call()], vec![echo], Arc::new(DenyAll));
    let err = h.agent.run(ask("loop")).await.unwrap_err();
    assert!(format!("{err:#}").contains("gave up after 2 model calls"));
}

#[tokio::test]
async fn refusal_and_truncation() {
    let mut refusal = response("refusal", json!([]));
    refusal["stop_details"] = json!({"type": "refusal", "category": "cyber"});
    let h = harness(vec![refusal], vec![], Arc::new(DenyAll));
    let out = h.agent.run(ask("x")).await.unwrap();
    assert_eq!(out.status, JobStatus::Refused);
    assert!(out.text.contains("cyber"));
    assert_eq!(h.store.job(&out.job_id).unwrap().unwrap().status, "refused");

    let h = harness(
        vec![response(
            "max_tokens",
            json!([{"type": "text", "text": "Part one"}]),
        )],
        vec![],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("x")).await.unwrap();
    assert_eq!(out.status, JobStatus::Truncated);
    assert!(out.text.starts_with("Part one"));
}

#[tokio::test]
async fn unknown_role_is_rejected_before_any_call() {
    let h = harness(vec![], vec![], Arc::new(DenyAll));
    let err = h
        .agent
        .run(RunRequest {
            role: "chef".into(),
            ..ask("x")
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown role 'chef'"));
    assert!(h.llm.requests().is_empty());
    assert!(h.store.recent_jobs("", 5).unwrap().is_empty());
}

#[tokio::test]
async fn server_tool_calls_are_audited() {
    let content = json!([
        {"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {"query": "gladwell new book"}},
        {"type": "web_search_tool_result", "tool_use_id": "srv_1", "content": [
            {"type": "web_search_result", "title": "Hachette", "url": "https://hachette.test/a", "encrypted_content": "zzz"},
            {"type": "web_search_result", "title": "", "url": "https://b.test/"}
        ]},
        {"type": "server_tool_use", "id": "srv_2", "name": "web_fetch", "input": {"url": "https://down.test"}},
        {"type": "web_fetch_tool_result", "tool_use_id": "srv_2",
         "content": {"type": "web_fetch_tool_result_error", "error_code": "url_not_accessible"}},
        {"type": "server_tool_use", "id": "srv_3", "name": "web_fetch", "input": {"url": "https://ok.test"}},
        {"type": "web_fetch_tool_result", "tool_use_id": "srv_3",
         "content": {"type": "web_fetch_result", "url": "https://ok.test",
                     "content": {"type": "document", "title": "OK page", "source": {"data": "long text"}}}},
        {"type": "text", "text": "Done"}
    ]);
    let h = harness(
        vec![response("end_turn", content)],
        vec![],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("search")).await.unwrap();

    let mut entries = h.store.audit_entries(None, Some(&out.job_id), 10).unwrap();
    entries.reverse();
    let summary: Vec<_> = entries
        .iter()
        .map(|r| {
            let e = &r.entry;
            (
                e.event.as_str(),
                e.tool.as_deref().unwrap(),
                e.decision.as_deref().unwrap(),
                e.output.as_deref().unwrap(),
                e.is_error,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "server_tool_call",
                "web_search",
                "server",
                "Hachette <https://hachette.test/a>\n<https://b.test/>",
                false
            ),
            (
                "server_tool_call",
                "web_fetch",
                "server",
                "error: url_not_accessible",
                true
            ),
            (
                "server_tool_call",
                "web_fetch",
                "server",
                "OK page <https://ok.test>",
                false
            ),
        ]
    );
    assert_eq!(
        entries[0].entry.input.as_deref(),
        Some(r#"{"query":"gladwell new book"}"#)
    );
}

#[tokio::test]
async fn cost_is_estimated_per_call_and_summed() {
    let mut searched = response(
        "tool_use",
        json!([{"type": "tool_use", "id": "t1", "name": "clock", "input": {}}]),
    );
    searched["usage"] = json!({"input_tokens": 1000, "output_tokens": 100,
                               "server_tool_use": {"web_search_requests": 1}});
    let h = harness(
        vec![
            searched,
            response("end_turn", json!([{"type": "text", "text": "ok"}])),
        ],
        vec![CountingTool::new("clock", ToolClass::Read)],
        Arc::new(DenyAll),
    );
    let out = h.agent.run(ask("x")).await.unwrap();
    // Sonnet 5.5: $2 / $10 per MTok, plus $10 per 1,000 searches.
    let expected = (1000.0 * 2.0 + 100.0 * 10.0 + 10.0 * 2.0 + 5.0 * 10.0) / 1e6 + 0.01;
    let cost = out.cost_usd.unwrap();
    assert!((cost - expected).abs() < 1e-9, "{cost} != {expected}");

    let totals = h.store.usage_totals(Some(&out.job_id), None).unwrap();
    assert!((totals.cost_usd - expected).abs() < 1e-9);
    assert_eq!((totals.web_search_requests, totals.unpriced_calls), (1, 0));
}

#[tokio::test]
async fn unpriced_model_has_no_cost() {
    let mut resp = response("end_turn", json!([{"type": "text", "text": "ok"}]));
    resp["model"] = json!("claude-future-9");
    let h = harness(vec![resp], vec![], Arc::new(DenyAll));
    let out = h.agent.run(ask("x")).await.unwrap();
    assert_eq!(out.cost_usd, None);
    let totals = h.store.usage_totals(Some(&out.job_id), None).unwrap();
    assert_eq!(totals.unpriced_calls, 1);
}

#[tokio::test]
async fn history_is_replayed_before_the_new_prompt() {
    let h = harness(
        vec![response(
            "end_turn",
            json!([{"type": "text", "text": "Day 4: a boat trip."}]),
        )],
        vec![],
        Arc::new(DenyAll),
    );
    let out = h
        .agent
        .run(RunRequest {
            history: vec![Turn {
                user: "Plan 10 days in Malta".into(),
                assistant: "Day 4: hiking in Gozo...".into(),
            }],
            conversation: Some("matrix:!room".into()),
            ..ask("make day 4 less hiking")
        })
        .await
        .unwrap();

    let msgs = &h.llm.requests()[0].messages;
    assert_eq!(msgs.len(), 3);
    assert_eq!(text_of(&msgs[0].content), "Plan 10 days in Malta");
    assert_eq!(msgs[1].role, Role::Assistant);
    assert_eq!(text_of(&msgs[1].content), "Day 4: hiking in Gozo...");
    assert!(text_of(&msgs[2].content).ends_with("make day 4 less hiking"));
    // The full transcript is stored, history included.
    assert_eq!(h.store.messages(&out.job_id).unwrap().len(), 4);
    let job = h.store.job(&out.job_id).unwrap().unwrap();
    assert_eq!(job.conversation.as_deref(), Some("matrix:!room"));
    assert_eq!(job.kind, "interactive");
}

#[tokio::test]
async fn read_only_jobs_see_and_run_only_read_tools() {
    let read = CountingTool::new("lookup", ToolClass::Read);
    let write = CountingTool::new("lights", ToolClass::ReversibleWrite);
    let home = Arc::new(CountingTool {
        name: "home_state",
        class: ToolClass::Read,
        calls: AtomicUsize::new(0),
        fail: false,
        private: true,
    });
    let h = harness(
        vec![
            response(
                "tool_use",
                json!([
                    {"type": "tool_use", "id": "t1", "name": "lookup", "input": {}},
                    // Not offered, but a model could still name them.
                    {"type": "tool_use", "id": "t2", "name": "lights", "input": {}},
                    {"type": "tool_use", "id": "t3", "name": "home_state", "input": {}}
                ]),
            ),
            response("end_turn", json!([{"type": "text", "text": "done"}])),
        ],
        vec![read.clone(), write.clone(), home.clone()],
        Arc::new(AllowAll),
    );
    h.agent
        .run(RunRequest {
            read_only: true,
            kind: JobKind::Research,
            ..ask("research")
        })
        .await
        .unwrap();

    let reqs = h.llm.requests();
    let offered: Vec<_> = reqs[0]
        .tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(offered.contains(&"lookup"));
    assert!(!offered.contains(&"lights"));
    assert!(
        !offered.contains(&"home_state"),
        "private data is not offered"
    );
    assert_eq!(read.calls.load(Ordering::SeqCst), 1);
    assert_eq!(write.calls.load(Ordering::SeqCst), 0);
    assert_eq!(home.calls.load(Ordering::SeqCst), 0);
    let results = &reqs[1].messages.last().unwrap().content;
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(results[2]["is_error"], true);
}

#[tokio::test]
async fn run_with_uses_the_given_confirmer() {
    let tool = CountingTool::new("unlock", ToolClass::Sensitive);
    let h = harness(
        vec![
            response(
                "tool_use",
                json!([{"type": "tool_use", "id": "t1", "name": "unlock", "input": {}}]),
            ),
            response("end_turn", json!([{"type": "text", "text": "Unlocked"}])),
        ],
        vec![tool.clone()],
        Arc::new(DenyAll),
    );
    h.agent.run_with(ask("unlock"), &AllowAll).await.unwrap();
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn voice_requests_ask_for_plain_speech() {
    let h = harness(
        vec![
            response("end_turn", json!([{"type": "text", "text": "a"}])),
            response("end_turn", json!([{"type": "text", "text": "b"}])),
        ],
        vec![],
        Arc::new(DenyAll),
    );
    h.agent.run(ask("hello")).await.unwrap();
    let mut voice = ask("hello");
    voice.source = crate::VOICE_SOURCE.into();
    h.agent.run(voice).await.unwrap();
    let first_text = |i: usize| {
        h.llm.requests()[i].messages[0].content[0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(!first_text(0).contains("spoken aloud"));
    assert!(first_text(1).contains("Reply channel: spoken aloud"));
    assert!(first_text(1).ends_with("</context>\n\nhello"));
}

#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<crate::Notice>>);

impl crate::Notifier for Recorder {
    fn notify(&self, notice: crate::Notice) {
        self.0.lock().unwrap().push(notice);
    }
}

#[tokio::test]
async fn finished_jobs_are_announced() {
    let h = harness(
        vec![response(
            "end_turn",
            json!([{"type": "text", "text": "Done."}]),
        )],
        vec![],
        Arc::new(DenyAll),
    );
    let recorder = Arc::new(Recorder::default());
    let agent = h.agent.with_notifier(recorder.clone());
    let mut request = ask("summarise my week");
    request.kind = JobKind::Research;
    request.schedule_id = Some("s1".into());
    let outcome = agent.run(request).await.unwrap();
    let notices = recorder.0.lock().unwrap().clone();
    assert_eq!(notices.len(), 1);
    match &notices[0] {
        crate::Notice::JobFinished {
            job_id,
            kind,
            status,
            prompt,
            text,
            scheduled,
            ..
        } => {
            assert_eq!(job_id, &outcome.job_id);
            assert_eq!(*kind, JobKind::Research);
            assert_eq!(status, "completed");
            assert_eq!(prompt, "summarise my week");
            assert_eq!(text.as_deref(), Some("Done."));
            assert!(scheduled);
        }
        other => panic!("unexpected notice {other:?}"),
    }
}

/// A watcher's memory, like `watch_report`: records one fixed item.
struct WatchTool(Arc<Store>);

#[async_trait]
impl Tool for WatchTool {
    fn name(&self) -> &str {
        "watch_report"
    }
    fn description(&self) -> &str {
        "test"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn class(&self) -> ToolClass {
        ToolClass::Read
    }
    fn only_for(&self) -> Option<JobKind> {
        Some(JobKind::Watch)
    }
    async fn call(&self, _input: Value, ctx: &ToolContext) -> Result<String> {
        let new = self.0.record_watch_items(
            "s1",
            &ctx.job_id,
            &[("https://x/book".into(), "New book".into(), None)],
        )?;
        Ok(json!({"new": new}).to_string())
    }
}

fn watch_script() -> Vec<Value> {
    vec![
        response(
            "tool_use",
            json!([{"type": "tool_use", "id": "w", "name": "watch_report", "input": {}}]),
        ),
        response(
            "end_turn",
            json!([{"type": "text", "text": "New book out."}]),
        ),
    ]
}

#[tokio::test]
async fn watchers_only_announce_new_items() {
    let llm = ScriptedLlm::new([watch_script(), watch_script()].concat());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(WatchTool(store.clone())))
        .unwrap();
    let recorder = Arc::new(Recorder::default());
    let agent = Agent::new(
        llm.clone(),
        Arc::new(registry),
        store.clone(),
        Arc::new(Config::default()),
        Arc::new(DenyAll),
    )
    .with_notifier(recorder.clone());
    let watch = || RunRequest {
        kind: JobKind::Watch,
        read_only: true,
        schedule_id: Some("s1".into()),
        ..ask("watch Gladwell")
    };

    agent.run(watch()).await.unwrap();
    assert_eq!(
        recorder.0.lock().unwrap().len(),
        1,
        "first sighting is news"
    );
    agent.run(watch()).await.unwrap();
    assert_eq!(recorder.0.lock().unwrap().len(), 1, "seen before: quiet");
    assert!(
        llm.requests()[0]
            .tools
            .iter()
            .any(|t| t["name"] == "watch_report"),
        "offered to watchers"
    );
}

#[tokio::test]
async fn watcher_tools_stay_with_watchers() {
    let h = harness(
        vec![
            response(
                "tool_use",
                json!([{"type": "tool_use", "id": "w", "name": "watch_report", "input": {}}]),
            ),
            response("end_turn", json!([{"type": "text", "text": "ok"}])),
        ],
        vec![],
        Arc::new(AllowAll),
    );
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(WatchTool(h.store.clone())))
        .unwrap();
    let agent = Agent::new(
        h.llm.clone(),
        Arc::new(registry),
        h.store.clone(),
        Arc::new(Config::default()),
        Arc::new(AllowAll),
    );
    agent.run(ask("hello")).await.unwrap();
    let reqs = h.llm.requests();
    assert!(!reqs[0].tools.iter().any(|t| t["name"] == "watch_report"));
    assert_eq!(
        reqs[1].messages.last().unwrap().content[0]["is_error"],
        true
    );
    assert!(h.store.watch_items("s1", 5).unwrap().is_empty());
}

#[tokio::test]
async fn web_search_uses_the_users_location() {
    let mut config = Config::default();
    config.tools.location = Some(crate::config::UserLocation {
        city: Some("Household".into()),
        ..Default::default()
    });
    let answer = || response("end_turn", json!([{"type": "text", "text": "ok"}]));
    let h = harness_with(config, vec![answer(), answer()], vec![], Arc::new(DenyAll));
    let ann = h
        .store
        .create_user(&crate::store::NewUser {
            username: "ann",
            display_name: "Ann",
            role: "user",
            status: "active",
            ..Default::default()
        })
        .unwrap();
    h.agent.run(ask("events near me")).await.unwrap();
    h.store
        .set_user_location(
            &ann,
            Some(&crate::config::UserLocation {
                city: Some("Austin".into()),
                country: Some("US".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    h.agent
        .run(RunRequest {
            user_id: ann.clone(),
            ..ask("events near me")
        })
        .await
        .unwrap();
    let city = |i: usize| {
        h.llm.requests()[i]
            .tools
            .iter()
            .find(|t| t["name"] == "web_search")
            .unwrap()["user_location"]["city"]
            .clone()
    };
    assert_eq!(city(0), "Household", "no user location: the household's");
    assert_eq!(city(1), "Austin");
    // The model is told too, so it can say where it looked.
    let context = |i: usize| {
        h.llm.requests()[i].messages[0].content[0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(context(0).contains("User's home (\"near me\"): Household"));
    assert!(
        context(1).contains("User's home (\"near me\"): Austin, US"),
        "{}",
        context(1)
    );
}
