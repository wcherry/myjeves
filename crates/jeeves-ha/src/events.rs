//! Home Assistant's live event stream (WebSocket API), feeding the home
//! rules. Subscribes to `state_changed`, loads every state once per
//! connection, and re-checks the time parts of rules every few seconds.
//! Reconnects with backoff; stays disconnected while there are no rules.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use jeeves_core::rules::Engine;
use jeeves_core::{Firing, HomeRules};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::Ha;
use crate::client::EntityState;

/// How often rules' durations and time windows are re-checked.
const TICK: Duration = Duration::from_secs(10);
/// A ping this often keeps the connection checked.
const PING_EVERY: Duration = Duration::from_secs(30);
/// No message (not even a pong) for this long: reconnect.
const SILENCE: Duration = Duration::from_secs(90);
/// Rules are re-read this often anyway (accounts can lose Home Assistant).
const RELOAD_EVERY: Duration = Duration::from_secs(300);
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(120);

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// What to do with rules that fired (the binary passes the `RuleRunner`).
pub type OnFire = Arc<dyn Fn(Vec<Firing>) + Send + Sync>;

/// Runs forever: listens while there are rules, reconnecting as needed.
pub async fn listen(ha: Arc<Ha>, rules: Arc<HomeRules>, on_fire: OnFire) {
    let mut engine = Engine::default();
    // The first load after starting only records states: they aren't news.
    let mut loaded_once = false;
    let mut backoff = BACKOFF_MIN;
    loop {
        match rules.live() {
            Ok(live) if live.is_empty() => {
                tracing::debug!("no home rules; not listening to Home Assistant");
                rules.changed().await;
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not read home rules");
                tokio::time::sleep(BACKOFF_MAX).await;
                continue;
            }
        }
        let mut session = Session {
            ha: &ha,
            rules: &rules,
            on_fire: &on_fire,
            engine: &mut engine,
            loaded_once: &mut loaded_once,
            connected: false,
        };
        let result = session.run().await;
        if session.connected {
            backoff = BACKOFF_MIN;
        }
        match result {
            Ok(()) => continue, // no rules left
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), retry_in = ?backoff, "Home Assistant event stream lost");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

struct Session<'a> {
    ha: &'a Ha,
    rules: &'a HomeRules,
    on_fire: &'a OnFire,
    engine: &'a mut Engine,
    loaded_once: &'a mut bool,
    /// Authenticated and subscribed.
    connected: bool,
}

