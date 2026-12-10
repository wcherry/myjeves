//! Saving files to Neutrino Drive, end-to-end encrypted.
//!
//! Drive content is encrypted on the client: the server stores opaque bytes. Jeeves writes the
//! way Neutrino's own clients do (`neutrino/agent_docs/chunked-file-encryption.md` and
//! `personal-access-tokens.md` §4), with the RustCrypto crates Neutrino's Windows client uses:
//!
//! - a fresh 32-byte file key (DEK) per file;
//! - content as **NEB1** `alg 0x01`: a 44-byte header (`NEB1`, version, alg, reserved, be32 chunk
//!   size, be64 length, secretstream header), then 1 MiB secretstream chunks, the last tagged
//!   FINAL, each with the 20-byte header prefix as associated data;
//! - metadata (`{"name","mimeType"}`) as one v0 secretstream message, base64url;
//! - the DEK sealed (`crypto_box_seal`) to the folder's owner in the upload itself, to the token's
//!   own agent key with `PUT /files/{id}/key`, and to everyone else `key-recipients` names (folder
//!   links, other agents) with `POST /files/{id}/key/share`.
//!
//! The owner can always open what Jeeves wrote; Jeeves can open it with its agent key.
//!
//! Reading: names, types and sizes are plain on the server (`GET /folders/{id}`). Content needs
//! the file key Neutrino keeps for the token (`GET /files/{id}/key`, filed under `pat:{id}`):
//! Neutrino's apps seal new files in the folder to it, and the owner's Settings page catches up
//! older ones.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crypto_box::{PublicKey, SecretKey};
use crypto_secretstream::{Key, PushStream, Tag};
use jeeves_core::DriveAccess;
use rand_core::{OsRng, RngCore};
use reqwest::Method;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{NeutrinoClient, id_segment};

/// Prefix of a connection string: the token, API address, agent key and folders in one line.
pub const CONNECTION_PREFIX: &str = "ntpc1_";
const KEY_BYTES: usize = 32;
const NEB1_CHUNK: usize = 1 << 20;
const NEB1_PREFIX_BYTES: usize = 20;

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// base64url or standard base64, padded or not (as every Neutrino client accepts).
pub fn unb64(s: &str) -> Option<Vec<u8>> {
    let normalized: String = s
        .trim()
        .chars()
        .filter(|c| *c != '=')
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    URL_SAFE_NO_PAD.decode(normalized).ok()
}

fn key32(s: &str, what: &str) -> Result<[u8; KEY_BYTES]> {
    unb64(s)
        .and_then(|b| <[u8; KEY_BYTES]>::try_from(b).ok())
        .with_context(|| format!("the {what} is not a 32-byte base64url key"))
}

/// What a connection string from Neutrino's "token created" panel holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Connection {
    /// The site, without `/api/v1`.
    pub url: String,
    pub token: String,
    /// With an agent key and a folder it may write to.
    pub drive: Option<DriveAccess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionJson {
    v: u32,
    api: String,
    token: String,
    #[serde(default)]
    key_subject: Option<String>,
    #[serde(default)]
    public_key: Option<String>,
    #[serde(default)]
    secret_key: Option<String>,
    #[serde(default)]
    folders: Vec<ConnectionFolder>,
}

#[derive(Deserialize)]
struct ConnectionFolder {
    id: String,
    #[serde(default)]
    permissions: Vec<String>,
}

/// Reads a connection string (`ntpc1_` + base64url JSON).
pub fn parse_connection(text: &str) -> Result<Connection> {
    let body = text
        .trim()
        .strip_prefix(CONNECTION_PREFIX)
        .context("a connection string starts with ntpc1_")?;
    let json = unb64(body).context("the connection string is damaged (not base64url)")?;
    let c: ConnectionJson =
        serde_json::from_slice(&json).context("the connection string is damaged (not JSON)")?;
    if c.v != 1 {
        bail!(
            "this connection string is version {}; Jeeves reads version 1",
            c.v
        );
    }
    let url = c
        .api
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/api/v1");
    if !(url.starts_with("https://") || url.starts_with("http://")) || !c.token.starts_with("ntp_")
    {
        bail!("the connection string has no Neutrino address or token");
    }
    let folder = c
        .folders
        .iter()
        .find(|f| f.permissions.iter().any(|p| p == "drive:write"));
    let drive = match (c.key_subject, c.public_key, c.secret_key, folder) {
        (Some(subject), Some(public), Some(secret), Some(folder)) => {
            let derived = SecretKey::from(key32(&secret, "agent secret key")?).public_key();
            if derived.as_bytes() != &key32(&public, "agent public key")? {
                bail!("the agent key in the connection string doesn't match itself");
            }
            id_segment(&folder.id)?;
            Some(DriveAccess {
                folder_id: folder.id.clone(),
                key_subject: subject,
                public_key: public,
                secret_key: secret,
            })
        }
        _ => None,
    };
    Ok(Connection {
        url: url.to_string(),
        token: c.token,
        drive,
    })
}

