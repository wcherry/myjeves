use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use jeeves_llm::{LlmBackend, LlmError, MessagesRequest, MessagesResponse, text_of};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::agent::Agent;
use crate::policy::{DenyAll, ToolClass};
use crate::router::Router;
use crate::store::Store;
use crate::tool::{Tool, ToolContext, ToolRegistry};

#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<MessagesRequest>>,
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

fn route(kind: &str, title: &str) -> Value {
    json!({
        "id": "r", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": json!({"kind": kind, "title": title}).to_string()}],
        "usage": {"input_tokens": 100, "output_tokens": 10}
    })
}

fn answer(model: &str, text: &str) -> Value {
    json!({
        "id": "a", "model": model, "stop_reason": "end_turn",
        "content": [{"type": "text", "text": text}],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

fn tool_call(name: &str) -> Value {
    json!({
        "id": "t", "model": "claude-sonnet-5-5", "stop_reason": "tool_use",
        "content": [{"type": "tool_use", "id": "tu1", "name": name, "input": {"entity": "lock.front_door"}}],
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

#[derive(Debug, Clone, PartialEq)]
struct Sent {
    conversation: String,
    text: String,
    reply_to: Option<String>,
    id: String,
}

#[derive(Default)]
struct RecordingSink {
    sent: Mutex<Vec<Sent>>,
    typing: Mutex<Vec<bool>>,
    notify: Notify,
}

impl RecordingSink {
    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    /// Waits until at least `n` messages have been sent.
    async fn wait_for(&self, n: usize) -> Vec<Sent> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.notify.notified();
                let sent = self.sent();
                if sent.len() >= n {
                    return sent;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for messages")
    }
}

#[async_trait]
impl ChatSink for RecordingSink {
    async fn send(
        &self,
        conversation: &str,
        markdown: &str,
        reply_to: Option<&str>,
    ) -> Result<String> {
        let id = {
            let mut sent = self.sent.lock().unwrap();
            let id = format!("$ev{}", sent.len());
            sent.push(Sent {
                conversation: conversation.into(),
                text: markdown.into(),
                reply_to: reply_to.map(Into::into),
                id: id.clone(),
            });
            id
        };
        self.notify.notify_waiters();
        Ok(id)
    }

    async fn typing(&self, _conversation: &str, on: bool) {
        self.typing.lock().unwrap().push(on);
    }
}

struct Lock {
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for Lock {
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
    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok("unlocked".into())
    }
}

struct Harness {
    chat: Arc<ChatService>,
    llm: Arc<ScriptedLlm>,
    sink: Arc<RecordingSink>,
    store: Arc<Store>,
    lock: Arc<Lock>,
}

fn harness_with(config: Config, responses: Vec<Value>) -> Harness {
    let config = Arc::new(config);
    let llm = Arc::new(ScriptedLlm {
        responses: Mutex::new(responses.into()),
        ..Default::default()
    });
    let store = Arc::new(Store::open_in_memory().unwrap());
    let lock = Arc::new(Lock {
        calls: AtomicUsize::new(0),
    });
    let mut tools = ToolRegistry::new();
    tools.register(lock.clone()).unwrap();
    let agent = Arc::new(Agent::new(
        llm.clone(),
        Arc::new(tools),
        store.clone(),
        config.clone(),
        Arc::new(DenyAll),
    ));
    let router = Router::new(llm.clone(), store.clone(), config.clone());
    let dispatcher = Dispatcher::new(agent, router, store.clone(), config.clone());
    let sink = Arc::new(RecordingSink::default());
    let chat = ChatService::new(String::new(), dispatcher, config, sink.clone());
    Harness {
        chat,
        llm,
        sink,
        store,
        lock,
    }
}

fn harness(responses: Vec<Value>) -> Harness {
    harness_with(Config::default(), responses)
}

fn msg(text: &str, id: &str) -> IncomingMessage {
    IncomingMessage {
        conversation: "matrix:!room".into(),
        source: "matrix".into(),
        message_ref: id.into(),
        text: text.into(),
    }
}

#[tokio::test]
async fn interactive_reply_goes_to_the_message() {
    let h = harness(vec![
        route("interactive", "time"),
        answer("claude-sonnet-5-5", "It's 8:22."),
    ]);
    h.chat.handle_message(msg("what time is it?", "$m1")).await;

    let sent = h.sink.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "It's 8:22.");
    assert_eq!(sent[0].conversation, "matrix:!room");
    assert_eq!(sent[0].reply_to.as_deref(), Some("$m1"));
    assert_eq!(*h.sink.typing.lock().unwrap(), [true, false]);

    let reqs = h.llm.requests.lock().unwrap();
    assert_eq!(reqs[0].model, "claude-haiku-5-5", "router first");
    assert_eq!(reqs[1].model, "claude-sonnet-5-5");
    let job = &h.store.recent_jobs("", 1).unwrap()[0];
    assert_eq!(
        (
            job.kind.as_str(),
            job.source.as_str(),
            job.conversation.as_deref()
        ),
        ("interactive", "matrix", Some("matrix:!room"))
    );
}

#[tokio::test]
async fn research_acks_then_reports_read_only() {
    let h = harness(vec![
        route("research", "Malta 10-day plan"),
        answer("claude-opus-5-5", "# Malta\nDay 1: Valletta"),
    ]);
    h.chat
        .handle_message(msg("Write a summary of visiting Malta", "$m1"))
        .await;

    let sent = h.sink.wait_for(2).await;
    assert!(sent[0].text.contains("researching *Malta 10-day plan*"));
    assert_eq!(sent[1].text, "# Malta\nDay 1: Valletta");
    assert_eq!(sent[1].reply_to.as_deref(), Some("$m1"));

    let reqs = h.llm.requests.lock().unwrap();
    assert_eq!(reqs[1].model, "claude-opus-5-5");
    let offered: Vec<_> = reqs[1]
        .tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        !offered.contains(&"unlock"),
        "research gets read-only tools"
    );
    assert!(offered.contains(&"web_search"));
    let job = &h.store.recent_jobs("", 1).unwrap()[0];
    assert_eq!(
        (job.kind.as_str(), job.role.as_str()),
        ("research", "research")
    );
}

/// Starts a message that will stop at a confirmation prompt, and returns the
/// prompt once it has been sent.
async fn start_unlock(h: &Harness) -> (tokio::task::JoinHandle<()>, Sent) {
    let chat = h.chat.clone();
    let task = tokio::spawn(async move {
        chat.handle_message(msg("unlock the front door", "$m1"))
            .await
    });
    let prompt = h.sink.wait_for(1).await.remove(0);
    assert!(prompt.text.contains("**Confirm:** `unlock` (sensitive)"));
    assert!(prompt.text.contains("lock.front_door"));
    assert_eq!(prompt.reply_to.as_deref(), Some("$m1"));
    (task, prompt)
}

#[tokio::test]
async fn reaction_approves_a_confirmation() {
    let h = harness(vec![
        route("interactive", "unlock"),
        tool_call("unlock"),
        answer("claude-sonnet-5-5", "The front door is unlocked."),
    ]);
    let (task, prompt) = start_unlock(&h).await;

    assert!(
        !h.chat.handle_reaction("matrix:!room", &prompt.id, "🎉"),
        "not an answer"
    );
    assert!(
        !h.chat.handle_reaction("matrix:!other", &prompt.id, "✅"),
        "wrong room"
    );
    assert!(
        h.chat
            .handle_reaction("matrix:!room", &prompt.id, "✅\u{fe0f}")
    );
    task.await.unwrap();

    assert_eq!(h.lock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.sink.sent().last().unwrap().text,
        "The front door is unlocked."
    );
    let audit = h.store.audit_entries(None, None, 1).unwrap();
    assert_eq!(audit[0].entry.decision.as_deref(), Some("confirmed"));
}

#[tokio::test]
async fn text_reply_declines_without_routing() {
    let h = harness(vec![
        route("interactive", "unlock"),
        tool_call("unlock"),
        answer("claude-sonnet-5-5", "OK, I left it locked."),
    ]);
    let (task, _) = start_unlock(&h).await;
    // No scripted response is left for a router call: "no" must not reach it.
    h.chat.handle_message(msg("No.", "$m2")).await;
    task.await.unwrap();

    assert_eq!(h.lock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(h.llm.requests.lock().unwrap().len(), 3);
    let audit = h.store.audit_entries(None, None, 1).unwrap();
    assert_eq!(audit[0].entry.decision.as_deref(), Some("declined"));
}

#[tokio::test]
async fn unanswered_confirmation_expires() {
    let mut config = Config::default();
    config.chat.confirm_timeout_secs = 0;
    let h = harness_with(
        config,
        vec![
            route("interactive", "unlock"),
            tool_call("unlock"),
            answer("claude-sonnet-5-5", "I didn't unlock it."),
        ],
    );
    h.chat
        .handle_message(msg("unlock the front door", "$m1"))
        .await;

    let texts: Vec<_> = h.sink.sent().into_iter().map(|s| s.text).collect();
    assert!(texts[0].starts_with("**Confirm:**"));
    assert_eq!(texts[1], "No answer, so I didn't do it.");
    assert_eq!(texts[2], "I didn't unlock it.");
    assert_eq!(h.lock.calls.load(Ordering::SeqCst), 0);
    assert!(!h.chat.confirmations.has_pending("matrix:!room"));
}

#[tokio::test]
async fn yes_without_a_pending_confirmation_is_a_normal_message() {
    let h = harness(vec![
        route("interactive", "yes"),
        answer("claude-sonnet-5-5", "Yes to what?"),
    ]);
    h.chat.handle_message(msg("yes", "$m1")).await;
    assert_eq!(h.sink.sent()[0].text, "Yes to what?");
}

#[tokio::test]
async fn later_messages_see_earlier_exchanges() {
    let h = harness(vec![
        route("interactive", "malta"),
        answer("claude-sonnet-5-5", "Malta is lovely in April."),
        route("interactive", "gozo"),
        answer("claude-sonnet-5-5", "Gozo too."),
    ]);
    h.chat
        .handle_message(msg("Is Malta nice in April?", "$m1"))
        .await;
    h.chat.handle_message(msg("And Gozo?", "$m2")).await;

    let reqs = h.llm.requests.lock().unwrap();
    let second_answer = &reqs[3].messages;
    assert_eq!(second_answer.len(), 3);
    assert_eq!(
        text_of(&second_answer[0].content),
        "Is Malta nice in April?"
    );
    assert_eq!(
        text_of(&second_answer[1].content),
        "Malta is lovely in April."
    );
    assert!(text_of(&reqs[2].messages[0].content).contains("User: Is Malta nice in April?"));
}

#[tokio::test]
async fn failures_are_reported_in_the_chat() {
    let mut config = Config::default();
    config.chat.interactive_role = "missing".into();
    let h = harness_with(config, vec![route("interactive", "x")]);
    h.chat.handle_message(msg("hello", "$m1")).await;
    let sent = h.sink.sent();
    assert!(
        sent[0]
            .text
            .starts_with("Sorry, that failed: unknown role 'missing'")
    );
}

#[test]
fn answers() {
    for yes in ["yes", "Y", "OK!", "go ahead.", "✅", "✅\u{fe0f}", "👍"] {
        assert_eq!(parse_answer(yes), Some(true), "{yes}");
    }
    for no in ["no", "Nope", "cancel", "❌", "👎"] {
        assert_eq!(parse_answer(no), Some(false), "{no}");
    }
    for other in ["yes please unlock the back door too", "maybe", "🎉", ""] {
        assert_eq!(parse_answer(other), None, "{other}");
    }
}
