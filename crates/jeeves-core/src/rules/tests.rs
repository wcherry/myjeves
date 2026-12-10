use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use jeeves_llm::{LlmBackend, LlmError, MessagesRequest, MessagesResponse};
use serde_json::json;

use super::*;
use crate::agent::Agent;
use crate::policy::DenyAll;
use crate::router::Router;
use crate::store::NewUser;
use crate::tool::ToolRegistry;

fn at(minutes: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + Duration::minutes(minutes)
}

/// A UTC instant at a local wall-clock time (windows use local time).
fn local(h: u32, m: u32) -> DateTime<Utc> {
    Local
        .with_ymd_and_hms(2026, 12, 9, h, m, 0)
        .earliest()
        .unwrap()
        .with_timezone(&Utc)
}

fn snap(entity: &str, state: &str, changed: DateTime<Utc>) -> EntitySnapshot {
    EntitySnapshot {
        entity_id: entity.into(),
        state: state.into(),
        attributes: json!({"friendly_name": "Garage door"})
            .as_object()
            .unwrap()
            .clone(),
        last_changed: Some(changed),
    }
}

fn rule(id: &str, trigger: Value) -> RuleRow {
    RuleRow {
        id: id.into(),
        user_id: "u".into(),
        title: "Garage".into(),
        trigger: Trigger::from_value(&trigger).unwrap().to_json(),
        action: "notify".into(),
        body: "{name} is {state}".into(),
        cooldown_minutes: 0,
        enabled: true,
        ..Default::default()
    }
}

fn engine(rules: Vec<RuleRow>) -> Engine {
    let mut e = Engine::default();
    e.set_rules(rules, at(0));
    e
}

#[test]
fn fires_when_the_condition_becomes_true_and_rearms_when_it_ends() {
    let mut e = engine(vec![rule(
        "r",
        json!({"entity_id": "cover.garage", "state": "open"}),
    )]);
    assert!(
        e.observe(snap("cover.garage", "closed", at(0)), at(0), false)
            .is_empty()
    );
    let fired = e.observe(snap("cover.garage", "open", at(1)), at(1), false);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].name, "Garage door");
    assert_eq!(fired[0].value, "open");
    assert_eq!(
        render("{name} is {state}", &fired[0]),
        "Garage door is open"
    );
    // Still open (an attribute update): not news.
    assert!(
        e.observe(snap("cover.garage", "open", at(1)), at(2), false)
            .is_empty()
    );
    assert!(e.tick(at(3)).is_empty());
    e.observe(snap("cover.garage", "closed", at(4)), at(4), false);
    assert_eq!(
        e.observe(snap("cover.garage", "open", at(5)), at(5), false)
            .len(),
        1
    );
}

#[test]
fn the_first_load_and_new_rules_do_not_fire_for_what_is_already_true() {
    let mut e = engine(vec![rule(
        "r",
        json!({"entity_id": "cover.garage", "state": "open"}),
    )]);
    assert!(
        e.observe(snap("cover.garage", "open", at(-60)), at(0), true)
            .is_empty()
    );
    assert!(e.tick(at(1)).is_empty());
    // A second rule made while the door is open doesn't fire either.
    e.set_rules(
        vec![
            rule("r", json!({"entity_id": "cover.garage", "state": "open"})),
            rule(
                "r2",
                json!({"entity_id": "cover.garage", "state": "open", "for_minutes": 10}),
            ),
        ],
        at(2),
    );
    assert!(e.tick(at(3)).is_empty());
    e.observe(snap("cover.garage", "closed", at(4)), at(4), false);
    let fired = e.observe(snap("cover.garage", "open", at(5)), at(5), false);
    assert_eq!(fired.len(), 1, "only the rule without a delay");
    assert_eq!(fired[0].rule.id, "r");
}