fn random_dek() -> [u8; KEY_BYTES] {
    let mut dek = [0u8; KEY_BYTES];
    OsRng.fill_bytes(&mut dek);
    dek
}

/// `crypto_box_seal(dek, recipient)`, base64url.
pub fn seal(dek: &[u8], recipient: &[u8; KEY_BYTES]) -> Result<String> {
    let sealed = PublicKey::from(*recipient)
        .seal(&mut OsRng, dek)
        .map_err(|_| anyhow::anyhow!("sealing the file key failed"))?;
    Ok(b64(&sealed))
}

/// v0: `[24-byte header][one FINAL message]` (metadata stays v0 on every client).
fn encrypt_v0(plaintext: &[u8], dek: &[u8; KEY_BYTES]) -> Result<Vec<u8>> {
    let (header, mut stream) = PushStream::init(OsRng, &Key::from(*dek));
    let mut message = plaintext.to_vec();
    stream
        .push(&mut message, &[], Tag::Final)
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    let mut out = header.as_ref().to_vec();
    out.extend_from_slice(&message);
    Ok(out)
}

/// NEB1 `alg 0x01` with 1 MiB chunks (spec §4.1), in memory: reports are small.
pub fn encrypt_neb1(plaintext: &[u8], dek: &[u8; KEY_BYTES]) -> Result<Vec<u8>> {
    let len = plaintext.len();
    let count = len.div_ceil(NEB1_CHUNK).max(1);
    let mut prefix = [0u8; NEB1_PREFIX_BYTES];
    prefix[..4].copy_from_slice(b"NEB1");
    prefix[4] = 0x01; // version
    prefix[5] = 0x01; // alg: sequential secretstream
    prefix[8..12].copy_from_slice(&(NEB1_CHUNK as u32).to_be_bytes());
    prefix[12..20].copy_from_slice(&(len as u64).to_be_bytes());
    let (header, mut stream) = PushStream::init(OsRng, &Key::from(*dek));
    let mut out = Vec::with_capacity(44 + len + 17 * count);
    out.extend_from_slice(&prefix);
    out.extend_from_slice(header.as_ref());
    for i in 0..count {
        let start = i * NEB1_CHUNK;
        let mut message = plaintext[start..(start + NEB1_CHUNK).min(len)].to_vec();
        let tag = if i == count - 1 {
            Tag::Final
        } else {
            Tag::Message
        };
        stream
            .push(&mut message, &prefix, tag)
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        out.extend_from_slice(&message);
    }
    Ok(out)
}

/// The `encrypted_metadata` upload field.
fn encrypt_metadata(name: &str, mime_type: &str, dek: &[u8; KEY_BYTES]) -> Result<String> {
    let json = serde_json::to_vec(&json!({"name": name, "mimeType": mime_type}))?;
    Ok(b64(&encrypt_v0(&json, dek)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recipient {
    recipient_id: String,
    kind: String,
    public_key: String,
    key_version: i64,
}

/// A file Jeeves saved.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedFile {
    pub id: String,
    pub name: String,
}

/// Turns a title into a file name: no path separators or control characters, at most 100
/// characters, `.md` added when missing.
pub fn file_name(title: &str, extension: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean: String = clean.chars().take(100).collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c == ' ' || c == '-');
    let base = if clean.is_empty() { "Untitled" } else { clean };
    if base.to_lowercase().ends_with(&format!(".{extension}")) {
        base.to_string()
    } else {
        format!("{base}.{extension}")
    }
}

/// Most bytes Jeeves downloads to read one file.
pub const MAX_READ_BYTES: usize = 2 << 20;

/// One entry of a folder listing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    /// "folder" or the file's MIME type.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    pub updated_at: String,
}

/// A file Jeeves read.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadFile {
    pub name: String,
    pub mime_type: String,
    pub content: Vec<u8>,
}

/// Whether bytes of this type are worth handing to the model as text.
pub fn is_text(mime_type: &str, name: &str) -> bool {
    let mime = mime_type.to_ascii_lowercase();
    let lower = name.to_ascii_lowercase();
    mime.starts_with("text/")
        || ["json", "xml", "yaml", "toml", "csv", "javascript", "x-sh"]
            .iter()
            .any(|t| mime.contains(t))
        || [
            ".md",
            ".markdown",
            ".txt",
            ".csv",
            ".json",
            ".yaml",
            ".yml",
            ".toml",
            ".log",
        ]
        .iter()
        .any(|e| lower.ends_with(e))
}

