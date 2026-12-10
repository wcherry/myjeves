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
