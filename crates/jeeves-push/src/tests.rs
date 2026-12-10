use std::sync::Mutex as StdMutex;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use ring::signature::{ECDSA_P256_SHA256_FIXED, KeyPair, UnparsedPublicKey};

use super::*;

/// A fresh P-256 key as an Apple-style `.p8` PEM, and its public key.
fn test_key() -> (String, Vec<u8>) {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let b64 = STANDARD.encode(pkcs8.as_ref());
    let lines: Vec<&str> = b64
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        lines.join("\n")
    );
    (pem, pair.public_key().as_ref().to_vec())
}

fn decode(part: &str) -> Value {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
}

#[test]
fn provider_tokens_are_signed_es256_and_cached() {
    let (pem, public) = test_key();
    let auth = ApnsAuth::new("TEAM123456", "KEY1234567", &pem).unwrap();
    let token = auth.token().unwrap();
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(
        decode(parts[0]),
        json!({"alg": "ES256", "kid": "KEY1234567"})
    );
    let claims = decode(parts[1]);
    assert_eq!(claims["iss"], "TEAM123456");
    assert!(claims["iat"].as_u64().unwrap() > 1_700_000_000);
    let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    assert_eq!(signature.len(), 64, "raw r||s, as JWS wants");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public)
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
        .expect("signature verifies");

    assert_eq!(auth.token().unwrap(), token, "reused while fresh");
    auth.reset();
    assert!(auth.token().is_ok());
}

#[test]
fn bad_keys_are_reported() {
    assert!(ApnsAuth::new("T", "K", "").is_err());
    assert!(
        ApnsAuth::new(
            "T",
            "K",
            "-----BEGIN PRIVATE KEY-----\nnot base64!\n-----END PRIVATE KEY-----"
        )
        .is_err()
    );
    let not_ec = STANDARD.encode([1u8, 2, 3]);
    assert!(ApnsAuth::new("T", "K", &not_ec).is_err());
}

fn finished(kind: JobKind, status: &str, scheduled: bool, seconds: u64) -> Notice {
    Notice::JobFinished {
        job_id: "job-1".into(),
        user_id: "u".into(),
        kind,
        status: status.into(),
        prompt: "Plan a weekend in Malta".into(),
        text: Some("## Malta\n\n**Day 1:** Valletta, see [the guide](https://x.example).\n\n| a | b |\n|---|---|".into()),
        scheduled,
        seconds,
    }
}

#[test]
fn which_jobs_are_worth_a_notification() {
    let config = PushConfig::default();
    let quick = finished(JobKind::Interactive, "completed", false, 3);
    assert_eq!(
        push_for(&quick, &config, 600),
        None,
        "read in the app already"
    );
    for notice in [
        finished(JobKind::Research, "completed", false, 3),
        finished(JobKind::Interactive, "completed", true, 3),
        finished(JobKind::Interactive, "completed", false, 45),
        finished(JobKind::Interactive, "failed", false, 1),
    ] {
        assert!(push_for(&notice, &config, 600).is_some(), "{notice:?}");
    }

    let push = push_for(
        &finished(JobKind::Research, "completed", false, 90),
        &config,
        600,
    )
    .unwrap();
    let aps = &push.payload["aps"];
    assert_eq!(aps["alert"]["title"], "Done: Plan a weekend in Malta");
    assert_eq!(
        aps["alert"]["body"],
        "Malta Day 1: Valletta, see the guide. | a | b |"
    );
    assert_eq!(aps["category"], JOB_CATEGORY);
    assert_eq!(push.payload["job_id"], "job-1");
    assert_eq!(push.collapse_id.as_deref(), Some("job-1"));

    let failed = push_for(
        &finished(JobKind::Research, "failed", false, 1),
        &config,
        600,
    )
    .unwrap();
    assert!(
        failed.payload["aps"]["alert"]["title"]
            .as_str()
            .unwrap()
            .starts_with("Failed: ")
    );

    let private = PushConfig {
        include_text: false,
        ..PushConfig::default()
    };
    let push = push_for(
        &finished(JobKind::Research, "completed", false, 90),
        &private,
        600,
    )
    .unwrap();
    assert_eq!(push.payload["aps"]["alert"]["body"], "Tap to read it.");
}

