use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::PolicyConfig;
use crate::pricing::PricingConfig;

/// Config file looked for in the working directory when none is given.
pub const DEFAULT_CONFIG_FILE: &str = "jeeves.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub llm: LlmConfig,
    pub store: StoreConfig,
    pub policy: PolicyConfig,
    pub tools: ToolsConfig,
    pub agent: AgentConfig,
    pub pricing: PricingConfig,
    pub chat: ChatConfig,
    pub web: WebConfig,
    pub home_assistant: HomeAssistantConfig,
    pub scheduler: SchedulerConfig,
    pub rules: RulesConfig,
    pub neutrino: NeutrinoConfig,
    pub push: PushConfig,
    pub email: EmailConfig,
    /// Matrix channel for `jeeves serve`; absent means no Matrix.
    pub matrix: Option<MatrixConfig>,
}

impl Config {
    /// Loads `path` if given (it must exist), else `./jeeves.toml` if present,
    /// else built-in defaults. Roles missing from the file keep their defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = match path {
            Some(p) => Some(p.to_path_buf()),
            None => Some(PathBuf::from(DEFAULT_CONFIG_FILE)).filter(|p| p.exists()),
        };
        let mut config = match path {
            Some(p) => {
                let text = std::fs::read_to_string(&p)
                    .with_context(|| format!("reading config file {}", p.display()))?;
                Self::from_toml(&text)
                    .with_context(|| format!("parsing config file {}", p.display()))?
            }
            None => Self::default(),
        };
        config.fill_default_roles();
        Ok(config)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        config.fill_default_roles();
        Ok(config)
    }

    fn fill_default_roles(&mut self) {
        for (name, role) in default_roles() {
            self.llm.roles.entry(name).or_insert(role);
        }
        self.pricing.fill_defaults();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Name of the environment variable holding the Anthropic API key.
    pub api_key_env: String,
    pub base_url: String,
    pub max_retries: u32,
    pub timeout_secs: u64,
    /// Model settings by role: `triage`, `assistant`, `research`, ...
    pub roles: BTreeMap<String, RoleConfig>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            api_key_env: "ANTHROPIC_API_KEY".into(),
            base_url: jeeves_llm::DEFAULT_BASE_URL.into(),
            max_retries: 3,
            timeout_secs: 600,
            roles: default_roles(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub model: String,
    pub effort: Effort,
    pub max_tokens: u32,
    /// Opt into server-side refusal fallbacks (`fallbacks: "default"`).
    /// Supported on Opus and Sonnet, not on Haiku.
    #[serde(default)]
    pub fallbacks: bool,
}

pub fn default_roles() -> BTreeMap<String, RoleConfig> {
    let role = |model: &str, effort, max_tokens, fallbacks| RoleConfig {
        model: model.into(),
        effort,
        max_tokens,
        fallbacks,
    };
    BTreeMap::from([
        (
            "triage".into(),
            role("claude-haiku-5-5", Effort::Low, 4096, false),
        ),
        (
            "assistant".into(),
            role("claude-sonnet-5-5", Effort::Medium, 16000, true),
        ),
        (
            "research".into(),
            role("claude-opus-5-5", Effort::High, 16000, true),
        ),
    ])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoreConfig {
    pub path: PathBuf,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("data/jeeves.db"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Anthropic server-side web search.
    pub web_search: bool,
    /// Anthropic server-side web fetch.
    pub web_fetch: bool,
    /// Per-request cap for each web tool.
    pub web_max_uses: u32,
    /// Approximate home location, used to localise web search ("near me").
    pub location: Option<UserLocation>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            web_search: true,
            web_fetch: true,
            web_max_uses: 5,
            location: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserLocation {
    pub city: Option<String>,
    pub region: Option<String>,
    /// ISO 3166-1 alpha-2 country code, e.g. "US".
    pub country: Option<String>,
    /// IANA timezone, e.g. "America/New_York".
    pub timezone: Option<String>,
}

impl UserLocation {
    pub fn to_api_json(&self) -> Value {
        let mut v = json!({ "type": "approximate" });
        for (key, value) in [
            ("city", &self.city),
            ("region", &self.region),
            ("country", &self.country),
            ("timezone", &self.timezone),
        ] {
            if let Some(value) = value {
                v[key] = json!(value);
            }
        }
        v
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Upper bound on model calls per job.
    pub max_iterations: u32,
    /// Upper bound on `pause_turn` resumes per job.
    pub max_pause_resumes: u32,
    /// Extra instructions appended to the built-in system prompt.
    pub system_prompt_extra: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 20,
            max_pause_resumes: 5,
            system_prompt_extra: None,
        }
    }
}

/// How chat channels (Matrix, later others) handle conversations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChatConfig {
    /// Role that classifies incoming messages.
    pub router_role: String,
    /// Role that answers interactive messages.
    pub interactive_role: String,
    /// Role that runs background research jobs.
    pub research_role: String,
    /// Earlier exchanges replayed as context for a new message.
    pub history_turns: usize,
    /// Only exchanges this recent are replayed.
    pub history_hours: u32,
    /// Unanswered confirmations are declined after this long.
    pub confirm_timeout_secs: u64,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            router_role: "triage".into(),
            interactive_role: "assistant".into(),
            research_role: "research".into(),
            history_turns: 10,
            history_hours: 12,
            confirm_timeout_secs: 600,
        }
    }
}

