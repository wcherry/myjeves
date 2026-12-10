//! Tools against a fake Home Assistant (axum) that records requests.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use super::*;

#[derive(Default)]
struct Fake {
    /// (method, path, body)
    calls: Mutex<Vec<(String, String, Value)>>,
}

type S = Arc<Fake>;

const TOKEN: &str = "test-token";

fn authorized(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

fn states() -> Value {
    json!([
        {"entity_id": "light.bedroom", "state": "off", "attributes": {"friendly_name": "Bedroom", "supported_color_modes": ["brightness"]}},
        {"entity_id": "light.patio", "state": "on", "attributes": {"friendly_name": "Patio Light"}},
        {"entity_id": "scene.den_relax", "state": "2026-12-01T00:00:00", "attributes": {"friendly_name": "Den Relax"}},
        {"entity_id": "cover.den_shades", "state": "open", "attributes": {"friendly_name": "Den shades", "device_class": "shade"}},
        {"entity_id": "lock.front_door", "state": "locked", "attributes": {"friendly_name": "Front door"}},
        {"entity_id": "automation.mine", "state": "on", "attributes": {"friendly_name": "My automation", "id": "1700000000000"}},
        {"entity_id": "sun.sun", "state": "below_horizon", "attributes": {"friendly_name": "Sun", "next_rising": "2026-12-08T15:05:00+00:00"}}
    ])
}

async fn fake_ha() -> (String, S) {
    let fake: S = Arc::default();
    let app = Router::new()
        .route(
            "/api/states",
            get(|h: HeaderMap| async move {
                if !authorized(&h) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                Ok(Json(states()))
            }),
        )
        .route(
            "/api/states/{id}",
            get(|h: HeaderMap, Path(id): Path<String>| async move {
                if !authorized(&h) {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                states()
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["entity_id"] == id)
                    .cloned()
                    .map(Json)
                    .ok_or(StatusCode::NOT_FOUND)
            }),
        )
        .route(
            "/api/template",
            post(|| async {
                json!({"light.bedroom": "Master Bedroom", "cover.den_shades": "Den", "scene.den_relax": "Den"}).to_string()
            }),
        )
        .route(
            "/api/services/{domain}/{service}",
            post(
                |State(f): State<S>, Path((d, s)): Path<(String, String)>, Json(body): Json<Value>| async move {
                    f.calls.lock().unwrap().push(("POST".into(), format!("/api/services/{d}/{s}"), body));
                    Json(json!([{"entity_id": "light.bedroom", "state": "on", "attributes": {}}]))
                },
            ),
        )
        .route(
            "/api/config/automation/config/{id}",
            get(|Path(id): Path<String>| async move {
                if id == "1700000000000" {
                    Ok(Json(json!({"id": id, "alias": "My automation", "actions": []})))
                } else {
                    Err(StatusCode::NOT_FOUND)
                }
            })
            .post(|State(f): State<S>, Path(id): Path<String>, Json(body): Json<Value>| async move {
                f.calls.lock().unwrap().push(("POST".into(), format!("/automation/{id}"), body));
                Json(json!({"result": "ok"}))
            })
            .delete(|State(f): State<S>, Path(id): Path<String>| async move {
                f.calls.lock().unwrap().push(("DELETE".into(), format!("/automation/{id}"), Value::Null));
                Json(json!({"result": "ok"}))
            }),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

async fn ha(token: &str) -> (Arc<Ha>, S) {
    let (url, fake) = fake_ha().await;
    let config = HomeAssistantConfig {
        confirm_entities: vec!["light.patio*".into()],
        ..Default::default()
    };
    (
        Arc::new(Ha::new(HaClient::new(&url, token).unwrap(), &config)),
        fake,
    )
}

fn ctx() -> ToolContext {
    ToolContext {
        job_id: "job".into(),
        ..Default::default()
    }
}

fn parse(out: &str) -> Value {
    serde_json::from_str(out).unwrap()
}

#[tokio::test]
async fn find_entities_searches_and_gives_an_overview() {
    let (ha, _) = ha(TOKEN).await;
    let tool = FindEntities(ha.clone());
    assert!(tool.reads_private_data());

    let out = parse(
        &tool
            .call(json!({"query": "bedroom"}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(out["total"], 1);
    assert_eq!(out["entities"][0]["entity_id"], "light.bedroom");
    assert_eq!(out["entities"][0]["area"], "Master Bedroom");

    let out = parse(&tool.call(json!({"area": "den"}), &ctx()).await.unwrap());
    assert_eq!(out["total"], 2);

    let out = parse(&tool.call(json!({}), &ctx()).await.unwrap());
    assert_eq!(out["areas"]["Den"], 2);
    assert_eq!(out["entity_counts"]["light"], 2);
    assert_eq!(out["scenes"][0]["entity_id"], "scene.den_relax");
    assert_eq!(out["automations"][0]["config_id"], "1700000000000");

    let out = parse(&tool.call(json!({"query": "garage"}), &ctx()).await.unwrap());
    assert_eq!(out["total"], 0);
    assert!(out["note"].as_str().unwrap().contains("Nothing matched"));
}

#[tokio::test]
async fn get_state_trims_attributes_and_reports_errors() {
    let (ha, _) = ha(TOKEN).await;
    ha.load().await.unwrap();
    let out = parse(
        &GetState(ha)
            .call(
                json!({"entity_ids": ["sun.sun", "light.gone", "not an id"]}),
                &ctx(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        out[0]["attributes"]["next_rising"],
        "2026-12-08T15:05:00+00:00"
    );
    assert!(out[1]["error"].as_str().unwrap().contains("404"));
    assert_eq!(out[2]["error"], "not an entity id");
}

#[tokio::test]
async fn call_service_sends_targets_and_data() {
    let (ha, fake) = ha(TOKEN).await;
    ha.load().await.unwrap();
    let tool = CallService(ha.clone());
    let input = json!({
        "domain": "light", "service": "turn_on",
        "entity_ids": ["light.bedroom"], "data": {"brightness_pct": 40}
    });
    assert_eq!(tool.classify(&input), ToolClass::ReversibleWrite);
    let out = parse(&tool.call(input, &ctx()).await.unwrap());
    assert_eq!(out["changed"][0]["state"], "on");
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls[0].1, "/api/services/light/turn_on");
    assert_eq!(
        calls[0].2,
        json!({"entity_id": ["light.bedroom"], "brightness_pct": 40})
    );
}

#[tokio::test]
async fn call_service_classification() {
    let (ha, _) = ha(TOKEN).await;
    let tool = CallService(ha.clone());
    let light = json!({"domain": "light", "service": "turn_on", "entity_ids": ["light.bedroom"]});
    assert_eq!(
        tool.classify(&light),
        ToolClass::Sensitive,
        "nothing known before the index loads"
    );
    ha.load().await.unwrap();
    assert_eq!(tool.classify(&light), ToolClass::ReversibleWrite);
    let cases = [
        (
            json!({"domain": "lock", "service": "unlock", "entity_ids": ["lock.front_door"]}),
            ToolClass::Sensitive,
        ),
        (
            json!({"domain": "homeassistant", "service": "turn_off", "entity_ids": ["lock.front_door"]}),
            ToolClass::Sensitive,
        ),
        (
            json!({"domain": "light", "service": "turn_off", "entity_ids": ["light.patio"]}),
            ToolClass::Sensitive,
        ),
        (
            json!({"domain": "cover", "service": "open_cover", "entity_ids": ["cover.den_shades"]}),
            ToolClass::ReversibleWrite,
        ),
        (
            json!({"domain": "light", "service": "turn_off", "data": {"area_id": "den"}}),
            ToolClass::Sensitive,
        ),
        (
            json!({"domain": "homeassistant", "service": "restart"}),
            ToolClass::Destructive,
        ),
        (
            json!({"domain": "../config", "service": "x"}),
            ToolClass::Sensitive,
        ),
    ];
    for (input, want) in cases {
        assert_eq!(tool.classify(&input), want, "{input}");
    }
}

#[tokio::test]
async fn call_service_rejects_bad_input() {
    let (ha, fake) = ha(TOKEN).await;
    let tool = CallService(ha);
    for input in [
        json!({"domain": "light/../../x", "service": "turn_on"}),
        json!({"domain": "light", "service": "turn_on", "entity_ids": ["bedroom"]}),
        json!({"domain": "light", "service": "turn_on", "data": {"entity_id": "light.bedroom"}}),
    ] {
        assert!(tool.call(input, &ctx()).await.is_err());
    }
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn save_automation_creates_jeeves_ids() {
    let (ha, fake) = ha(TOKEN).await;
    ha.load().await.unwrap();
    let tool = SaveAutomation(ha.clone());
    let input = json!({
        "alias": "Bedroom sunrise!",
        "triggers": [{"trigger": "sun", "event": "sunrise", "offset": "-00:30:00"}],
        "actions": [{"action": "light.turn_on", "target": {"entity_id": "light.bedroom"}, "data": {"transition": 1800}}]
    });
    assert_eq!(tool.classify(&input), ToolClass::ReversibleWrite);
    let out = parse(&tool.call(input, &ctx()).await.unwrap());
    let id = out["id"].as_str().unwrap();
    assert!(id.starts_with("jeeves_bedroom_sunrise_"), "{id}");
    assert_eq!(out["created"], true);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls[0].1, format!("/automation/{id}"));
    let body = &calls[0].2;
    assert_eq!(body["mode"], "single");
    assert_eq!(body["conditions"], json!([]));
    assert_eq!(body["description"], "Created by Jeeves.");
    assert_eq!(body["triggers"][0]["offset"], "-00:30:00");
}

#[test]
fn slugs() {
    assert_eq!(slug("Bedroom sunrise!"), "bedroom_sunrise");
    assert_eq!(slug("  Lady’s light @ 3am "), "lady_s_light_3am");
}

#[tokio::test]
async fn save_automation_does_not_repeat_the_prefix() {
    let (ha, _) = ha(TOKEN).await;
    let out = parse(
        &SaveAutomation(ha)
            .call(
                json!({"alias": "Jeeves test", "triggers": [{"trigger": "time", "at": "03:00"}],
                         "actions": [{"action": "light.turn_on"}]}),
                &ctx(),
            )
            .await
            .unwrap(),
    );
    assert!(
        out["id"].as_str().unwrap().starts_with("jeeves_test_"),
        "{}",
        out["id"]
    );
}

#[tokio::test]
async fn save_automation_classification() {
    let (ha, _) = ha(TOKEN).await;
    ha.load().await.unwrap();
    let tool = SaveAutomation(ha);
    let base = |id: Option<&str>, action: Value| {
        let mut v = json!({"alias": "x", "triggers": [{"trigger": "time", "at": "07:00"}], "actions": [action]});
        if let Some(id) = id {
            v["id"] = json!(id);
        }
        v
    };
    let light = json!({"action": "light.turn_on", "target": {"entity_id": "light.bedroom"}});
    let unlock = json!({"action": "lock.unlock", "target": {"entity_id": "lock.front_door"}});
    assert_eq!(
        tool.classify(&base(Some("jeeves_x_1"), light.clone())),
        ToolClass::ReversibleWrite
    );
    assert_eq!(tool.classify(&base(None, unlock)), ToolClass::Sensitive);
    assert_eq!(
        tool.classify(&base(Some("1700000000000"), light)),
        ToolClass::Destructive,
        "not ours"
    );
}

#[tokio::test]
async fn save_automation_validates() {
    let (ha, fake) = ha(TOKEN).await;
    let tool = SaveAutomation(ha);
    for input in [
        json!({"alias": "x", "triggers": [], "actions": [{"action": "light.turn_on"}]}),
        json!({"alias": "x", "triggers": [{"trigger": "sun"}], "actions": []}),
        json!({"id": "../../x", "alias": "x", "triggers": [{"trigger": "sun"}], "actions": [{"action": "light.turn_on"}]}),
    ] {
        assert!(tool.call(input, &ctx()).await.is_err());
    }
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn get_and_delete_automations() {
    let (ha, fake) = ha(TOKEN).await;
    let out = parse(
        &GetAutomation(ha.clone())
            .call(json!({"id": "1700000000000"}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(out["alias"], "My automation");

    let delete = DeleteAutomation(ha);
    assert_eq!(
        delete.classify(&json!({"id": "jeeves_x_1"})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        delete.classify(&json!({"id": "1700000000000"})),
        ToolClass::Destructive
    );
    delete
        .call(json!({"id": "jeeves_x_1"}), &ctx())
        .await
        .unwrap();
    assert_eq!(fake.calls.lock().unwrap()[0].1, "/automation/jeeves_x_1");
}

#[tokio::test]
async fn bad_token_is_explained() {
    let (ha, _) = ha("wrong").await;
    let err = ha.load().await.unwrap_err().to_string();
    assert!(err.contains("rejected the token"), "{err}");
}

#[tokio::test]
async fn index_is_cached_and_invalidated() {
    let (ha, _) = ha(TOKEN).await;
    assert!(ha.cached().is_none());
    let a = ha.index().await.unwrap();
    let b = ha.index().await.unwrap();
    assert!(Arc::ptr_eq(&a, &b), "cached");
    ha.invalidate();
    assert!(ha.cached().is_some(), "kept for classification");
    let c = ha.index().await.unwrap();
    assert!(!Arc::ptr_eq(&a, &c), "reloaded");
}

#[tokio::test]
async fn sun_times_come_from_sun_sun() {
    use jeeves_core::{SunEvent, SunTimes};
    let (ha, _) = ha(TOKEN).await;
    let rise = ha.next_event(SunEvent::Sunrise).await.unwrap();
    assert_eq!(rise.to_rfc3339(), "2026-12-08T15:05:00+00:00");
    let err = ha
        .next_event(SunEvent::Sunset)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("next_setting"), "{err}");
}

#[tokio::test]
async fn rules_are_made_for_real_entities_and_report_what_is_true_now() {
    use crate::rule_tools::{DeleteRule, ListRules, UpdateRule};
    let (ha, _) = ha(TOKEN).await;
    let store = Arc::new(jeeves_core::Store::open_in_memory().unwrap());
    let rules = Arc::new(jeeves_core::HomeRules::new(
        store,
        Arc::new(jeeves_core::Config::default()),
    ));
    let mut registry = jeeves_core::ToolRegistry::new();
    rule_tools::register(&mut registry, ha.clone(), rules.clone()).unwrap();
    let create = registry.get("ha_rule_create").unwrap();
    assert_eq!(create.class(), ToolClass::ReversibleWrite);

    let out = parse(
        &create
            .call(
                json!({
                    "title": "Shades left open",
                    "trigger": {"entity_id": ["cover.den_shades", "lock.front_door"], "state": "open", "for_minutes": 30},
                    "notify": "{name} has been open for half an hour."
                }),
                &ctx(),
            )
            .await
            .unwrap(),
    );
    assert_eq!(
        out["when"],
        "cover.den_shades or lock.front_door is open for 30 min"
    );
    assert_eq!(out["cooldown_minutes"], 15);
    assert_eq!(out["entities_now"][0]["now"], "open");
    assert_eq!(out["entities_now"][0]["matches_now"], true);
    assert_eq!(out["entities_now"][1]["matches_now"], false);
    let id = out["id"].as_str().unwrap().to_string();

    // Unknown entities, both actions, scheduled runs: refused.
    for (input, source) in [
        (
            json!({"title": "x", "trigger": {"entity_id": "cover.garage", "state": "open"}, "notify": "x"}),
            "",
        ),
        (
            json!({"title": "x", "trigger": {"entity_id": "cover.den_shades", "state": "open"}, "notify": "x", "task": "y"}),
            "",
        ),
        (
            json!({"title": "x", "trigger": {"entity_id": "cover.den_shades", "state": "open"}, "notify": "x"}),
            "schedule",
        ),
        (
            json!({"title": "x", "trigger": {"entity_id": "cover.den_shades", "state": "open"}, "notify": "x"}),
            "rule",
        ),
    ] {
        let ctx = ToolContext {
            source: source.into(),
            ..ctx()
        };
        assert!(
            create.call(input.clone(), &ctx).await.is_err(),
            "{input} {source}"
        );
    }

    let out = parse(
        &UpdateRule {
            ha: ha.clone(),
            rules: rules.clone(),
        }
        .call(
            json!({"id": id, "task": "Check whether anyone is home and close them if not.", "enabled": false}),
            &ctx(),
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        out["task"],
        "Check whether anyone is home and close them if not."
    );
    assert_eq!(out["enabled"], false);
    let list = parse(
        &ListRules(rules.clone())
            .call(json!({}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(list["rules"].as_array().unwrap().len(), 1);
    DeleteRule(rules.clone())
        .call(json!({"id": id}), &ctx())
        .await
        .unwrap();
    assert!(rules.list("").unwrap().is_empty());
}
