//! Home rules: react when Home Assistant changes. "Tell me when the
//! printer finishes", "if the garage door is open for 10 minutes after
//! 10pm, let me know".
//!
//! A rule watches one or more entities. Its condition is a state (or an
//! attribute, or a number above/below a limit), optionally held for some
//! minutes, optionally only within a daily time window. The rule fires when
//! the condition *becomes* true for an entity, and can fire again for that
//! entity only after it was false in between and the cooldown has passed.
//!
//! Firing either sends a notification (`notify`, no model call) or starts a
//! job (`agent`) that can look around and act, with the usual confirmations.
//! The Home Assistant event stream (in `jeeves-ha`) feeds the [`Engine`];
//! the [`RuleRunner`] acts on what it reports.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::agent::JobKind;
use crate::config::Config;
use crate::dispatch::{Dispatcher, Start};
use crate::notify::{Notice, Notifier};
use crate::policy::Confirmer;
use crate::store::{RuleRow, Store};

/// Source recorded on jobs that rules start.
pub const RULE_SOURCE: &str = "rule";

const MAX_ENTITIES: usize = 20;
const MAX_VALUES: usize = 20;
const MAX_TITLE: usize = 120;
const MAX_BODY: usize = 2000;
/// Every rule waits at least this long between firings: devices flap
/// (a light reported on, off, on within a second).
pub const MIN_COOLDOWN: u32 = 1;
/// Rules that start the assistant wait at least this long between firings.
pub const MIN_AGENT_COOLDOWN: u32 = 5;
const MAX_COOLDOWN: u32 = 7 * 24 * 60;
/// Earlier firings of the same rule an agent run sees.
const AGENT_HISTORY: (usize, u32) = (3, 24 * 7);

/// States that mean "Home Assistant doesn't know". They match only when a
/// rule asks for them by name.
fn is_unavailable(v: &str) -> bool {
    v.eq_ignore_ascii_case("unavailable") || v.eq_ignore_ascii_case("unknown")
}

fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A string or a list of strings (numbers and booleans are accepted too).
fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let value = Value::deserialize(d)?;
    let items = match value {
        Value::Array(items) => items,
        other => vec![other],
    };
    items
        .iter()
        .map(|v| {
            value_text(v)
                .ok_or_else(|| serde::de::Error::custom("expected a string or a list of strings"))
        })
        .collect()
}

/// A daily time window in the home's local time; it may run past midnight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub from: String,
    pub to: String,
}

fn parse_hm(t: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(t.trim(), "%H:%M")
        .with_context(|| format!("'{t}' is not a time like 22:00"))
}

impl Window {
    pub fn contains(&self, now: NaiveTime) -> bool {
        let (Ok(from), Ok(to)) = (parse_hm(&self.from), parse_hm(&self.to)) else {
            return false;
        };
        if from <= to {
            from <= now && now < to
        } else {
            now >= from || now < to
        }
    }
}

/// When a rule fires. As JSON (what the tools take):
/// `{"entity_id": "cover.garage_door", "state": "open", "for_minutes": 10,
///   "between": {"from": "22:00", "to": "06:00"}}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// Each entity is watched on its own.
    #[serde(rename = "entity_id", deserialize_with = "one_or_many")]
    pub entities: Vec<String>,
    /// Compare this attribute instead of the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    /// Matches when the value is one of these.
    #[serde(
        default,
        rename = "state",
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub states: Vec<String>,
    /// Matches when the value is none of these (and is known).
    #[serde(
        default,
        rename = "not_state",
        deserialize_with = "one_or_many",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub not_states: Vec<String>,
    /// Matches when the value is a number above this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above: Option<f64>,
    /// Matches when the value is a number below this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub below: Option<f64>,
    /// The condition must hold this long first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub for_minutes: u32,
    /// Only fire within this daily window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub between: Option<Window>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

pub fn is_entity_id(s: &str) -> bool {
    let name = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    s.split_once('.').is_some_and(|(d, o)| name(d) && name(o))
}

impl Trigger {
    pub fn from_json(text: &str) -> Result<Self> {
        serde_json::from_str(text).with_context(|| format!("bad rule trigger {text}"))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("trigger serializes")
    }

    /// Reads a tool's `trigger` object.
    pub fn from_value(value: &Value) -> Result<Self> {
        let trigger: Self = serde_json::from_value(value.clone()).map_err(|e| {
            anyhow::anyhow!(
                "invalid trigger ({e}). Example: {{\"entity_id\":\"cover.garage_door\",\
                 \"state\":\"open\",\"for_minutes\":10,\"between\":{{\"from\":\"22:00\",\"to\":\"06:00\"}}}}"
            )
        })?;
        trigger.validate()?;
        Ok(trigger)
    }