#[test]
fn confirmations_get_buttons_and_expire() {
    let notice = Notice::Confirmation {
        id: 7,
        job_id: "job-2".into(),
        user_id: "u".into(),
        tool: "ha_call_service".into(),
        summary: "unlock (door: front)".into(),
    };
    let push = push_for(&notice, &PushConfig::default(), 600).unwrap();
    assert_eq!(push.payload["aps"]["category"], CONFIRM_CATEGORY);
    assert_eq!(
        push.payload["aps"]["alert"]["body"],
        "Allow unlock (door: front)?"
    );
    assert_eq!(push.payload["confirmation_id"], 7);
    assert_eq!(push.payload["job_id"], "job-2");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires = push.expires_at.unwrap();
    assert!((now + 590..=now + 610).contains(&expires));

    let private = PushConfig {
        include_text: false,
        ..PushConfig::default()
    };
    let push = push_for(&notice, &private, 600).unwrap();
    assert_eq!(
        push.payload["aps"]["alert"]["body"],
        "Allow ha call service?"
    );
}

#[test]
fn fired_rules_send_their_message() {
    let notice = Notice::RuleFired {
        rule_id: "r1".into(),
        user_id: "u".into(),
        title: "Garage left open".into(),
        message: "Garage door has been open for 10 minutes.".into(),
    };
    let push = push_for(&notice, &PushConfig::default(), 600).unwrap();
    assert_eq!(push.payload["aps"]["alert"]["title"], "Garage left open");
    assert_eq!(
        push.payload["aps"]["alert"]["body"],
        "Garage door has been open for 10 minutes."
    );
    assert_eq!(push.payload["rule_id"], "r1");
    assert!(push.payload.get("job_id").is_none());
    let private = PushConfig {
        include_text: false,
        ..PushConfig::default()
    };
    let push = push_for(&notice, &private, 600).unwrap();
    assert_eq!(push.payload["aps"]["alert"]["body"], "A home rule fired.");
}

#[test]
fn clipping_counts_characters() {
    assert_eq!(clip("  short  ", 10), "short");
    assert_eq!(clip("ééééééééééé", 5), "éééé…");
}

#[derive(Default)]
struct Seen(StdMutex<Vec<(String, HeaderMap, Value)>>);

async fn fake_apns(
    State(seen): State<Arc<Seen>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    seen.0.lock().unwrap().push((token.clone(), headers, body));
    match token.as_str() {
        "aa" => StatusCode::OK.into_response(),
        "gone" => (StatusCode::GONE, Json(json!({"reason": "Unregistered"}))).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"reason": "InternalServerError"})),
        )
            .into_response(),
    }
}

async fn fake_server() -> (String, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let app = axum::Router::new()
        .route("/3/device/{token}", post(fake_apns))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

#[tokio::test]
async fn deliveries_reach_devices_and_gone_devices_are_forgotten() {
    let (url, seen) = fake_server().await;
    let (pem, _) = test_key();
    let apns = Apns::with_urls(
        ApnsAuth::new("TEAM123456", "KEY1234567", &pem).unwrap(),
        "dev.example.jeeves",
        &format!("{url}/prod"),
        &url,
    )
    .unwrap();
    let store = Store::open_in_memory().unwrap();
    let user = test_user(&store);
    let token = store.create_api_token(&user, "iPhone", "h").unwrap();
    for (apns_token, environment) in [
        ("aa", "sandbox"),
        ("gone", "sandbox"),
        ("broken", "sandbox"),
    ] {
        store
            .upsert_push_device(
                &token,
                &PushDevice {
                    apns_token: apns_token.into(),
                    name: apns_token.into(),
                    environment: environment.into(),
                },
            )
            .unwrap();
    }
    let push = push_for(
        &Notice::Confirmation {
            id: 3,
            job_id: "j".into(),
            user_id: "u".into(),
            tool: "unlock".into(),
            summary: "unlock (door: front)".into(),
        },
        &PushConfig::default(),
        600,
    )
    .unwrap();

    PushNotifier::deliver(&apns, &store, &user, &push).await;

    let seen = seen.0.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let (device, headers, body) = &seen[0];
    assert_eq!(device, "aa");
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("bearer ey")
    );
    assert_eq!(headers["apns-topic"], "dev.example.jeeves");
    assert_eq!(headers["apns-push-type"], "alert");
    assert_eq!(headers["apns-collapse-id"], "confirm-3");
    assert!(headers.contains_key("apns-expiration"));
    assert_eq!(body["confirmation_id"], 3);

    let left: Vec<_> = store
        .push_devices(&user)
        .unwrap()
        .into_iter()
        .map(|d| d.apns_token)
        .collect();
    assert_eq!(left, ["aa", "broken"], "only the gone device is forgotten");
}