/// Writes into the user's Drive folder with the token's agent key.
pub struct Drive<'a> {
    client: &'a NeutrinoClient,
    access: &'a DriveAccess,
}

impl<'a> Drive<'a> {
    pub fn new(client: &'a NeutrinoClient, access: &'a DriveAccess) -> Self {
        Self { client, access }
    }

    pub fn folder_id(&self) -> &str {
        &self.access.folder_id
    }

    async fn recipients(&self) -> Result<Vec<Recipient>> {
        let folder = id_segment(&self.access.folder_id)?;
        let v = self
            .client
            .get(&format!("/drive/folders/{folder}/key-recipients"), &[])
            .await
            .context("reading who can open files in the Neutrino folder")?;
        Ok(serde_json::from_value(v["recipients"].clone()).unwrap_or_default())
    }

    /// Checks the token may write to the folder: the settings page asks before saving.
    pub async fn check(&self) -> Result<()> {
        let recipients = self.recipients().await?;
        if !recipients.iter().any(|r| r.kind == "owner") {
            bail!("Neutrino didn't name the folder's owner, so a file couldn't be opened");
        }
        Ok(())
    }

    /// The folder's subfolders and files, newest first; `folder` defaults to Jeeves's folder.
    pub async fn list(&self, folder: Option<&str>, limit: usize) -> Result<Vec<Entry>> {
        let folder = id_segment(folder.unwrap_or(&self.access.folder_id))?;
        let v = self
            .client
            .get(
                &format!("/drive/folders/{folder}"),
                &[
                    ("limit", limit.to_string()),
                    ("orderBy", "updatedAt".into()),
                    ("direction", "desc".into()),
                ],
            )
            .await
            .context("listing the Neutrino folder")?;
        let text = |e: &Value, k: &str| e[k].as_str().unwrap_or_default().to_string();
        let mut out: Vec<Entry> = v["folders"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| Entry {
                id: text(f, "id"),
                name: text(f, "name"),
                kind: "folder".into(),
                size_bytes: None,
                updated_at: text(f, "updatedAt"),
            })
            .collect();
        out.extend(v["files"].as_array().into_iter().flatten().map(|f| Entry {
            id: text(f, "id"),
            name: text(f, "name"),
            kind: text(f, "mimeType"),
            size_bytes: f["sizeBytes"].as_i64(),
            updated_at: text(f, "updatedAt"),
        }));
        Ok(out)
    }