    pub fn validate(&self) -> Result<()> {
        if self.entities.is_empty() || self.entities.len() > MAX_ENTITIES {
            bail!("a rule watches 1 to {MAX_ENTITIES} entities");
        }
        for e in &self.entities {
            if !is_entity_id(e) {
                bail!("'{e}' is not an entity id like cover.garage_door");
            }
        }
        if let Some(a) = &self.attribute
            && (a.trim().is_empty() || a.len() > 100)
        {
            bail!("attribute must be an attribute name");
        }
        let numeric = self.above.is_some() || self.below.is_some();
        let groups = [
            !self.states.is_empty(),
            !self.not_states.is_empty(),
            numeric,
        ];
        match groups.iter().filter(|g| **g).count() {
            0 => bail!("say what to look for: state, not_state, or above/below"),
            1 => {}
            _ => bail!("use only one of state, not_state, or above/below"),
        }
        for list in [&self.states, &self.not_states] {
            if list.len() > MAX_VALUES || list.iter().any(|v| v.is_empty() || v.len() > 100) {
                bail!("give at most {MAX_VALUES} non-empty values");
            }
        }
        if let (Some(a), Some(b)) = (self.above, self.below)
            && a >= b
        {
            bail!("with both, above must be lower than below (a range)");
        }
        if self.above.is_some_and(|v| !v.is_finite()) || self.below.is_some_and(|v| !v.is_finite())
        {
            bail!("above and below must be numbers");
        }
        if self.for_minutes > 24 * 60 {
            bail!("for_minutes is at most a day (1440)");
        }
        if let Some(w) = &self.between {
            let (from, to) = (parse_hm(&w.from)?, parse_hm(&w.to)?);
            if from == to {
                bail!("the time window is empty: from and to are the same");
            }
        }
        Ok(())
    }

    /// The value the rule compares: the attribute, or the state.
    pub fn value_of(&self, s: &EntitySnapshot) -> Option<String> {
        match &self.attribute {
            Some(a) => s.attributes.get(a).and_then(value_text),
            None => Some(s.state.clone()),
        }
    }

    /// Whether a value meets the condition (time aside).
    pub fn matches(&self, value: Option<&str>) -> bool {
        let Some(v) = value.map(str::trim) else {
            return false;
        };
        if !self.states.is_empty() {
            return self.states.iter().any(|s| s.eq_ignore_ascii_case(v));
        }
        if is_unavailable(v) {
            return false;
        }
        if !self.not_states.is_empty() {
            return !self.not_states.iter().any(|s| s.eq_ignore_ascii_case(v));
        }
        let Ok(n) = v.parse::<f64>() else {
            return false;
        };
        self.above.is_none_or(|a| n > a) && self.below.is_none_or(|b| n < b)
    }

    /// e.g. "cover.garage_door is open for 10 min, between 22:00 and 06:00".
    pub fn describe(&self) -> String {
        let what = match &self.attribute {
            Some(a) => format!("{} {a}", self.entities.join(" or ")),
            None => self.entities.join(" or "),
        };
        let cond = if !self.states.is_empty() {
            format!("is {}", self.states.join(" or "))
        } else if !self.not_states.is_empty() {
            format!("is not {}", self.not_states.join(" or "))
        } else {
            match (self.above, self.below) {
                (Some(a), Some(b)) => format!("is between {a} and {b}"),
                (Some(a), None) => format!("is above {a}"),
                (None, Some(b)) => format!("is below {b}"),
                (None, None) => "changes".into(),
            }
        };
        let mut out = format!("{what} {cond}");
        if self.for_minutes > 0 {
            out.push_str(&format!(" for {} min", self.for_minutes));
        }
        if let Some(w) = &self.between {
            out.push_str(&format!(", between {} and {}", w.from, w.to));
        }
        out
    }
}

/// What a rule does when it fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleAction {
    /// Send this notification. `{name}`, `{state}` and `{entity_id}` are
    /// filled in.
    Notify(String),
    /// Start the assistant with this task.
    Agent(String),
}