#[tokio::test]
async fn production_devices_use_the_production_endpoint() {
    let (url, seen) = fake_server().await;
    let (pem, _) = test_key();
    let apns = Apns::with_urls(
        ApnsAuth::new("T", "K", &pem).unwrap(),
        "t",
        &url,
        "http://127.0.0.1:9",
    )
    .unwrap();
    let device = PushDevice {
        apns_token: "aa".into(),
        name: "phone".into(),
        environment: "production".into(),
    };
    let push = Push {
        payload: json!({"aps": {}}),
        collapse_id: None,
        expires_at: None,
    };
    assert_eq!(apns.send(&device, &push).await, Delivery::Sent);
    assert_eq!(seen.0.lock().unwrap().len(), 1);
}

fn test_user(store: &Store) -> String {
    store
        .create_user(&jeeves_core::NewUser {
            username: "ann",
            display_name: "Ann",
            role: "user",
            status: "active",
            ..Default::default()
        })
        .unwrap()
}

#[test]
fn scheduled_runs_can_be_answered() {
    let config = PushConfig::default();
    let category = |kind, status, scheduled| {
        push_for(&finished(kind, status, scheduled, 1), &config, 60)
            .unwrap()
            .payload["aps"]["category"]
            .clone()
    };
    assert_eq!(
        category(JobKind::Interactive, "completed", true),
        REPLY_CATEGORY
    );
    assert_eq!(category(JobKind::Watch, "completed", true), JOB_CATEGORY);
    assert_eq!(category(JobKind::Interactive, "failed", true), JOB_CATEGORY);
    assert_eq!(
        category(JobKind::Research, "completed", false),
        JOB_CATEGORY
    );
}

#[test]
fn quiet_hours() {
    let t = |s: &str| chrono::NaiveTime::parse_from_str(s, "%H:%M").unwrap();
    let night = ("22:00".to_string(), "07:00".to_string());
    for (now, quiet) in [
        ("23:30", true),
        ("03:00", true),
        ("07:00", false),
        ("12:00", false),
        ("22:00", true),
    ] {
        assert_eq!(in_quiet_hours(&night, t(now)), quiet, "{now}");
    }
    let afternoon = ("13:00".to_string(), "15:00".to_string());
    assert!(in_quiet_hours(&afternoon, t("14:00")));
    assert!(!in_quiet_hours(&afternoon, t("16:00")));
    assert!(!in_quiet_hours(&("x".into(), "07:00".into()), t("03:00")));

    let push = push_for(
        &finished(JobKind::Research, "completed", false, 1),
        &PushConfig::default(),
        60,
    )
    .unwrap();
    let quiet = quieten(&push);
    assert_eq!(quiet.payload["aps"]["interruption-level"], "passive");
    assert!(quiet.payload["aps"].get("sound").is_none());
    assert_eq!(
        quiet.payload["aps"]["alert"], push.payload["aps"]["alert"],
        "same text"
    );
}

#[tokio::test]
async fn quiet_hours_reach_the_device_silently() {
    let (url, seen) = fake_server().await;
    let store = Store::open_in_memory().unwrap();
    let user = test_user(&store);
    store
        .upsert_push_device(
            &store.create_api_token(&user, "p", "h").unwrap(),
            &PushDevice {
                apns_token: "aa".into(),
                name: "phone".into(),
                environment: "sandbox".into(),
            },
        )
        .unwrap();
    // Quiet all day except the minute after now, so the test can't straddle.
    let now = chrono::Local::now().time();
    let from = (now + chrono::Duration::minutes(2))
        .format("%H:%M")
        .to_string();
    let to = (now + chrono::Duration::minutes(1))
        .format("%H:%M")
        .to_string();
    store.set_quiet_hours(&user, Some((&from, &to))).unwrap();
    let (pem, _) = test_key();
    let apns = Apns::with_urls(
        ApnsAuth::new("T", "K", &pem).unwrap(),
        "dev.x",
        "http://127.0.0.1:9",
        &url,
    )
    .unwrap();
    let push = push_for(
        &finished(JobKind::Research, "completed", false, 1),
        &PushConfig::default(),
        60,
    )
    .unwrap();
    PushNotifier::deliver(&apns, &store, &user, &push).await;
    let sent = seen.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].2["aps"]["interruption-level"], "passive");
}
