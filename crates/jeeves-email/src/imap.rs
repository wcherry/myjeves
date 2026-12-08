//! Read-only IMAP: implicit TLS, EXAMINE (never SELECT) and BODY.PEEK, so
//! reading never marks mail as seen or changes a mailbox.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDate};
use futures_util::TryStreamExt;
use jeeves_core::EmailAccount;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// What to look for. Search terms are plain ASCII substrings (IMAP SEARCH).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub since: NaiveDate,
    pub from: Option<String>,
    pub subject: Option<String>,
    pub text: Option<String>,
    /// Newest messages kept per account.
    pub limit: usize,
}

/// One fetched message, not yet parsed.
#[derive(Debug, Clone)]
pub struct RawMail {
    pub account: String,
    pub received: Option<DateTime<FixedOffset>>,
    pub raw: Vec<u8>,
}

/// A mail account Jeeves can search. The IMAP implementation is
/// [`ImapAccount`]; tests use a fake.
#[async_trait]
pub trait MailSource: Send + Sync {
    fn name(&self) -> &str;
    async fn fetch(&self, query: &Query) -> Result<Vec<RawMail>>;
}

/// Bytes fetched per message: enough for the text parts, which come before
/// attachments in practically all mail.
const FETCH_BYTES: usize = 200_000;
const TIMEOUT: Duration = Duration::from_secs(45);

pub struct ImapAccount {
    account: EmailAccount,
    password: String,
    tls: TlsConnector,
}

type Session = async_imap::Session<TlsStream<TcpStream>>;

impl ImapAccount {
    pub fn new(account: EmailAccount, password: String) -> Self {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Self {
            account,
            password,
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    async fn connect(&self) -> Result<Session> {
        let a = &self.account;
        let tcp = TcpStream::connect((a.host.as_str(), a.port))
            .await
            .with_context(|| format!("connecting to {}:{}", a.host, a.port))?;
        let server_name = rustls::pki_types::ServerName::try_from(a.host.clone())
            .with_context(|| format!("bad host name {}", a.host))?;
        let tls = self
            .tls
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS with {}", a.host))?;
        let mut client = async_imap::Client::new(tls);
        client
            .read_response()
            .await
            .context("reading the server greeting")?
            .context("server closed the connection")?;
        client
            .login(&a.username, &self.password)
            .await
            .map_err(|(e, _)| e)
            .with_context(|| format!("logging in as {}", a.username))
    }

    async fn fetch_inner(&self, query: &Query) -> Result<Vec<RawMail>> {
        let search = search_query(query)?;
        let mut session = self.connect().await?;
        let mut out = Vec::new();
        for mailbox in &self.account.mailboxes {
            session
                .examine(mailbox)
                .await
                .with_context(|| format!("opening {mailbox}"))?;
            let mut uids: Vec<u32> = session
                .uid_search(&search)
                .await
                .with_context(|| format!("searching {mailbox}"))?
                .into_iter()
                .collect();
            // UIDs grow with arrival, so the largest are the newest.
            uids.sort_unstable_by(|a, b| b.cmp(a));
            uids.truncate(query.limit);
            if uids.is_empty() {
                continue;
            }
            let set = uids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let fetches: Vec<_> = session
                .uid_fetch(
                    &set,
                    format!("(UID INTERNALDATE BODY.PEEK[]<0.{FETCH_BYTES}>)"),
                )
                .await
                .with_context(|| format!("fetching from {mailbox}"))?
                .try_collect()
                .await
                .with_context(|| format!("fetching from {mailbox}"))?;
            for f in fetches {
                if let Some(body) = f.body() {
                    out.push(RawMail {
                        account: self.account.name.clone(),
                        received: f.internal_date(),
                        raw: body.to_vec(),
                    });
                }
            }
        }
        let _ = session.logout().await;
        Ok(out)
    }

    /// Logs in and counts the messages in each mailbox, for `jeeves email-check`.
    pub async fn check(&self) -> Result<Vec<(String, u32)>> {
        tokio::time::timeout(TIMEOUT, async {
            let mut session = self.connect().await?;
            let mut out = Vec::new();
            for mailbox in &self.account.mailboxes {
                let m = session
                    .examine(mailbox)
                    .await
                    .with_context(|| format!("opening {mailbox}"))?;
                out.push((mailbox.clone(), m.exists));
            }
            let _ = session.logout().await;
            Ok(out)
        })
        .await
        .context("timed out")?
    }
}

#[async_trait]
impl MailSource for ImapAccount {
    fn name(&self) -> &str {
        &self.account.name
    }

    async fn fetch(&self, query: &Query) -> Result<Vec<RawMail>> {
        tokio::time::timeout(TIMEOUT, self.fetch_inner(query))
            .await
            .with_context(|| format!("{} timed out", self.account.name))?
    }
}

/// The IMAP SEARCH criteria for `query`. Terms must be printable ASCII
/// (no literals, no CHARSET), quoted with `\` and `"` escaped.
pub fn search_query(query: &Query) -> Result<String> {
    let mut s = format!("SINCE {}", query.since.format("%-d-%b-%Y"));
    for (key, value) in [
        ("FROM", &query.from),
        ("SUBJECT", &query.subject),
        ("TEXT", &query.text),
    ] {
        let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        if !v.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) {
            bail!("search terms must be plain ASCII: {v:?}");
        }
        let quoted = v.replace('\\', "\\\\").replace('"', "\\\"");
        s.push_str(&format!(" {key} \"{quoted}\""));
    }
    Ok(s)
}
