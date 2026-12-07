//! Matrix channel: a bot account that talks to its allowed users in their
//! rooms (end-to-end encrypted rooms included) and hands messages and
//! reactions to the [`ChatService`].
//!
//! Safety rules enforced here:
//! - only `allowed_users` are listened to, and only their invites are accepted;
//! - messages that arrived while Jeeves was offline are skipped, so an old
//!   "unlock the door" is never acted on late.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use jeeves_core::{ChatService, ChatSink, IncomingMessage, MatrixConfig};
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent;
use matrix_sdk::ruma::events::relation::Reply;
use matrix_sdk::ruma::events::room::member::StrippedRoomMemberEvent;
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContent,
};
use matrix_sdk::ruma::{EventId, MilliSecondsSinceUnixEpoch, OwnedUserId, RoomId, UserId};
use matrix_sdk::{Client, Room, RoomState};
use serde::{Deserialize, Serialize};

/// Conversation ids for Matrix rooms are `matrix:<room id>`.
const CONVERSATION_PREFIX: &str = "matrix:";

/// Messages older than this when first seen are ignored (clock skew margin
/// for messages that were sent just before a sync).
const MAX_MESSAGE_AGE: Duration = Duration::from_secs(5 * 60);

pub fn conversation_id(room_id: &RoomId) -> String {
    format!("{CONVERSATION_PREFIX}{room_id}")
}

fn room_id_of(conversation: &str) -> Result<&RoomId> {
    let raw = conversation
        .strip_prefix(CONVERSATION_PREFIX)
        .ok_or_else(|| anyhow!("not a Matrix conversation: {conversation}"))?;
    <&RoomId>::try_from(raw).map_err(|e| anyhow!("invalid room id {raw}: {e}"))
}

/// Saved login, so restarts reuse the same device (and its encryption keys).
#[derive(Serialize, Deserialize)]
struct SavedSession {
    homeserver_url: String,
    session: MatrixSession,
}

/// A logged-in Matrix client plus the rules for who may talk to it.
pub struct MatrixChannel {
    client: Client,
    allowed: Arc<Vec<OwnedUserId>>,
}

impl MatrixChannel {
    /// Restores the saved session, or logs in with the password from the
    /// environment on first run and saves the session.
    pub async fn connect(config: &MatrixConfig) -> Result<Self> {
        let allowed = config
            .allowed_users
            .iter()
            .map(|u| {
                UserId::parse(u.as_str()).with_context(|| format!("invalid allowed user '{u}'"))
            })
            .collect::<Result<Vec<_>>>()?;
        if allowed.is_empty() {
            bail!("matrix.allowed_users is empty: nobody could talk to Jeeves");
        }
        let bot = UserId::parse(config.user_id.as_str())
            .with_context(|| format!("invalid matrix.user_id '{}'", config.user_id))?;

        std::fs::create_dir_all(&config.state_dir)
            .with_context(|| format!("creating {}", config.state_dir.display()))?;
        let passphrase = std::env::var(&config.store_passphrase_env)
            .ok()
            .filter(|p| !p.is_empty());
        if passphrase.is_none() {
            tracing::warn!(
                "{} is not set: the Matrix store (encryption keys) is not encrypted at rest",
                config.store_passphrase_env
            );
        }
        let session_file = config.state_dir.join("session.json");

        let saved = read_session(&session_file)?;
        if let Some(saved) = &saved
            && saved.homeserver_url != config.homeserver_url
        {
            bail!(
                "{} belongs to {}, not {}; move it aside to log in again",
                session_file.display(),
                saved.homeserver_url,
                config.homeserver_url
            );
        }

        let client = Client::builder()
            .homeserver_url(&config.homeserver_url)
            .sqlite_store(config.state_dir.join("store"), passphrase.as_deref())
            .build()
            .await
            .context("building the Matrix client")?;

        match saved {
            Some(saved) => {
                if saved.session.meta.user_id != bot {
                    bail!(
                        "{} is for {}, but matrix.user_id is {bot}",
                        session_file.display(),
                        saved.session.meta.user_id
                    );
                }
                client
                    .restore_session(saved.session)
                    .await
                    .context("restoring the saved Matrix session")?;
                tracing::info!(user = %bot, "restored Matrix session");
            }
            None => {
                let password = std::env::var(&config.password_env)
                    .ok()
                    .filter(|p| !p.is_empty())
                    .with_context(|| {
                        format!(
                            "first Matrix login needs the bot's password in {}",
                            config.password_env
                        )
                    })?;
                client
                    .matrix_auth()
                    .login_username(&bot, &password)
                    .initial_device_display_name(&config.device_name)
                    .await
                    .context("logging in to Matrix")?;
                let session = client
                    .matrix_auth()
                    .session()
                    .context("no session after login")?;
                write_session(
                    &session_file,
                    &SavedSession {
                        homeserver_url: config.homeserver_url.clone(),
                        session,
                    },
                )?;
                tracing::info!(user = %bot, file = %session_file.display(), "logged in to Matrix and saved the session");
            }
        }

        Ok(Self {
            client,
            allowed: Arc::new(allowed),
        })
    }

