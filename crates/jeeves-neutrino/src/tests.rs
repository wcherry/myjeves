//! Tools against a fake Neutrino (axum) that records writes.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::Timelike;
use serde_json::{Value, json};

use super::*;

const TOKEN: &str = "ntp_test";

#[derive(Default)]
struct Fake {
    /// (method, path, body)
    writes: Mutex<Vec<(String, String, Value)>>,
    next_id: Mutex<u32>,
    /// Refuse reminders with PAT_SCOPE (token without calendar:write).
    no_reminders: bool,
}

type S = Arc<Fake>;

impl Fake {
    fn id(&self, prefix: &str) -> String {
        let mut n = self.next_id.lock().unwrap();
        *n += 1;
        format!("{prefix}{n}")
    }
    fn record(&self, method: &str, path: String, body: Value) {
        self.writes
            .lock()
            .unwrap()
            .push((method.into(), path, body));
    }
}

fn authorized(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"code": "UNAUTHORIZED", "message": "bad token"})),
    )
        .into_response()
}

async fn fake() -> (String, S) {
    fake_with(Fake::default()).await
}

async fn fake_with(fake: Fake) -> (String, S) {
    let fake: S = Arc::new(fake);
    let app = Router::new()
        .route(
            "/api/v1/calendar/calendars",
            get(|h: HeaderMap| async move {
                if !authorized(&h) {
                    return unauthorized();
                }
                Json(json!({"calendars": [
                    {"id": "c1", "name": "Personal", "isDefault": true, "readOnly": false},
                    {"id": "c2", "name": "Holidays", "isDefault": false, "readOnly": true}
                ]}))
                .into_response()
            }),
        )
        .route(
            "/api/v1/calendar/events",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                assert!(q.contains_key("from") && q.contains_key("to"));
                Json(json!({"events": [
                    {"id": "e-dentist", "title": "Dentist", "startTime": "2026-12-08T17:00:00Z", "endTime": "2026-12-08T18:00:00Z",
                     "allDay": false, "calendarId": "c1", "attendees": [], "cancelled": false, "description": "Bring X-rays"},
                    {"id": "e-xmas", "title": "Christmas", "startTime": "2026-12-25T00:00:00Z", "endTime": "2026-12-26T00:00:00Z",
                     "allDay": true, "calendarId": "c2", "attendees": [], "cancelled": false},
                    {"id": "e-gone", "title": "Cancelled", "startTime": "2026-12-09T17:00:00Z", "endTime": "2026-12-09T18:00:00Z",
                     "allDay": false, "calendarId": "c1", "attendees": [], "cancelled": true}
                ]}))
            })
            .post(|State(f): State<S>, Json(body): Json<Value>| async move {
                let id = f.id("e");
                f.record("POST", "/events".into(), body.clone());
                let mut ev = body;
                ev["id"] = json!(id);
                (StatusCode::CREATED, Json(ev))
            }),
        )
        .route(
            "/api/v1/calendar/events/{id}",
            axum::routing::put(|State(f): State<S>, Path(id): Path<String>, Json(body): Json<Value>| async move {
                f.record("PUT", format!("/events/{id}"), body.clone());
                let mut ev = body;
                ev["id"] = json!(id);
                Json(ev)
            })
            .delete(|State(f): State<S>, Path(id): Path<String>| async move {
                f.record("DELETE", format!("/events/{id}"), Value::Null);
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/api/v1/calendar/tasks/lists",
            get(|| async {
                Json(json!({"taskLists": [{"id": "l1", "name": "Hold'em plan"}, {"id": "l2", "name": "Groceries"}]}))
            }),
        )
        .route(
            "/api/v1/calendar/tasks",
            get(|| async {
                Json(json!([
                    {"id": "t-milk", "title": "Milk", "done": false, "listId": "l2", "dueDate": "2026-12-08T00:00:00Z", "dueHasTime": false, "tags": []},
                    {"id": "t-old", "title": "Old", "done": true, "listId": "l2", "tags": []},
                    {"id": "t-inbox", "title": "Inbox thing", "done": false, "listId": null, "tags": []}
                ]))
            })
            .post(|State(f): State<S>, Json(body): Json<Value>| async move {
                let id = f.id("t");
                f.record("POST", "/tasks".into(), body.clone());
                let mut t = body;
                t["id"] = json!(id);
                (StatusCode::CREATED, Json(t))
            }),
        )
        .route(
            "/api/v1/calendar/tasks/{id}",
            patch(|State(f): State<S>, Path(id): Path<String>, Json(body): Json<Value>| async move {
                f.record("PATCH", format!("/tasks/{id}"), body.clone());
                let mut t = body;
                t["id"] = json!(id);
                Json(t)
            })
            .delete(|State(f): State<S>, Path(id): Path<String>| async move {
                f.record("DELETE", format!("/tasks/{id}"), Value::Null);
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/api/v1/calendar/reminders",
            get(|| async {
                Json(json!({"reminders": [
                    {"id": "r-late", "title": "Bins out", "dueTime": "2026-12-09T03:00:00Z", "completed": false, "recurrenceRule": "FREQ=WEEKLY;BYDAY=TU"},
                    {"id": "r-early", "title": "Call mum", "dueTime": "2026-12-08T01:00:00Z", "completed": false},
                    {"id": "r-done", "title": "Done", "dueTime": "2026-12-01T01:00:00Z", "completed": true}
                ]}))
            })
            .post(|State(f): State<S>, Json(body): Json<Value>| async move {
                if f.no_reminders {
                    return (StatusCode::FORBIDDEN, Json(json!({"code": "PAT_SCOPE", "message": "calendar:write"}))).into_response();
                }
                let id = f.id("r");
                f.record("POST", "/reminders".into(), body.clone());
                let mut r = body;
                r["id"] = json!(id);
                r["completed"] = json!(false);
                (StatusCode::CREATED, Json(r)).into_response()
            }),
        )
        .route(
            "/api/v1/calendar/reminders/{id}",
            delete(|State(f): State<S>, Path(id): Path<String>| async move {
                f.record("DELETE", format!("/reminders/{id}"), Value::Null);
                StatusCode::NO_CONTENT
            }),
        )
        .route("/never", post(|| async { "" }))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

fn neutrino(url: &str, token: &str) -> Arc<Neutrino> {
    Arc::new(Neutrino::new(
        NeutrinoClient::new(url, token).unwrap(),
        Arc::new(Store::open_in_memory().unwrap()),
        &NeutrinoConfig::default(),
        "u",
    ))
}

fn ctx() -> ToolContext {
    ToolContext {
        job_id: "job1".into(),
        ..Default::default()
    }
}

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

fn writes(f: &S) -> Vec<(String, String, Value)> {
    f.writes.lock().unwrap().clone()
}

#[test]
fn client_checks_url_and_token() {
    assert!(NeutrinoClient::new("neutrino.lan", TOKEN).is_err());
    assert!(NeutrinoClient::new("https://neutrino.lan", "app-password").is_err());
    assert!(NeutrinoClient::new("https://neutrino.lan/api/v1/", TOKEN).is_ok());
}

#[tokio::test]
async fn events_are_listed_in_local_time() {
    let (url, _) = fake().await;
    let n = neutrino(&url, TOKEN);
    let out = parse(
        &CalendarEvents(n.clone())
            .call(json!({"from": "2026-12-08", "to": "2026-12-31"}), &ctx())
            .await
            .unwrap(),
    );
    let events = out["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "cancelled ones are hidden");
    assert_eq!(events[0]["title"], "Dentist");
    assert_eq!(events[0]["calendar"], "Personal");
    assert_eq!(events[0]["created_by_jeeves"], false);
    assert_eq!(
        events[1]["start"], "2026-12-25",
        "all-day events show dates"
    );
    assert_eq!(events[1]["calendar"], "Holidays");

    let out = parse(
        &CalendarEvents(n.clone())
            .call(json!({"query": "x-ray"}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(out["events"].as_array().unwrap().len(), 1);
    assert!(
        CalendarEvents(n.clone())
            .call(json!({"from": "2026-01-01", "to": "2026-12-31"}), &ctx())
            .await
            .is_err(),
        "range cap"
    );
    assert!(CalendarEvents(n).reads_private_data());
}

#[tokio::test]
async fn events_are_created_in_the_default_calendar_and_remembered() {
    let (url, fake) = fake().await;
    let n = neutrino(&url, TOKEN);
    let save = SaveEvent(n.clone());
    let input = json!({"title": "Haircut", "start": "2026-12-10T09:30"});
    assert_eq!(save.classify(&input), ToolClass::ReversibleWrite);
    let out = parse(&save.call(input, &ctx()).await.unwrap());
    let id = out["id"].as_str().unwrap().to_string();
    let body = &writes(&fake)[0].2;
    assert_eq!(body["calendarId"], "c1");
    assert_eq!(body["allDay"], false);
    let start = DateTime::parse_from_rfc3339(body["startTime"].as_str().unwrap()).unwrap();
    let end = DateTime::parse_from_rfc3339(body["endTime"].as_str().unwrap()).unwrap();
    assert_eq!(
        start.with_timezone(&Local).hour(),
        9,
        "local 09:30 sent as UTC"
    );
    assert_eq!(end - start, Duration::hours(1), "default length");
    assert!(body["startTime"].as_str().unwrap().ends_with('Z'));

    // Ours: changing and deleting need no confirmation; others' do.
    assert_eq!(
        save.classify(&json!({"id": id, "title": "Haircut + beard"})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        save.classify(&json!({"id": "e-dentist", "title": "x"})),
        ToolClass::Destructive
    );
    assert_eq!(
        save.classify(
            &json!({"title": "Lunch", "start": "2026-12-10T12:00", "attendees": ["a@b.c"]})
        ),
        ToolClass::ExternalFacing
    );
    let delete = DeleteEvent(n.clone());
    assert_eq!(
        delete.classify(&json!({"id": id})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        delete.classify(&json!({"id": "e-dentist"})),
        ToolClass::Destructive
    );
    delete.call(json!({"id": id}), &ctx()).await.unwrap();
    assert_eq!(
        delete.classify(&json!({"id": id})),
        ToolClass::Destructive,
        "forgotten after delete"
    );
}

#[tokio::test]
async fn all_day_events_and_partial_updates() {
    let (url, fake) = fake().await;
    let n = neutrino(&url, TOKEN);
    let save = SaveEvent(n);
    save.call(json!({"title": "Malta", "start": "2027-03-01", "end": "2027-03-10", "calendar": "personal"}), &ctx())
        .await
        .unwrap();
    let body = &writes(&fake)[0].2;
    assert_eq!(body["allDay"], true);
    assert_eq!(body["startTime"], "2027-03-01T00:00:00Z");
    assert_eq!(
        body["endTime"], "2027-03-11T00:00:00Z",
        "end date is inclusive"
    );

    save.call(json!({"id": "e-dentist", "location": "Main St"}), &ctx())
        .await
        .unwrap();
    let (method, path, body) = writes(&fake)[1].clone();
    assert_eq!(
        (method.as_str(), path.as_str()),
        ("PUT", "/events/e-dentist")
    );
    assert_eq!(
        body,
        json!({"location": "Main St"}),
        "only the given fields"
    );

    let err = save
        .call(
            json!({"title": "x", "start": "2027-01-01T10:00", "calendar": "Work"}),
            &ctx(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Personal, Holidays"), "{err}");
    assert!(
        save.call(json!({"title": "x"}), &ctx()).await.is_err(),
        "start required"
    );
    assert!(
        save.call(
            json!({"title": "x", "start": "2027-01-01T10:00", "end": "2027-01-01T09:00"}),
            &ctx()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_plan_becomes_tasks_with_reminders() {
    let (url, fake) = fake().await;
    let n = neutrino(&url, TOKEN);
    let save = SaveTasks(n.clone());
    let input = json!({"tasks": [
        {"title": "Day 1: hand rankings", "list": "hold'em plan", "due": "2026-12-08", "remind_at": "2026-12-08T19:00"},
        {"title": "Day 2: position", "list": "Hold'em plan", "due": "2026-12-09", "notes": "Read chapter 2"},
        {"title": "Day 3: pot odds", "list": "Hold'em plan", "due": "2026-12-10T19:00"}
    ]});
    assert_eq!(save.classify(&input), ToolClass::ReversibleWrite);
    let out = parse(&save.call(input, &ctx()).await.unwrap());
    assert_eq!(out["saved"], 3);
    assert!(
        out["results"][0]["reminder"]
            .as_str()
            .unwrap()
            .contains("19:00")
    );
    let w = writes(&fake);
    assert_eq!(w.len(), 4, "3 tasks + 1 reminder");
    assert_eq!(w[0].2["listId"], "l1");
    assert_eq!(w[0].2["dueDate"], "2026-12-08T00:00:00Z");
    assert_eq!(w[0].2["dueHasTime"], false);
    assert_eq!(w[1].1, "/reminders");
    assert_eq!(
        w[1].2["linkedTaskId"],
        w[0].2.get("id").cloned().unwrap_or(json!("t1"))
    );
    assert_eq!(w[3].2["dueHasTime"], true);

    // Ticking a task done is fine on anyone's task; editing others' is not.
    assert_eq!(
        save.classify(&json!({"tasks": [{"id": "t-milk", "done": true}]})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        save.classify(&json!({"tasks": [{"id": "t-milk", "title": "Oat milk"}]})),
        ToolClass::Destructive
    );
    assert_eq!(
        save.classify(&json!({"tasks": [{"id": "t1", "title": "Day 1: rankings"}]})),
        ToolClass::ReversibleWrite
    );
    let del = DeleteTasks(n);
    assert_eq!(
        del.classify(&json!({"ids": ["t1", "t3"]})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        del.classify(&json!({"ids": ["t1", "t-milk"]})),
        ToolClass::Destructive
    );
}

#[tokio::test]
async fn task_validation_happens_before_any_write() {
    let (url, fake) = fake().await;
    let save = SaveTasks(neutrino(&url, TOKEN));
    for input in [
        json!({"tasks": [{"title": "ok", "list": "Groceries"}, {"title": "bad", "list": "Nope"}]}),
        json!({"tasks": [{"title": "ok", "list": "Groceries"}, {"title": "bad due", "list": "Groceries", "due": "soon"}]}),
        json!({"tasks": []}),
    ] {
        assert!(save.call(input, &ctx()).await.is_err());
    }
    assert!(writes(&fake).is_empty());
    let too_many: Vec<Value> = (0..61)
        .map(|i| json!({"title": format!("t{i}"), "list": "Groceries"}))
        .collect();
    assert!(save.call(json!({"tasks": too_many}), &ctx()).await.is_err());
}

#[tokio::test]
async fn reminders_report_missing_scope() {
    let (url, _) = fake_with(Fake {
        no_reminders: true,
        ..Default::default()
    })
    .await;
    let n = neutrino(&url, TOKEN);
    let out = parse(
        &SaveTasks(n.clone())
            .call(json!({"tasks": [{"title": "x", "list": "Groceries", "remind_at": "2026-12-08T10:00"}]}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(out["saved"], 1, "the task is still created");
    assert!(
        out["results"][0]["reminder_error"]
            .as_str()
            .unwrap()
            .contains("permission")
    );
    let err = SaveReminder(n)
        .call(
            json!({"title": "Call mum", "at": "2026-12-08T17:00"}),
            &ctx(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Access tokens"), "{err}");
}

#[tokio::test]
async fn tasks_and_reminders_are_listed() {
    let (url, _) = fake().await;
    let n = neutrino(&url, TOKEN);
    let out = parse(&ListTasks(n.clone()).call(json!({}), &ctx()).await.unwrap());
    assert_eq!(out["lists"], "Hold'em plan, Groceries");
    assert_eq!(
        out["tasks"].as_array().unwrap().len(),
        2,
        "done tasks hidden"
    );
    assert_eq!(out["tasks"][0]["list"], "Groceries");
    assert_eq!(out["tasks"][1]["list"], "Inbox");
    assert_eq!(out["tasks"][0]["due"], "2026-12-08");
    let out = parse(
        &ListTasks(n.clone())
            .call(json!({"include_done": true}), &ctx())
            .await
            .unwrap(),
    );
    assert_eq!(out["tasks"].as_array().unwrap().len(), 3);

    let out = parse(&ListReminders(n).call(json!({}), &ctx()).await.unwrap());
    let r = out["reminders"].as_array().unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["title"], "Call mum", "sorted by time");
}

#[tokio::test]
async fn standalone_reminders() {
    let (url, fake) = fake().await;
    let n = neutrino(&url, TOKEN);
    let save = SaveReminder(n.clone());
    let out = parse(&save.call(json!({"title": "Bins", "at": "2026-12-08T19:00", "recurrence_rule": "FREQ=WEEKLY;BYDAY=MO"}), &ctx()).await.unwrap());
    let id = out["id"].as_str().unwrap().to_string();
    assert_eq!(writes(&fake)[0].2["recurrenceRule"], "FREQ=WEEKLY;BYDAY=MO");
    assert_eq!(
        save.classify(&json!({"id": "r-late", "completed": true})),
        ToolClass::ReversibleWrite
    );
    assert_eq!(
        save.classify(&json!({"id": "r-late", "title": "x"})),
        ToolClass::Destructive
    );
    assert_eq!(
        save.classify(&json!({"id": id, "title": "x"})),
        ToolClass::ReversibleWrite
    );
    let del = DeleteReminder(n);
    assert_eq!(del.classify(&json!({"id": id})), ToolClass::ReversibleWrite);
    assert_eq!(
        del.classify(&json!({"id": "r-late"})),
        ToolClass::Destructive
    );
    assert!(
        save.call(json!({"title": "no time"}), &ctx())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bad_token_and_bad_ids() {
    let (url, _) = fake().await;
    let err = neutrino(&url, "ntp_wrong")
        .calendars()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rejected the token"), "{err}");
    let n = neutrino(&url, TOKEN);
    assert!(
        DeleteEvent(n)
            .call(json!({"id": "../../admin"}), &ctx())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn tasks_without_a_list_go_to_the_inbox() {
    let (url, fake) = fake().await;
    let save = SaveTasks(neutrino(&url, TOKEN));
    save.call(json!({"tasks": [{"title": "Buy stamps"}]}), &ctx())
        .await
        .unwrap();
    let body = &writes(&fake)[0].2;
    assert_eq!(body["title"], "Buy stamps");
    assert!(body.get("listId").is_none(), "no listId means the inbox");
    let err = save
        .call(json!({"tasks": [{"title": "x", "list": "Nope"}]}), &ctx())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Hold'em plan, Groceries"), "{err}");
}