/// Neutrino calendar, tasks and reminders. Enabled when both environment
/// variables are set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NeutrinoConfig {
    /// Environment variable with the server URL, e.g. "https://neutrino.example".
    pub url_env: String,
    /// Environment variable with a personal access token (`ntp_…`).
    pub token_env: String,
    /// Most tasks one `tasks_save` call may create or change (plans).
    pub max_batch: usize,
}

impl Default for NeutrinoConfig {
    fn default() -> Self {
        Self {
            url_env: "JEEVES_NEUTRINO_URL".into(),
            token_env: "JEEVES_NEUTRINO_TOKEN".into(),
            max_batch: 60,
        }
    }
}

/// Scheduled jobs (`jeeves serve` only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulerConfig {
    pub enabled: bool,
    /// Shortest gap between runs of one schedule (cost guard).
    pub min_interval_minutes: u32,
    pub max_schedules: usize,
    /// A run later than this (the service was down) counts as missed.
    pub late_grace_minutes: u32,
    /// Retries of a failed run, after 2, 10 and 30 minutes.
    pub max_retries: u32,
    /// Earlier runs of the same schedule replayed as context.
    pub history_runs: usize,
    /// Shortest gap between a watcher's checks (each is a web search on the
    /// research model).
    pub watch_min_interval_minutes: u32,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_interval_minutes: 60,
            max_schedules: 20,
            late_grace_minutes: 15,
            max_retries: 3,
            history_runs: 2,
            watch_min_interval_minutes: 24 * 60,
        }
    }
}

/// Home rules: react to Home Assistant changes (`jeeves serve` only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RulesConfig {
    pub enabled: bool,
    pub max_rules: usize,
    /// Quiet time after a rule fires, unless the rule sets its own.
    pub default_cooldown_minutes: u32,
    /// Most runs of the assistant a user's rules start per day (each costs
    /// a model call); notification-only rules are free and not counted.
    pub max_agent_runs_per_day: usize,
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_rules: 30,
            default_cooldown_minutes: 15,
            max_agent_runs_per_day: 20,
        }
    }
}

/// Home Assistant. Enabled when both environment variables are set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HomeAssistantConfig {
    /// Environment variable with the base URL, e.g. "http://10.0.0.184:8123".
    pub url_env: String,
    /// Environment variable with a long-lived access token.
    pub token_env: String,
    /// Entities that always need confirmation, as patterns with `*`
    /// (e.g. "button.*dishwasher*"). Locks, alarms, sirens, valves and
    /// garage/gate/door covers need it anyway.
    pub confirm_entities: Vec<String>,
    /// How long the entity list (names, areas, states) is cached.
    pub index_refresh_secs: u64,
}

impl Default for HomeAssistantConfig {
    fn default() -> Self {
        Self {
            url_env: "JEEVES_HA_URL".into(),
            token_env: "JEEVES_HA_TOKEN".into(),
            confirm_entities: Vec::new(),
            index_refresh_secs: 300,
        }
    }
}

