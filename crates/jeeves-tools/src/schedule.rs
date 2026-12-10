//! Tools to create and manage schedules: Jeeves's own recurring or one-off
//! work (digests, checks, reports), shown on the dashboard when it runs.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Local, Utc};
use jeeves_core::scheduler::SCHEDULE_SOURCE;
use jeeves_core::{
    JobKind, NewSchedule, SchedulePatch, ScheduleView, Schedules, Spec, Tool, ToolClass,
    ToolContext, ToolRegistry,
};
use serde_json::{Value, json};

pub fn register(registry: &mut ToolRegistry, schedules: Arc<Schedules>) -> Result<()> {
    registry.register(Arc::new(CreateSchedule(schedules.clone())))?;
    registry.register(Arc::new(ListSchedules(schedules.clone())))?;
    registry.register(Arc::new(UpdateSchedule(schedules.clone())))?;
    registry.register(Arc::new(DeleteSchedule(schedules)))?;
    Ok(())
}

/// Scheduled runs (and runs a home rule started) can't change schedules:
/// no runaway self-scheduling.
fn refuse_in_scheduled_run(ctx: &ToolContext) -> Result<()> {
    if ctx.source == SCHEDULE_SOURCE || ctx.source == jeeves_core::RULE_SOURCE {
        bail!("scheduled runs can't create or change schedules");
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

fn kind_label(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Interactive => "task",
        JobKind::Research => "research",
        JobKind::Watch => "watch",
    }
}

fn parse_kind(input: &Value) -> Result<Option<JobKind>> {
    match input.get("kind").and_then(Value::as_str) {
        None => Ok(None),
        Some("task") => Ok(Some(JobKind::Interactive)),
        Some("research") => Ok(Some(JobKind::Research)),
        Some("watch") => Ok(Some(JobKind::Watch)),
        Some(other) => bail!("kind must be \"task\", \"research\" or \"watch\", not \"{other}\""),
    }
}

fn str_field(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn summary(view: &ScheduleView) -> Value {
    let r = &view.row;
    json!({
        "id": r.id,
        "title": r.title,
        "when": view.describe(),
        "kind": kind_label(view.kind),
        "enabled": r.enabled,
        "next_run": r.next_run_at.as_deref().map(local),
        "last_run": r.last_run_at.as_deref().map(local),
        "last_status": r.last_status,
        "catch_up": r.catch_up,
        "prompt": r.prompt,
    })
}

async fn with_preview(schedules: &Schedules, view: &ScheduleView) -> Value {
    let mut out = summary(view);
    if let Some(spec) = &view.spec
        && view.row.enabled
        && let Ok(runs) = schedules.preview(spec, 3).await
    {
        out["next_runs"] = json!(
            runs.iter()
                .map(|t: &DateTime<Utc>| local(&t.to_rfc3339()))
                .collect::<Vec<_>>()
        );
    }
    out
}

const WHEN_SCHEMA_DESCRIPTION: &str = "When it runs, in the home's local time. One of: \
    {\"type\":\"cron\",\"cron\":\"0 7 * * 1-5\"} (minute hour day-of-month month day-of-week), \
    {\"type\":\"every\",\"minutes\":360}, {\"type\":\"once\",\"at\":\"2026-12-08T07:00\"}, \
    {\"type\":\"sun\",\"event\":\"sunrise\"|\"sunset\",\"offset_minutes\":-30}.";

pub struct CreateSchedule(pub Arc<Schedules>);

#[async_trait]
impl Tool for CreateSchedule {
    fn name(&self) -> &str {
        "schedule_create"
    }

    fn description(&self) -> &str {
        "Schedule Jeeves's own work to run later or repeatedly: a morning digest, a weekly check, \
         a report at a set time. Each run is a job whose answer appears on the dashboard and in the \
         Jeeves iPhone app, which gets a notification when it finishes. Not for device timing (lights at sunrise): create a Home \
         Assistant automation for that. Kinds:\n\
         - \"research\": searches the web, can't act.\n\
         - \"task\": can use every tool (Home Assistant, calendar, ...) but should not read web pages.\n\
         - \"watch\": a watcher for news (\"tell me when X has a new book or is speaking near me\"). \
         Each check searches the web and notifies the user only about items it hasn't reported \
         before; a check with nothing new stays silent. Check weekly (e.g. cron \"0 9 * * 1\") \
         unless the user asks for another frequency; daily is the most often allowed. The prompt \
         says what to look for and where (official site, feeds, event listings); \"near me\" uses \
         the user's home location.\n\
         Coaching and check-ins (\"a daily Hold'em exercise and ask how it went\") are \"task\" \
         schedules: each run reads today's step (e.g. from the Neutrino plan list), sends it, and asks \
         how the last one went. The user can reply to a run from the notification, the app or the \
         dashboard; replies join the schedule's conversation, so later runs see them and can adjust \
         the plan.\n\
         The prompt must stand on its own: it runs without this conversation. Check next_runs in \
         the result and tell the user when it will run."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "Short name, e.g. \"Morning digest\"."},
                "prompt": {"type": "string", "description": "What to do on each run, written as a full request."},
                "kind": {"type": "string", "enum": ["task", "research", "watch"]},
                "when": {"type": "object", "description": WHEN_SCHEMA_DESCRIPTION},
                "catch_up": {"type": "boolean", "description": "Run once when Jeeves comes back after missing a run (default true). False for things that only make sense on time."}
            },
            "required": ["title", "prompt", "kind", "when"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::ReversibleWrite
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        refuse_in_scheduled_run(ctx)?;
        let spec = Spec::from_value(input.get("when").context("when is required")?)?;
        let view = self
            .0
            .create(
                &ctx.user_id,
                NewSchedule {
                    title: str_field(&input, "title").context("title is required")?,
                    prompt: str_field(&input, "prompt").context("prompt is required")?,
                    kind: parse_kind(&input)?.context("kind is required")?,
                    spec,
                    catch_up: input
                        .get("catch_up")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    created_by_job: Some(ctx.job_id.clone()),
                },
            )
            .await?;
        Ok(with_preview(&self.0, &view).await.to_string())
    }
}

pub struct ListSchedules(pub Arc<Schedules>);

#[async_trait]
impl Tool for ListSchedules {
    fn name(&self) -> &str {
        "schedule_list"
    }

    fn description(&self) -> &str {
        "List Jeeves's schedules with their timing, next and last run, and status."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    fn reads_private_data(&self) -> bool {
        true
    }

    async fn call(&self, _input: Value, ctx: &ToolContext) -> Result<String> {
        let list: Vec<Value> = self.0.list(&ctx.user_id)?.iter().map(summary).collect();
        Ok(json!({ "schedules": list }).to_string())
    }
}

pub struct UpdateSchedule(pub Arc<Schedules>);

#[async_trait]
impl Tool for UpdateSchedule {
    fn name(&self) -> &str {
        "schedule_update"
    }

    fn description(&self) -> &str {
        "Change a schedule: pause or resume it (enabled), or change its title, prompt, kind, \
         timing or catch_up. Only the fields given change. Ids come from schedule_list."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "enabled": {"type": "boolean"},
                "title": {"type": "string"},
                "prompt": {"type": "string"},
                "kind": {"type": "string", "enum": ["task", "research", "watch"]},
                "when": {"type": "object", "description": WHEN_SCHEMA_DESCRIPTION},
                "catch_up": {"type": "boolean"}
            },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn class(&self) -> ToolClass {
        ToolClass::ReversibleWrite
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        refuse_in_scheduled_run(ctx)?;
        let id = str_field(&input, "id").context("id is required")?;
        let spec = input.get("when").map(Spec::from_value).transpose()?;
        let view = self
            .0
            .update(
                &ctx.user_id,
                &id,
                SchedulePatch {
                    title: str_field(&input, "title"),
                    prompt: str_field(&input, "prompt"),
                    kind: parse_kind(&input)?,
                    spec,
                    catch_up: input.get("catch_up").and_then(Value::as_bool),
                    enabled: input.get("enabled").and_then(Value::as_bool),
                },
            )
            .await?;
        Ok(with_preview(&self.0, &view).await.to_string())
    }
}

pub struct DeleteSchedule(pub Arc<Schedules>);

#[async_trait]
impl Tool for DeleteSchedule {
    fn name(&self) -> &str {
        "schedule_delete"
    }

    fn description(&self) -> &str {
        "Delete a schedule. Its past runs stay on the dashboard."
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
        refuse_in_scheduled_run(ctx)?;
        let id = str_field(&input, "id").context("id is required")?;
        let title = self.0.get(&ctx.user_id, &id)?.map(|v| v.row.title);
        if !self.0.delete(&ctx.user_id, &id)? {
            bail!("no schedule with id {id}");
        }
        Ok(json!({"deleted": id, "title": title}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_core::{Config, Store};

    fn schedules() -> Arc<Schedules> {
        Arc::new(Schedules::new(
            Arc::new(Store::open_in_memory().unwrap()),
            Arc::new(Config::default()),
            None,
        ))
    }

    fn ctx(source: &str) -> ToolContext {
        ToolContext {
            job_id: "job1".into(),
            source: source.into(),
            user_id: "u".into(),
        }
    }

    #[tokio::test]
    async fn create_list_update_delete() {
        let s = schedules();
        let out: Value = serde_json::from_str(
            &CreateSchedule(s.clone())
                .call(
                    json!({"title": "Morning digest", "prompt": "Summarise the printer and weather",
                           "kind": "task", "when": {"type": "cron", "cron": "0 7 * * *"}}),
                    &ctx("web"),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let id = out["id"].as_str().unwrap().to_string();
        assert_eq!(out["kind"], "task");
        assert_eq!(out["next_runs"].as_array().unwrap().len(), 3);
        assert!(out["next_runs"][0].as_str().unwrap().ends_with("07:00"));
        assert_eq!(
            s.get("u", &id)
                .unwrap()
                .unwrap()
                .row
                .created_by_job
                .as_deref(),
            Some("job1")
        );

        let list: Value = serde_json::from_str(
            &ListSchedules(s.clone())
                .call(json!({}), &ctx("web"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list["schedules"][0]["title"], "Morning digest");
        assert!(ListSchedules(s.clone()).reads_private_data());

        let out: Value = serde_json::from_str(
            &UpdateSchedule(s.clone())
                .call(json!({"id": id, "enabled": false}), &ctx("web"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out["enabled"], false);
        assert!(out.get("next_runs").is_none(), "no preview while paused");

        DeleteSchedule(s.clone())
            .call(json!({"id": id}), &ctx("web"))
            .await
            .unwrap();
        assert!(s.list("u").unwrap().is_empty());
    }

    #[tokio::test]
    async fn bad_input_and_scheduled_runs_are_refused() {
        let s = schedules();
        let create = CreateSchedule(s.clone());
        let base = json!({"title": "x", "prompt": "y", "kind": "task", "when": {"type": "every", "minutes": 120}});
        let err = create
            .call(base.clone(), &ctx("schedule"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("scheduled runs"), "{err}");
        let mut bad = base.clone();
        bad["kind"] = json!("chat");
        assert!(create.call(bad, &ctx("web")).await.is_err());
        let mut fast = base;
        fast["when"] = json!({"type": "every", "minutes": 5});
        assert!(create.call(fast, &ctx("web")).await.is_err());
        assert!(s.list("u").unwrap().is_empty());
    }
}
