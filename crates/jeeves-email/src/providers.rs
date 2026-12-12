//! The mail providers Settings offers, and how each one connects.

use std::sync::Arc;

use anyhow::{Context, Result};
use jeeves_core::config::{EmailConfig, ImapSecurity, ProtonBridge};
use tokio_rustls::TlsConnector;

use crate::ImapAccount;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Gmail,
    Outlook,
    Yahoo,
    Proton,
    Other,
}

pub const ALL: [Provider; 5] = [
    Provider::Gmail,
    Provider::Outlook,
    Provider::Yahoo,
    Provider::Proton,
    Provider::Other,
];

impl Provider {
    /// Stored id; unknown or empty ids (accounts from before providers) are Other.
    pub fn from_id(id: &str) -> Self {
        match id {
            "gmail" => Self::Gmail,
            "outlook" => Self::Outlook,
            "yahoo" => Self::Yahoo,
            "proton" => Self::Proton,
            _ => Self::Other,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Outlook => "outlook",
            Self::Yahoo => "yahoo",
            Self::Proton => "proton",
            Self::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::Outlook => "Outlook.com / Hotmail",
            Self::Yahoo => "Yahoo Mail",
            Self::Proton => "Proton Mail",
            Self::Other => "Other (IMAP)",
        }
    }

    /// The fixed server, for providers that have one (Proton's comes from
    /// the admin's Bridge settings).
    pub fn server(self) -> Option<(&'static str, u16, ImapSecurity)> {
        match self {
            Self::Gmail => Some(("imap.gmail.com", 993, ImapSecurity::Tls)),
            Self::Outlook => Some((crate::oauth::HOST, 993, ImapSecurity::Tls)),
            Self::Yahoo => Some(("imap.mail.yahoo.com", 993, ImapSecurity::Tls)),
            Self::Proton | Self::Other => None,
        }
    }

    /// Why this server can't offer the provider, if it can't.
    pub fn unavailable(self, config: &EmailConfig) -> Option<&'static str> {
        match self {
            Self::Proton
                if config
                    .proton
                    .as_ref()
                    .is_none_or(|b| !b.certificate.exists()) =>
            {
                Some(
                    "Proton Mail needs Proton Mail Bridge on the Jeeves server, which isn't set up. \
                 Contact the admin to use Proton.",
                )
            }
            Self::Outlook if config.outlook.is_none() => Some(
                "Outlook needs a Microsoft sign-in set up on the Jeeves server, which isn't done. \
                 Contact the admin to use Outlook.",
            ),
            _ => None,
        }
    }
}

/// What to tell someone whose username or password the server refused,
/// instead of the server's raw reply. None for other failures (can't
/// connect, certificate problems), which are shown as they are.
pub fn login_refused(provider: Provider, error: &str) -> Option<String> {
    let lower = error.to_ascii_lowercase();
    let refused = [
        "authenticationfailed",
        "invalid credentials",
        "authenticate failed",
        "login failed",
        "[auth]",
    ]
    .iter()
    .any(|s| lower.contains(s));
    if !refused {
        return None;
    }
    Some(match provider {
        Provider::Yahoo => "Yahoo didn't accept that password. Yahoo Mail doesn't let other apps use \
                            your Yahoo password: in Yahoo, open Account security and, under External \
                            connections, choose Create app password, then paste that password here."
            .into(),
        Provider::Gmail => "Gmail didn't accept that password. Gmail doesn't let other apps use your \
                            Google password: make an app password at myaccount.google.com/apppasswords \
                            (it needs 2-Step Verification on) and paste that here."
            .into(),
        Provider::Proton => "Proton Mail Bridge didn't accept that. Use the username and the password \
                             that Bridge shows for this account, not your Proton password."
            .into(),
        Provider::Outlook | Provider::Other => {
            "The mail server didn't accept that username and password. Many providers need an app \
             password made in your account's security settings rather than your usual password."
                .into()
        }
    })
}

/// Bridge's certificate from its file.
pub fn bridge_certificate(bridge: &ProtonBridge) -> Result<Vec<u8>> {
    let pem = std::fs::read_to_string(&bridge.certificate).with_context(|| {
        format!(
            "reading Proton Bridge's certificate {} (the admin runs `jeeves proton-cert`)",
            bridge.certificate.display()
        )
    })?;
    crate::tls::pem_to_der(&pem)
}

/// Connects to Bridge accepting whatever certificate it offers, and returns
/// it (DER), for the admin to check and save.
pub async fn fetch_bridge_certificate(
    host: &str,
    port: u16,
    security: ImapSecurity,
) -> Result<Vec<u8>> {
    let (config, seen) = crate::tls::capture();
    let tls = TlsConnector::from(Arc::new(config));
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        ImapAccount::open(&tls, host, port, security),
    )
    .await
    .context("timed out")??;
    let cert = seen.lock().unwrap().clone();
    cert.context("Bridge offered no certificate")
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn refused_logins_say_what_to_do() {
        let yahoo = r#"logging in as a@yahoo.com: no response: code: None, info: Some("[AUTHENTICATIONFAILED] LOGIN Invalid credentials")"#;
        let why = login_refused(Provider::Yahoo, yahoo).unwrap();
        assert!(why.contains("Create app password"), "{why}");
        let gmail =
            "logging in as a@gmail.com: [AUTHENTICATIONFAILED] Invalid credentials (Failure)";
        assert!(
            login_refused(Provider::Gmail, gmail)
                .unwrap()
                .contains("apppasswords")
        );
        assert!(
            login_refused(
                Provider::Other,
                "connecting to imap.x.com:993: connection refused"
            )
            .is_none()
        );
    }
}