    /// Sends replies through this client.
    pub fn sink(&self) -> Arc<dyn ChatSink> {
        Arc::new(MatrixSink {
            client: self.client.clone(),
        })
    }

    /// Syncs forever, handing messages and reactions to `chat`.
    pub async fn run(self, chat: Arc<ChatService>) -> Result<()> {
        // Catch up first, without handlers: anything already in the rooms
        // (including messages sent while we were offline) is not acted on.
        let response = self
            .client
            .sync_once(SyncSettings::default())
            .await
            .context("initial Matrix sync")?;
        tracing::info!("Matrix initial sync done; listening");

        let me = self
            .client
            .user_id()
            .context("Matrix client has no user id")?
            .to_owned();

        let allowed = self.allowed.clone();
        self.client
            .add_event_handler(move |ev: StrippedRoomMemberEvent, room: Room| {
                let allowed = allowed.clone();
                let me = me.clone();
                async move {
                    if ev.state_key != me || room.state() != RoomState::Invited {
                        return;
                    }
                    if !allowed.contains(&ev.sender) {
                        tracing::warn!(sender = %ev.sender, room = %room.room_id(), "ignoring invite from a user not in allowed_users");
                        return;
                    }
                    tokio::spawn(join_with_retry(room));
                }
            });

        let me = self.client.user_id().map(ToOwned::to_owned);
        let allowed = self.allowed.clone();
        let chat_for_messages = chat.clone();
        self.client
            .add_event_handler(move |ev: OriginalSyncRoomMessageEvent, room: Room| {
                let allowed = allowed.clone();
                let chat = chat_for_messages.clone();
                let me = me.clone();
                async move {
                    if room.state() != RoomState::Joined || Some(&ev.sender) == me.as_ref() {
                        return;
                    }
                    if !allowed.contains(&ev.sender) {
                        tracing::debug!(sender = %ev.sender, "ignoring message from a user not in allowed_users");
                        return;
                    }
                    let Some(text) = message_text(&ev) else {
                        return;
                    };
                    if is_stale(ev.origin_server_ts) {
                        tracing::info!(event = %ev.event_id, "ignoring a message that is too old");
                        return;
                    }
                    let msg = IncomingMessage {
                        conversation: conversation_id(room.room_id()),
                        source: "matrix".into(),
                        message_ref: ev.event_id.to_string(),
                        text,
                    };
                    // Handled in its own task: a turn may wait on a
                    // confirmation, which arrives through this same handler.
                    tokio::spawn(async move { chat.handle_message(msg).await });
                }
            });

        let allowed = self.allowed.clone();
        self.client
            .add_event_handler(move |ev: OriginalSyncReactionEvent, room: Room| {
                let allowed = allowed.clone();
                let chat = chat.clone();
                async move {
                    if !allowed.contains(&ev.sender) {
                        return;
                    }
                    let annotation = &ev.content.relates_to;
                    chat.handle_reaction(
                        &conversation_id(room.room_id()),
                        annotation.event_id.as_str(),
                        &annotation.key,
                    );
                }
            });

        self.client
            .sync(SyncSettings::default().token(response.next_batch))
            .await
            .context("Matrix sync stopped")?;
        Ok(())
    }
}

/// Plain text of a text message, without the quoted fallback some clients
/// put in front of replies. Edits, notices and other types are ignored.
fn message_text(ev: &OriginalSyncRoomMessageEvent) -> Option<String> {
    if matches!(ev.content.relates_to, Some(Relation::Replacement(_))) {
        return None;
    }
    let MessageType::Text(text) = &ev.content.msgtype else {
        return None;
    };
    let body = strip_reply_fallback(&text.body).trim().to_string();
    (!body.is_empty()).then_some(body)
}

