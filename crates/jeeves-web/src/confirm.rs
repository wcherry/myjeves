//! Confirmations answered on the dashboard. A job that needs approval waits
//! here until someone clicks Allow or Decline, or the timeout declines it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use jeeves_core::{ConfirmRequest, Confirmer, Notice, Notifier};
use tokio::sync::oneshot;

/// What the dashboard shows for a pending confirmation.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingView {
    pub id: u64,
    pub job_id: String,
    /// The job's user: the only one who sees and answers it.
    pub user_id: String,
    pub tool: String,
    pub class: String,
    pub input: String,
    /// One sentence a voice assistant can read out.
    pub summary: String,
    pub asked_at: chrono::DateTime<chrono::Utc>,
}

struct Pending {
    view: PendingView,
    answer: oneshot::Sender<bool>,
}

#[derive(Default)]
pub struct WebConfirmations {
    pending: Mutex<BTreeMap<u64, Pending>>,
    next_id: AtomicU64,
    notifier: OnceLock<Arc<dyn Notifier>>,
}

impl WebConfirmations {
    /// Tells `notifier` about each new confirmation (push notifications).
    /// Only the first call has an effect.
    pub fn set_notifier(&self, notifier: Arc<dyn Notifier>) {
        let _ = self.notifier.set(notifier);
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, request: &ConfirmRequest) -> (u64, oneshot::Receiver<bool>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        let input = serde_json::to_string_pretty(&request.input)
            .unwrap_or_else(|_| request.input.to_string());
        let view = PendingView {
            id,
            job_id: request.job_id.clone(),
            user_id: request.user_id.clone(),
            tool: request.tool.clone(),
            class: request.class.as_str().replace('_', " "),
            input,
            summary: describe(&request.tool, &request.input),
            asked_at: chrono::Utc::now(),
        };
        let notice = Notice::Confirmation {
            id,
            job_id: view.job_id.clone(),
            user_id: view.user_id.clone(),
            tool: view.tool.clone(),
            summary: view.summary.clone(),
        };
        // Pending before anyone hears of it, so an instant answer finds it.
        self.lock().insert(id, Pending { view, answer: tx });
        if let Some(n) = self.notifier.get() {
            n.notify(notice);
        }
        (id, rx)
    }

    /// A user's pending confirmations, oldest first.
    pub fn list(&self, user_id: &str) -> Vec<PendingView> {
        self.lock()
            .values()
            .filter(|p| p.view.user_id == user_id)
            .map(|p| p.view.clone())
            .collect()
    }

    /// A job's pending confirmations (check the job's owner first).
    pub fn for_job(&self, job_id: &str) -> Vec<PendingView> {
        self.lock()
            .values()
            .filter(|p| p.view.job_id == job_id)
            .map(|p| p.view.clone())
            .collect()
    }

    /// Answers one of `user_id`'s confirmations. Returns its job id, or
    /// `None` if they have no such confirmation (answered, expired, the job
    /// ended, or someone else's).
    pub fn answer(&self, user_id: &str, id: u64, allow: bool) -> Option<String> {
        let pending = {
            let mut map = self.lock();
            if map.get(&id)?.view.user_id != user_id {
                return None;
            }
            map.remove(&id)?
        };
        pending
            .answer
            .send(allow)
            .ok()
            .map(|()| pending.view.job_id)
    }

    fn remove(&self, id: u64) {
        self.lock().remove(&id);
    }
}

/// "calendar delete event (id: e-1)": the tool and its simple arguments.
pub fn describe(tool: &str, input: &serde_json::Value) -> String {
    use serde_json::Value;
    let clip = |s: &str| {
        if s.chars().count() > 60 {
            format!("{}…", s.chars().take(60).collect::<String>())
        } else {
            s.to_string()
        }
    };
    let details: Vec<String> = input
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| {
                    let v = match v {
                        Value::String(s) => clip(s),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_string) => clip(
                            &a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                        Value::Array(a) => format!("{} items", a.len()),
                        _ => return None,
                    };
                    Some(format!("{}: {v}", k.replace('_', " ")))
                })
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    let name = tool.replace('_', " ");
    if details.is_empty() {
        name
    } else {
        format!("{name} ({})", details.join("; "))
    }
}

pub struct WebConfirmer {
    pub confirmations: Arc<WebConfirmations>,
    pub timeout: Duration,
}

#[async_trait]
impl Confirmer for WebConfirmer {
    async fn confirm(&self, request: &ConfirmRequest) -> bool {
        let (id, answer) = self.confirmations.add(request);
        match tokio::time::timeout(self.timeout, answer).await {
            Ok(Ok(allow)) => allow,
            Ok(Err(_)) => false,
            Err(_) => {
                self.confirmations.remove(id);
                tracing::info!(
                    job_id = request.job_id,
                    tool = request.tool,
                    "confirmation expired; declined"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_core::ToolClass;
    use serde_json::json;

    fn request(job: &str) -> ConfirmRequest {
        ConfirmRequest {
            job_id: job.into(),
            user_id: "ann".into(),
            tool: "unlock".into(),
            class: ToolClass::Sensitive,
            input: json!({"entity": "lock.front_door"}),
        }
    }

    async fn wait_for_pending(c: &WebConfirmations) -> PendingView {
        for _ in 0..100 {
            if let Some(p) = c.list("ann").into_iter().next() {
                return p;
            }
            tokio::task::yield_now().await;
        }
        panic!("no pending confirmation");
    }

    #[tokio::test]
    async fn allow_and_decline() {
        for allow in [true, false] {
            let confirmations = Arc::new(WebConfirmations::default());
            let confirmer = WebConfirmer {
                confirmations: confirmations.clone(),
                timeout: Duration::from_secs(5),
            };
            let task = tokio::spawn(async move { confirmer.confirm(&request("job-1")).await });
            let pending = wait_for_pending(&confirmations).await;
            assert_eq!(pending.class, "sensitive");
            assert!(pending.input.contains("lock.front_door"));
            assert_eq!(pending.summary, "unlock (entity: lock.front_door)");
            assert_eq!(confirmations.for_job("job-1").len(), 1);
            assert!(confirmations.for_job("job-2").is_empty());

            assert!(confirmations.list("bob").is_empty());
            assert_eq!(
                confirmations.answer("bob", pending.id, true),
                None,
                "not bob's"
            );
            assert_eq!(
                confirmations.answer("ann", pending.id, allow).as_deref(),
                Some("job-1")
            );
            assert_eq!(task.await.unwrap(), allow);
            assert!(confirmations.list("ann").is_empty());
            assert_eq!(
                confirmations.answer("ann", pending.id, true),
                None,
                "answered once"
            );
        }
    }

    #[tokio::test]
    async fn timeout_declines_and_clears() {
        let confirmations = Arc::new(WebConfirmations::default());
        let confirmer = WebConfirmer {
            confirmations: confirmations.clone(),
            timeout: Duration::from_millis(10),
        };
        assert!(!confirmer.confirm(&request("job-1")).await);
        assert!(confirmations.list("ann").is_empty());
    }
}
