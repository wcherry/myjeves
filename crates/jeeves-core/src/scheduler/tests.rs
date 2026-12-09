use std::collections::VecDeque;

use async_trait::async_trait;
use jeeves_llm::{LlmBackend, LlmError, MessagesRequest, MessagesResponse, text_of};
use serde_json::{Value, json};

use super::*;
use crate::agent::Agent;
use crate::config::Config;
use crate::policy::DenyAll;
use crate::router::Router;
use crate::schedule::{NewSchedule, SchedulePatch};
use crate::store::{NewJob, Store};
use crate::tool::ToolRegistry;

/// Answers in order; `None` is an API error (overloaded).
#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<Option<String>>>,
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
        match next {
            Some(text) => Ok(serde_json::from_value(json!({
                "id": "a", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": text}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }))
            .unwrap()),
            None => Err(LlmError::Api {
                status: 529,
                kind: "overloaded_error".into(),
                message: "Overloaded".into(),
            }),
        }
    }
}

struct Harness {
    scheduler: Arc<Scheduler>,
    schedules: Arc<Schedules>,
    store: Arc<Store>,
    llm: Arc<ScriptedLlm>,
}

fn harness(responses: Vec<Option<&str>>) -> Harness {
    let config = Arc::new(Config::default());
    let llm = Arc::new(ScriptedLlm {
        responses: Mutex::new(
            responses
                .into_iter()
                .map(|r| r.map(str::to_string))
                .collect(),
        ),
        ..Default::default()
    });
    let store = Arc::new(Store::open_in_memory().unwrap());
    let agent = Arc::new(Agent::new(
        llm.clone(),
        Arc::new(ToolRegistry::new()),
        store.clone(),
        config.clone(),
        Arc::new(DenyAll),
    ));
    let router = Router::new(llm.clone(), store.clone(), config.clone());
    let dispatcher = Arc::new(Dispatcher::new(
        agent,
        router,
        store.clone(),
        config.clone(),
    ));
    let schedules = Arc::new(Schedules::new(store.clone(), config, None));
    let scheduler = Arc::new(Scheduler::new(
        schedules.clone(),
        dispatcher,
        Arc::new(DenyAll),
    ));
    Harness {
        scheduler,
        schedules,
        store,
        llm,
    }
}

async fn create(h: &Harness, spec: Spec, catch_up: bool) -> String {
    h.schedules
        .create(
            "",
            NewSchedule {
                title: "Morning digest".into(),
                prompt: "Summarise my print status".into(),
                kind: JobKind::Interactive,
                spec,
                catch_up,
                created_by_job: None,
            },
        )
        .await
        .unwrap()
        .row
        .id
}

/// Waits until the schedule's last run is no longer running.
async fn settled(h: &Harness, id: &str) -> crate::store::ScheduleRow {
    for _ in 0..200 {
        let row = h.store.schedule(id).unwrap().unwrap();
        if row.last_status.as_deref() != Some("running")
            && !h.scheduler.running.lock().unwrap().contains(id)
        {
            return row;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("run did not finish");
}

fn due_now(h: &Harness, id: &str, minutes_ago: i64) -> DateTime<Utc> {
    let now = Utc::now();
    h.store
        .set_schedule_next(
            id,
            Some(&(now - Duration::minutes(minutes_ago)).to_rfc3339()),
        )
        .unwrap();
    now
}

#[tokio::test]
async fn due_schedule_runs_and_advances() {
    let h = harness(vec![Some("Print is 90% done.")]);
    let id = create(&h, Spec::Every { minutes: 120 }, true).await;
    assert!(
        h.scheduler.tick(Utc::now()).await.unwrap().is_empty(),
        "not due yet"
    );

    let now = due_now(&h, &id, 1);
    let started = h.scheduler.tick(now).await.unwrap();
    assert_eq!(started.len(), 1);
    let row = settled(&h, &id).await;
    assert_eq!(row.last_status.as_deref(), Some("completed"));
    assert_eq!(row.last_job_id.as_deref(), Some(started[0].as_str()));
    assert!(row.next_run_at.unwrap() > now.to_rfc3339(), "advanced");

    let job = h.store.job(&started[0]).unwrap().unwrap();
    assert_eq!(job.source, "schedule");
    assert_eq!(job.schedule_id.as_deref(), Some(id.as_str()));
    assert_eq!(job.conversation, Some(format!("schedule:{id}")));
    assert_eq!(job.result.as_deref(), Some("Print is 90% done."));
    let prompt = text_of(&h.llm.requests.lock().unwrap()[0].messages[0].content);
    assert!(
        prompt.contains("Scheduled run of \"Morning digest\" (every 2 h)"),
        "{prompt}"
    );
    assert!(
        prompt.ends_with("Task: Summarise my print status"),
        "{prompt}"
    );
}

#[tokio::test]
async fn later_runs_see_earlier_ones() {
    let h = harness(vec![Some("Monday: 3 prints."), Some("Tuesday: 1 print.")]);
    let id = create(&h, Spec::Every { minutes: 120 }, true).await;
    h.scheduler.tick(due_now(&h, &id, 1)).await.unwrap();
    settled(&h, &id).await;
    h.scheduler.tick(due_now(&h, &id, 1)).await.unwrap();
    settled(&h, &id).await;
    let reqs = h.llm.requests.lock().unwrap();
    assert_eq!(reqs[1].messages.len(), 3, "previous run replayed");
    assert_eq!(text_of(&reqs[1].messages[1].content), "Monday: 3 prints.");
}

#[tokio::test]
async fn missed_runs_skip_or_catch_up_once() {
    let h = harness(vec![Some("caught up")]);
    let skip = create(&h, Spec::Every { minutes: 120 }, false).await;
    let catch = create(&h, Spec::Every { minutes: 120 }, true).await;
    // Both were due 3 hours ago (the service was down).
    due_now(&h, &skip, 180);
    let now = due_now(&h, &catch, 180);
    let started = h.scheduler.tick(now).await.unwrap();
    assert_eq!(started.len(), 1, "only the catch-up schedule runs, once");
    let skipped = h.store.schedule(&skip).unwrap().unwrap();
    assert_eq!(skipped.last_status.as_deref(), Some("missed"));
    assert!(skipped.next_run_at.unwrap() > now.to_rfc3339());
    assert_eq!(
        settled(&h, &catch).await.last_status.as_deref(),
        Some("completed")
    );
}

#[tokio::test]
async fn failed_runs_retry_with_backoff() {
    let h = harness(vec![None]);
    let id = create(
        &h,
        Spec::Cron {
            cron: "0 7 * * *".into(),
        },
        true,
    )
    .await;
    let regular = h.store.schedule(&id).unwrap().unwrap().next_run_at.unwrap();
    h.scheduler.tick(due_now(&h, &id, 1)).await.unwrap();
    let row = settled(&h, &id).await;
    assert_eq!(row.last_status.as_deref(), Some("failed"));
    assert_eq!(row.failures, 1);
    let retry = row.next_run_at.unwrap();
    assert!(
        retry < regular,
        "retry ({retry}) comes before the regular run ({regular})"
    );
    let minutes = (DateTime::parse_from_rfc3339(&retry)
        .unwrap()
        .with_timezone(&Utc)
        - Utc::now())
    .num_minutes();
    assert!(
        (1..=2).contains(&minutes),
        "first retry after ~2 min, got {minutes}"
    );
}

#[tokio::test]
async fn a_failed_one_shot_is_retried_then_finishes() {
    let h = harness(vec![None, Some("done")]);
    let at = (Utc::now() + Duration::hours(1)).fixed_offset();
    let id = create(&h, Spec::Once { at }, true).await;
    // Its time has come: the one-shot was due a minute ago.
    let mut row = h.store.schedule(&id).unwrap().unwrap();
    row.spec = Spec::Once {
        at: (Utc::now() - Duration::minutes(1)).fixed_offset(),
    }
    .to_json();
    h.store.update_schedule(&row).unwrap();
    h.scheduler.tick(due_now(&h, &id, 1)).await.unwrap();
    let row = settled(&h, &id).await;
    assert!(row.enabled, "revived for the retry");
    assert!(row.next_run_at.is_some());

    h.scheduler.tick(due_now(&h, &id, 0)).await.unwrap();
    let row = settled(&h, &id).await;
    assert_eq!(row.last_status.as_deref(), Some("completed"));
    assert_eq!(row.failures, 0);
    assert!(!row.enabled, "a one-shot is finished after it runs");
    assert!(row.next_run_at.is_none());
}

#[tokio::test]
async fn paused_schedules_do_not_run_but_can_run_now() {
    let h = harness(vec![Some("ran")]);
    let id = create(&h, Spec::Every { minutes: 120 }, true).await;
    h.schedules
        .update(
            "",
            &id,
            SchedulePatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        h.scheduler
            .tick(due_now(&h, &id, 1))
            .await
            .unwrap()
            .is_empty()
    );
    let job = h.scheduler.run_now("", &id).unwrap();
    let row = settled(&h, &id).await;
    assert_eq!(row.last_job_id.as_deref(), Some(job.as_str()));
    assert!(!row.enabled, "still paused");
}

#[tokio::test]
async fn overlapping_runs_are_skipped() {
    let h = harness(vec![]);
    let id = create(&h, Spec::Every { minutes: 120 }, true).await;
    h.scheduler.running.lock().unwrap().insert(id.clone());
    let now = due_now(&h, &id, 1);
    assert!(h.scheduler.tick(now).await.unwrap().is_empty());
    let row = h.store.schedule(&id).unwrap().unwrap();
    assert!(row.next_run_at.unwrap() > now.to_rfc3339());
}

#[tokio::test]
async fn interrupted_research_is_rerun_once() {
    let h = harness(vec![Some("Malta report")]);
    for (id, kind) in [("r1", "research"), ("i1", "interactive")] {
        h.store
            .create_job(&NewJob {
                id,
                kind,
                source: "web",
                role: "assistant",
                prompt: "Plan 10 days in Malta",
                conversation: Some("web"),
                ..Default::default()
            })
            .unwrap();
    }
    let interrupted = h.store.fail_interrupted_jobs().unwrap();
    assert_eq!(interrupted.len(), 2);
    let started = h.scheduler.resume_interrupted(&interrupted);
    assert_eq!(started.len(), 1, "only the research job");
    for _ in 0..200 {
        if h.store.job(&started[0]).unwrap().unwrap().status != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let job = h.store.job(&started[0]).unwrap().unwrap();
    assert_eq!(job.retry_of.as_deref(), Some("r1"));
    assert_eq!(job.kind, "research");
    assert_eq!(job.result.as_deref(), Some("Malta report"));
    assert!(
        h.scheduler.resume_interrupted(&interrupted).is_empty(),
        "never twice"
    );
}

#[tokio::test]
async fn invalid_spec_disables_the_schedule() {
    let h = harness(vec![]);
    let id = create(&h, Spec::Every { minutes: 120 }, true).await;
    let mut row = h.store.schedule(&id).unwrap().unwrap();
    row.spec = "{\"type\":\"nope\"}".into();
    h.store.update_schedule(&row).unwrap();
    let now = due_now(&h, &id, 1);
    assert!(h.scheduler.tick(now).await.unwrap().is_empty());
    assert!(!h.store.schedule(&id).unwrap().unwrap().enabled);
    let _ = Value::Null;
}

#[tokio::test]
async fn watchers_check_at_most_daily_and_see_what_they_reported() {
    let h = harness(vec![Some("Nothing new.")]);
    let watch = |spec: Spec| NewSchedule {
        title: "Gladwell".into(),
        prompt: "New books or talks near me by Malcolm Gladwell".into(),
        kind: JobKind::Watch,
        spec,
        catch_up: true,
        created_by_job: None,
    };
    for spec in [
        Spec::Every { minutes: 120 },
        Spec::Cron {
            cron: "0 */6 * * *".into(),
        },
        Spec::Once {
            at: (Utc::now() + Duration::hours(3)).fixed_offset(),
        },
    ] {
        assert!(h.schedules.create("", watch(spec)).await.is_err());
    }
    let id = h
        .schedules
        .create(
            "",
            watch(Spec::Cron {
                cron: "0 9 * * 1".into(),
            }),
        )
        .await
        .unwrap()
        .row
        .id;
    // Turning an hourly task into a watcher is refused too.
    let hourly = create(&h, Spec::Every { minutes: 60 }, true).await;
    let patch = SchedulePatch {
        kind: Some(JobKind::Watch),
        ..Default::default()
    };
    assert!(h.schedules.update("", &hourly, patch).await.is_err());

    h.store
        .record_watch_items(
            &id,
            "earlier",
            &[(
                "k".into(),
                "Revenge of the Tipping Point".into(),
                Some("https://x/b".into()),
            )],
        )
        .unwrap();
    let job_id = h.scheduler.run_now("", &id).unwrap();
    settled(&h, &id).await;
    let job = h.store.job(&job_id).unwrap().unwrap();
    assert_eq!(
        (job.kind.as_str(), job.role.as_str()),
        ("watch", "research")
    );
    let request = h.llm.requests.lock().unwrap().last().unwrap().clone();
    let first = request.messages[0].content[0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(first.contains("Watcher \"Gladwell\""), "{first}");
    assert!(first.contains("- Revenge of the Tipping Point (https://x/b)"));
    assert_eq!(request.messages.len(), 1, "no earlier runs replayed");
}
