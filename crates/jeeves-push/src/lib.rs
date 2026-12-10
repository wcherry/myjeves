//! Push notifications to the Jeeves iOS app through Apple Push Notification
//! service (APNs): a finished background job, or an action waiting for the
//! user's OK (with Allow / Decline buttons on the notification).
//!
//! Authentication is token-based: an ES256 JWT signed with the APNs auth key
//! (`.p8`) from the Apple Developer account, renewed every 50 minutes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use jeeves_core::{JobKind, Notice, Notifier, PushConfig, PushDevice, Store};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde_json::{Value, json};

pub const PRODUCTION_URL: &str = "https://api.push.apple.com";
pub const SANDBOX_URL: &str = "https://api.sandbox.push.apple.com";
/// Notification categories the app registers (with their buttons).
pub const CONFIRM_CATEGORY: &str = "JEEVES_CONFIRM";
pub const JOB_CATEGORY: &str = "JEEVES_JOB";
/// A scheduled run the user can answer (coach check-ins): a Reply button
/// with a text field.
pub const REPLY_CATEGORY: &str = "JEEVES_REPLY";
/// Apple accepts a provider token for an hour; renew well before.
const TOKEN_LIFETIME: Duration = Duration::from_secs(50 * 60);
const BODY_CHARS: usize = 180;

/// Signs APNs provider tokens.
pub struct ApnsAuth {
    team_id: String,
    key_id: String,
    key: EcdsaKeyPair,
    rng: SystemRandom,
    cached: Mutex<Option<(String, SystemTime)>>,
}

impl ApnsAuth {
    /// `pem`: the `.p8` file's contents (PKCS#8, P-256).
    pub fn new(team_id: &str, key_id: &str, pem: &str) -> Result<Self> {
        let der = pem_to_der(pem)?;
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
            .map_err(|e| anyhow!("not an APNs (P-256) key: {e}"))?;
        Ok(Self {
            team_id: team_id.trim().to_string(),
            key_id: key_id.trim().to_string(),
            key,
            rng,
            cached: Mutex::new(None),
        })
    }

    /// The current provider token, signing a new one when it is old.
    pub fn token(&self) -> Result<String> {
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((token, at)) = &*cached
            && at.elapsed().is_ok_and(|age| age < TOKEN_LIFETIME)
        {
            return Ok(token.clone());
        }
        let now = SystemTime::now();
        let iat = now.duration_since(UNIX_EPOCH)?.as_secs();
        let header = json!({"alg": "ES256", "kid": self.key_id});
        let claims = json!({"iss": self.team_id, "iat": iat});
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = self
            .key
            .sign(&self.rng, signing_input.as_bytes())
            .map_err(|_| anyhow!("signing the APNs token failed"))?;
        let token = format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        );
        *cached = Some((token.clone(), now));
        Ok(token)
    }

    /// Forgets the cached token (Apple rejected it).
    fn reset(&self) {
        *self.cached.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("-----"))
        .collect();
    if body.is_empty() {
        bail!("the key file is empty");
    }
    STANDARD
        .decode(body)
        .context("the key file is not PEM (base64)")
}

/// What happened to one notification.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    Sent,
    /// The device token is no longer valid (app deleted): forget it.
    Gone(String),
    Failed(String),
}

/// One notification: the payload plus APNs headers.
#[derive(Debug, Clone, PartialEq)]
pub struct Push {
    pub payload: Value,
    /// Replaces an earlier notification with the same id.
    pub collapse_id: Option<String>,
    /// Apple drops it if undelivered by then (seconds since 1970).
    pub expires_at: Option<u64>,
}

pub struct Apns {
    http: reqwest::Client,
    auth: ApnsAuth,
    topic: String,
    production_url: String,
    sandbox_url: String,
}

impl Apns {
    pub fn new(auth: ApnsAuth, topic: &str) -> Result<Self> {
        Self::with_urls(auth, topic, PRODUCTION_URL, SANDBOX_URL)
    }

