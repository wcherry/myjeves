//! The scheduler loop: starts due schedules, skips or catches up runs missed
//! while the service was down, retries failed runs with backoff, and
//! re-runs research jobs that a restart interrupted.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};

use crate::agent::{JobKind, JobStatus};
use crate::dispatch::{Dispatcher, Start};
use crate::policy::Confirmer;
use crate::router::clip;
use crate::schedule::{ScheduleView, Schedules, Spec};
use crate::store::JobRow;

/// How often due schedules are checked.
const TICK: std::time::Duration = std::time::Duration::from_secs(20);
/// Waits before retrying a failed run.
const BACKOFF_MINUTES: [i64; 3] = [2, 10, 30];
/// Interrupted research jobs older than this are not re-run.
const RESUME_WITHIN_HOURS: i64 = 24;
/// How far back a schedule's earlier runs are replayed.
const HISTORY_HOURS: u32 = 24 * 45;

pub const SCHEDULE_SOURCE: &str = "schedule";

pub struct Scheduler {
    schedules: Arc<Schedules>,
    dispatcher: Arc<Dispatcher>,
    confirmer: Arc<dyn Confirmer>,
    /// Schedules with a run in progress (no overlapping runs).
    running: Mutex<HashSet<String>>,
}

/// Already-reported items shown to a watcher (the tool dedupes anyway).
const WATCH_SEEN_SHOWN: usize = 30;

