//! Home Assistant tools: find entities, read state, call services, and
//! create `jeeves_` automations. HA's long-lived token has full access, so
//! every call is classified here (see `policy`) and passes the policy gate.

pub mod client;
pub mod events;
pub mod index;
pub mod policy;
pub mod rule_tools;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use jeeves_core::{HomeAssistantConfig, Tool, ToolClass, ToolContext, ToolRegistry};
use serde_json::{Map, Value, json};

pub use client::{ConfigKind, EntityState, HaClient};
pub use index::{Index, IndexedEntity};
use policy::{Classifier, max_class};

/// Prefix of the config ids of automations Jeeves creates.
pub const JEEVES_PREFIX: &str = "jeeves_";

struct Cached {
    index: Arc<Index>,
    /// When it was loaded; `None` after a change, so the next lookup reloads.
    loaded: Option<Instant>,
}

/// Connection to Home Assistant plus a cached entity index.
pub struct Ha {
    client: HaClient,
    confirm_entities: Vec<String>,
    refresh: Duration,
    cache: RwLock<Option<Cached>>,
}

impl Ha {
    pub fn new(client: HaClient, config: &HomeAssistantConfig) -> Self {
        Self {
            client,
            confirm_entities: config.confirm_entities.clone(),
            refresh: Duration::from_secs(config.index_refresh_secs),
            cache: RwLock::new(None),
        }
    }

    /// Connects using the URL and token from the environment. `None` when
    /// neither is set (Home Assistant is optional).
    pub fn from_env(config: &HomeAssistantConfig) -> Result<Option<Self>> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        match (var(&config.url_env), var(&config.token_env)) {
            (None, None) => Ok(None),
            (Some(url), Some(token)) => Ok(Some(Self::new(HaClient::new(&url, &token)?, config))),
            _ => bail!(
                "set both {} and {} to use Home Assistant",
                config.url_env,
                config.token_env
            ),
        }
    }

    pub fn client(&self) -> &HaClient {
        &self.client
    }

    /// The index as last loaded, however old. Used to classify calls.
    pub fn cached(&self) -> Option<Arc<Index>> {
        self.cache.read().unwrap().as_ref().map(|c| c.index.clone())
    }

    /// Marks the index stale after a change; it is kept for classification.
    pub fn invalidate(&self) {
        if let Some(c) = self.cache.write().unwrap().as_mut() {
            c.loaded = None;
        }
    }

    /// The index, reloaded when older than `index_refresh_secs`.
    pub async fn index(&self) -> Result<Arc<Index>> {
        if let Some(c) = self.cache.read().unwrap().as_ref()
            && c.loaded.is_some_and(|at| at.elapsed() < self.refresh)
        {
            return Ok(c.index.clone());
        }
        self.load().await
    }

    /// Loads states and areas from Home Assistant.
    pub async fn load(&self) -> Result<Arc<Index>> {
        let (states, areas) = tokio::join!(self.client.states(), self.client.entity_areas());
        let states = states?;
        let areas = areas.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read Home Assistant areas");
            Default::default()
        });
        let index = Arc::new(Index::build(states, &areas));
        *self.cache.write().unwrap() = Some(Cached {
            index: index.clone(),
            loaded: Some(Instant::now()),
        });
        Ok(index)
    }

    fn classify_service(&self, input: &Value) -> ToolClass {
        let Ok(call) = ServiceCall::parse(input) else {
            // The call will be refused anyway; never under-classify.
            return ToolClass::Sensitive;
        };
        let index = self.cached();
        let classifier = Classifier {
            index: index.as_deref(),
            confirm_entities: &self.confirm_entities,
        };
        classifier.service_call(
            &call.domain,
            &call.service,
            &call.entity_ids,
            call.other_targets,
        )
    }

    fn classify_actions(&self, actions: &Value) -> ToolClass {
        let index = self.cached();
        Classifier {
            index: index.as_deref(),
            confirm_entities: &self.confirm_entities,
        }
        .actions(actions)
    }
}

/// Sunrise and sunset from `sun.sun`, for sun-relative schedules.
#[async_trait]
impl jeeves_core::SunTimes for Ha {
    async fn next_event(
        &self,
        event: jeeves_core::SunEvent,
    ) -> Result<chrono::DateTime<chrono::Utc>> {
        let sun = self.client.state("sun.sun").await?;
        let key = match event {
            jeeves_core::SunEvent::Sunrise => "next_rising",
            jeeves_core::SunEvent::Sunset => "next_setting",
        };
        let text = sun
            .attr_str(key)
            .with_context(|| format!("sun.sun has no {key}"))?;
        Ok(chrono::DateTime::parse_from_rfc3339(text)
            .with_context(|| format!("sun.sun {key}: {text}"))?
            .with_timezone(&chrono::Utc))
    }
}