impl RuleAction {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Notify(_) => "notify",
            Self::Agent(_) => "agent",
        }
    }

    pub fn body(&self) -> &str {
        match self {
            Self::Notify(t) | Self::Agent(t) => t,
        }
    }

    pub fn from_row(row: &RuleRow) -> Self {
        match row.action.as_str() {
            "agent" => Self::Agent(row.body.clone()),
            _ => Self::Notify(row.body.clone()),
        }
    }
}

/// A rule as the tools and dashboard show it.
#[derive(Debug, Clone)]
pub struct RuleView {
    pub row: RuleRow,
    pub trigger: Option<Trigger>,
    pub action: RuleAction,
}

impl RuleView {
    pub fn new(row: RuleRow) -> Self {
        let trigger = Trigger::from_json(&row.trigger).ok();
        let action = RuleAction::from_row(&row);
        Self {
            row,
            trigger,
            action,
        }
    }

    pub fn describe(&self) -> String {
        self.trigger
            .as_ref()
            .map_or_else(|| "invalid rule".into(), Trigger::describe)
    }
}

/// One entity's state as Home Assistant reports it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EntitySnapshot {
    pub entity_id: String,
    pub state: String,
    pub attributes: Map<String, Value>,
    /// When the state (not the attributes) last changed.
    pub last_changed: Option<DateTime<Utc>>,
}

impl EntitySnapshot {
    pub fn name(&self) -> &str {
        self.attributes
            .get("friendly_name")
            .and_then(Value::as_str)
            .unwrap_or(&self.entity_id)
    }
}

/// A rule whose condition just became true for an entity.
#[derive(Debug, Clone, PartialEq)]
pub struct Firing {
    pub rule: RuleRow,
    pub entity_id: String,
    pub name: String,
    pub value: String,
    pub at: DateTime<Utc>,
}

struct Loaded {
    row: RuleRow,
    trigger: Trigger,
}

#[derive(Debug, Default, Clone, Copy)]
struct Track {
    /// Since when the value has matched; `None` while it doesn't.
    since: Option<DateTime<Utc>>,
    /// The whole condition (including time) held at the last check.
    active: bool,
}

/// Evaluates rules against entity states. Pure: no I/O, time is passed in.
#[derive(Default)]
pub struct Engine {
    rules: Vec<Loaded>,
    states: HashMap<String, EntitySnapshot>,
    tracks: HashMap<(String, String), Track>,
}

impl Engine {
    pub fn has_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether any rule watches this entity.
    pub fn watches(&self, entity_id: &str) -> bool {
        self.rules
            .iter()
            .any(|r| r.trigger.entities.iter().any(|e| e == entity_id))
    }

    pub fn state(&self, entity_id: &str) -> Option<&EntitySnapshot> {
        self.states.get(entity_id)
    }

    /// Replaces the rules. A rule that is new or whose trigger changed
    /// starts from the current states without firing: a door that is
    /// already open when the rule is made doesn't count as opening.
    pub fn set_rules(&mut self, rows: Vec<RuleRow>, now: DateTime<Utc>) {
        let old: HashMap<String, Trigger> = self
            .rules
            .drain(..)
            .map(|l| (l.row.id, l.trigger))
            .collect();
        let mut kept = std::mem::take(&mut self.tracks);
        for row in rows {
            let trigger = match Trigger::from_json(&row.trigger) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(rule = %row.id, error = %format!("{e:#}"), "skipping rule");
                    continue;
                }
            };
            let same = old.get(&row.id) == Some(&trigger);
            for entity in &trigger.entities {
                let key = (row.id.clone(), entity.clone());
                let track = match kept.remove(&key) {
                    Some(t) if same => t,
                    _ => {
                        let mut t = Track::default();
                        if let Some(s) = self.states.get(entity) {
                            t.since = matched_since(&trigger, s, now);
                            t.active = holds(&trigger, t.since, now);
                        }
                        t
                    }
                };
                self.tracks.insert(key, track);
            }
            self.rules.push(Loaded { row, trigger });
        }
    }

    /// Takes in a state. With `silent`, nothing fires (the first load after
    /// starting: those states aren't news).
    pub fn observe(
        &mut self,
        snapshot: EntitySnapshot,
        now: DateTime<Utc>,
        silent: bool,
    ) -> Vec<Firing> {
        let entity = snapshot.entity_id.clone();
        self.states.insert(entity.clone(), snapshot);
        let Self {
            rules,
            states,
            tracks,
        } = self;
        let snap = &states[&entity];
        let mut out = Vec::new();
        for rule in rules.iter() {
            if !rule.trigger.entities.contains(&entity) {
                continue;
            }
            let track = tracks
                .entry((rule.row.id.clone(), entity.clone()))
                .or_default();
            let value = rule.trigger.value_of(snap);
            if !rule.trigger.matches(value.as_deref()) {
                track.since = None;
            } else if track.since.is_none() {
                track.since = matched_since(&rule.trigger, snap, now);
            }
            if let Some(f) = step(rule, snap, track, now)
                && !silent
            {
                out.push(f);
            }
        }
        out
    }

    /// An entity that Home Assistant removed: it matches nothing.
    pub fn remove(&mut self, entity_id: &str) {
        self.states.remove(entity_id);
        for ((_, e), t) in self.tracks.iter_mut() {
            if e == entity_id {
                *t = Track::default();
            }
        }
    }

    /// Re-checks the time parts (held long enough, inside the window).
    pub fn tick(&mut self, now: DateTime<Utc>) -> Vec<Firing> {
        let Self {
            rules,
            states,
            tracks,
        } = self;
        let mut out = Vec::new();
        for rule in rules.iter() {
            for entity in &rule.trigger.entities {
                let (Some(snap), Some(track)) = (
                    states.get(entity),
                    tracks.get_mut(&(rule.row.id.clone(), entity.clone())),
                ) else {
                    continue;
                };
                out.extend(step(rule, snap, track, now));
            }
        }
        out
    }
}