impl Session<'_> {
    /// Returns `Ok` when there are no rules left to watch.
    async fn run(&mut self) -> Result<()> {
        let client = self.ha.client();
        let mut ws = connect(&client.websocket_url()).await?;
        handshake(&mut ws, client.token()).await?;
        self.connected = true;

        // Load states after subscribing, so no change slips in between.
        self.engine.set_rules(self.rules.live()?, Utc::now());
        let states = client.states().await.context("loading states")?;
        let silent = !*self.loaded_once;
        let now = Utc::now();
        let mut fired = Vec::new();
        for s in states {
            fired.extend(self.engine.observe(s.snapshot(), now, silent));
        }
        *self.loaded_once = true;
        self.fire(fired);
        tracing::info!("listening to Home Assistant for home rules");

        let mut tick = tokio::time::interval(TICK);
        let mut reload = tokio::time::interval(RELOAD_EVERY);
        reload.reset();
        let mut last_message = Instant::now();
        let mut last_ping = Instant::now();
        let mut next_id = 2u64;
        let rules = self.rules;
        loop {
            tokio::select! {
                msg = ws.next() => {
                    let msg = match msg {
                        None => bail!("Home Assistant closed the connection"),
                        Some(m) => m.context("reading from Home Assistant")?,
                    };
                    last_message = Instant::now();
                    match msg {
                        Message::Text(text) => self.handle(&text)?,
                        Message::Close(_) => bail!("Home Assistant closed the connection"),
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    if last_message.elapsed() > SILENCE {
                        bail!("no word from Home Assistant for {} s", SILENCE.as_secs());
                    }
                    if last_ping.elapsed() >= PING_EVERY {
                        send(&mut ws, json!({"id": next_id, "type": "ping"})).await?;
                        next_id += 1;
                        last_ping = Instant::now();
                    }
                    let fired = self.engine.tick(Utc::now());
                    self.fire(fired);
                }
                () = rules.changed() => {
                    if !self.reload()? {
                        return Ok(());
                    }
                }
                _ = reload.tick() => {
                    if !self.reload()? {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Re-reads the rules; `false` when none are left.
    fn reload(&mut self) -> Result<bool> {
        let live = self.rules.live()?;
        if live.is_empty() {
            return Ok(false);
        }
        self.engine.set_rules(live, Utc::now());
        Ok(true)
    }

    fn handle(&mut self, text: &str) -> Result<()> {
        let msg: Value = serde_json::from_str(text).context("Home Assistant sent bad JSON")?;
        if msg["type"] != "event" {
            return Ok(()); // pongs, results
        }
        let data = &msg["event"]["data"];
        let Some(entity) = data["entity_id"].as_str() else {
            return Ok(());
        };
        if data["new_state"].is_null() {
            self.engine.remove(entity);
            return Ok(());
        }
        match serde_json::from_value::<EntityState>(data["new_state"].clone()) {
            Ok(state) => {
                let fired = self.engine.observe(state.snapshot(), Utc::now(), false);
                self.fire(fired);
            }
            Err(e) => tracing::debug!(entity, error = %e, "unreadable state change"),
        }
        Ok(())
    }

    fn fire(&self, fired: Vec<Firing>) {
        if !fired.is_empty() {
            (self.on_fire)(fired);
        }
    }
}

async fn connect(url: &str) -> Result<Ws> {
    let connector = if url.starts_with("wss://") {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Some(Connector::Rustls(Arc::new(config)))
    } else {
        None
    };
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(30),
        tokio_tungstenite::connect_async_tls_with_config(url, None, false, connector),
    )
    .await
    .context("connecting to Home Assistant timed out")?
    .with_context(|| format!("connecting to {url}"))?;
    Ok(ws)
}

async fn send(ws: &mut Ws, msg: Value) -> Result<()> {
    ws.send(Message::Text(msg.to_string().into()))
        .await
        .context("writing to Home Assistant")
}

/// The next JSON message, skipping pings and the like.
async fn receive(ws: &mut Ws) -> Result<Value> {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws.next())
            .await
            .context("Home Assistant did not answer")?
            .context("Home Assistant closed the connection")?
            .context("reading from Home Assistant")?;
        match msg {
            Message::Text(text) => return serde_json::from_str(&text).context("bad JSON"),
            Message::Close(_) => bail!("Home Assistant closed the connection"),
            _ => {}
        }
    }
}

/// Authenticates and subscribes to state changes.
async fn handshake(ws: &mut Ws, token: &str) -> Result<()> {
    let hello = receive(ws).await?;
    if hello["type"] != "auth_required" {
        bail!("unexpected greeting from Home Assistant: {hello}");
    }
    send(ws, json!({"type": "auth", "access_token": token})).await?;
    let auth = receive(ws).await?;
    match auth["type"].as_str() {
        Some("auth_ok") => {}
        Some("auth_invalid") => bail!(
            "Home Assistant rejected the token: {}",
            auth["message"].as_str().unwrap_or("auth_invalid")
        ),
        _ => bail!("unexpected answer to auth: {auth}"),
    }
    send(
        ws,
        json!({"id": 1, "type": "subscribe_events", "event_type": "state_changed"}),
    )
    .await?;
    let result = receive(ws).await?;
    if result["id"] != 1 || result["success"] != true {
        bail!("could not subscribe to state changes: {result}");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