    /// For tests: other APNs endpoints.
    pub fn with_urls(auth: ApnsAuth, topic: &str, production: &str, sandbox: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            auth,
            topic: topic.to_string(),
            production_url: production.trim_end_matches('/').to_string(),
            sandbox_url: sandbox.trim_end_matches('/').to_string(),
        })
    }

    /// Reads the key and ids named by `config` from the environment. `None`
    /// when push isn't configured.
    pub fn from_env(config: &PushConfig) -> Result<Option<Self>> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let (Some(file), Some(key_id), Some(team_id)) = (
            var(&config.key_file_env),
            var(&config.key_id_env),
            var(&config.team_id_env),
        ) else {
            return Ok(None);
        };
        let pem = std::fs::read_to_string(file.trim())
            .with_context(|| format!("reading the APNs key ({})", config.key_file_env))?;
        let auth = ApnsAuth::new(&team_id, &key_id, &pem)?;
        Ok(Some(Self::new(auth, &config.bundle_id)?))
    }

    pub async fn send(&self, device: &PushDevice, push: &Push) -> Delivery {
        match self.try_send(device, push).await {
            Ok(d) => d,
            Err(e) => Delivery::Failed(format!("{e:#}")),
        }
    }

    async fn try_send(&self, device: &PushDevice, push: &Push) -> Result<Delivery> {
        let base = if device.environment == "sandbox" {
            &self.sandbox_url
        } else {
            &self.production_url
        };
        let mut request = self
            .http
            .post(format!("{base}/3/device/{}", device.apns_token))
            .header("authorization", format!("bearer {}", self.auth.token()?))
            .header("apns-topic", &self.topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            .json(&push.payload);
        if let Some(id) = &push.collapse_id {
            request = request.header("apns-collapse-id", id);
        }
        if let Some(at) = push.expires_at {
            request = request.header("apns-expiration", at.to_string());
        }
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(Delivery::Sent);
        }
        let reason = response
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v["reason"].as_str().map(str::to_string))
            .unwrap_or_else(|| status.to_string());
        Ok(match (status.as_u16(), reason.as_str()) {
            (410, _) | (400, "BadDeviceToken" | "DeviceTokenNotForTopic") => Delivery::Gone(reason),
            (403, "ExpiredProviderToken" | "InvalidProviderToken") => {
                self.auth.reset();
                Delivery::Failed(reason)
            }
            _ => Delivery::Failed(reason),
        })
    }
}

/// Builds the notification for a notice, or `None` when it isn't worth one
/// (a quick interactive answer the user is already reading).
pub fn push_for(notice: &Notice, config: &PushConfig, confirm_timeout_secs: u64) -> Option<Push> {
    match notice {
        Notice::JobFinished {
            job_id,
            user_id: _,
            kind,
            status,
            prompt,
            text,
            scheduled,
            seconds,
        } => {
            let failed = status != "completed";
            let worth_it = failed
                || *kind == JobKind::Research
                || *scheduled
                || *seconds >= config.interactive_after_secs;
            if !worth_it {
                return None;
            }
            let title = match status.as_str() {
                "completed" => format!("Done: {}", clip(prompt, 60)),
                "refused" => format!("Declined: {}", clip(prompt, 60)),
                _ => format!("Failed: {}", clip(prompt, 60)),
            };
            let body = match text {
                Some(t) if config.include_text => clip(&plain_text(t), BODY_CHARS),
                _ => "Tap to read it.".to_string(),
            };
            Some(Push {
                payload: json!({
                    "aps": {
                        "alert": {"title": title, "body": body},
                        "sound": "default",
                        "category": if *scheduled && *kind != JobKind::Watch && !failed {
                            REPLY_CATEGORY
                        } else {
                            JOB_CATEGORY
                        },
                        "thread-id": "jobs",
                    },
                    "job_id": job_id,
                }),
                collapse_id: Some(job_id.clone()),
                expires_at: None,
            })
        }
        Notice::RuleFired {
            rule_id,
            user_id: _,
            title,
            message,
        } => {
            let body = if config.include_text {
                clip(message, BODY_CHARS)
            } else {
                "A home rule fired.".to_string()
            };
            Some(Push {
                payload: json!({
                    "aps": {
                        "alert": {"title": clip(title, 60), "body": body},
                        "sound": "default",
                        "thread-id": "rules",
                    },
                    "rule_id": rule_id,
                }),
                collapse_id: None,
                expires_at: None,
            })
        }
        Notice::Confirmation {
            id,
            job_id,
            user_id: _,
            tool,
            summary,
        } => {
            let what = if config.include_text { summary } else { tool };
            let expires =
                SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() + confirm_timeout_secs;
            Some(Push {
                payload: json!({
                    "aps": {
                        "alert": {
                            "title": "Jeeves needs your OK",
                            "body": format!("Allow {}?", clip(&what.replace('_', " "), BODY_CHARS)),
                        },
                        "sound": "default",
                        "category": CONFIRM_CATEGORY,
                        "thread-id": "confirmations",
                    },
                    "job_id": job_id,
                    "confirmation_id": id,
                }),
                collapse_id: Some(format!("confirm-{id}")),
                // Unanswered confirmations are declined after the timeout.
                expires_at: Some(expires),
            })
        }
    }
}