/// The prompt a watcher's check gets.
fn watch_prompt(view: &ScheduleView, seen: &[crate::store::WatchItem]) -> String {
    let seen = if seen.is_empty() {
        "Nothing yet: this is the first check, so everything you find is new.".to_string()
    } else {
        seen.iter()
            .map(|i| match &i.url {
                Some(u) => format!("- {} ({u})", i.title),
                None => format!("- {}", i.title),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "Watcher \"{}\" ({}). Nobody is waiting: check for news and report it.\n\n\
         Look for: {}\n\n\
         Search the web (prefer official sites, feeds and event listings; \"near me\" means the \
         user's home location). Then call watch_report once with every relevant item you found, \
         each with its URL; it says which ones are new. Your final answer is sent to the user's \
         phone only if something is new: list just the new items, one short line each with its \
         link. If nothing is new, answer \"Nothing new.\"\n\n\
         Already reported (newest first):\n{seen}",
        view.row.title,
        view.describe(),
        view.row.prompt
    )
}

/// The prompt a scheduled run gets.
fn scheduled_prompt(view: &ScheduleView) -> String {
    format!(
        "Scheduled run of \"{}\" ({}). Nobody is waiting for a reply: do the task and write \
         the result as your final answer; it is shown on the dashboard. Actions that need \
         confirmation wait on the dashboard and are declined if nobody answers.\n\nTask: {}",
        view.row.title,
        view.describe(),
        view.row.prompt
    )
}

fn backoff(failures: u32) -> Duration {
    let i = (failures.max(1) as usize - 1).min(BACKOFF_MINUTES.len() - 1);
    Duration::minutes(BACKOFF_MINUTES[i])
}

impl Scheduler {
    pub fn new(
        schedules: Arc<Schedules>,
        dispatcher: Arc<Dispatcher>,
        confirmer: Arc<dyn Confirmer>,
    ) -> Self {
        Self {
            schedules,
            dispatcher,
            confirmer,
            running: Mutex::default(),
        }
    }

    pub fn schedules(&self) -> &Arc<Schedules> {
        &self.schedules
    }

    /// Runs forever, checking for due schedules.
    pub async fn run(self: Arc<Self>) {
        tracing::info!("scheduler started");
        loop {
            if let Err(e) = self.tick(Utc::now()).await {
                tracing::error!(error = %format!("{e:#}"), "scheduler tick failed");
            }
            tokio::time::sleep(TICK).await;
        }
    }

    /// Starts every schedule due at `now`. Returns the ids of started jobs.
    pub async fn tick(self: &Arc<Self>, now: DateTime<Utc>) -> Result<Vec<String>> {
        let store = self.schedules.store();
        let grace = Duration::minutes(i64::from(
            self.schedules.config().scheduler.late_grace_minutes,
        ));
        let mut started = Vec::new();
        for row in store.due_schedules(&now.to_rfc3339())? {
            let view = ScheduleView::new(row);
            let id = view.row.id.clone();
            let Some(spec) = view.spec.clone() else {
                tracing::error!(schedule = %id, "invalid spec; disabling");
                store.set_schedule_next(&id, None)?;
                continue;
            };
            let next = match self.schedules.next_after(&spec, now).await {
                Ok(next) => next,
                Err(e) => {
                    // E.g. Home Assistant unreachable for a sun schedule.
                    tracing::warn!(schedule = %id, error = %format!("{e:#}"), "next run unknown; retrying later");
                    store.set_schedule_next(
                        &id,
                        Some(&(now + Duration::minutes(10)).to_rfc3339()),
                    )?;
                    continue;
                }
            };
            let next_text = next.map(|t| t.to_rfc3339());

            if self.running.lock().unwrap().contains(&id) {
                tracing::info!(schedule = %id, "previous run still going; skipping this one");
                store.set_schedule_next(&id, next_text.as_deref())?;
                continue;
            }
            let due_at = view
                .row
                .next_run_at
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or(now);
            // Missed runs are coalesced: at most one catch-up run.
            if now - due_at > grace && !view.row.catch_up {
                tracing::info!(schedule = %id, due = %due_at, "missed run skipped");
                store.set_schedule_next(&id, next_text.as_deref())?;
                store.schedule_finished(&id, "missed", view.row.failures)?;
                continue;
            }
            match self.launch(&view, next_text.as_deref()) {
                Ok(job_id) => started.push(job_id),
                Err(e) => {
                    tracing::error!(schedule = %id, error = %format!("{e:#}"), "could not start run");
                    store.set_schedule_next(&id, next_text.as_deref())?;
                    store.schedule_finished(&id, "failed", view.row.failures + 1)?;
                }
            }
        }
        Ok(started)
    }

    /// Starts a run now, whatever the schedule's state ("Run now").
    pub fn run_now(self: &Arc<Self>, user_id: &str, id: &str) -> Result<String> {
        let row = self
            .schedules
            .store()
            .schedule(id)?
            .filter(|s| s.user_id == user_id)
            .context("no schedule with that id")?;
        if self.running.lock().unwrap().contains(id) {
            anyhow::bail!("a run of this schedule is still going");
        }
        let next = row.next_run_at.clone();
        self.launch(&ScheduleView::new(row), next.as_deref())
    }

    fn launch(self: &Arc<Self>, view: &ScheduleView, next: Option<&str>) -> Result<String> {
        let id = view.row.id.clone();
        let dispatched = self.dispatcher.start(
            Start {
                user_id: view.row.user_id.clone(),
                prompt: if view.kind == JobKind::Watch {
                    let seen = self.schedules.store().watch_items(&id, WATCH_SEEN_SHOWN)?;
                    watch_prompt(view, &seen)
                } else {
                    scheduled_prompt(view)
                },
                source: SCHEDULE_SOURCE.into(),
                conversation: format!("schedule:{id}"),
                kind: view.kind,
                title: view.row.title.clone(),
                schedule_id: Some(id.clone()),
                retry_of: None,
                // Watchers get the reported items instead of earlier runs.
                history: Some((
                    if view.kind == JobKind::Watch {
                        0
                    } else {
                        self.schedules.config().scheduler.history_runs
                    },
                    HISTORY_HOURS,
                )),
            },
            self.confirmer.clone(),
        )?;
        let job_id = dispatched.job_id.clone();
        self.schedules
            .store()
            .schedule_started(&id, &job_id, next)?;
        self.running.lock().unwrap().insert(id.clone());
        tracing::info!(schedule = %id, job = %job_id, title = %view.row.title, "scheduled run started");

        let this = self.clone();
        let failures_before = view.row.failures;
        tokio::spawn(async move {
            let status = match dispatched.wait().await {
                Ok(outcome) => outcome.status,
                Err(e) => {
                    tracing::error!(schedule = %id, error = %format!("{e:#}"), "scheduled run failed");
                    JobStatus::Failed
                }
            };
            this.running.lock().unwrap().remove(&id);
            if let Err(e) = this.finished(&id, status, failures_before) {
                tracing::error!(schedule = %id, error = %format!("{e:#}"), "could not record run");
            }
        });
        Ok(job_id)
    }

    /// Records a run's end; schedules a retry after a failure.
    fn finished(&self, id: &str, status: JobStatus, failures_before: u32) -> Result<()> {
        let store = self.schedules.store();
        if status != JobStatus::Failed {
            return store.schedule_finished(id, status.as_str(), 0);
        }
        let failures = failures_before + 1;
        store.schedule_finished(id, "failed", failures)?;
        let Some(row) = store.schedule(id)? else {
            return Ok(()); // deleted meanwhile
        };
        if failures > self.schedules.config().scheduler.max_retries {
            tracing::warn!(schedule = %id, failures, "giving up retrying until the next run");
            return Ok(());
        }
        let retry_at = Utc::now() + backoff(failures);
        let regular = row
            .next_run_at
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        // A one-shot is finished (disabled) once started; a retry revives it.
        let once = Spec::from_json(&row.spec).is_ok_and(|s| s.is_once());
        if regular.is_some_and(|r| r <= retry_at) || (!row.enabled && !once) {
            return Ok(());
        }
        tracing::info!(schedule = %id, failures, at = %retry_at, "retrying failed run");
        store.retry_schedule(id, &retry_at.to_rfc3339())
    }

    /// Re-runs research jobs a restart interrupted: they only read, so
    /// running them again is safe. Interactive jobs may have acted halfway
    /// and stay failed. Returns the new job ids.
    pub fn resume_interrupted(&self, interrupted: &[JobRow]) -> Vec<String> {
        let store = self.schedules.store();
        let cutoff = Utc::now() - Duration::hours(RESUME_WITHIN_HOURS);
        let mut started = Vec::new();
        for job in interrupted {
            if job.kind != JobKind::Research.as_str() || job.retry_of.is_some() {
                continue;
            }
            let recent = DateTime::parse_from_rfc3339(&job.created_at)
                .is_ok_and(|t| t.with_timezone(&Utc) > cutoff);
            if !recent || store.has_retry(&job.id).unwrap_or(true) {
                continue;
            }
            let result = self.dispatcher.start(
                Start {
                    user_id: job.user_id.clone(),
                    prompt: job.prompt.clone(),
                    source: job.source.clone(),
                    conversation: job.conversation.clone().unwrap_or_else(|| "web".into()),
                    kind: JobKind::Research,
                    title: clip(&job.prompt, 60),
                    schedule_id: job.schedule_id.clone(),
                    retry_of: Some(job.id.clone()),
                    history: None,
                },
                self.confirmer.clone(),
            );
            match result {
                Ok(d) => {
                    tracing::info!(old = %job.id, new = %d.job_id, "re-running interrupted research job");
                    started.push(d.job_id);
                }
                Err(e) => {
                    tracing::error!(job = %job.id, error = %format!("{e:#}"), "could not re-run")
                }
            }
        }
        // Scheduled runs that were cut off count as failed.
        if let Err(e) = store.fail_running_schedules() {
            tracing::error!(error = %format!("{e:#}"), "could not reset schedule status");
        }
        started
    }
}

#[cfg(test)]
mod tests;
