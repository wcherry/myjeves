//! Turns a request from any interface into a running job: load the
//! conversation's history, route it (answer now vs. background research),
//! record the job and start it. Interfaces decide how to wait and reply.

use std::sync::Arc;

use anyhow::{Result, anyhow};

use crate::agent::{Agent, JobKind, RunOutcome, RunRequest, Turn};
use crate::config::Config;
use crate::policy::Confirmer;
use crate::router::{Router, clip};
use crate::store::{JobRow, Store};

/// Longest earlier answer replayed as history (research reports are long).
const HISTORY_ANSWER_CHARS: usize = 4000;

/// A chat: `chat:<id>`. The dashboard starts one per new question; a reply
/// to a job in a shared conversation starts `chat:<that job's id>`.
pub const CHAT_PREFIX: &str = "chat:";

/// A new, empty chat.
pub fn new_chat() -> String {
    format!("{CHAT_PREFIX}{}", uuid::Uuid::now_v7())
}

/// The conversation a reply to `job` joins. A chat's, a schedule's or a
/// rule's own conversation is kept (check-in replies see earlier runs). A
/// job in a shared conversation (the app's chat, an API caller) starts a chat
/// of its own, so the reply follows *that* exchange and not whatever was
/// asked most recently.
pub fn reply_conversation(job: &JobRow) -> String {
    match job.conversation.as_deref() {
        Some(c)
            if c.starts_with("schedule:")
                || c.starts_with("rule:")
                || c.starts_with(CHAT_PREFIX) =>
        {
            c.to_string()
        }
        _ => format!("{CHAT_PREFIX}{}", job.id),
    }
}

#[derive(Debug, Clone)]
pub struct Ask {
    /// The user asking; the job and its history are theirs.
    pub user_id: String,
    pub prompt: String,
    /// Interface name recorded on the job: `web`, `api`, `matrix`, ...
    pub source: String,
    /// Conversation for history, e.g. `chat:<id>` or `matrix:!room:server`.
    pub conversation: String,
}

/// A job to start without routing.
#[derive(Debug, Clone, Default)]
pub struct Start {
    pub user_id: String,
    pub prompt: String,
    pub source: String,
    pub conversation: String,
    pub kind: JobKind,
    pub title: String,
    pub schedule_id: Option<String>,
    pub retry_of: Option<String>,
    /// History to replay as (turns, hours back); the chat settings when
    /// `None`. Scheduled runs see their own earlier runs this way.
    pub history: Option<(usize, u32)>,
}

/// A job that has been recorded and started.
pub struct Dispatched {
    pub job_id: String,
    pub kind: JobKind,
    /// Short description from the router.
    pub title: String,
    handle: tokio::task::JoinHandle<Result<RunOutcome>>,
}

impl Dispatched {
    /// Waits for the job to finish.
    pub async fn wait(self) -> Result<RunOutcome> {
        self.handle
            .await
            .map_err(|e| anyhow!("job task stopped: {e}"))?
    }
}

pub struct Dispatcher {
    agent: Arc<Agent>,
    router: Router,
    store: Arc<Store>,
    config: Arc<Config>,
}

impl Dispatcher {
    pub fn new(agent: Arc<Agent>, router: Router, store: Arc<Store>, config: Arc<Config>) -> Self {
        Self {
            agent,
            router,
            store,
            config,
        }
    }

    /// Routes the request and starts the job in the background. Fails only
    /// if the job can't be recorded (e.g. a role missing from the config).
    pub async fn dispatch(&self, ask: Ask, confirmer: Arc<dyn Confirmer>) -> Result<Dispatched> {
        let chat = &self.config.chat;
        let history = self.history(
            &ask.user_id,
            &ask.conversation,
            chat.history_turns,
            chat.history_hours,
        );
        let route = self.router.route(&ask.user_id, &ask.prompt, &history).await;
        self.start_with_history(
            Start {
                user_id: ask.user_id,
                prompt: route.prompt,
                source: ask.source,
                conversation: ask.conversation,
                kind: route.kind,
                title: route.title,
                ..Default::default()
            },
            history,
            confirmer,
        )
    }

    /// Starts a job whose kind is already known (scheduled runs, restarts),
    /// without asking the router.
    pub fn start(&self, start: Start, confirmer: Arc<dyn Confirmer>) -> Result<Dispatched> {
        let chat = &self.config.chat;
        let (turns, hours) = start
            .history
            .unwrap_or((chat.history_turns, chat.history_hours));
        let history = self.history(&start.user_id, &start.conversation, turns, hours);
        self.start_with_history(start, history, confirmer)
    }

    fn start_with_history(
        &self,
        start: Start,
        history: Vec<Turn>,
        confirmer: Arc<dyn Confirmer>,
    ) -> Result<Dispatched> {
        let chat = &self.config.chat;
        let (role, read_only) = match start.kind {
            JobKind::Interactive => (chat.interactive_role.clone(), false),
            // Research and watchers read untrusted web pages: no acting on them.
            JobKind::Research | JobKind::Watch => (chat.research_role.clone(), true),
        };
        let job = self.agent.prepare(RunRequest {
            role,
            prompt: start.prompt,
            source: start.source,
            kind: start.kind,
            conversation: Some(start.conversation),
            history,
            read_only,
            schedule_id: start.schedule_id,
            retry_of: start.retry_of,
            user_id: start.user_id,
        })?;
        let job_id = job.job_id.clone();
        let agent = self.agent.clone();
        let handle = tokio::spawn(async move { agent.execute(job, confirmer.as_ref()).await });
        Ok(Dispatched {
            job_id,
            kind: start.kind,
            title: start.title,
            handle,
        })
    }

    /// Recent finished exchanges in the conversation, oldest first. A chat
    /// started by replying to a job elsewhere begins with that exchange.
    fn history(&self, user_id: &str, conversation: &str, turns: usize, hours: u32) -> Vec<Turn> {
        if turns == 0 {
            return Vec::new();
        }
        let is_chat = conversation.starts_with(CHAT_PREFIX);
        let root = conversation
            .strip_prefix(CHAT_PREFIX)
            .and_then(|id| self.store.job(id).ok().flatten())
            .filter(|j| j.user_id == user_id && j.conversation.as_deref() != Some(conversation));
        // A chat is one subject: its age doesn't matter, only its length.
        let since = if is_chat {
            chrono::DateTime::<chrono::Utc>::UNIX_EPOCH
        } else {
            chrono::Utc::now() - chrono::Duration::hours(i64::from(hours))
        };
        let replies = turns - usize::from(root.is_some());
        let jobs =
            match self
                .store
                .conversation_jobs(user_id, conversation, &since.to_rfc3339(), replies)
            {
                Ok(jobs) => jobs,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "could not load history");
                    Vec::new()
                }
            };
        root.into_iter()
            .chain(jobs)
            .filter_map(|j| {
                Some(Turn {
                    user: j.prompt,
                    assistant: clip(&j.result?, HISTORY_ANSWER_CHARS),
                })
            })
            .collect()
    }
}
