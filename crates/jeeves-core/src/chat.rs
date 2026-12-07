//! Channel-independent chat handling: route each message, run it as an
//! interactive turn or a background job, and ask for confirmations in the
//! conversation. A channel (Matrix today) turns its events into calls here and
//! implements [`ChatSink`] to send replies.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::agent::{Agent, JobKind, JobStatus, RunOutcome, RunRequest, Turn};
use crate::config::Config;
use crate::policy::{ConfirmRequest, Confirmer};
use crate::router::{Router, clip};
use crate::store::Store;

/// Longest earlier answer replayed as history (research reports are long).
const HISTORY_ANSWER_CHARS: usize = 4000;

/// A message from the user on some channel.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// Conversation id, unique across channels, e.g. `matrix:!room:server`.
    pub conversation: String,
    /// Channel name recorded on the job: `matrix`, ...
    pub source: String,
    /// Channel reference to the message, used to reply to it.
    pub message_ref: String,
    pub text: String,
}

/// Where replies go. Implemented by each channel.
#[async_trait]
pub trait ChatSink: Send + Sync {
    /// Sends Markdown text, optionally as a reply to a message. Returns the
    /// sent message's reference.
    async fn send(
        &self,
        conversation: &str,
        markdown: &str,
        reply_to: Option<&str>,
    ) -> Result<String>;

    /// Shows or clears a "typing" indicator. Best effort.
    async fn typing(&self, conversation: &str, on: bool);
}

struct PendingConfirmation {
    id: u64,
    conversation: String,
    prompt_ref: String,
    answer: oneshot::Sender<bool>,
}

/// Confirmations waiting for an answer in some conversation.
#[derive(Default)]
pub struct Confirmations {
    pending: Mutex<Vec<PendingConfirmation>>,
    next_id: AtomicU64,
}

impl Confirmations {
    fn add(&self, conversation: &str, prompt_ref: &str) -> (u64, oneshot::Receiver<bool>) {
        let (tx, rx) = oneshot::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock().push(PendingConfirmation {
            id,
            conversation: conversation.to_string(),
            prompt_ref: prompt_ref.to_string(),
            answer: tx,
        });
        (id, rx)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PendingConfirmation>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn remove(&self, id: u64) {
        self.lock().retain(|p| p.id != id);
    }

    fn take_where(
        &self,
        pred: impl Fn(&PendingConfirmation) -> bool,
    ) -> Option<PendingConfirmation> {
        let mut pending = self.lock();
        let index = pending.iter().rposition(pred)?;
        Some(pending.remove(index))
    }

    /// Answers the confirmation whose prompt is `prompt_ref` (a reaction).
    pub fn answer_prompt(&self, conversation: &str, prompt_ref: &str, allow: bool) -> bool {
        self.take_where(|p| p.conversation == conversation && p.prompt_ref == prompt_ref)
            .is_some_and(|p| p.answer.send(allow).is_ok())
    }

    /// Answers the most recent confirmation in a conversation (a text reply).
    pub fn answer_latest(&self, conversation: &str, allow: bool) -> bool {
        self.take_where(|p| p.conversation == conversation)
            .is_some_and(|p| p.answer.send(allow).is_ok())
    }

    pub fn has_pending(&self, conversation: &str) -> bool {
        self.lock().iter().any(|p| p.conversation == conversation)
    }
}

/// Reads a confirmation answer from a reaction key or a short reply.
pub fn parse_answer(text: &str) -> Option<bool> {
    let t = text
        .trim()
        .trim_end_matches(['.', '!'])
        .trim()
        .to_lowercase();
    // Reaction keys may carry a variation selector (U+FE0F).
    let t = t.trim_end_matches('\u{fe0f}');
    match t {
        "y" | "yes" | "ok" | "okay" | "sure" | "allow" | "approve" | "approved" | "confirm"
        | "do it" | "go ahead" | "✅" | "👍" | "✔" => Some(true),
        "n" | "no" | "nope" | "deny" | "decline" | "cancel" | "stop" | "don't" | "❌" | "👎"
        | "✖" => Some(false),
        _ => None,
    }
}

/// Asks in the conversation and waits for a reaction or a yes/no reply.
struct ChatConfirmer {
    conversation: String,
    reply_to: String,
    sink: Arc<dyn ChatSink>,
    confirmations: Arc<Confirmations>,
    timeout: Duration,
}

#[async_trait]
impl Confirmer for ChatConfirmer {
    async fn confirm(&self, request: &ConfirmRequest) -> bool {
        let input = serde_json::to_string_pretty(&request.input)
            .unwrap_or_else(|_| request.input.to_string());
        let prompt = format!(
            "**Confirm:** `{}` ({})\n\n```json\n{}\n```\n\nReact ✅ to allow or ❌ to decline, or reply yes / no. Expires in {} min.",
            request.tool,
            request.class.as_str().replace('_', " "),
            input,
            self.timeout.as_secs().div_ceil(60),
        );
        let prompt_ref = match self
            .sink
            .send(&self.conversation, &prompt, Some(&self.reply_to))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not send confirmation prompt; declining");
                return false;
            }
        };
        let (id, answer) = self.confirmations.add(&self.conversation, &prompt_ref);
        // The typing indicator would be misleading while we wait on the user.
        self.sink.typing(&self.conversation, false).await;
        let allowed = match tokio::time::timeout(self.timeout, answer).await {
            Ok(Ok(allowed)) => allowed,
            Ok(Err(_)) => false,
            Err(_) => {
                self.confirmations.remove(id);
                let _ = self
                    .sink
                    .send(
                        &self.conversation,
                        "No answer, so I didn't do it.",
                        Some(&prompt_ref),
                    )
                    .await;
                false
            }
        };
        self.sink.typing(&self.conversation, true).await;
        allowed
    }
}

