//! Drive encryption against Neutrino's own vectors, and the whole save against a fake server.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Multipart, Path, State};
use axum::routing::{get, post, put};
use crypto_box::SecretKey;
use serde_json::Value;

use super::*;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 7 + 3) & 0xff) as u8).collect()
}

fn std_b64(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

#[test]
fn opens_neutrinos_vectors() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/neb1_vectors.json")).unwrap();
    let dek: [u8; 32] = std_b64(fixture["dek"].as_str().unwrap())
        .try_into()
        .unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let len: usize = case["length"].as_str().map_or_else(
            || case["length"].as_u64().unwrap() as usize,
            |s| s.parse().unwrap(),
        );
        let ct = std_b64(case["ciphertext"].as_str().unwrap());
        assert_eq!(
            decrypt(&ct, &dek).unwrap(),
            pattern(len),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn neb1_round_trips_and_has_the_spec_layout() {
    let dek = random_dek();
    for len in [0, 100, NEB1_CHUNK, NEB1_CHUNK + 7] {
        let plain = pattern(len);
        let ct = encrypt_neb1(&plain, &dek).unwrap();
        let n = len.div_ceil(NEB1_CHUNK).max(1);
        assert_eq!(ct.len(), 44 + len + 17 * n, "length formula, {len}");
        assert_eq!(&ct[..8], b"NEB1\x01\x01\x00\x00");
        assert_eq!(&ct[8..12], &(NEB1_CHUNK as u32).to_be_bytes());
        assert_eq!(&ct[12..20], &(len as u64).to_be_bytes());
        assert_eq!(decrypt(&ct, &dek).unwrap(), plain);
    }
    // The header is authenticated: change the length and the first chunk fails.
    let mut ct = encrypt_neb1(b"hello", &dek).unwrap();
    ct[19] ^= 1;
    assert!(decrypt(&ct, &dek).is_err());
}

fn keypair() -> (String, String) {
    let secret = SecretKey::generate(&mut OsRng);
    (b64(secret.public_key().as_bytes()), b64(&secret.to_bytes()))
}

fn connection(json: Value) -> String {
    format!("{CONNECTION_PREFIX}{}", b64(json.to_string().as_bytes()))
}

#[test]
fn connection_strings() {
    let (public, secret) = keypair();
    let c = parse_connection(&connection(json!({
        "v": 1, "api": "https://n.example/api/v1", "token": "ntp_a_b",
        "keySubject": "pat:t1", "publicKey": public, "secretKey": secret,
        "folders": [{"id": "f-read", "permissions": ["drive:read"]},
                    {"id": "f-write", "permissions": ["drive:read", "drive:write"]}],
        "future": "ignored"
    })))
    .unwrap();
    assert_eq!(c.url, "https://n.example");
    assert_eq!(c.token, "ntp_a_b");
    let drive = c.drive.unwrap();
    assert_eq!(drive.folder_id, "f-write", "the folder it may write to");
    assert_eq!(drive.key_subject, "pat:t1");

    // Calendar only: no Drive.
    let c = parse_connection(&connection(json!({
        "v": 1, "api": "https://n.example/api/v1", "token": "ntp_a_b", "folders": []
    })))
    .unwrap();
    assert!(c.drive.is_none());

    let (other, _) = keypair();
    for bad in [
        "ntp_a_b".to_string(),
        "ntpc1_!!!".to_string(),
        connection(json!({"v": 2, "api": "https://n.example", "token": "ntp_a_b"})),
        connection(json!({"v": 1, "api": "n.example", "token": "ntp_a_b"})),
        connection(
            json!({"v": 1, "api": "https://n.example/api/v1", "token": "ntp_a_b",
            "keySubject": "pat:t1", "publicKey": other, "secretKey": secret,
            "folders": [{"id": "f", "permissions": ["drive:write"]}]}),
        ),
    ] {
        assert!(parse_connection(&bad).is_err(), "{bad}");
    }
}

#[test]
fn file_names_are_safe() {
    assert_eq!(
        file_name("2026-12-10 Kyoto: 5 days", "md"),
        "2026-12-10 Kyoto- 5 days.md"
    );
    assert_eq!(file_name("../../etc/passwd", "md"), "etc-passwd.md");
    assert_eq!(file_name("  ", "md"), "Untitled.md");
    assert_eq!(file_name("notes.MD", "md"), "notes.MD");
    assert_eq!(file_name(&"x".repeat(300), "md").chars().count(), 103);
}

/// Text fields, file body and file name of an upload.
type Upload = (Vec<(String, String)>, Vec<u8>, String);

#[derive(Default)]
struct Fake {
    upload: Mutex<Option<Upload>>,
    own_key: Mutex<Option<Value>>,
    shares: Mutex<Vec<Value>>,
}

#[tokio::test]
async fn saves_a_file_everyone_entitled_can_open() {
    let (owner_pub, owner_secret) = keypair();
    let (agent_pub, agent_secret) = keypair();
    let (link_pub, link_secret) = keypair();
    let fake = Arc::new(Fake::default());
    let recipients = json!({"recipients": [
        {"recipientId": "owner-id", "kind": "owner", "publicKey": owner_pub, "keyVersion": 3},
        {"recipientId": "pat:t1", "kind": "agent", "publicKey": agent_pub, "keyVersion": 1},
        {"recipientId": "guest:l1", "kind": "link", "publicKey": link_pub, "keyVersion": 1}
    ]});
    let app = Router::new()
        .route(
            "/api/v1/drive/folders/{id}/key-recipients",
            get(move |Path(id): Path<String>| {
                let r = recipients.clone();
                async move {
                    assert_eq!(id, "reports");
                    axum::Json(r)
                }
            }),
        )
        .route(
            "/api/v1/drive/files/upload",
            post(
                |State(f): State<Arc<Fake>>, mut form: Multipart| async move {
                    let mut fields = Vec::new();
                    let mut body = Vec::new();
                    let mut filename = String::new();
                    while let Some(field) = form.next_field().await.unwrap() {
                        let name = field.name().unwrap().to_string();
                        if name == "file" {
                            filename = field.file_name().unwrap().to_string();
                            body = field.bytes().await.unwrap().to_vec();
                        } else {
                            fields.push((name, field.text().await.unwrap()));
                        }
                    }
                    *f.upload.lock().unwrap() = Some((fields, body, filename.clone()));
                    axum::Json(json!({"id": "file-1", "name": filename}))
                },
            ),
        )
        .route(
            "/api/v1/drive/files/{id}/key",
            put(
                |State(f): State<Arc<Fake>>, axum::Json(v): axum::Json<Value>| async move {
                    *f.own_key.lock().unwrap() = Some(v);
                    axum::Json(json!({}))
                },
            )
            // The token's own copy; none for files nobody sealed to it.
            .get(|State(f): State<Arc<Fake>>, Path(id): Path<String>| async move {
                match (id.as_str(), f.own_key.lock().unwrap().clone()) {
                    ("file-1", Some(k)) => Ok(axum::Json(json!({"fileId": id, "userId": "pat:t1",
                        "encryptedFileKey": k["encryptedFileKey"], "keyVersion": 1}))),
                    _ => Err(axum::http::StatusCode::NOT_FOUND),
                }
            }),
        )
        .route(
            "/api/v1/drive/files/{id}/metadata",
            get(|Path(id): Path<String>| async move {
                let name = if id == "file-1" { "2026-12-10 Kyoto.md" } else { "Old notes.md" };
                axum::Json(json!({"id": id, "name": name, "mimeType": "text/markdown",
                    "sizeBytes": 70, "encryptedMetadata": "x"}))
            }),
        )
        .route(
            "/api/v1/drive/files/{id}",
            get(|State(f): State<Arc<Fake>>| async move {
                f.upload.lock().unwrap().clone().unwrap().1
            }),
        )
        .route(
            "/api/v1/drive/folders/{id}",
            get(|Path(id): Path<String>| async move {
                assert_eq!(id, "reports");
                axum::Json(json!({"folder": null,
                    "folders": [{"id": "sub", "name": "Trips", "updatedAt": "2026-12-09T10:00:00"}],
                    "files": [{"id": "file-1", "name": "2026-12-10 Kyoto.md", "mimeType": "text/markdown",
                               "sizeBytes": 70, "updatedAt": "2026-12-10T08:00:00"}]}))
            }),
        )
        .route(
            "/api/v1/drive/files/{id}/key/share",
            post(
                |State(f): State<Arc<Fake>>, axum::Json(v): axum::Json<Value>| async move {
                    f.shares.lock().unwrap().push(v);
                    axum::Json(json!({}))
                },
            ),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = NeutrinoClient::new(&format!("http://{addr}"), "ntp_a_b").unwrap();
    let access = DriveAccess {
        folder_id: "reports".into(),
        key_subject: "pat:t1".into(),
        public_key: agent_pub,
        secret_key: agent_secret.clone(),
    };
    let report = "# Kyoto\n\nDay 1: temples.\n";
    let saved = Drive::new(&client, &access)
        .save("2026-12-10 Kyoto.md", "text/markdown", report.as_bytes())
        .await
        .unwrap();
    assert_eq!(saved.id, "file-1");

    let (fields, body, filename) = fake.upload.lock().unwrap().clone().unwrap();
    assert_eq!(filename, "2026-12-10 Kyoto.md");
    let field = |k: &str| fields.iter().find(|(n, _)| n == k).unwrap().1.clone();
    assert_eq!(field("folder_id"), "reports");
    assert_eq!(field("mime_type"), "text/markdown");
    assert_eq!(
        field("key_version"),
        "3",
        "sealed to the owner's active key"
    );
    // The owner opens it.
    let dek = open_sealed(&field("encrypted_file_key"), &owner_secret).unwrap();
    assert_eq!(decrypt(&body, &dek).unwrap(), report.as_bytes());
    let meta: Value = serde_json::from_slice(
        &decrypt(&unb64(&field("encrypted_metadata")).unwrap(), &dek).unwrap(),
    )
    .unwrap();
    assert_eq!(
        meta,
        json!({"name": "2026-12-10 Kyoto.md", "mimeType": "text/markdown"})
    );
    // So does Jeeves, with its agent key, and the folder link; nobody else is sent a copy.
    let own = fake.own_key.lock().unwrap().clone().unwrap();
    assert_eq!(own["keyVersion"], 1);
    assert_eq!(
        open_sealed(own["encryptedFileKey"].as_str().unwrap(), &agent_secret).unwrap(),
        dek
    );
    let shares = fake.shares.lock().unwrap().clone();
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0]["recipientId"], "guest:l1");
    assert_eq!(
        open_sealed(
            shares[0]["encryptedFileKey"].as_str().unwrap(),
            &link_secret
        )
        .unwrap(),
        dek
    );

    // Jeeves reads it back with its own key copy.
    let drive = Drive::new(&client, &access);
    let listed = drive.list(None, 50).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(
        (listed[0].kind.as_str(), listed[0].name.as_str()),
        ("folder", "Trips")
    );
    assert_eq!(listed[1].id, "file-1");
    let read = drive.read("file-1").await.unwrap();
    assert_eq!(read.content, report.as_bytes());
    assert_eq!(read.mime_type, "text/markdown");
    // A file nobody sealed to the token says how to fix it.
    let err = format!("{:#}", drive.read("file-2").await.unwrap_err());
    assert!(
        err.contains("no key for \"Old notes.md\"") && err.contains("shield"),
        "{err}"
    );
}

#[test]
fn text_types() {
    assert!(is_text("text/markdown", "a.md"));
    assert!(is_text("application/json", "a"));
    assert!(is_text("application/octet-stream", "notes.TXT"));
    assert!(!is_text("image/png", "photo.png"));
    assert!(!is_text("application/pdf", "doc.pdf"));
}
