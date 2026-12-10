//! Signing in to Outlook.com with Microsoft's device code flow, and the
//! XOAUTH2 IMAP login it enables.
//!
//! The user opens microsoft.com/devicelogin, enters a short code and agrees
//! to let Jeeves read mail; Jeeves never sees the password. It keeps the
//! refresh token (encrypted, like passwords) and trades it for a one-hour
//! access token before each connection. Microsoft may hand back a new refresh
//! token; the caller stores it.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use jeeves_core::config::OutlookApp;
use serde::Deserialize;

/// Delegated IMAP access, plus a refresh token.
pub const SCOPE: &str = "https://outlook.office.com/IMAP.AccessAsUser.All offline_access";
/// Outlook.com's IMAP server.
pub const HOST: &str = "outlook.office365.com";

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?)
}

fn endpoint(app: &OutlookApp, what: &str) -> String {
    format!(
        "{}/{}/oauth2/v2.0/{what}",
        app.authority.trim_end_matches('/'),
        app.tenant
    )
}

/// What the user is shown to sign in.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeviceCode {
    /// Secret: identifies this sign-in when Jeeves asks for the tokens.
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
}

pub async fn start(app: &OutlookApp) -> Result<DeviceCode> {
    let resp = http()?
        .post(endpoint(app, "devicecode"))
        .form(&[("client_id", app.client_id.as_str()), ("scope", SCOPE)])
        .send()
        .await
        .context("reaching Microsoft sign-in")?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Microsoft sign-in refused to start: {}",
            body["error_description"]
                .as_str()
                .or(body["error"].as_str())
                .unwrap_or("no reason given")
        );
    }
    serde_json::from_value(body).context("Microsoft's sign-in answer was not understood")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Poll {
    /// The user hasn't finished yet.
    Pending,
    /// Signed in: the refresh token to keep.
    Done { refresh_token: String },
}

/// Asks once whether the user has finished signing in.
pub async fn poll(app: &OutlookApp, device_code: &str) -> Result<Poll> {
    let body = token_request(
        app,
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", &app.client_id),
            ("device_code", device_code),
        ],
    )
    .await?;
    match body {
        Ok(t) => Ok(Poll::Done {
            refresh_token: t
                .refresh_token
                .context("Microsoft gave no refresh token (is offline_access allowed?)")?,
        }),
        Err((code, _)) if code == "authorization_pending" || code == "slow_down" => {
            Ok(Poll::Pending)
        }
        Err((code, _)) if code == "expired_token" => {
            bail!("the sign-in code expired; start again")
        }
        Err((code, _)) if code == "authorization_declined" => {
            bail!("the sign-in was declined")
        }
        Err((code, message)) => bail!("Microsoft sign-in failed: {code}: {message}"),
    }
}

/// An access token, and the refresh token to keep from now on.
#[derive(Debug, Clone, PartialEq)]
pub struct Access {
    pub access_token: String,
    pub expires_in: u64,
    /// `Some` when Microsoft replaced the refresh token.
    pub new_refresh_token: Option<String>,
}

pub async fn refresh(app: &OutlookApp, refresh_token: &str) -> Result<Access> {
    let body = token_request(
        app,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &app.client_id),
            ("refresh_token", refresh_token),
            ("scope", SCOPE),
        ],
    )
    .await?;
    match body {
        Ok(t) => Ok(Access {
            access_token: t.access_token.context("Microsoft gave no access token")?,
            expires_in: t.expires_in.unwrap_or(3600),
            new_refresh_token: t.refresh_token.filter(|r| r != refresh_token),
        }),
        Err((code, message)) if code == "invalid_grant" => bail!(
            "Microsoft no longer accepts Jeeves's sign-in for this account ({message}); \
             remove the account in Settings and add it again"
        ),
        Err((code, message)) => bail!("Microsoft sign-in failed: {code}: {message}"),
    }
}

#[derive(Deserialize)]
struct Tokens {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

/// `Ok(tokens)` or `Err((error code, description))` from the token endpoint.
async fn token_request(
    app: &OutlookApp,
    form: &[(&str, &str)],
) -> Result<std::result::Result<Tokens, (String, String)>> {
    let resp = http()?
        .post(endpoint(app, "token"))
        .form(form)
        .send()
        .await
        .context("reaching Microsoft sign-in")?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if status.is_success() {
        return Ok(Ok(
            serde_json::from_value(body).context("Microsoft's token answer was not understood")?
        ));
    }
    let code = body["error"].as_str().unwrap_or("error").to_string();
    // The description starts with an AADSTS code and carries trace ids.
    let message = body["error_description"]
        .as_str()
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok(Err((code, message)))
}

/// The SASL XOAUTH2 initial response (async-imap base64-encodes it).
pub struct XOAuth2 {
    pub user: String,
    pub access_token: String,
}

impl async_imap::Authenticator for &XOAuth2 {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> String {
        format!(
            "user={}\x01auth=Bearer {}\x01\x01",
            self.user, self.access_token
        )
    }
}