/// Registers the Home Assistant tools.
pub fn register(registry: &mut ToolRegistry, ha: Arc<Ha>) -> Result<()> {
    registry.register(Arc::new(FindEntities(ha.clone())))?;
    registry.register(Arc::new(GetState(ha.clone())))?;
    registry.register(Arc::new(CallService(ha.clone())))?;
    registry.register(Arc::new(GetAutomation(ha.clone())))?;
    registry.register(Arc::new(SaveAutomation(ha.clone())))?;
    registry.register(Arc::new(DeleteAutomation(ha)))?;
    Ok(())
}

fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_entity_id(s: &str) -> bool {
    s.split_once('.')
        .is_some_and(|(d, o)| is_name(d) && is_name(o))
}

/// Config ids go into a URL path; HA's own are digits, ours are names.
fn check_config_id(id: &str) -> Result<()> {
    if !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Ok(())
    } else {
        bail!("invalid automation id '{id}'")
    }
}

fn input_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// A validated `ha_call_service` input.
struct ServiceCall {
    domain: String,
    service: String,
    entity_ids: Vec<String>,
    /// Areas, devices, floors, labels or "all" are targeted.
    other_targets: bool,
    body: Map<String, Value>,
}

const OTHER_TARGETS: &[&str] = &["area_id", "device_id", "floor_id", "label_id"];

impl ServiceCall {
    fn parse(input: &Value) -> Result<Self> {
        let domain = input_str(input, "domain").context("domain is required")?;
        let service = input_str(input, "service").context("service is required")?;
        if !is_name(domain) || !is_name(service) {
            bail!("domain and service must be lowercase names like 'light' and 'turn_on'");
        }
        let entity_ids: Vec<String> = match input.get("entity_ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .context("entity_ids must be strings")
                })
                .collect::<Result<_>>()?,
            Some(_) => bail!("entity_ids must be a list"),
        };
        if let Some(bad) = entity_ids.iter().find(|id| !is_entity_id(id)) {
            bail!("'{bad}' is not an entity id; find it with ha_find_entities");
        }
        let body = match input.get("data") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => bail!("data must be an object"),
        };
        if body.contains_key("entity_id") || body.contains_key("target") {
            bail!("put entity ids in entity_ids, not in data");
        }
        let other_targets = OTHER_TARGETS.iter().any(|k| body.contains_key(*k));
        let mut body = body;
        if !entity_ids.is_empty() {
            body.insert("entity_id".into(), json!(entity_ids));
        }
        Ok(Self {
            domain: domain.to_string(),
            service: service.to_string(),
            entity_ids,
            other_targets,
            body,
        })
    }
}

/// Shortens long attribute values (lists of effects, pictures, ...).
fn trim_attributes(attrs: &Map<String, Value>) -> Map<String, Value> {
    const MAX: usize = 300;
    attrs
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "entity_picture" | "icon" | "supported_features"))
        .map(|(k, v)| {
            let text = v.to_string();
            let v = if text.len() > MAX {
                let cut: String = text.chars().take(MAX).collect();
                Value::String(format!("{cut}… (shortened)"))
            } else {
                v.clone()
            };
            (k.clone(), v)
        })
        .collect()
}

// ---------------------------------------------------------------- tools

pub struct FindEntities(pub Arc<Ha>);

#[async_trait]
impl Tool for FindEntities {
    fn name(&self) -> &str {
        "ha_find_entities"
    }

    fn description(&self) -> &str {
        "Find Home Assistant entities (lights, scenes, scripts, automations, sensors, media players, ...) \
         by words in their name, area or id. Always use this to get entity ids; never guess them. \
         With no arguments it returns an overview: areas, how many entities of each kind, and all \
         scenes, scripts and automations. Results include each entity's current state."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Words to match, e.g. \"bedroom lamp\". All words must match."},
                "domain": {"type": "string", "description": "Only this kind, e.g. \"light\", \"scene\", \"media_player\"."},
                "area": {"type": "string", "description": "Only entities in an area whose name contains this, e.g. \"den\"."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Default 25."}
            },
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    fn reads_private_data(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let index = self.0.index().await?;
        let query = input_str(&input, "query");
        let domain = input_str(&input, "domain");
        let area = input_str(&input, "area");
        if query.is_none() && domain.is_none() && area.is_none() {
            return Ok(overview(&index).to_string());
        }
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(25)
            .clamp(1, 100) as usize;
        let (hits, total) = index.search(query, domain, area, limit);
        let mut out = json!({ "total": total, "entities": hits });
        if total > hits.len() {
            out["note"] = json!(format!(
                "Showing {} of {total}; narrow the search.",
                hits.len()
            ));
        }
        if total == 0 {
            out["note"] = json!(
                "Nothing matched. Try fewer words, or call with no arguments for an overview."
            );
        }
        Ok(out.to_string())
    }
}

