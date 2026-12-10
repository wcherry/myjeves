//! Tools to make and manage home rules (see `jeeves_core::rules`). Offered
//! only to users who may use Home Assistant.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Local};
use jeeves_core::scheduler::SCHEDULE_SOURCE;
use jeeves_core::{
    HomeRules, NewRule, RULE_SOURCE, RuleAction, RulePatch, RuleView, Tool, ToolClass, ToolContext,
    ToolRegistry, Trigger,
};
use serde_json::{Value, json};

use crate::Ha;

pub fn register(registry: &mut ToolRegistry, ha: Arc<Ha>, rules: Arc<HomeRules>) -> Result<()> {
    registry.register(Arc::new(CreateRule {
        ha: ha.clone(),
        rules: rules.clone(),
    }))?;
    registry.register(Arc::new(ListRules(rules.clone())))?;
    registry.register(Arc::new(UpdateRule {
        ha,
        rules: rules.clone(),
    }))?;
    registry.register(Arc::new(DeleteRule(rules)))?;
    Ok(())
}

/// Runs nobody asked for in person can't make or change rules.
fn refuse_unattended(ctx: &ToolContext) -> Result<()> {
    if ctx.source == SCHEDULE_SOURCE || ctx.source == RULE_SOURCE {
        bail!("scheduled runs and rule runs can't create or change rules");
    }
    Ok(())
}

fn local(t: &str) -> String {
    DateTime::parse_from_rfc3339(t)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%a %b %-d, %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| t.to_string())
}

fn summary(view: &RuleView) -> Value {
    let r = &view.row;
    let mut out = json!({
        "id": r.id,
        "title": r.title,
        "when": view.describe(),
        "trigger": view.trigger,
        "enabled": r.enabled,
        "cooldown_minutes": r.cooldown_minutes,
        "fired": r.fire_count,
        "last_fired": r.last_fired_at.as_deref().map(local),
        "last_message": r.last_message,
    });
    match &view.action {
        RuleAction::Notify(m) => out["notify"] = json!(m),
        RuleAction::Agent(t) => out["task"] = json!(t),
    }
    out
}

fn text(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn action(input: &Value) -> Result<Option<RuleAction>> {
    match (text(input, "notify"), text(input, "task")) {
        (Some(_), Some(_)) => bail!("give either notify or task, not both"),
        (Some(m), None) => Ok(Some(RuleAction::Notify(m))),
        (None, Some(t)) => Ok(Some(RuleAction::Agent(t))),
        (None, None) => Ok(None),
    }
}

fn cooldown(input: &Value) -> Result<Option<u32>> {
    match input.get("cooldown_minutes") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .context("cooldown_minutes must be a whole number of minutes"),
    }
}

/// Checks the entities exist and says what each one is now.
async fn current(ha: &Ha, trigger: &Trigger) -> Result<Value> {
    let index = ha.index().await?;
    let mut out = Vec::new();
    for e in &trigger.entities {
        let Some(entity) = index.get(e) else {
            bail!("Home Assistant has no entity '{e}'; look it up with ha_find_entities");
        };
        // The attribute isn't in the index; read the full state for it.
        let value = match &trigger.attribute {
            None => Some(entity.state.clone()),
            Some(_) => trigger.value_of(&ha.client().state(e).await?.snapshot()),
        };
        out.push(json!({
            "entity_id": e,
            "name": entity.name,
            "now": value,
            "matches_now": trigger.matches(value.as_deref()),
        }));
    }
    Ok(json!(out))
}

const TRIGGER_DESCRIPTION: &str = "When it fires. {\"entity_id\": one id or a list (each watched on its own), \
    then exactly one of \"state\" (a value or list: fires when it becomes one of them), \"not_state\" \
    (fires when it becomes anything else, ignoring unavailable/unknown), or \"above\"/\"below\" (numbers; \
    both make a range). Optional: \"attribute\" (compare an attribute instead of the state), \
    \"for_minutes\" (must hold this long first), \"between\": {\"from\": \"22:00\", \"to\": \"06:00\"} \
    (home's local time; may pass midnight). Use the exact entity ids and state values Home Assistant \
    uses (check with ha_find_entities / ha_get_state).}";

pub struct CreateRule {
    pub ha: Arc<Ha>,
    pub rules: Arc<HomeRules>,
}

#[async_trait]
impl Tool for CreateRule {
    fn name(&self) -> &str {
        "ha_rule_create"
    }

