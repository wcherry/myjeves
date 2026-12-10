//! The listener against a fake Home Assistant WebSocket API.

use std::sync::Mutex;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use jeeves_core::{Config, HomeAssistantConfig, NewRule, RuleAction, Store};
use tokio::sync::broadcast;

use super::*;
use crate::HaClient;

const TOKEN: &str = "ws-token";

struct Fake {
    states: Mutex<Vec<Value>>,
    events: broadcast::Sender<Value>,
    /// Clients that finished the handshake.
    subscribed: tokio::sync::Notify,
}

fn state(entity: &str, state: &str) -> Value {
    json!({"entity_id": entity, "state": state, "last_changed": "2026-12-09T10:00:00+00:00",
           "attributes": {"friendly_name": entity.split('.').nth(1).unwrap().replace('_', " ")}})
}

async fn socket(ws: WebSocketUpgrade, State(fake): State<Arc<Fake>>) -> Response {
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let send = |v: Value| WsMessage::Text(v.to_string().into());
        let next = async |socket: &mut WebSocket| -> Value {
            loop {
                if let Some(Ok(WsMessage::Text(t))) = socket.recv().await {
                    return serde_json::from_str(&t).unwrap();
                }
            }
        };
        socket
            .send(send(json!({"type": "auth_required"})))
            .await
            .unwrap();
        let auth = next(&mut socket).await;
        if auth["access_token"] != TOKEN {
            let _ = socket
                .send(send(json!({"type": "auth_invalid", "message": "bad"})))
                .await;
            return;
        }
        socket.send(send(json!({"type": "auth_ok"}))).await.unwrap();
        let sub = next(&mut socket).await;
        assert_eq!(sub["type"], "subscribe_events");
        assert_eq!(sub["event_type"], "state_changed");
        let mut events = fake.events.subscribe();
        socket
            .send(send(
                json!({"id": sub["id"], "type": "result", "success": true}),
            ))
            .await
            .unwrap();
        fake.subscribed.notify_one();
        loop {
            tokio::select! {
                e = events.recv() => {
                    let Ok(new_state) = e else { return };
                    let msg = json!({"id": sub["id"], "type": "event", "event": {
                        "event_type": "state_changed",
                        "data": {"entity_id": new_state["entity_id"], "new_state": new_state}
                    }});
                    if socket.send(send(msg)).await.is_err() { return; }
                }
                m = socket.recv() => match m {
                    Some(Ok(WsMessage::Text(t))) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["type"] == "ping" {
                            let _ = socket.send(send(json!({"id": v["id"], "type": "pong"}))).await;
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return,
                }
            }
        }
    })
}

async fn fake_ha() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake {
        states: Mutex::new(vec![
            state("cover.garage_door", "closed"),
            state("light.porch", "on"),
        ]),
        events: broadcast::channel(16).0,
        subscribed: tokio::sync::Notify::new(),
    });
    let app = Router::new()
        .route(
            "/api/states",
            get(|State(f): State<Arc<Fake>>| async move {
                axum::Json(Value::Array(f.states.lock().unwrap().clone()))
            }),
        )
        .route("/api/websocket", get(socket))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

fn notify_rule(title: &str, trigger: Value) -> NewRule {
    NewRule {
        title: title.into(),
        trigger: jeeves_core::Trigger::from_value(&trigger).unwrap(),
        action: RuleAction::Notify("{name} is {state}".into()),
        cooldown_minutes: Some(1),
        created_by_job: None,
    }
}

async fn fired_count(fired: &Mutex<Vec<Firing>>, n: usize) {
    for _ in 0..300 {
        if fired.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected {n} firings, got {:?}", fired.lock().unwrap());
}

#[tokio::test]
async fn state_changes_fire_rules_and_new_rules_are_picked_up() {
    let (url, fake) = fake_ha().await;
    let ha = Arc::new(Ha::new(
        HaClient::new(&url, TOKEN).unwrap(),
        &HomeAssistantConfig::default(),
    ));
    let store = Arc::new(Store::open_in_memory().unwrap());
    let user = store
        .create_user(&jeeves_core::NewUser {
            username: "ann",
            display_name: "Ann",
            role: "user",
            status: "active",
            ha_allowed: true,
            ..Default::default()
        })
        .unwrap();
    let rules = Arc::new(HomeRules::new(store, Arc::new(Config::default())));
    rules
        .create(
            &user,
            notify_rule(
                "Garage",
                json!({"entity_id": "cover.garage_door", "state": "open"}),
            ),
        )
        .unwrap();
    // Already true when Jeeves starts: not news.
    rules
        .create(
            &user,
            notify_rule("Porch", json!({"entity_id": "light.porch", "state": "on"})),
        )
        .unwrap();

    let fired: Arc<Mutex<Vec<Firing>>> = Arc::default();
    let sink = fired.clone();
    tokio::spawn(listen(
        ha,
        rules.clone(),
        Arc::new(move |f| sink.lock().unwrap().extend(f)),
    ));
    tokio::time::timeout(Duration::from_secs(5), fake.subscribed.notified())
        .await
        .expect("the listener subscribes");

    for s in ["open", "open", "closed", "open"] {
        fake.events.send(state("cover.garage_door", s)).unwrap();
    }
    fired_count(&fired, 2).await;
    {
        let fired = fired.lock().unwrap();
        assert!(
            fired
                .iter()
                .all(|f| f.rule.title == "Garage" && f.value == "open")
        );
        assert_eq!(fired[0].name, "garage door");
    }

    // A rule made while listening starts watching right away.
    rules
        .create(
            &user,
            notify_rule(
                "Porch off",
                json!({"entity_id": "light.porch", "state": "off"}),
            ),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake.events.send(state("light.porch", "off")).unwrap();
    fired_count(&fired, 3).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let titles: Vec<String> = fired
        .lock()
        .unwrap()
        .iter()
        .map(|f| f.rule.title.clone())
        .collect();
    assert_eq!(titles, ["Garage", "Garage", "Porch off"]);
}

#[tokio::test]
async fn a_bad_token_is_reported() {
    let (url, _fake) = fake_ha().await;
    let mut ws = connect(&HaClient::new(&url, "nope").unwrap().websocket_url())
        .await
        .unwrap();
    let err = handshake(&mut ws, "nope").await.unwrap_err();
    assert!(format!("{err:#}").contains("rejected the token"), "{err:#}");
}

#[test]
fn websocket_urls() {
    let url = |base: &str| HaClient::new(base, "t").unwrap().websocket_url();
    assert_eq!(
        url("http://10.0.0.184:8123/"),
        "ws://10.0.0.184:8123/api/websocket"
    );
    assert_eq!(
        url("https://ha.example.com"),
        "wss://ha.example.com/api/websocket"
    );
}
