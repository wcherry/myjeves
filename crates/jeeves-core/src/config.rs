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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    fn defaults_round_trip_through_toml() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        let back = Config::from_toml(&text).unwrap();
        assert_eq!(back.llm.roles, default_roles());
    }
}
