//! Users' credentials (Neutrino token, email passwords), sealed with
//! AES-256-GCM under one server key from the environment. The user's id is
//! the associated data, so a blob moved to another account won't open.
//!
//! Nothing in the dashboard ever shows them, to the admin or to the user;
//! but whoever has both the server's key and its database can decrypt them.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// Environment variable with the server key: 32 random bytes, base64
/// (`openssl rand -base64 32`).
pub const KEY_ENV: &str = "JEEVES_SECRET_KEY";

/// What a user has connected. Serialised to JSON, then sealed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSecrets {
    pub neutrino: Option<NeutrinoCreds>,
    pub email: Vec<EmailCreds>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NeutrinoCreds {
    pub url: String,
    pub token: String,
    /// The Drive folder reports are saved to, and the token's agent key
    /// (from a connection string); `None` without Drive access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveAccess>,
}

/// Where in Neutrino Drive Jeeves writes, and the X25519 key pair Drive
/// files are sealed to for it (the token's agent key, `pat:{id}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriveAccess {
    pub folder_id: String,
    pub key_subject: String,
    /// base64url, 32 bytes.
    pub public_key: String,
    /// base64url, 32 bytes.
    pub secret_key: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmailCreds {
    /// Short name, e.g. "gmail".
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// App password (or Bridge password); empty for Outlook.
    pub password: String,
    pub mailboxes: Vec<String>,
    /// "gmail", "outlook", "yahoo", "proton" or "other" (empty before
    /// providers existed: same as "other").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default)]
    pub security: crate::config::ImapSecurity,
    /// Outlook: the OAuth refresh token (Microsoft replaces it as it's used).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_refresh: Option<String>,
}

pub struct SecretBox {
    key: LessSafeKey,
}

impl SecretBox {
    /// From base64 key text (32 bytes once decoded).
    pub fn new(key_b64: &str) -> Result<Self> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(key_b64.trim())
            .context("the secret key isn't base64")?;
        if raw.len() != 32 {
            bail!("the secret key must be 32 bytes (`openssl rand -base64 32`)");
        }
        let key = UnboundKey::new(&AES_256_GCM, &raw).map_err(|_| anyhow!("bad key"))?;
        Ok(Self {
            key: LessSafeKey::new(key),
        })
    }

    /// `None` when the variable isn't set.
    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var(KEY_ENV).ok().filter(|k| !k.trim().is_empty()) {
            Some(k) => Self::new(&k)
                .with_context(|| format!("checking {KEY_ENV}"))
                .map(Some),
            None => Ok(None),
        }
    }

    /// Nonce (random, 12 bytes) followed by the ciphertext and tag.
    pub fn seal(&self, user_id: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| anyhow!("no randomness: {e}"))?;
        let mut data = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(user_id.as_bytes()),
                &mut data,
            )
            .map_err(|_| anyhow!("sealing failed"))?;
        let mut out = nonce.to_vec();
        out.extend(data);
        Ok(out)
    }

    pub fn open(&self, user_id: &str, blob: &[u8]) -> Result<Vec<u8>> {
        if blob.len() < NONCE_LEN {
            bail!("sealed data is too short");
        }
        let (nonce, sealed) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| anyhow!("bad nonce"))?;
        let mut data = sealed.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(user_id.as_bytes()), &mut data)
            .map_err(|_| anyhow!("can't open the stored credentials (wrong key?)"))?;
        Ok(plain.to_vec())
    }
}

/// Loads and saves users' credentials.
pub struct Secrets {
    store: Arc<Store>,
    sbox: Option<SecretBox>,
}

impl Secrets {
    /// `sbox` is `None` when no server key is configured: nothing can be
    /// stored, and users see why on their settings page.
    pub fn new(store: Arc<Store>, sbox: Option<SecretBox>) -> Self {
        Self { store, sbox }
    }

    pub fn enabled(&self) -> bool {
        self.sbox.is_some()
    }

    pub fn load(&self, user_id: &str) -> Result<UserSecrets> {
        let Some((blob, _)) = self.store.user_secret(user_id)? else {
            return Ok(UserSecrets::default());
        };
        let sbox = self.sbox.as_ref().with_context(|| {
            format!("{KEY_ENV} is not set, so stored credentials can't be read")
        })?;
        Ok(serde_json::from_slice(&sbox.open(user_id, &blob)?)?)
    }

    pub fn save(&self, user_id: &str, secrets: &UserSecrets) -> Result<()> {
        let sbox = self
            .sbox
            .as_ref()
            .with_context(|| format!("set {KEY_ENV} on the server to store credentials"))?;
        let blob = sbox.seal(user_id, &serde_json::to_vec(secrets)?)?;
        self.store.set_user_secret(user_id, &blob)
    }

    /// Changes `user_id`'s credentials with `edit` and saves them.
    pub fn update(&self, user_id: &str, edit: impl FnOnce(&mut UserSecrets)) -> Result<()> {
        let mut s = self.load(user_id)?;
        edit(&mut s);
        self.save(user_id, &s)
    }

    /// A version stamp that changes whenever the credentials do.
    pub fn version(&self, user_id: &str) -> Result<Option<String>> {
        self.store.user_secret_updated(user_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    #[test]
    fn seal_and_open_bound_to_the_user() {
        let b = SecretBox::new(KEY).unwrap();
        let blob = b.seal("ann", b"token").unwrap();
        assert_eq!(b.open("ann", &blob).unwrap(), b"token");
        assert!(b.open("bob", &blob).is_err(), "another user's blob");
        let mut bad = blob.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(b.open("ann", &bad).is_err(), "tampered");
        assert_ne!(b.seal("ann", b"token").unwrap(), blob, "fresh nonce");
        assert!(
            SecretBox::new("HxwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEAAAA=")
                .unwrap()
                .open("ann", &blob)
                .is_err(),
            "another key"
        );
        assert!(SecretBox::new("c2hvcnQ=").is_err(), "too short");
        assert!(SecretBox::new("not base64!").is_err());
    }

    #[test]
    fn stored_encrypted() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let uid = store
            .create_user(&crate::NewUser {
                username: "ann",
                display_name: "Ann",
                role: "user",
                status: "active",
                ..Default::default()
            })
            .unwrap();
        let s = Secrets::new(store.clone(), Some(SecretBox::new(KEY).unwrap()));
        assert_eq!(s.load(&uid).unwrap(), UserSecrets::default());
        assert!(s.version(&uid).unwrap().is_none());
        s.update(&uid, |x| {
            x.neutrino = Some(NeutrinoCreds {
                url: "https://n.example".into(),
                token: "ntp_secret".into(),
                drive: None,
            })
        })
        .unwrap();
        let v1 = s.version(&uid).unwrap().unwrap();
        let (blob, _) = store.user_secret(&uid).unwrap().unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("ntp_secret"));
        assert_eq!(s.load(&uid).unwrap().neutrino.unwrap().token, "ntp_secret");
        s.update(&uid, |x| x.neutrino = None).unwrap();
        assert_ne!(s.version(&uid).unwrap().unwrap(), v1);

        let no_key = Secrets::new(store, None);
        assert!(no_key.load(&uid).is_err());
        assert!(no_key.save(&uid, &UserSecrets::default()).is_err());
    }
}