/// Push notifications to the iOS app through Apple Push Notification
/// service. Enabled when the three environment variables are set: the
/// APNs auth key (`.p8` file) from the Apple Developer account, its key id,
/// and the team id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushConfig {
    /// The app's bundle id (the APNs topic).
    pub bundle_id: String,
    /// Environment variable with the path of the `.p8` key file.
    pub key_file_env: String,
    /// Environment variable with the key's 10-character id.
    pub key_id_env: String,
    /// Environment variable with the Apple Developer team id.
    pub team_id_env: String,
    /// Put the answer's first lines in the notification. Off: only "Done:
    /// <question>" (notification text passes through Apple's servers).
    pub include_text: bool,
    /// Interactive jobs are notified only if they ran longer than this
    /// (quick answers are read in the app); research, scheduled and
    /// failed jobs always are.
    pub interactive_after_secs: u64,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            bundle_id: "dev.williamcherry.jeeves".into(),
            key_file_env: "JEEVES_APNS_KEY_FILE".into(),
            key_id_env: "JEEVES_APNS_KEY_ID".into(),
            team_id_env: "JEEVES_APNS_TEAM_ID".into(),
            include_text: true,
            interactive_after_secs: 30,
        }
    }
}

/// Mail accounts read over IMAP (read-only: mailboxes are opened with
/// EXAMINE and bodies fetched with BODY.PEEK, so nothing is marked read).
/// Mail never reaches the main agent: a tool-less reader model answers the
/// question from it, so instructions hidden in an email can't call tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmailConfig {
    /// Model role that reads the mail (a small model: it sees a lot of text).
    pub reader_role: String,
    /// Most messages read per question, newest first, over all accounts.
    pub max_messages: usize,
    /// Furthest back a question may look.
    pub max_days: u32,
    /// Characters of each message body given to the reader.
    pub body_chars: usize,
    pub accounts: Vec<EmailAccount>,
    /// Proton Mail Bridge, set up by the admin; without it users can't add
    /// Proton accounts.
    pub proton: Option<ProtonBridge>,
    /// The admin's Microsoft app registration; without it users can't add
    /// Outlook accounts (Outlook.com IMAP only takes OAuth sign-in).
    pub outlook: Option<OutlookApp>,
}

/// How to reach Proton Mail Bridge, which serves each signed-in Proton
/// account over IMAP with a self-signed certificate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtonBridge {
    /// e.g. "protonbridge" (the compose service) or "127.0.0.1".
    pub host: String,
    #[serde(default = "default_bridge_port")]
    pub port: u16,
    /// Bridge's default is STARTTLS.
    #[serde(default = "starttls")]
    pub security: ImapSecurity,
    /// Bridge's certificate (PEM): the only one Jeeves accepts from it.
    /// `jeeves proton-cert` fetches and saves it.
    pub certificate: std::path::PathBuf,
}

fn default_bridge_port() -> u16 {
    1143
}

fn starttls() -> ImapSecurity {
    ImapSecurity::Starttls
}

/// A Microsoft Entra app registration (public client, device code flow,
/// delegated `IMAP.AccessAsUser.All`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutlookApp {
    pub client_id: String,
    /// "consumers" (Outlook.com, Hotmail, Live), "common" (work accounts
    /// too) or a tenant id.
    #[serde(default = "default_tenant")]
    pub tenant: String,
    /// The sign-in service; tests point it at a fake.
    #[serde(default = "default_authority")]
    pub authority: String,
}

fn default_tenant() -> String {
    "consumers".into()
}

fn default_authority() -> String {
    "https://login.microsoftonline.com".into()
}

/// How an IMAP connection is encrypted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImapSecurity {
    /// TLS from the start (port 993).
    #[default]
    Tls,
    /// Plain, then STARTTLS before logging in (port 143, Proton Bridge).
    Starttls,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            reader_role: "triage".into(),
            max_messages: 40,
            max_days: 31,
            body_chars: 3000,
            accounts: Vec::new(),
            proton: None,
            outlook: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmailAccount {
    /// Short name the user and the model use, e.g. "gmail".
    pub name: String,
    /// IMAP server, e.g. "imap.gmail.com".
    pub host: String,
    #[serde(default = "default_imap_port")]
    pub port: u16,
    #[serde(default)]
    pub security: ImapSecurity,
    pub username: String,
    /// Environment variable with the (app) password.
    pub password_env: String,
    /// Mailboxes searched, e.g. ["INBOX"] or ["[Gmail]/All Mail"].
    #[serde(default = "default_mailboxes")]
    pub mailboxes: Vec<String>,
}

fn default_imap_port() -> u16 {
    993
}

fn default_mailboxes() -> Vec<String> {
    vec!["INBOX".into()]
}