fn strip_reply_fallback(body: &str) -> &str {
    if !body.starts_with("> ") {
        return body;
    }
    match body.find("\n\n") {
        Some(end) if body[..end].lines().all(|l| l.starts_with('>')) => &body[end + 2..],
        _ => body,
    }
}

fn is_stale(ts: MilliSecondsSinceUnixEpoch) -> bool {
    let now = MilliSecondsSinceUnixEpoch::now();
    let age_ms = u64::from(now.get()).saturating_sub(u64::from(ts.get()));
    age_ms > MAX_MESSAGE_AGE.as_millis() as u64
}

/// Joining right after an invite can fail while the server catches up.
async fn join_with_retry(room: Room) {
    let mut delay = Duration::from_secs(2);
    for attempt in 1..=5 {
        match room.join().await {
            Ok(()) => {
                tracing::info!(room = %room.room_id(), "joined room");
                return;
            }
            Err(e) => {
                tracing::warn!(room = %room.room_id(), attempt, error = %e, "could not join room; retrying");
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
    }
    tracing::error!(room = %room.room_id(), "giving up joining room");
}

fn read_session(path: &Path) -> Result<Option<SavedSession>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes the session (it holds an access token) readable by the owner only.
fn write_session(path: &Path, session: &SavedSession) -> Result<()> {
    let tmp: PathBuf = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(session)?;
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

struct MatrixSink {
    client: Client,
}

impl MatrixSink {
    fn room(&self, conversation: &str) -> Result<Room> {
        let room_id = room_id_of(conversation)?;
        self.client
            .get_room(room_id)
            .ok_or_else(|| anyhow!("not in room {room_id}"))
    }
}

#[async_trait]
impl ChatSink for MatrixSink {
    async fn send(
        &self,
        conversation: &str,
        markdown: &str,
        reply_to: Option<&str>,
    ) -> Result<String> {
        let room = self.room(conversation)?;
        let mut content = RoomMessageEventContent::text_markdown(markdown);
        if let Some(event_id) = reply_to {
            let event_id =
                EventId::parse(event_id).with_context(|| format!("invalid event id {event_id}"))?;
            content.relates_to = Some(Relation::Reply(Reply::with_event_id(event_id)));
        }
        let sent = room.send(content).await.context("sending Matrix message")?;
        Ok(sent.response.event_id.to_string())
    }

    async fn typing(&self, conversation: &str, on: bool) {
        if let Ok(room) = self.room(conversation)
            && let Err(e) = room.typing_notice(on).await
        {
            tracing::debug!(error = %e, "typing notice failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_ids_round_trip() {
        let room = <&RoomId>::try_from("!abc:example.org").unwrap();
        let conv = conversation_id(room);
        assert_eq!(conv, "matrix:!abc:example.org");
        assert_eq!(room_id_of(&conv).unwrap(), room);
        assert!(room_id_of("cli:x").is_err());
        assert!(room_id_of("matrix:not-a-room").is_err());
    }

    #[test]
    fn reply_fallback_is_removed() {
        assert_eq!(
            strip_reply_fallback("> <@me:x> unlock it\n> please\n\nyes"),
            "yes"
        );
        assert_eq!(
            strip_reply_fallback("> quoting\nnot a fallback"),
            "> quoting\nnot a fallback"
        );
        assert_eq!(strip_reply_fallback("plain"), "plain");
    }

    #[test]
    fn staleness() {
        assert!(!is_stale(MilliSecondsSinceUnixEpoch::now()));
        let old = MilliSecondsSinceUnixEpoch(
            (u64::from(MilliSecondsSinceUnixEpoch::now().get()) - 10 * 60 * 1000)
                .try_into()
                .unwrap(),
        );
        assert!(is_stale(old));
    }

    #[test]
    fn session_file_is_private() {
        let dir = std::env::temp_dir().join(format!("jeeves-matrix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        let session: MatrixSession = serde_json::from_value(serde_json::json!({
            "user_id": "@jeeves:example.org", "device_id": "DEV", "access_token": "secret"
        }))
        .unwrap();
        write_session(
            &path,
            &SavedSession {
                homeserver_url: "https://example.org".into(),
                session,
            },
        )
        .unwrap();
        let back = read_session(&path).unwrap().unwrap();
        assert_eq!(back.session.meta.device_id.as_str(), "DEV");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(read_session(&dir.join("missing.json")).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