/// When the value started matching, if it does: HA's `last_changed` for a
/// state (so "open for 10 min" counts time before Jeeves started), now for
/// an attribute.
fn matched_since(
    trigger: &Trigger,
    snap: &EntitySnapshot,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let value = trigger.value_of(snap);
    if !trigger.matches(value.as_deref()) {
        return None;
    }
    Some(match (&trigger.attribute, snap.last_changed) {
        (None, Some(changed)) if changed <= now => changed,
        _ => now,
    })
}

/// The whole condition: matching, for long enough, inside the window.
fn holds(trigger: &Trigger, since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let Some(since) = since else {
        return false;
    };
    if now - since < Duration::minutes(i64::from(trigger.for_minutes)) {
        return false;
    }
    trigger
        .between
        .as_ref()
        .is_none_or(|w| w.contains(now.with_timezone(&Local).time()))
}

/// Updates `track` and returns a firing when the condition became true.
fn step(
    rule: &Loaded,
    snap: &EntitySnapshot,
    track: &mut Track,
    now: DateTime<Utc>,
) -> Option<Firing> {
    let on = holds(&rule.trigger, track.since, now);
    let fire = on && !track.active;
    track.active = on;
    fire.then(|| Firing {
        rule: rule.row.clone(),
        entity_id: snap.entity_id.clone(),
        name: snap.name().to_string(),
        value: rule.trigger.value_of(snap).unwrap_or_default(),
        at: now,
    })
}

/// Fills `{name}`, `{state}` and `{entity_id}` into a message.
pub fn render(text: &str, f: &Firing) -> String {
    text.replace("{name}", &f.name)
        .replace("{state}", &f.value)
        .replace("{entity_id}", &f.entity_id)
}

#[derive(Debug, Clone)]
pub struct NewRule {
    pub title: String,
    pub trigger: Trigger,
    pub action: RuleAction,
    /// `None` uses the configured default.
    pub cooldown_minutes: Option<u32>,
    pub created_by_job: Option<String>,
}

/// Fields to change; `None` keeps the current value.
#[derive(Debug, Clone, Default)]
pub struct RulePatch {
    pub title: Option<String>,
    pub trigger: Option<Trigger>,
    pub action: Option<RuleAction>,
    pub cooldown_minutes: Option<u32>,
    pub enabled: Option<bool>,
}

/// Creates, changes and lists rules. Shared by the tools, the dashboard and
/// the event listener, which it tells about changes.
pub struct HomeRules {
    store: Arc<Store>,
    config: Arc<Config>,
    changed: tokio::sync::Notify,
}

