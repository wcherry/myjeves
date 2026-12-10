//! Home Assistant REST API client. Only what Jeeves needs: states, areas
//! (through the template API, so no WebSocket), service calls, and the
//! automation and script config APIs.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Deserialize)]
pub struct EntityState {
    pub entity_id: String,
    pub state: String,
    #[serde(default)]
    pub attributes: serde_json::Map<String, Value>,
    #[serde(default)]
    pub last_changed: Option<String>,
}

impl EntityState {
    pub fn domain(&self) -> &str {
        self.entity_id.split('.').next().unwrap_or("")
    }

    pub fn attr_str(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).and_then(Value::as_str)
    }

    pub fn friendly_name(&self) -> &str {
        self.attr_str("friendly_name").unwrap_or(&self.entity_id)
    }

    /// The state as the home rules see it.
    pub fn snapshot(self) -> jeeves_core::EntitySnapshot {
        let last_changed = self
            .last_changed
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        jeeves_core::EntitySnapshot {
            entity_id: self.entity_id,
            state: self.state,
            attributes: self.attributes,
            last_changed,
        }
    }
}

/// Which config API: automations or scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    Automation,
    Script,
}

impl ConfigKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Automation => "automation",
            Self::Script => "script",
        }
    }
}

/// Renders `{entity_id: area name}` for every entity that has an area.
const AREAS_TEMPLATE: &str = "{% set ns = namespace(m={}) %}{% for s in states %}{% set a = area_name(s.entity_id) %}{% if a %}{% set ns.m = dict(ns.m, **{s.entity_id: a}) %}{% endif %}{% endfor %}{{ ns.m | tojson }}";

pub struct HaClient {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl HaClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let base = base_url.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            bail!("Home Assistant URL must start with http:// or https:// (got '{base}')");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            base,
            token: token.trim().to_string(),
        })
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<reqwest::Response> {
        let resp = request
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("Home Assistant: {what}"))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| body.chars().take(300).collect());
        match status.as_u16() {
            401 => bail!("Home Assistant rejected the token (401): check JEEVES_HA_TOKEN"),
            404 => bail!("Home Assistant: {what}: not found (404) {detail}"),
            code => bail!("Home Assistant: {what}: HTTP {code} {detail}"),
        }
    }

    /// The WebSocket API's address (`ws://…/api/websocket`).
    pub fn websocket_url(&self) -> String {
        let rest = self
            .base
            .strip_prefix("https://")
            .map(|r| format!("wss://{r}"))
            .or_else(|| {
                self.base
                    .strip_prefix("http://")
                    .map(|r| format!("ws://{r}"))
            })
            .unwrap_or_else(|| self.base.clone());
        format!("{rest}/api/websocket")
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub async fn states(&self) -> Result<Vec<EntityState>> {
        let resp = self
            .send(self.http.get(self.url("/api/states")), "listing states")
            .await?;
        resp.json().await.context("decoding states")
    }

    pub async fn state(&self, entity_id: &str) -> Result<EntityState> {
        let resp = self
            .send(
                self.http.get(self.url(&format!("/api/states/{entity_id}"))),
                &format!("reading {entity_id}"),
            )
            .await?;
        resp.json().await.context("decoding state")
    }

    /// Area name for each entity that has one.
    pub async fn entity_areas(&self) -> Result<HashMap<String, String>> {
        let resp = self
            .send(
                self.http
                    .post(self.url("/api/template"))
                    .json(&json!({ "template": AREAS_TEMPLATE })),
                "reading areas",
            )
            .await?;
        let text = resp.text().await?;
        serde_json::from_str(&text).context("decoding areas")
    }

    /// Calls a service. `data` holds the target (`entity_id`) and service
    /// data. Returns the states HA reports as changed.
    pub async fn call_service(&self, domain: &str, service: &str, data: &Value) -> Result<Value> {
        let resp = self
            .send(
                self.http
                    .post(self.url(&format!("/api/services/{domain}/{service}")))
                    .json(data),
                &format!("calling {domain}.{service}"),
            )
            .await?;
        Ok(resp.json().await.unwrap_or(Value::Null))
    }

    pub async fn get_config(&self, kind: ConfigKind, id: &str) -> Result<Value> {
        let resp = self
            .send(
                self.http
                    .get(self.url(&format!("/api/config/{}/config/{id}", kind.as_str()))),
                &format!("reading {} {id}", kind.as_str()),
            )
            .await?;
        resp.json().await.context("decoding config")
    }

    /// Creates or replaces an automation or script. HA reloads it.
    pub async fn save_config(&self, kind: ConfigKind, id: &str, config: &Value) -> Result<()> {
        self.send(
            self.http
                .post(self.url(&format!("/api/config/{}/config/{id}", kind.as_str())))
                .json(config),
            &format!("saving {} {id}", kind.as_str()),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_config(&self, kind: ConfigKind, id: &str) -> Result<()> {
        self.send(
            self.http
                .delete(self.url(&format!("/api/config/{}/config/{id}", kind.as_str()))),
            &format!("deleting {} {id}", kind.as_str()),
        )
        .await?;
        Ok(())
    }
}