/// Whether `now` falls within quiet hours ("22:00", "07:00"), which may
/// run past midnight.
pub fn in_quiet_hours(hours: &(String, String), now: chrono::NaiveTime) -> bool {
    let parse = |t: &str| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok();
    let (Some(from), Some(to)) = (parse(&hours.0), parse(&hours.1)) else {
        return false;
    };
    if from <= to {
        from <= now && now < to
    } else {
        now >= from || now < to
    }
}

/// Delivers silently: to Notification Center, without sound or lighting
/// the screen.
pub fn quieten(push: &Push) -> Push {
    let mut quiet = push.clone();
    if let Some(aps) = quiet.payload.get_mut("aps").and_then(Value::as_object_mut) {
        aps.remove("sound");
        aps.insert("interruption-level".into(), json!("passive"));
    }
    quiet
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max - 1).collect::<String>().trim_end()
        )
    }
}

/// Markdown to one line of plain text, roughly: enough for a notification.
fn plain_text(markdown: &str) -> String {
    let mut out = String::new();
    for line in markdown.lines() {
        let line = line
            .trim()
            .trim_start_matches(['#', '>'])
            .trim_start_matches("- ")
            .trim_start_matches("* ")
            .trim();
        if line.is_empty() || line.chars().all(|c| matches!(c, '-' | '|' | ':' | ' ')) {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    // [text](url) -> text
    let mut text = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        match after.find("](").and_then(|close| {
            after[close + 2..]
                .find(')')
                .map(|end| (close, close + 2 + end))
        }) {
            Some((close, end)) => {
                text.push_str(&rest[..open]);
                text.push_str(&after[..close]);
                rest = &after[end + 1..];
            }
            None => {
                text.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    text.push_str(rest);
    text.replace(['*', '`'], "").replace("__", "")
}

/// Sends notices to every registered device.
pub struct PushNotifier {
    apns: Arc<Apns>,
    store: Arc<Store>,
    config: PushConfig,
    confirm_timeout_secs: u64,
}

impl PushNotifier {
    pub fn new(
        apns: Apns,
        store: Arc<Store>,
        config: PushConfig,
        confirm_timeout_secs: u64,
    ) -> Self {
        Self {
            apns: Arc::new(apns),
            store,
            config,
            confirm_timeout_secs,
        }
    }

    /// Sends `push` to every device of `user_id`; forgets devices Apple
    /// says are gone.
    pub async fn deliver(apns: &Apns, store: &Store, user_id: &str, push: &Push) {
        // Quiet hours are in the server's local time (TZ).
        let quiet = store
            .user_prefs(user_id)
            .ok()
            .and_then(|p| p.quiet_hours)
            .is_some_and(|h| in_quiet_hours(&h, chrono::Local::now().time()));
        let quieter;
        let push = if quiet {
            quieter = quieten(push);
            &quieter
        } else {
            push
        };
        let devices = match store.push_devices(user_id) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "listing push devices failed");
                return;
            }
        };
        for device in devices {
            match apns.send(&device, push).await {
                Delivery::Sent => tracing::debug!(device = device.name, "push sent"),
                Delivery::Gone(reason) => {
                    tracing::info!(
                        device = device.name,
                        reason,
                        "push device gone; forgetting it"
                    );
                    if let Err(e) = store.forget_push_device(&device.apns_token) {
                        tracing::error!(error = %format!("{e:#}"), "forgetting push device failed");
                    }
                }
                Delivery::Failed(reason) => {
                    tracing::warn!(device = device.name, reason, "push failed")
                }
            }
        }
    }
}

impl Notifier for PushNotifier {
    fn notify(&self, notice: Notice) {
        let Some(push) = push_for(&notice, &self.config, self.confirm_timeout_secs) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("no async runtime; push dropped");
            return;
        };
        let user_id = match &notice {
            Notice::JobFinished { user_id, .. }
            | Notice::Confirmation { user_id, .. }
            | Notice::RuleFired { user_id, .. } => user_id.clone(),
        };
        let apns = self.apns.clone();
        let store = self.store.clone();
        runtime.spawn(async move { Self::deliver(&apns, &store, &user_id, &push).await });
    }
}

#[cfg(test)]
mod tests;