pub struct ChatService {
    agent: Arc<Agent>,
    router: Router,
    store: Arc<Store>,
    config: Arc<Config>,
    sink: Arc<dyn ChatSink>,
    confirmations: Arc<Confirmations>,
}

impl ChatService {
    pub fn new(
        agent: Arc<Agent>,
        router: Router,
        store: Arc<Store>,
        config: Arc<Config>,
        sink: Arc<dyn ChatSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            agent,
            router,
            store,
            config,
            sink,
            confirmations: Arc::default(),
        })
    }

    /// Handles a reaction to one of our messages. Returns whether it
    /// answered a confirmation.
    pub fn handle_reaction(&self, conversation: &str, target_ref: &str, key: &str) -> bool {
        match parse_answer(key) {
            Some(allow) => self
                .confirmations
                .answer_prompt(conversation, target_ref, allow),
            None => false,
        }
    }

    /// Handles one message to completion. Background jobs are spawned and
    /// report back on their own; this returns once they have started.
    pub async fn handle_message(self: &Arc<Self>, msg: IncomingMessage) {
        if self.confirmations.has_pending(&msg.conversation)
            && let Some(allow) = parse_answer(&msg.text)
            && self.confirmations.answer_latest(&msg.conversation, allow)
        {
            return;
        }

        let history = self.history(&msg.conversation);
        let route = self.router.route(&msg.text, &history).await;
        match route.kind {
            JobKind::Interactive => self.interactive(&msg, route.prompt, history).await,
            JobKind::Research => {
                self.reply(
                    &msg,
                    &format!(
                        "On it: researching *{}*. I'll post the result here when it's done.",
                        route.title
                    ),
                )
                .await;
                let this = Arc::clone(self);
                tokio::spawn(async move { this.research(msg, route.prompt, history).await });
            }
        }
    }

    async fn interactive(&self, msg: &IncomingMessage, prompt: String, history: Vec<Turn>) {
        self.sink.typing(&msg.conversation, true).await;
        let confirmer = self.confirmer(msg);
        let result = self
            .agent
            .run_with(
                RunRequest {
                    role: self.config.chat.interactive_role.clone(),
                    prompt,
                    source: msg.source.clone(),
                    kind: JobKind::Interactive,
                    conversation: Some(msg.conversation.clone()),
                    history,
                    read_only: false,
                },
                &confirmer,
            )
            .await;
        self.sink.typing(&msg.conversation, false).await;
        self.reply(msg, &reply_text(result)).await;
    }

    async fn research(&self, msg: IncomingMessage, prompt: String, history: Vec<Turn>) {
        let confirmer = self.confirmer(&msg);
        let result = self
            .agent
            .run_with(
                RunRequest {
                    role: self.config.chat.research_role.clone(),
                    prompt,
                    source: msg.source.clone(),
                    kind: JobKind::Research,
                    conversation: Some(msg.conversation.clone()),
                    history,
                    // Research reads untrusted web pages: no acting on them.
                    read_only: true,
                },
                &confirmer,
            )
            .await;
        self.reply(&msg, &reply_text(result)).await;
    }

    fn confirmer(&self, msg: &IncomingMessage) -> ChatConfirmer {
        ChatConfirmer {
            conversation: msg.conversation.clone(),
            reply_to: msg.message_ref.clone(),
            sink: self.sink.clone(),
            confirmations: self.confirmations.clone(),
            timeout: Duration::from_secs(self.config.chat.confirm_timeout_secs),
        }
    }

    async fn reply(&self, msg: &IncomingMessage, text: &str) {
        if let Err(e) = self
            .sink
            .send(&msg.conversation, text, Some(&msg.message_ref))
            .await
        {
            tracing::error!(error = %format!("{e:#}"), conversation = msg.conversation, "could not send reply");
        }
    }

    /// Recent finished exchanges in the conversation, oldest first.
    fn history(&self, conversation: &str) -> Vec<Turn> {
        let chat = &self.config.chat;
        if chat.history_turns == 0 {
            return Vec::new();
        }
        let since = chrono::Utc::now() - chrono::Duration::hours(i64::from(chat.history_hours));
        match self
            .store
            .conversation_jobs(conversation, &since.to_rfc3339(), chat.history_turns)
        {
            Ok(jobs) => jobs
                .into_iter()
                .filter_map(|j| {
                    Some(Turn {
                        user: j.prompt,
                        assistant: clip(&j.result?, HISTORY_ANSWER_CHARS),
                    })
                })
                .collect(),
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not load history");
                Vec::new()
            }
        }
    }
}

fn reply_text(result: Result<RunOutcome>) -> String {
    match result {
        Ok(out) => {
            let text = out.text.trim();
            match (out.status, text.is_empty()) {
                (JobStatus::Completed, true) => "Done.".into(),
                _ => text.to_string(),
            }
        }
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "job failed");
            format!(
                "Sorry, that failed: {}",
                clip(&e.root_cause().to_string(), 300)
            )
        }
    }
}

#[cfg(test)]
mod tests;
