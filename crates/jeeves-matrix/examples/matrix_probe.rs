//! End-to-end smoke test for `jeeves serve`: logs in as a *user* account,
//! opens an encrypted DM with the bot and runs a short scripted conversation.
//!
//! ```sh
//! PROBE_PASSWORD=... cargo run -p jeeves-matrix --example matrix_probe -- \
//!     https://matrix.example.org @me:example.org @jeeves:example.org \
//!     "What time is it?" "research: capital of Malta, one sentence"
//! ```
//!
//! Each message waits for Jeeves's final reply. Confirmation prompts are
//! approved with a ✅ reaction (set `PROBE_DECLINE=1` to decline with ❌).
//! Acknowledgements of background jobs ("On it: ...") wait for the result.

// matrix-sdk's sync future is deeply nested; spawning it needs more headroom.
#![recursion_limit = "256"]

use std::time::Duration;

use anyhow::{Context, Result, bail};
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::Annotation;
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
};
use matrix_sdk::ruma::{OwnedEventId, UserId};
use matrix_sdk::{Client, Room};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(180);

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [homeserver, user, bot, messages @ ..] = args.as_slice() else {
        bail!("usage: matrix_probe <homeserver_url> <user_id> <bot_user_id> <message>...");
    };
    let password = std::env::var("PROBE_PASSWORD").context("set PROBE_PASSWORD")?;
    let decline = std::env::var("PROBE_DECLINE").is_ok_and(|v| v == "1");
    let user = UserId::parse(user.as_str())?;
    let bot = UserId::parse(bot.as_str())?;

    let store = std::env::temp_dir().join(format!("jeeves-probe-{}", std::process::id()));
    let client = Client::builder()
        .homeserver_url(homeserver)
        .sqlite_store(&store, None)
        .build()
        .await?;
    client
        .matrix_auth()
        .login_username(&user, &password)
        .initial_device_display_name("jeeves probe")
        .await
        .context("probe login")?;
    client.sync_once(SyncSettings::default()).await?;

    let (tx, mut rx) = mpsc::unbounded_channel::<(OwnedEventId, String)>();
    let bot_for_handler = bot.clone();
    client.add_event_handler(move |ev: OriginalSyncRoomMessageEvent| {
        let tx = tx.clone();
        let bot = bot_for_handler.clone();
        async move {
            if ev.sender == bot
                && let MessageType::Text(text) = ev.content.msgtype
            {
                let _ = tx.send((ev.event_id, text.body));
            }
        }
    });
    let syncer = client.clone();
    tokio::spawn(async move { syncer.sync(SyncSettings::default()).await });

    let room = client.create_dm(&bot).await.context("creating DM")?;
    println!(
        "room {} (encrypted: {})",
        room.room_id(),
        room.latest_encryption_state().await?.is_encrypted()
    );
    wait_for_join(&room, &bot).await?;
    println!("bot joined");

    for message in messages {
        println!("\n> {message}");
        room.send(RoomMessageEventContent::text_plain(message))
            .await?;
        loop {
            let (event_id, body) = tokio::time::timeout(WAIT, rx.recv())
                .await
                .context("timed out waiting for Jeeves")?
                .context("sync stopped")?;
            println!("< {}", body.replace('\n', "\n  "));
            if body.contains("**Confirm:**") {
                let key = if decline { "❌" } else { "✅" };
                room.send(ReactionEventContent::new(Annotation::new(
                    event_id,
                    key.into(),
                )))
                .await?;
                println!("  (reacted {key})");
                continue;
            }
            if body.starts_with("On it:") || body.starts_with("No answer") {
                continue;
            }
            break;
        }
    }

    let _ = std::fs::remove_dir_all(store);
    Ok(())
}

async fn wait_for_join(room: &Room, bot: &UserId) -> Result<()> {
    for _ in 0..60 {
        if let Some(member) = room.get_member(bot).await?
            && member.membership() == &matrix_sdk::ruma::events::room::member::MembershipState::Join
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bail!("bot did not join within 30 s")
}