#[test]
fn for_minutes_waits_and_a_short_blip_does_not_count() {
    let mut e = engine(vec![rule(
        "r",
        json!({"entity_id": "cover.garage", "state": "open", "for_minutes": 10}),
    )]);
    e.observe(snap("cover.garage", "closed", at(0)), at(0), true);
    assert!(
        e.observe(snap("cover.garage", "open", at(1)), at(1), false)
            .is_empty()
    );
    e.observe(snap("cover.garage", "closed", at(5)), at(5), false);
    assert!(e.tick(at(12)).is_empty(), "closed after 4 minutes");

    e.observe(snap("cover.garage", "open", at(20)), at(20), false);
    assert!(e.tick(at(29)).is_empty());
    assert_eq!(e.tick(at(30)).len(), 1);
    assert!(e.tick(at(40)).is_empty(), "fires once per opening");
}

#[test]
fn a_time_window_fires_when_it_opens_if_the_condition_already_holds() {
    let mut e = Engine::default();
    e.set_rules(
        vec![rule(
            "r",
            json!({"entity_id": "cover.garage", "state": "open", "for_minutes": 10,
                   "between": {"from": "22:00", "to": "06:00"}}),
        )],
        local(20, 0),
    );
    e.observe(
        snap("cover.garage", "closed", local(20, 0)),
        local(20, 0),
        true,
    );
    e.observe(
        snap("cover.garage", "open", local(21, 0)),
        local(21, 0),
        false,
    );
    assert!(e.tick(local(21, 30)).is_empty(), "outside the window");
    let fired = e.tick(local(22, 0));
    assert_eq!(fired.len(), 1, "left open into the night");
    assert!(e.tick(local(23, 0)).is_empty());
}

#[test]
fn numbers_attributes_and_unavailable_states() {
    let mut e = engine(vec![
        rule(
            "battery",
            json!({"entity_id": ["sensor.phone_battery", "sensor.lock_battery"], "below": 20}),
        ),
        rule(
            "progress",
            json!({"entity_id": "sensor.x2d", "attribute": "progress", "state": 100}),
        ),
        rule(
            "offline",
            json!({"entity_id": "sensor.x2d", "state": "unavailable"}),
        ),
        rule(
            "not_idle",
            json!({"entity_id": "sensor.x2d", "not_state": "idle"}),
        ),
    ]);
    for id in ["sensor.phone_battery", "sensor.lock_battery"] {
        e.observe(snap(id, "50", at(0)), at(0), true);
    }
    assert!(
        e.observe(snap("sensor.phone_battery", "unknown", at(1)), at(1), false)
            .is_empty()
    );
    let fired = e.observe(snap("sensor.lock_battery", "15", at(2)), at(2), false);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].entity_id, "sensor.lock_battery");
    assert!(
        e.observe(snap("sensor.lock_battery", "12", at(3)), at(3), false)
            .is_empty(),
        "still below"
    );

    e.observe(snap("sensor.x2d", "idle", at(0)), at(4), true);
    let mut printing = snap("sensor.x2d", "printing", at(5));
    printing.attributes.insert("progress".into(), json!(40));
    let fired = e.observe(printing.clone(), at(5), false);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].rule.id, "not_idle");
    printing.attributes.insert("progress".into(), json!(100));
    let fired = e.observe(printing, at(6), false);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].rule.id, "progress");
    // Unavailable only matches when asked for, so `not_idle` re-arms.
    let fired = e.observe(snap("sensor.x2d", "unavailable", at(7)), at(7), false);
    assert_eq!(
        fired.iter().map(|f| f.rule.id.as_str()).collect::<Vec<_>>(),
        ["offline"]
    );
}

#[test]
fn triggers_are_checked() {
    let ok = |v: Value| Trigger::from_value(&v);
    assert!(ok(json!({"entity_id": "cover.garage", "state": "open"})).is_ok());
    let t = ok(json!({"entity_id": ["a.b", "c.d"], "state": [true, 3]})).unwrap();
    assert_eq!(t.states, ["true", "3"]);
    for bad in [
        json!({"entity_id": "cover.garage"}),
        json!({"entity_id": "Garage", "state": "open"}),
        json!({"entity_id": "a.b", "state": "on", "above": 3}),
        json!({"entity_id": "a.b", "above": 30, "below": 10}),
        json!({"entity_id": "a.b", "state": "on", "for_minutes": 2000}),
        json!({"entity_id": "a.b", "state": "on", "between": {"from": "22:00", "to": "22:00"}}),
        json!({"entity_id": "a.b", "state": "on", "between": {"from": "late", "to": "06:00"}}),
        json!({"entity_id": "a.b", "state": "on", "when": "now"}),
    ] {
        assert!(ok(bad.clone()).is_err(), "{bad}");
    }
    assert_eq!(
        ok(
            json!({"entity_id": "cover.garage", "state": "open", "for_minutes": 10,
                  "between": {"from": "22:00", "to": "06:00"}})
        )
        .unwrap()
        .describe(),
        "cover.garage is open for 10 min, between 22:00 and 06:00"
    );
}