fn overview(index: &Index) -> Value {
    let mut domains: BTreeMap<&str, usize> = BTreeMap::new();
    let mut areas: BTreeMap<&str, usize> = BTreeMap::new();
    for e in index.iter() {
        *domains.entry(e.domain()).or_default() += 1;
        if let Some(a) = &e.area {
            *areas.entry(a.as_str()).or_default() += 1;
        }
    }
    let of = |domain: &str| -> Vec<&IndexedEntity> {
        index.iter().filter(|e| e.domain() == domain).collect()
    };
    json!({
        "areas": areas,
        "entity_counts": domains,
        "scenes": of("scene"),
        "scripts": of("script"),
        "automations": of("automation"),
        "note": "Use query, domain or area to list other entities."
    })
}

pub struct GetState(pub Arc<Ha>);

#[async_trait]
impl Tool for GetState {
    fn name(&self) -> &str {
        "ha_get_state"
    }

    fn description(&self) -> &str {
        "Read the current state and attributes of Home Assistant entities (brightness, temperature, \
         media playing, sunrise time from sun.sun, ...). Takes entity ids from ha_find_entities."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "entity_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 20}
            },
            "required": ["entity_ids"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    fn reads_private_data(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let ids: Vec<&str> = input
            .get("entity_ids")
            .and_then(Value::as_array)
            .context("entity_ids is required")?
            .iter()
            .filter_map(Value::as_str)
            .take(20)
            .collect();
        let index = self.0.cached();
        let mut out = Vec::new();
        for id in ids {
            if !is_entity_id(id) {
                out.push(json!({"entity_id": id, "error": "not an entity id"}));
                continue;
            }
            match self.0.client.state(id).await {
                Ok(s) => {
                    let area = index
                        .as_ref()
                        .and_then(|i| i.get(id))
                        .and_then(|e| e.area.clone());
                    out.push(json!({
                        "entity_id": s.entity_id,
                        "state": s.state,
                        "area": area,
                        "last_changed": s.last_changed,
                        "attributes": trim_attributes(&s.attributes),
                    }));
                }
                Err(e) => out.push(json!({"entity_id": id, "error": format!("{e:#}")})),
            }
        }
        Ok(Value::Array(out).to_string())
    }
}

pub struct CallService(pub Arc<Ha>);

#[async_trait]
impl Tool for CallService {
    fn name(&self) -> &str {
        "ha_call_service"
    }

    fn description(&self) -> &str {
        "Call a Home Assistant service (action) on entities, e.g. light.turn_on with \
         data {\"brightness_pct\": 40}, scene.turn_on, script.turn_on, media_player.media_pause, \
         cover.open_cover. Get entity ids from ha_find_entities first. Locks, alarms, garage doors \
         and some other devices need the user's confirmation; the result says if they declined."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "domain": {"type": "string", "description": "e.g. \"light\""},
                "service": {"type": "string", "description": "e.g. \"turn_on\""},
                "entity_ids": {"type": "array", "items": {"type": "string"}, "description": "Target entities."},
                "data": {"type": "object", "description": "Service data, e.g. {\"brightness_pct\": 40, \"transition\": 5}. Not entity ids."}
            },
            "required": ["domain", "service"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::Sensitive
    }

    fn classify(&self, input: &Value) -> ToolClass {
        self.0.classify_service(input)
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let call = ServiceCall::parse(&input)?;
        let changed = self
            .0
            .client
            .call_service(&call.domain, &call.service, &Value::Object(call.body))
            .await;
        self.0.invalidate();
        let changed = changed?;
        let states: Vec<Value> = changed
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|s| json!({"entity_id": s["entity_id"], "state": s["state"]}))
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({
            "ok": true,
            "changed": states,
            "note": "Devices can take a moment to report; use ha_get_state if the result matters."
        })
        .to_string())
    }
}

pub struct GetAutomation(pub Arc<Ha>);

#[async_trait]
impl Tool for GetAutomation {
    fn name(&self) -> &str {
        "ha_get_automation"
    }

    fn description(&self) -> &str {
        "Read an automation's configuration (triggers, conditions, actions) by its config id, as \
         listed by ha_find_entities. Automations Jeeves created have ids starting with \"jeeves_\"."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    fn reads_private_data(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let id = input_str(&input, "id").context("id is required")?;
        check_config_id(id)?;
        let config = self.0.client.get_config(ConfigKind::Automation, id).await?;
        Ok(config.to_string())
    }
}

pub struct SaveAutomation(pub Arc<Ha>);

/// "Bedroom sunrise!" -> "bedroom_sunrise"
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    out.trim_end_matches('_').chars().take(40).collect()
}

