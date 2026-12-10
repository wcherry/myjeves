//! Connecting: STARTTLS, a pinned certificate (Proton Mail Bridge) and the
//! Outlook sign-in, against a fake IMAP server with a self-signed certificate.

use std::sync::{Arc, Mutex};

use base64::Engine;
use jeeves_core::EmailAccount;
use jeeves_core::config::{ImapSecurity, OutlookApp};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::{Auth, ImapAccount, OutlookAuth};

struct Cert {
    der: Vec<u8>,
    server: Arc<rustls::ServerConfig>,
}

fn self_signed() -> Cert {
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let der = made.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![der.clone().into()], key)
    .unwrap();
    Cert {
        der,
        server: Arc::new(server),
    }
}

/// Serves one connection: greeting, STARTTLS, then LOGIN or XOAUTH2, EXAMINE
/// and LOGOUT. Records what the client logged in with.
async fn fake_imap(cert: &Cert) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let acceptor = tokio_rustls::TlsAcceptor::from(cert.server.clone());
    let log = seen.clone();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut plain = BufReader::new(tcp);
        plain
            .get_mut()
            .write_all(b"* OK fake ready\r\n")
            .await
            .unwrap();
        let mut line = String::new();
        plain.read_line(&mut line).await.unwrap();
        let tag = line.split_whitespace().next().unwrap().to_string();
        assert!(line.contains("STARTTLS"), "{line}");
        plain
            .get_mut()
            .write_all(format!("{tag} OK begin TLS\r\n").as_bytes())
            .await
            .unwrap();
        let Ok(tls) = acceptor.accept(plain.into_inner()).await else {
            return; // the client refused the certificate
        };
        serve(BufReader::new(tls), log).await;
    });
    (port, seen)
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: BufReader<S>,
    log: Arc<Mutex<Vec<String>>>,
) {
    loop {
        let mut line = String::new();
        if s.read_line(&mut line).await.unwrap() == 0 {
            return;
        }
        let tag = line.split_whitespace().next().unwrap().to_string();
        let rest = line[tag.len()..].trim().to_string();
        let reply = if rest.starts_with("LOGIN") {
            log.lock().unwrap().push(rest.clone());
            format!("{tag} OK logged in\r\n")
        } else if rest == "AUTHENTICATE XOAUTH2" {
            s.get_mut().write_all(b"+ \r\n").await.unwrap();
            let mut answer = String::new();
            s.read_line(&mut answer).await.unwrap();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(answer.trim())
                .unwrap();
            log.lock()
                .unwrap()
                .push(String::from_utf8(decoded).unwrap());
            format!("{tag} OK signed in\r\n")
        } else if rest.starts_with("EXAMINE") {
            format!("* 7 EXISTS\r\n* FLAGS ()\r\n{tag} OK [READ-ONLY] examined\r\n")
        } else if rest == "LOGOUT" {
            s.get_mut()
                .write_all(format!("* BYE\r\n{tag} OK bye\r\n").as_bytes())
                .await
                .unwrap();
            return;
        } else {
            format!("{tag} BAD unexpected\r\n")
        };
        s.get_mut().write_all(reply.as_bytes()).await.unwrap();
    }
}

fn account(port: u16) -> EmailAccount {
    EmailAccount {
        name: "proton".into(),
        host: "127.0.0.1".into(),
        port,
        security: ImapSecurity::Starttls,
        username: "ann@proton.me".into(),
        password_env: String::new(),
        mailboxes: vec!["INBOX".into()],
    }
}

#[tokio::test]
async fn bridge_starttls_with_its_pinned_certificate() {
    let cert = self_signed();
    let (port, seen) = fake_imap(&cert).await;
    let boxes = ImapAccount::new(account(port), "bridgepw".into())
        .pin_certificate(cert.der.clone())
        .check()
        .await
        .unwrap();
    assert_eq!(boxes, [("INBOX".to_string(), 7)]);
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [r#"LOGIN "ann@proton.me" "bridgepw""#]
    );
}

#[tokio::test]
async fn any_other_certificate_is_refused() {
    let cert = self_signed();
    // Not pinned: public authorities don't vouch for Bridge's own certificate.
    let (port, seen) = fake_imap(&cert).await;
    let err = ImapAccount::new(account(port), "pw".into())
        .check()
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("TLS"), "{err:#}");
    // Pinned to a different certificate.
    let (port, _) = fake_imap(&cert).await;
    let err = ImapAccount::new(account(port), "pw".into())
        .pin_certificate(self_signed().der)
        .check()
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("pinned"), "{err:#}");
    assert!(seen.lock().unwrap().is_empty(), "no password sent");
}

#[tokio::test]
async fn proton_cert_fetches_the_certificate_offered() {
    let cert = self_signed();
    let (port, _) = fake_imap(&cert).await;
    let der = crate::providers::fetch_bridge_certificate("127.0.0.1", port, ImapSecurity::Starttls)
        .await
        .unwrap();
    assert_eq!(der, cert.der);
    let pem = crate::tls::der_to_pem(&der);
    assert_eq!(crate::tls::pem_to_der(&pem).unwrap(), der);
    assert_eq!(crate::tls::fingerprint(&der).len(), 32 * 3 - 1);
}

/// Microsoft's token endpoint: trades the refresh token and hands back a new one.
async fn fake_token_endpoint() -> String {
    use axum::routing::post;
    let router = axum::Router::new().route(
        "/consumers/oauth2/v2.0/token",
        post(|body: String| async move {
            assert!(
                body.contains("grant_type=refresh_token") && body.contains("refresh_token=rt-1")
            );
            axum::Json(
                serde_json::json!({"access_token": "at-1", "refresh_token": "rt-2",
                "expires_in": 3600, "token_type": "Bearer"}),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn outlook_signs_in_with_an_access_token_and_keeps_the_new_refresh_token() {
    let cert = self_signed();
    let (port, seen) = fake_imap(&cert).await;
    let app = OutlookApp {
        client_id: "app-1".into(),
        tenant: "consumers".into(),
        authority: fake_token_endpoint().await,
    };
    let stored = Arc::new(Mutex::new(None));
    let keep = stored.clone();
    let mut a = account(port);
    a.username = "ann@outlook.com".into();
    let auth = OutlookAuth::new(
        app,
        "rt-1".into(),
        Some(Arc::new(move |t: String| *keep.lock().unwrap() = Some(t))),
    );
    let boxes = ImapAccount::with_auth(a, Auth::Outlook(auth))
        .pin_certificate(cert.der.clone())
        .check()
        .await
        .unwrap();
    assert_eq!(boxes.len(), 1);
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["user=ann@outlook.com\x01auth=Bearer at-1\x01\x01"]
    );
    assert_eq!(stored.lock().unwrap().as_deref(), Some("rt-2"));
}