// ------------------------------------------------------------ runner

#[derive(Default)]
struct ScriptedLlm {
    responses: Mutex<VecDeque<String>>,
    requests: Mutex<Vec<MessagesRequest>>,
}

#[async_trait]
impl LlmBackend for ScriptedLlm {
    async fn create(&self, request: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
        self.requests.lock().unwrap().push(request.clone());
        let text = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("no response left");
        Ok(serde_json::from_value(json!({
            "id": "a", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }))
        .unwrap())
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Notice>>);

impl Notifier for Recorder {
    fn notify(&self, notice: Notice) {
        self.0.lock().unwrap().push(notice);
    }
}

struct Harness {
    runner: RuleRunner,
    rules: Arc<HomeRules>,
    store: Arc<Store>,
    llm: Arc<ScriptedLlm>,
    notices: Arc<Recorder>,
    user: String,
}

fn harness(config: Config) -> Harness {
    let config = Arc::new(config);
    let store = Arc::new(Store::open_in_memory().unwrap());
    let user = store
        .create_user(&NewUser {
            username: "ann",
            display_name: "Ann",
            password_hash: None,
            role: "user",
            status: "active",
            ha_allowed: true,
            note: None,
        })
        .unwrap();
    let llm = Arc::new(ScriptedLlm::default());
    let notices = Arc::new(Recorder::default());
    let agent = Arc::new(
        Agent::new(
            llm.clone(),
            Arc::new(ToolRegistry::new()),
            store.clone(),
            config.clone(),
            Arc::new(DenyAll),
        )
        .with_notifier(notices.clone()),
    );
    let router = Router::new(llm.clone(), store.clone(), config.clone());
    let dispatcher = Arc::new(Dispatcher::new(
        agent,
        router,
        store.clone(),
        config.clone(),
    ));
    let rules = Arc::new(HomeRules::new(store.clone(), config));
    Harness {
        runner: RuleRunner::new(
            rules.clone(),
            dispatcher,
            Arc::new(DenyAll),
            Some(notices.clone()),
        ),
        rules,
        store,
        llm,
        notices,
        user,
    }
}

fn new_rule(action: RuleAction, cooldown: Option<u32>) -> NewRule {
    NewRule {
        title: "Garage left open".into(),
        trigger: Trigger::from_value(&json!({"entity_id": "cover.garage", "state": "open"}))
            .unwrap(),
        action,
        cooldown_minutes: cooldown,
        created_by_job: None,
    }
}

fn firing(row: &RuleRow, minutes: i64) -> Firing {
    Firing {
        rule: row.clone(),
        entity_id: "cover.garage".into(),
        name: "Garage door".into(),
        value: "open".into(),
        at: at(minutes),
    }
}

#[tokio::test]
async fn notify_rules_send_a_notification_and_respect_the_cooldown() {
    let h = harness(Config::default());
    let view = h
        .rules
        .create(
            &h.user,
            new_rule(RuleAction::Notify("{name} is {state}".into()), None),
        )
        .unwrap();
    assert_eq!(view.row.cooldown_minutes, 15, "the default");
    assert_eq!(
        h.runner.fire(&firing(&view.row, 0)).unwrap(),
        Fired::Notified
    );
    assert_eq!(
        h.notices.0.lock().unwrap().as_slice(),
        [Notice::RuleFired {
            rule_id: view.row.id.clone(),
            user_id: h.user.clone(),
            title: "Garage left open".into(),
            message: "Garage door is open".into(),
        }]
    );
    assert_eq!(
        h.runner.fire(&firing(&view.row, 10)).unwrap(),
        Fired::Skipped("cooldown")
    );
    assert_eq!(
        h.runner.fire(&firing(&view.row, 16)).unwrap(),
        Fired::Notified
    );
    let row = h.store.rule(&view.row.id).unwrap().unwrap();
    assert_eq!(row.fire_count, 2);
    assert_eq!(row.last_message.as_deref(), Some("Garage door is open"));

    // Paused, or the account lost Home Assistant: nothing happens.
    h.rules
        .update(
            &h.user,
            &view.row.id,
            RulePatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(h.store.live_rules().unwrap().is_empty());
    assert_eq!(
        h.runner.fire(&firing(&view.row, 60)).unwrap(),
        Fired::Skipped("paused")
    );
    h.rules
        .update(
            &h.user,
            &view.row.id,
            RulePatch {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    h.store.set_ha_allowed(&h.user, false).unwrap();
    assert!(h.store.live_rules().unwrap().is_empty());
    assert!(matches!(
        h.runner.fire(&firing(&view.row, 120)).unwrap(),
        Fired::Skipped(_)
    ));
    assert_eq!(h.notices.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn agent_rules_start_a_job_up_to_a_daily_limit() {
    let mut config = Config::default();
    config.rules.max_agent_runs_per_day = 1;
    let h = harness(config);
    assert!(
        h.rules
            .create(
                &h.user,
                new_rule(RuleAction::Agent("Close it".into()), Some(1))
            )
            .is_err(),
        "assistant rules need a longer cooldown"
    );
    let view = h
        .rules
        .create(
            &h.user,
            new_rule(
                RuleAction::Agent("Check the camera and tell me if a car is inside.".into()),
                Some(5),
            ),
        )
        .unwrap();
    h.llm
        .responses
        .lock()
        .unwrap()
        .push_back("The garage is empty.".into());
    let now = Utc::now();
    let mut f = firing(&view.row, 0);
    f.at = now;
    let Fired::Started(job_id) = h.runner.fire(&f).unwrap() else {
        panic!("expected a job");
    };
    for _ in 0..200 {
        if h.store.job(&job_id).unwrap().unwrap().status != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let job = h.store.job(&job_id).unwrap().unwrap();
    assert_eq!(job.status, "completed");
    assert_eq!(job.source, RULE_SOURCE);
    assert_eq!(
        job.conversation.as_deref(),
        Some(&*format!("rule:{}", view.row.id))
    );
    assert!(job.prompt.contains("Garage door (cover.garage) is open"));
    assert!(job.prompt.contains("Task: Check the camera"));
    // The finished run reaches the phone even though it was quick.
    assert!(h.notices.0.lock().unwrap().iter().any(|n| matches!(
        n,
        Notice::JobFinished {
            scheduled: true,
            ..
        }
    )));

    f.at = now + Duration::minutes(10);
    assert_eq!(
        h.runner.fire(&f).unwrap(),
        Fired::Skipped("daily limit of assistant runs reached")
    );
}

#[test]
fn rules_belong_to_their_user_and_are_limited() {
    let mut config = Config::default();
    config.rules.max_rules = 1;
    let h = harness(config);
    assert!(
        h.rules
            .create(
                &h.user,
                new_rule(RuleAction::Notify("Open!".into()), Some(0))
            )
            .is_err(),
        "no cooldown at all lets a flapping device spam"
    );
    let view = h
        .rules
        .create(
            &h.user,
            new_rule(RuleAction::Notify("Open!".into()), Some(1)),
        )
        .unwrap();
    assert!(
        h.rules
            .create(&h.user, new_rule(RuleAction::Notify("Again".into()), None))
            .is_err()
    );
    assert!(h.rules.get("someone-else", &view.row.id).unwrap().is_none());
    assert!(!h.rules.delete("someone-else", &view.row.id).unwrap());
    assert!(h.rules.delete(&h.user, &view.row.id).unwrap());
    assert!(h.rules.list(&h.user).unwrap().is_empty());
}