fn non_empty_array<'a>(input: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    match input.get(key).and_then(Value::as_array) {
        Some(a) if !a.is_empty() => Ok(a),
        _ => bail!("{key} must be a non-empty list"),
    }
}

#[async_trait]
impl Tool for SaveAutomation {
    fn name(&self) -> &str {
        "ha_save_automation"
    }

    fn description(&self) -> &str {
        "Create or update a Home Assistant automation. Use this for anything that should happen at \
         a time or on an event (e.g. lights before sunrise): HA runs it even when Jeeves is down. \
         Uses the modern format, e.g. triggers [{\"trigger\": \"sun\", \"event\": \"sunrise\", \
         \"offset\": \"-00:30:00\"}], actions [{\"action\": \"light.turn_on\", \"target\": \
         {\"entity_id\": \"light.bedroom\"}, \"data\": {\"transition\": 1800, \"brightness_pct\": 100}}]. \
         Leave id out to create a new one (Jeeves gives it an id starting with \"jeeves_\"); pass the id to \
         change an existing one. Changing automations Jeeves did not create needs the user's \
         confirmation, as do actions on locks, alarms and similar devices. Tell the user the alias and \
         what it will do."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Only to update an existing automation."},
                "alias": {"type": "string", "description": "Short name shown in Home Assistant."},
                "description": {"type": "string"},
                "triggers": {"type": "array", "items": {"type": "object"}},
                "conditions": {"type": "array", "items": {"type": "object"}},
                "actions": {"type": "array", "items": {"type": "object"}},
                "mode": {"type": "string", "enum": ["single", "restart", "queued", "parallel"]}
            },
            "required": ["alias", "triggers", "actions"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::ReversibleWrite
    }

    fn classify(&self, input: &Value) -> ToolClass {
        let actions = self
            .0
            .classify_actions(input.get("actions").unwrap_or(&Value::Null));
        match input_str(input, "id") {
            Some(id) if !id.starts_with(JEEVES_PREFIX) => {
                max_class(actions, ToolClass::Destructive)
            }
            _ => actions,
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let alias = input_str(&input, "alias").context("alias is required")?;
        let triggers = non_empty_array(&input, "triggers")?;
        let actions = non_empty_array(&input, "actions")?;
        let conditions = input
            .get("conditions")
            .cloned()
            .unwrap_or_else(|| json!([]));
        if !conditions.is_array() {
            bail!("conditions must be a list");
        }
        let (id, created) = match input_str(&input, "id") {
            Some(id) => (id.to_string(), false),
            None => {
                let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
                let name = slug(alias);
                // "Jeeves test" -> "test", not "jeeves_jeeves_test".
                let name = name
                    .strip_prefix(JEEVES_PREFIX)
                    .map(str::to_string)
                    .unwrap_or(name);
                let name = if name.is_empty() {
                    "automation".to_string()
                } else {
                    name
                };
                (format!("{JEEVES_PREFIX}{name}_{stamp}"), true)
            }
        };
        check_config_id(&id)?;
        let description = input_str(&input, "description").unwrap_or("Created by Jeeves.");
        let config = json!({
            "id": id,
            "alias": alias,
            "description": description,
            "triggers": triggers,
            "conditions": conditions,
            "actions": actions,
            "mode": input_str(&input, "mode").unwrap_or("single"),
        });
        let saved = self
            .0
            .client
            .save_config(ConfigKind::Automation, &id, &config)
            .await;
        self.0.invalidate();
        saved?;
        Ok(json!({
            "ok": true,
            "id": id,
            "alias": alias,
            "created": created,
        })
        .to_string())
    }
}

pub struct DeleteAutomation(pub Arc<Ha>);

#[async_trait]
impl Tool for DeleteAutomation {
    fn name(&self) -> &str {
        "ha_delete_automation"
    }

    fn description(&self) -> &str {
        "Delete a Home Assistant automation by config id. Deleting one Jeeves did not create (id not \
         starting with \"jeeves_\") needs the user's confirmation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::Destructive
    }

    fn classify(&self, input: &Value) -> ToolClass {
        match input_str(input, "id") {
            Some(id) if id.starts_with(JEEVES_PREFIX) => ToolClass::ReversibleWrite,
            _ => ToolClass::Destructive,
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String> {
        let id = input_str(&input, "id").context("id is required")?;
        check_config_id(id)?;
        let deleted = self
            .0
            .client
            .delete_config(ConfigKind::Automation, id)
            .await;
        self.0.invalidate();
        deleted?;
        Ok(json!({"ok": true, "deleted": id}).to_string())
    }
}
