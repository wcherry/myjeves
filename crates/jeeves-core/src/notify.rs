//! Events worth telling the user about away from the dashboard: a job that
//! finished in the background, or an action waiting for their OK. The mobile
//! app gets them as push notifications; other implementations may log them.

use crate::agent::JobKind;

#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// A job ended (completed, failed, ...).
    JobFinished {
        job_id: String,
        user_id: String,
        kind: JobKind,
        status: String,
        prompt: String,
        /// The answer, or the error for a failed job.
        text: Option<String>,
        /// Started by a schedule rather than by someone asking.
        scheduled: bool,
        /// How long it ran.
        seconds: u64,
    },
    /// A home rule fired and its action is a notification.
    RuleFired {
        rule_id: String,
        user_id: String,
        title: String,
        message: String,
    },
    /// A job waits for the user to allow or decline an action.
    Confirmation {
        id: u64,
        job_id: String,
        user_id: String,
        tool: String,
        /// "unlock (door: front)".
        summary: String,
    },
}

/// Receives notices. Called inline from the job, so implementations must
/// not block: hand slow work (network) to a task.
pub trait Notifier: Send + Sync {
    fn notify(&self, notice: Notice);
}