impl HomeRules {
    pub fn new(store: Arc<Store>, config: Arc<Config>) -> Self {
        Self {
            store,
            config,
            changed: tokio::sync::Notify::new(),
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// Wakes when a rule was created, changed or deleted.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    fn touch(&self) {
        // One listener; a stored permit means no change is missed.
        self.changed.notify_one();
    }

    fn check(title: &str, action: &RuleAction, cooldown: u32) -> Result<()> {
        if title.trim().is_empty() || title.chars().count() > MAX_TITLE {
            bail!("the title is required (max {MAX_TITLE} characters)");
        }
        let body = action.body().trim();
        if body.is_empty() || body.chars().count() > MAX_BODY {
            bail!(
                "the {} is required (max {MAX_BODY} characters)",
                match action {
                    RuleAction::Notify(_) => "message",
                    RuleAction::Agent(_) => "task",
                }
            );
        }
        if !(MIN_COOLDOWN..=MAX_COOLDOWN).contains(&cooldown) {
            bail!("cooldown_minutes is from {MIN_COOLDOWN} to a week ({MAX_COOLDOWN})");
        }
        if matches!(action, RuleAction::Agent(_)) && cooldown < MIN_AGENT_COOLDOWN {
            bail!(
                "a rule that starts the assistant needs a cooldown of at least {MIN_AGENT_COOLDOWN} minutes"
            );
        }
        Ok(())
    }

    fn owned(&self, user_id: &str, id: &str) -> Result<Option<RuleRow>> {
        Ok(self.store.rule(id)?.filter(|r| r.user_id == user_id))
    }

    pub fn create(&self, user_id: &str, new: NewRule) -> Result<RuleView> {
        let cfg = &self.config.rules;
        let cooldown = match (new.cooldown_minutes, &new.action) {
            (Some(c), _) => c,
            (None, RuleAction::Agent(_)) => cfg.default_cooldown_minutes.max(MIN_AGENT_COOLDOWN),
            (None, RuleAction::Notify(_)) => cfg.default_cooldown_minutes.max(MIN_COOLDOWN),
        };
        Self::check(&new.title, &new.action, cooldown)?;
        new.trigger.validate()?;
        if self.store.count_rules(user_id)? >= cfg.max_rules {
            bail!(
                "there are already {} rules (the maximum); delete one first",
                cfg.max_rules
            );
        }
        let row = RuleRow {
            id: uuid::Uuid::now_v7().to_string(),
            user_id: user_id.to_string(),
            title: new.title.trim().to_string(),
            trigger: new.trigger.to_json(),
            action: new.action.kind().to_string(),
            body: new.action.body().trim().to_string(),
            cooldown_minutes: cooldown,
            enabled: true,
            created_at: Utc::now().to_rfc3339(),
            created_by_job: new.created_by_job,
            ..Default::default()
        };
        self.store.create_rule(&row)?;
        self.touch();
        Ok(RuleView::new(row))
    }

    pub fn update(&self, user_id: &str, id: &str, patch: RulePatch) -> Result<RuleView> {
        let mut row = self.owned(user_id, id)?.context("no rule with that id")?;
        if let Some(t) = patch.title {
            row.title = t.trim().to_string();
        }
        if let Some(trigger) = patch.trigger {
            trigger.validate()?;
            row.trigger = trigger.to_json();
        }
        if let Some(action) = patch.action {
            row.action = action.kind().to_string();
            row.body = action.body().trim().to_string();
        }
        if let Some(c) = patch.cooldown_minutes {
            row.cooldown_minutes = c;
        }
        if let Some(e) = patch.enabled {
            row.enabled = e;
        }
        Self::check(
            &row.title,
            &RuleAction::from_row(&row),
            row.cooldown_minutes,
        )?;
        self.store.update_rule(&row)?;
        self.touch();
        Ok(RuleView::new(row))
    }

    pub fn delete(&self, user_id: &str, id: &str) -> Result<bool> {
        if self.owned(user_id, id)?.is_none() {
            return Ok(false);
        }
        let deleted = self.store.delete_rule(id)?;
        self.touch();
        Ok(deleted)
    }

    pub fn get(&self, user_id: &str, id: &str) -> Result<Option<RuleView>> {
        Ok(self.owned(user_id, id)?.map(RuleView::new))
    }

    pub fn list(&self, user_id: &str) -> Result<Vec<RuleView>> {
        Ok(self
            .store
            .rules(user_id)?
            .into_iter()
            .map(RuleView::new)
            .collect())
    }

    /// The rules the listener should watch.
    pub fn live(&self) -> Result<Vec<RuleRow>> {
        self.store.live_rules()
    }
}

/// What came of a firing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fired {
    Notified,
    /// A job started; its id.
    Started(String),
    /// Not acted on, and why.
    Skipped(&'static str),
}

/// Acts on firings: checks the rule is still on and out of its cooldown,
/// then notifies or starts a job.
pub struct RuleRunner {
    rules: Arc<HomeRules>,
    dispatcher: Arc<Dispatcher>,
    confirmer: Arc<dyn Confirmer>,
    notifier: Option<Arc<dyn Notifier>>,
}

impl RuleRunner {
    pub fn new(
        rules: Arc<HomeRules>,
        dispatcher: Arc<Dispatcher>,
        confirmer: Arc<dyn Confirmer>,
        notifier: Option<Arc<dyn Notifier>>,
    ) -> Self {
        Self {
            rules,
            dispatcher,
            confirmer,
            notifier,
        }
    }

