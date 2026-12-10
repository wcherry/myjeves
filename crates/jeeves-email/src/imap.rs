//! Read-only IMAP: TLS or STARTTLS, EXAMINE (never SELECT) and BODY.PEEK, so
//! reading never marks mail as seen or changes a mailbox. Logs in with a
//! password, or with an Outlook access token (XOAUTH2).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDate};
use futures_util::TryStreamExt;
use jeeves_core::EmailAccount;
use jeeves_core::config::{ImapSecurity, OutlookApp};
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
    auth: Auth,
    tls: TlsConnector,
}

/// How an account logs in.
pub enum Auth {
    Password(String),
    /// Outlook.com: a refresh token traded for access tokens.
    Outlook(OutlookAuth),
}

/// Called with a refresh token Microsoft replaced, to store it.
pub type OnNewRefresh = Arc<dyn Fn(String) + Send + Sync>;

pub struct OutlookAuth {
    app: OutlookApp,
    refresh_token: Mutex<String>,
    on_new_refresh: Option<OnNewRefresh>,
    access: Mutex<Option<(String, Instant)>>,
}

impl OutlookAuth {
    pub fn new(
        app: OutlookApp,
        refresh_token: String,
        on_new_refresh: Option<OnNewRefresh>,
    ) -> Self {
        Self {
            app,
            refresh_token: Mutex::new(refresh_token),
            on_new_refresh,
            access: Mutex::new(None),
        }
    }

    /// A current access token, refreshed when it has less than five minutes left.
    async fn access_token(&self) -> Result<String> {
        if let Some((token, until)) = self.access.lock().unwrap().clone()
            && Instant::now() < until
        {
            return Ok(token);
        }
        let refresh = self.refresh_token.lock().unwrap().clone();
        let access = crate::oauth::refresh(&self.app, &refresh).await?;
        if let Some(new) = access.new_refresh_token {
            *self.refresh_token.lock().unwrap() = new.clone();
            if let Some(store) = &self.on_new_refresh {
                store(new);
            }
        }
        let until = Instant::now() + Duration::from_secs(access.expires_in.saturating_sub(300));
        *self.access.lock().unwrap() = Some((access.access_token.clone(), until));
        Ok(access.access_token)
    }
}

type Session = async_imap::Session<TlsStream<TcpStream>>;

impl ImapAccount {
    /// Password login, trusting the public certificate authorities.
    pub fn new(account: EmailAccount, password: String) -> Self {
        Self::with_auth(account, Auth::Password(password))
    }

    pub fn with_auth(account: EmailAccount, auth: Auth) -> Self {
        Self {
            account,
            auth,
            tls: TlsConnector::from(Arc::new(crate::tls::public_roots())),
        }
    }

    /// Trusts only this certificate (DER): Proton Mail Bridge's own.
    pub fn pin_certificate(mut self, der: Vec<u8>) -> Self {
        self.tls = TlsConnector::from(Arc::new(crate::tls::pinned(der)));
        self
    }

    /// Connects and encrypts (TLS, or STARTTLS after the greeting); returns
    /// the client ready to log in.
    pub(crate) async fn open(
        tls: &TlsConnector,
        host: &str,
        port: u16,
        security: ImapSecurity,
    ) -> Result<async_imap::Client<TlsStream<TcpStream>>> {
        let tcp = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("connecting to {host}:{port}"))?;
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
            .with_context(|| format!("bad host name {host}"))?;
        let tcp = match security {
            ImapSecurity::Tls => tcp,
            ImapSecurity::Starttls => {
                let mut plain = async_imap::Client::new(tcp);
                plain
                    .read_response()
                    .await
                    .context("reading the server greeting")?
                    .context("server closed the connection")?;
                plain
                    .run_command_and_check_ok("STARTTLS", None)
                    .await
                    .context("the server refused STARTTLS")?;
                plain.into_inner()
            }
        };
        let stream = tls
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS with {host}"))?;
        let mut client = async_imap::Client::new(stream);
        if security == ImapSecurity::Tls {
            client
                .read_response()
                .await
                .context("reading the server greeting")?
                .context("server closed the connection")?;
        }
        Ok(client)
    }

    async fn connect(&self) -> Result<Session> {
        let a = &self.account;
        let client = Self::open(&self.tls, &a.host, a.port, a.security).await?;
        match &self.auth {
            Auth::Password(password) => client
                .login(&a.username, password)
                .await
                .map_err(|(e, _)| e)
                .with_context(|| format!("logging in as {}", a.username)),
            Auth::Outlook(outlook) => {
                let token = outlook.access_token().await?;
                let auth = crate::oauth::XOAuth2 {
                    user: a.username.clone(),
                    access_token: token,
                };
                client
                    .authenticate("XOAUTH2", &auth)
                    .await
                    .map_err(|(e, _)| e)
                    .with_context(|| format!("signing in as {} with Microsoft", a.username))
            }
        }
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
