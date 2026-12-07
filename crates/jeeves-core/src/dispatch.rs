//! Turns a request from any interface into a running job: load the
//! conversation's history, route it (answer now vs. background research),
//! record the job and start it. Interfaces decide how to wait and reply.

use std::sync::Arc;

use anyhow::{Result, anyhow};

use crate::agent::{Agent, JobKind, RunOutcome, RunRequest, Turn};
use crate::config::Config;
use crate::policy::Confirmer;
use crate::router::{Router, clip};
use crate::store::Store;

/// Longest earlier answer replayed as history (research reports are long).
const HISTORY_ANSWER_CHARS: usize = 4000;

#[derive(Debug, Clone)]
pub struct Ask {
    pub prompt: String,
    /// Interface name recorded on the job: `web`, `api`, `matrix`, ...
    pub source: String,
    /// Conversation for history, e.g. `web` or `matrix:!room:server`.
    pub conversation: String,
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
        let history = self.history(&ask.conversation);
        let route = self.router.route(&ask.prompt, &history).await;
        let chat = &self.config.chat;
        let (role, read_only) = match route.kind {
            JobKind::Interactive => (chat.interactive_role.clone(), false),
            // Research reads untrusted web pages: no acting on them.
            JobKind::Research => (chat.research_role.clone(), true),
        };
        let job = self.agent.prepare(RunRequest {
            role,
            prompt: route.prompt,
            source: ask.source,
            kind: route.kind,
            conversation: Some(ask.conversation),
            history,
            read_only,
        })?;
        let job_id = job.job_id.clone();
        let agent = self.agent.clone();
        let handle = tokio::spawn(async move { agent.execute(job, confirmer.as_ref()).await });
        Ok(Dispatched {
            job_id,
            kind: route.kind,
            title: route.title,
            handle,
        })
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