    /// Downloads and decrypts a file with the token's copy of its key.
    pub async fn read(&self, file_id: &str) -> Result<ReadFile> {
        let id = id_segment(file_id)?;
        let info = self
            .client
            .get(&format!("/drive/files/{id}/metadata"), &[])
            .await?;
        let name = info["name"].as_str().unwrap_or("file").to_string();
        let mime_type = info["mimeType"]
            .as_str()
            .unwrap_or("application/octet-stream")
            .to_string();
        if info["sizeBytes"].as_i64().unwrap_or(0) > MAX_READ_BYTES as i64 {
            bail!(
                "{name} is too large to read ({} MB at most)",
                MAX_READ_BYTES >> 20
            );
        }
        let encrypted = info["encryptedMetadata"]
            .as_str()
            .is_some_and(|m| !m.is_empty());
        let key = if encrypted {
            let k = self
                .client
                .get(&format!("/drive/files/{id}/key"), &[])
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "Jeeves has no key for \"{name}\" yet. In Neutrino → Settings → Security → \
                         Access tokens, use the shield button on Jeeves's token to share existing \
                         files with it"
                    )
                })?;
            let sealed = k["encryptedFileKey"]
                .as_str()
                .context("Neutrino's key answer has no encryptedFileKey")?;
            Some(open_sealed(sealed, &self.access.secret_key)?)
        } else {
            None
        };
        let body = self
            .client
            .download(&format!("/drive/files/{id}"), MAX_READ_BYTES + 64 * 1024)
            .await?;
        let content = match key {
            Some(dek) => decrypt(&body, &dek).with_context(|| format!("decrypting {name}"))?,
            None => body,
        };
        Ok(ReadFile {
            name,
            mime_type,
            content,
        })
    }

    /// Encrypts and uploads a file; returns its id and name.
    pub async fn save(&self, name: &str, mime_type: &str, content: &[u8]) -> Result<SavedFile> {
        let recipients = self.recipients().await?;
        let owner = recipients
            .iter()
            .find(|r| r.kind == "owner")
            .context("Neutrino didn't name the folder's owner, so a file couldn't be opened")?;
        let dek = random_dek();
        let body = encrypt_neb1(content, &dek)?;
        let form = Form::new()
            .text("folder_id", self.access.folder_id.clone())
            .text(
                "encrypted_metadata",
                encrypt_metadata(name, mime_type, &dek)?,
            )
            .text("mime_type", mime_type.to_string())
            .text(
                "encrypted_file_key",
                seal(&dek, &key32(&owner.public_key, "owner's key")?)?,
            )
            .text("key_version", owner.key_version.to_string())
            .part(
                "file",
                Part::bytes(body)
                    .file_name(name.to_string())
                    .mime_str("application/octet-stream")?,
            );
        let uploaded = self
            .client
            .upload("/drive/files/upload", form)
            .await
            .context("uploading to Neutrino Drive")?;
        let id = uploaded["id"]
            .as_str()
            .context("Neutrino's upload answer has no file id")?
            .to_string();
        let segment = id_segment(&id)?;
        // Jeeves's own copy, filed under the token's key subject.
        let own = key32(&self.access.public_key, "agent public key")?;
        self.client
            .send(
                Method::PUT,
                &format!("/drive/files/{segment}/key"),
                &json!({"encryptedFileKey": seal(&dek, &own)?, "keyVersion": 1}),
            )
            .await
            .context("storing Jeeves's copy of the file key")?;
        // Folder links and other agents: best effort, as in every Neutrino client. A miss shows
        // up in the owner's catch-up ("unkeyed files").
        for r in recipients
            .iter()
            .filter(|r| r.kind != "owner" && r.recipient_id != self.access.key_subject)
        {
            let sealed = key32(&r.public_key, "recipient key").and_then(|k| seal(&dek, &k));
            let shared = match sealed {
                Ok(sealed) => {
                    self.client
                        .send(
                            Method::POST,
                            &format!("/drive/files/{segment}/key/share"),
                            &json!({"recipientId": r.recipient_id, "encryptedFileKey": sealed,
                                    "keyVersion": r.key_version}),
                        )
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = shared {
                tracing::warn!(file = %id, recipient = %r.recipient_id, error = %format!("{e:#}"), "could not share the file key");
            }
        }
        Ok(SavedFile {
            id,
            name: uploaded["name"].as_str().unwrap_or(name).to_string(),
        })
    }
}

/// Opens a NEB1 (`alg 0x01`) or v0 body.
pub fn decrypt(data: &[u8], dek: &[u8; KEY_BYTES]) -> Result<Vec<u8>> {
    use crypto_secretstream::{Header, PullStream};
    let fail = || anyhow::anyhow!("the file could not be decrypted");
    if data.len() >= 44 && &data[..4] == b"NEB1" {
        let prefix = &data[..NEB1_PREFIX_BYTES];
        if data[4] != 1 || data[5] != 1 || data[6..8] != [0, 0] {
            bail!("unsupported NEB1 header");
        }
        let chunk = u32::from_be_bytes(data[8..12].try_into()?) as usize;
        let len = u64::from_be_bytes(data[12..20].try_into()?) as usize;
        if !(4096..=16 << 20).contains(&chunk) {
            bail!("bad NEB1 chunk size");
        }
        let count = len.div_ceil(chunk).max(1);
        if data.len() != 44 + len + 17 * count {
            bail!("NEB1 length doesn't match its header");
        }
        let header = Header::try_from(&data[20..44]).map_err(|_| fail())?;
        let mut stream = PullStream::init(header, &Key::from(*dek));
        let mut out = Vec::with_capacity(len);
        for i in 0..count {
            let want = chunk.min(len - i * chunk);
            let start = 44 + i * (chunk + 17);
            let mut message = data[start..start + want + 17].to_vec();
            let tag = stream.pull(&mut message, prefix).map_err(|_| fail())?;
            let expected = if i == count - 1 {
                Tag::Final
            } else {
                Tag::Message
            };
            if message.len() != want || tag != expected {
                return Err(fail());
            }
            out.extend_from_slice(&message);
        }
        return Ok(out);
    }
    if data.len() < 24 + 17 {
        return Err(fail());
    }
    let header = Header::try_from(&data[..24]).map_err(|_| fail())?;
    let mut stream = PullStream::init(header, &Key::from(*dek));
    let mut message = data[24..].to_vec();
    stream.pull(&mut message, &[]).map_err(|_| fail())?;
    Ok(message)
}

/// Opens a sealed file key with the agent's secret key.
pub fn open_sealed(sealed_b64: &str, secret_key: &str) -> Result<[u8; KEY_BYTES]> {
    let sealed = unb64(sealed_b64).context("not base64url")?;
    let opened = SecretKey::from(key32(secret_key, "secret key")?)
        .unseal(&sealed)
        .map_err(|_| anyhow::anyhow!("the file key could not be opened"))?;
    <[u8; KEY_BYTES]>::try_from(opened).map_err(|_| anyhow::anyhow!("bad file key length"))
}

#[cfg(test)]
mod tests;