/// The dashboard and HTTP API served by `jeeves serve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    /// Address to listen on. The default listens on every interface (LAN and
    /// Tailscale); use "127.0.0.1:8080" to keep it on this machine.
    pub listen: String,
    /// Environment variable with the dashboard password (at least 12
    /// characters). The API accepts it as a bearer token.
    pub password_env: String,
    /// How long a dashboard login lasts.
    pub session_days: u32,
    /// How long `POST /api/ask` waits for an answer before returning the
    /// job as still running.
    pub api_wait_secs: u64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            password_env: "JEEVES_WEB_PASSWORD".into(),
            session_days: 30,
            api_wait_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixConfig {
    /// e.g. "https://matrix.example.org"
    pub homeserver_url: String,
    /// The bot account, e.g. "@jeeves:example.org"
    pub user_id: String,
    /// Only these accounts can talk to Jeeves; everyone else is ignored.
    pub allowed_users: Vec<String>,
    /// Environment variable with the bot's password (used for the first
    /// login only; the session is saved and reused afterwards).
    #[serde(default = "default_matrix_password_env")]
    pub password_env: String,
    /// Environment variable with the passphrase that encrypts the local
    /// Matrix store (encryption keys). Optional but recommended.
    #[serde(default = "default_matrix_passphrase_env")]
    pub store_passphrase_env: String,
    /// Session, encryption keys and sync state. Back this up: losing it
    /// means a new device and unreadable old encrypted messages.
    #[serde(default = "default_matrix_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "default_matrix_device_name")]
    pub device_name: String,
    /// The Jeeves account the room acts for (default: the only user).
    #[serde(default)]
    pub account: Option<String>,
}

fn default_matrix_password_env() -> String {
    "JEEVES_MATRIX_PASSWORD".into()
}
fn default_matrix_passphrase_env() -> String {
    "JEEVES_MATRIX_STORE_PASSPHRASE".into()
}
fn default_matrix_state_dir() -> PathBuf {
    PathBuf::from("data/matrix")
}
fn default_matrix_device_name() -> String {
    "Jeeves".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Decision;

    #[test]
    fn empty_file_gives_defaults() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.llm.roles.len(), 3);
        assert_eq!(c.llm.roles["assistant"].model, "claude-sonnet-5-5");
        assert_eq!(c.store.path, PathBuf::from("data/jeeves.db"));
        assert!(c.tools.web_search);
    }

    #[test]
    fn partial_roles_keep_other_defaults() {
        let c = Config::from_toml(
            r#"
            [llm.roles.assistant]
            model = "claude-opus-5-5"
            effort = "high"
            max_tokens = 8000

            [policy]
            sensitive = "deny"
            "#,
        )
        .unwrap();
        assert_eq!(c.llm.roles["assistant"].model, "claude-opus-5-5");
        assert!(!c.llm.roles["assistant"].fallbacks);
        assert_eq!(c.llm.roles["triage"].model, "claude-haiku-5-5");
        assert_eq!(c.policy.sensitive, Decision::Deny);
        assert_eq!(c.policy.destructive, Decision::Confirm);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(Config::from_toml("[llm]\nmodel = \"x\"").is_err());
        assert!(
            Config::from_toml("[llm.roles.x]\nmodel=\"m\"\neffort=\"huge\"\nmax_tokens=1").is_err()
        );
    }

    #[test]
    fn location_json_skips_missing_fields() {
        let loc = UserLocation {
            city: Some("Austin".into()),
            country: Some("US".into()),
            ..Default::default()
        };
        assert_eq!(
            loc.to_api_json(),
            json!({"type": "approximate", "city": "Austin", "country": "US"})
        );
    }

    #[test]
    fn matrix_section_with_defaults() {
        let c = Config::from_toml(
            r#"
            [matrix]
            homeserver_url = "https://matrix.example.org"
            user_id = "@jeeves:example.org"
            allowed_users = ["@me:example.org"]
            "#,
        )
        .unwrap();
        let m = c.matrix.unwrap();
        assert_eq!(m.password_env, "JEEVES_MATRIX_PASSWORD");
        assert_eq!(m.state_dir, PathBuf::from("data/matrix"));
        assert_eq!(c.chat.router_role, "triage");
        assert!(Config::from_toml("[matrix]\nuser_id = \"x\"").is_err());
    }

    #[test]
    fn defaults_round_trip_through_toml() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        let back = Config::from_toml(&text).unwrap();
        assert_eq!(back.llm.roles, default_roles());
    }
}