    fn description(&self) -> &str {
        "Create a home rule: Jeeves watches Home Assistant and tells the user, or acts, when something \
         happens. Examples: \"tell me when the printer finishes\" (the print status becomes finish), \
         \"if the garage door is open for 10 minutes after 10pm, let me know\" (state open, \
         for_minutes 10, between 22:00 and 06:00: it also fires at 22:00 if the door was left open \
         earlier), \"warn me when a battery drops below 15%\". A rule fires when its condition becomes \
         true, again only after it was false in between, and not within the cooldown.\n\
         Give \"notify\" (a notification text; {name}, {state} and {entity_id} are filled in; free) \
         for alerts. Give \"task\" instead only when each firing needs judgment or other tools \
         (\"check the camera and tell me if the print failed\"): it starts the assistant, costs a model \
         run each time and is capped per day; actions on locks and similar still need the user's OK.\n\
         For device-to-device reactions that need no message or judgment (motion turns a light on), \
         create a Home Assistant automation instead: HA runs it even when Jeeves is down.\n\
         Find the entity ids first. The result says each entity's value now and whether it already \
         matches: a rule doesn't fire for what is already true when it is made, so tell the user."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "Short name, e.g. \"Garage left open\"; the notification's title."},
                "trigger": {"type": "object", "description": TRIGGER_DESCRIPTION},
                "notify": {"type": "string", "description": "Notification text, e.g. \"{name} has been open for 10 minutes.\""},
                "task": {"type": "string", "description": "Instead of notify: what the assistant should do each time, as a full request."},
                "cooldown_minutes": {"type": "integer", "description": "Quiet time after firing (default 15; at least 1, and at least 5 with a task)."}
            },
            "required": ["title", "trigger"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::ReversibleWrite
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        refuse_unattended(ctx)?;
        let title = text(&input, "title").context("title is required")?;
        let trigger = Trigger::from_value(input.get("trigger").context("trigger is required")?)?;
        let action = action(&input)?.context("give notify (a message) or task")?;
        let now = current(&self.ha, &trigger).await?;
        let view = self.rules.create(
            &ctx.user_id,
            NewRule {
                title,
                trigger,
                action,
                cooldown_minutes: cooldown(&input)?,
                created_by_job: Some(ctx.job_id.clone()),
            },
        )?;
        let mut out = summary(&view);
        out["entities_now"] = now;
        Ok(out.to_string())
    }
}

pub struct ListRules(pub Arc<HomeRules>);

#[async_trait]
impl Tool for ListRules {
    fn name(&self) -> &str {
        "ha_rule_list"
    }

    fn description(&self) -> &str {
        "List the user's home rules (what each watches, what it does, when it last fired)."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    async fn call(&self, _input: Value, ctx: &ToolContext) -> Result<String> {
        let rules = self.0.list(&ctx.user_id)?;
        Ok(json!({"rules": rules.iter().map(summary).collect::<Vec<_>>()}).to_string())
    }
}

pub struct UpdateRule {
    pub ha: Arc<Ha>,
    pub rules: Arc<HomeRules>,
}

#[async_trait]
impl Tool for UpdateRule {
    fn name(&self) -> &str {
        "ha_rule_update"
    }

    fn description(&self) -> &str {
        "Change a home rule by id: any of title, trigger (replaced whole), notify or task, \
         cooldown_minutes, or enabled (false pauses it)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "title": {"type": "string"},
                "trigger": {"type": "object", "description": TRIGGER_DESCRIPTION},
                "notify": {"type": "string"},
                "task": {"type": "string"},
                "cooldown_minutes": {"type": "integer"},
                "enabled": {"type": "boolean"}
            },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::ReversibleWrite
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        refuse_unattended(ctx)?;
        let id = text(&input, "id").context("id is required")?;
        let trigger = input.get("trigger").map(Trigger::from_value).transpose()?;
        let now = match &trigger {
            Some(t) => Some(current(&self.ha, t).await?),
            None => None,
        };
        let view = self.rules.update(
            &ctx.user_id,
            &id,
            RulePatch {
                title: text(&input, "title"),
                trigger,
                action: action(&input)?,
                cooldown_minutes: cooldown(&input)?,
                enabled: input.get("enabled").and_then(Value::as_bool),
            },
        )?;
        let mut out = summary(&view);
        if let Some(now) = now {
            out["entities_now"] = now;
        }
        Ok(out.to_string())
    }
}

pub struct DeleteRule(pub Arc<HomeRules>);

#[async_trait]
impl Tool for DeleteRule {
    fn name(&self) -> &str {
        "ha_rule_delete"
    }

    fn description(&self) -> &str {
        "Delete a home rule by id."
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
        ToolClass::ReversibleWrite
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        refuse_unattended(ctx)?;
        let id = text(&input, "id").context("id is required")?;
        if !self.0.delete(&ctx.user_id, &id)? {
            bail!("no rule with that id");
        }
        Ok(json!({"ok": true, "deleted": id}).to_string())
    }
}