    pub fn rules(&self) -> &Arc<HomeRules> {
        &self.rules
    }

    pub fn fire(&self, f: &Firing) -> Result<Fired> {
        let store = self.rules.store();
        let Some(row) = store.rule(&f.rule.id)? else {
            return Ok(Fired::Skipped("deleted"));
        };
        if !row.enabled {
            return Ok(Fired::Skipped("paused"));
        }
        let allowed = store
            .user(&row.user_id)?
            .is_some_and(|u| u.status == "active" && u.ha_allowed);
        if !allowed {
            return Ok(Fired::Skipped("account can't use Home Assistant"));
        }
        let last = row
            .last_fired_at
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        if last.is_some_and(|t| {
            f.at - t.with_timezone(&Utc) < Duration::minutes(i64::from(row.cooldown_minutes))
        }) {
            return Ok(Fired::Skipped("cooldown"));
        }
        let at = f.at.to_rfc3339();
        match RuleAction::from_row(&row) {
            RuleAction::Notify(text) => {
                let message = render(&text, f);
                store.rule_fired(&row.id, &at, &message, None)?;
                if let Some(n) = &self.notifier {
                    n.notify(Notice::RuleFired {
                        rule_id: row.id.clone(),
                        user_id: row.user_id.clone(),
                        title: row.title.clone(),
                        message,
                    });
                }
                Ok(Fired::Notified)
            }
            RuleAction::Agent(task) => {
                let midnight = Local
                    .from_local_datetime(
                        &f.at
                            .with_timezone(&Local)
                            .date_naive()
                            .and_time(NaiveTime::MIN),
                    )
                    .earliest()
                    .map_or(f.at, |t| t.with_timezone(&Utc));
                let today =
                    store.count_jobs_from(&row.user_id, RULE_SOURCE, &midnight.to_rfc3339())?;
                if today >= self.rules.config().rules.max_agent_runs_per_day {
                    return Ok(Fired::Skipped("daily limit of assistant runs reached"));
                }
                let trigger = Trigger::from_json(&row.trigger)?;
                let dispatched = self.dispatcher.start(
                    Start {
                        user_id: row.user_id.clone(),
                        prompt: agent_prompt(&row, &trigger, f, &task),
                        source: RULE_SOURCE.into(),
                        conversation: format!("rule:{}", row.id),
                        kind: JobKind::Interactive,
                        title: row.title.clone(),
                        schedule_id: None,
                        retry_of: None,
                        history: Some(AGENT_HISTORY),
                    },
                    self.confirmer.clone(),
                )?;
                let what = format!("{} is {}", f.name, f.value);
                store.rule_fired(&row.id, &at, &what, Some(&dispatched.job_id))?;
                Ok(Fired::Started(dispatched.job_id))
            }
        }
    }

    /// Acts on firings, logging what happened.
    pub fn fire_all(&self, firings: Vec<Firing>) {
        for f in firings {
            match self.fire(&f) {
                Ok(Fired::Skipped(why)) => {
                    tracing::info!(rule = %f.rule.id, entity = %f.entity_id, why, "rule fired; not acted on")
                }
                Ok(done) => {
                    tracing::info!(rule = %f.rule.id, entity = %f.entity_id, value = %f.value, ?done, "rule fired")
                }
                Err(e) => {
                    tracing::error!(rule = %f.rule.id, error = %format!("{e:#}"), "rule failed")
                }
            }
        }
    }
}

fn agent_prompt(row: &RuleRow, trigger: &Trigger, f: &Firing, task: &str) -> String {
    format!(
        "Home rule \"{}\" fired at {}: {} ({}) is {}. The rule: {}.\n\
         Nobody asked in person. Do the task and write a short result as your final answer; it \
         is sent to the user's phone. Actions that need confirmation wait for the user's OK in \
         the app and are declined if nobody answers.\n\nTask: {}",
        row.title,
        f.at.with_timezone(&Local).format("%H:%M"),
        f.name,
        f.entity_id,
        f.value,
        trigger.describe(),
        task
    )
}

#[cfg(test)]
mod tests;
