//! Schedules: when a stored prompt runs. Times are computed in the local
//! time zone (set `TZ` in Docker) and stored as RFC 3339 UTC.
//!
//! Device timing (lights at sunrise) belongs in Home Assistant automations;
//! schedules run Jeeves's own work: digests, checks, reports.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Duration, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use croner::Cron;
use croner::parser::{CronParser, Seconds};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::agent::JobKind;
use crate::config::Config;
use crate::store::{ScheduleRow, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SunEvent {
    Sunrise,
    Sunset,
}

impl SunEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sunrise => "sunrise",
            Self::Sunset => "sunset",
        }
    }
}

/// When a schedule runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Spec {
    /// One run at a time. Without an offset it is local time.
    Once {
        #[serde(deserialize_with = "local_datetime")]
        at: DateTime<FixedOffset>,
    },
    /// Five-field cron (minute hour day-of-month month day-of-week), local time.
    Cron { cron: String },
    /// Every N minutes from now.
    Every { minutes: u32 },
    /// Daily at sunrise or sunset plus an offset (negative = before).
    Sun {
        event: SunEvent,
        #[serde(default)]
        offset_minutes: i32,
    },
}

fn local_datetime<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<FixedOffset>, D::Error> {
    let text = String::deserialize(d)?;
    parse_local_datetime(&text).map_err(serde::de::Error::custom)
}

/// RFC 3339, or a local time without offset ("2026-12-08T07:00").
pub fn parse_local_datetime(text: &str) -> Result<DateTime<FixedOffset>> {
    let text = text.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t);
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, fmt) {
            let local = Local
                .from_local_datetime(&naive)
                .earliest()
                .with_context(|| format!("{text} does not exist in the local time zone"))?;
            return Ok(local.fixed_offset());
        }
    }
    bail!("'{text}' is not a date and time like 2026-12-08T07:00")
}

fn parse_cron(expr: &str) -> Result<Cron> {
    if expr.split_whitespace().count() != 5 {
        bail!("cron needs five fields: minute hour day-of-month month day-of-week (got '{expr}')");
    }
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .build()
        .parse(expr)
        .map_err(|e| anyhow::anyhow!("invalid cron '{expr}': {e}"))
}

/// Next sunrise or sunset (Home Assistant's `sun.sun`).
#[async_trait]
pub trait SunTimes: Send + Sync {
    async fn next_event(&self, event: SunEvent) -> Result<DateTime<Utc>>;
}

fn minutes_label(minutes: i64) -> String {
    match minutes {
        m if m % (24 * 60) == 0 => format!("{} day(s)", m / (24 * 60)),
        m if m % 60 == 0 => format!("{} h", m / 60),
        m if m > 60 => format!("{} h {} min", m / 60, m % 60),
        m => format!("{m} min"),
    }
}

impl Spec {
    pub fn from_json(text: &str) -> Result<Self> {
        serde_json::from_str(text).with_context(|| format!("bad schedule spec {text}"))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("spec serializes")
    }

    /// Reads a tool's `when` object.
    pub fn from_value(value: &Value) -> Result<Self> {
        serde_json::from_value(value.clone()).map_err(|e| {
            anyhow::anyhow!(
                "invalid 'when' ({e}). Use one of {{\"type\":\"cron\",\"cron\":\"0 7 * * *\"}}, \
                 {{\"type\":\"every\",\"minutes\":120}}, {{\"type\":\"once\",\"at\":\"2026-12-08T07:00\"}}, \
                 {{\"type\":\"sun\",\"event\":\"sunrise\",\"offset_minutes\":-30}}"
            )
        })
    }

    pub fn is_once(&self) -> bool {
        matches!(self, Self::Once { .. })
    }

    /// Short human description, e.g. "daily 30 min before sunrise".
    pub fn describe(&self) -> String {
        match self {
            Self::Once { at } => format!(
                "once, {}",
                at.with_timezone(&Local).format("%a %b %-d %Y, %H:%M")
            ),
            Self::Cron { cron } => match parse_cron(cron) {
                Ok(c) => format!("{} (cron {cron})", c.describe()),
                Err(_) => format!("cron {cron}"),
            },
            Self::Every { minutes } => format!("every {}", minutes_label(i64::from(*minutes))),
            Self::Sun {
                event,
                offset_minutes: 0,
            } => format!("daily at {}", event.as_str()),
            Self::Sun {
                event,
                offset_minutes,
            } => format!(
                "daily {} {} {}",
                minutes_label(i64::from(offset_minutes.abs())),
                if *offset_minutes < 0 {
                    "before"
                } else {
                    "after"
                },
                event.as_str()
            ),
        }
    }

    /// Checks the spec, including the minimum interval between runs.
    pub fn validate(&self, min_interval_minutes: u32, now: DateTime<Utc>) -> Result<()> {
        let min = Duration::minutes(i64::from(min_interval_minutes));
        match self {
            Self::Once { at } => {
                if at.with_timezone(&Utc) <= now {
                    bail!(
                        "{} is in the past",
                        at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
                    );
                }
            }
            Self::Cron { cron } => {
                let parsed = parse_cron(cron)?;
                let mut prev = parsed
                    .find_next_occurrence(&now.with_timezone(&Local), false)
                    .map_err(|e| anyhow::anyhow!("cron '{cron}' never runs: {e}"))?;
                // The tightest gap shows up within the first runs.
                for _ in 0..24 {
                    let Ok(next) = parsed.find_next_occurrence(&prev, false) else {
                        break;
                    };
                    if next - prev < min {
                        bail!(
                            "cron '{cron}' runs more often than every {} (the minimum)",
                            minutes_label(min.num_minutes())
                        );
                    }
                    prev = next;
                }
            }
            Self::Every { minutes } => {
                if i64::from(*minutes) < min.num_minutes() {
                    bail!(
                        "the shortest interval is {}",
                        minutes_label(min.num_minutes())
                    );
                }
            }
            Self::Sun { offset_minutes, .. } => {
                if offset_minutes.abs() > 12 * 60 {
                    bail!("the sun offset must be within 12 hours");
                }
            }
        }
        Ok(())
    }

    /// First run strictly after `after`; `None` when there is none (a
    /// one-shot that has passed).
    pub async fn next_after(
        &self,
        after: DateTime<Utc>,
        sun: Option<&dyn SunTimes>,
    ) -> Result<Option<DateTime<Utc>>> {
        Ok(match self {
            Self::Once { at } => {
                let at = at.with_timezone(&Utc);
                (at > after).then_some(at)
            }
            Self::Cron { cron } => {
                let next = parse_cron(cron)?
                    .find_next_occurrence(&after.with_timezone(&Local), false)
                    .map_err(|e| anyhow::anyhow!("cron '{cron}': {e}"))?;
                Some(next.with_timezone(&Utc))
            }
            Self::Every { minutes } => Some(after + Duration::minutes(i64::from(*minutes))),
            Self::Sun {
                event,
                offset_minutes,
            } => {
                let sun = sun.context("sunrise and sunset schedules need Home Assistant")?;
                let offset = Duration::minutes(i64::from(*offset_minutes));
                // `sun.sun` gives the next event after now; the run is
                // `event + offset`, which can fall on either side of it.
                let mut at = sun.next_event(*event).await? + offset;
                while at <= after {
                    at += Duration::days(1);
                }
                while at - Duration::days(1) > after {
                    at -= Duration::days(1);
                }
                Some(at)
            }
        })
    }
}

/// A schedule as the tools and dashboard show it.
#[derive(Debug, Clone)]
pub struct ScheduleView {
    pub row: ScheduleRow,
    pub spec: Option<Spec>,
    pub kind: JobKind,
}

impl ScheduleView {
    pub fn new(row: ScheduleRow) -> Self {
        let spec = Spec::from_json(&row.spec).ok();
        let kind = kind_from_str(&row.kind);
        Self { row, spec, kind }
    }

    pub fn describe(&self) -> String {
        self.spec
            .as_ref()
            .map_or_else(|| "invalid schedule".into(), Spec::describe)
    }
}

pub fn kind_from_str(kind: &str) -> JobKind {
    match kind {
        "research" => JobKind::Research,
        "watch" => JobKind::Watch,
        _ => JobKind::Interactive,
    }
}

#[derive(Debug, Clone)]
pub struct NewSchedule {
    pub title: String,
    pub prompt: String,
    pub kind: JobKind,
    pub spec: Spec,
    pub catch_up: bool,
    pub created_by_job: Option<String>,
}

/// Fields to change; `None` keeps the current value.
#[derive(Debug, Clone, Default)]
pub struct SchedulePatch {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub kind: Option<JobKind>,
    pub spec: Option<Spec>,
    pub catch_up: Option<bool>,
    pub enabled: Option<bool>,
}

/// Creates, changes and lists schedules, with validation and next-run
/// computation. Shared by the tools, the dashboard and the scheduler loop.
pub struct Schedules {
    store: Arc<Store>,
    config: Arc<Config>,
    sun: Option<Arc<dyn SunTimes>>,
}

const MAX_TITLE: usize = 120;
const MAX_PROMPT: usize = 4000;

impl Schedules {
    pub fn new(store: Arc<Store>, config: Arc<Config>, sun: Option<Arc<dyn SunTimes>>) -> Self {
        Self { store, config, sun }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    pub async fn next_after(
        &self,
        spec: &Spec,
        after: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        spec.next_after(after, self.sun.as_deref()).await
    }

    /// The next `n` runs after now, for confirming a schedule is right.
    pub async fn preview(&self, spec: &Spec, n: usize) -> Result<Vec<DateTime<Utc>>> {
        let mut out = Vec::new();
        let mut after = Utc::now();
        while out.len() < n {
            match self.next_after(spec, after).await? {
                Some(t) => {
                    out.push(t);
                    // Sun times come from "the next event after now"; step a
                    // day past the last one for an approximate preview.
                    after = t + Duration::seconds(1);
                }
                None => break,
            }
        }
        Ok(out)
    }

    fn check_text(title: &str, prompt: &str) -> Result<()> {
        if title.trim().is_empty() || prompt.trim().is_empty() {
            bail!("title and prompt are required");
        }
        if title.chars().count() > MAX_TITLE || prompt.chars().count() > MAX_PROMPT {
            bail!("title (max {MAX_TITLE}) or prompt (max {MAX_PROMPT} characters) is too long");
        }
        Ok(())
    }

    /// Checks timing for a kind: watchers repeat, and no more often than
    /// `watch_min_interval_minutes`.
    fn validate_for(&self, kind: JobKind, spec: &Spec) -> Result<()> {
        let cfg = &self.config.scheduler;
        if kind == JobKind::Watch {
            if spec.is_once() {
                bail!(
                    "a watcher repeats: give it a cron or an interval (weekly unless asked otherwise)"
                );
            }
            spec.validate(
                cfg.watch_min_interval_minutes.max(cfg.min_interval_minutes),
                Utc::now(),
            )
            .map_err(|e| anyhow::anyhow!("{e} for a watcher"))
        } else {
            spec.validate(cfg.min_interval_minutes, Utc::now())
        }
    }

    /// One of `user_id`'s schedules.
    fn owned(&self, user_id: &str, id: &str) -> Result<Option<ScheduleRow>> {
        Ok(self.store.schedule(id)?.filter(|s| s.user_id == user_id))
    }

    pub async fn create(&self, user_id: &str, new: NewSchedule) -> Result<ScheduleView> {
        Self::check_text(&new.title, &new.prompt)?;
        let cfg = &self.config.scheduler;
        if self.store.count_schedules(user_id)? >= cfg.max_schedules {
            bail!(
                "there are already {} schedules (the maximum); delete one first",
                cfg.max_schedules
            );
        }
        let now = Utc::now();
        self.validate_for(new.kind, &new.spec)?;
        let next = self
            .next_after(&new.spec, now)
            .await?
            .context("the schedule never runs")?;
        let row = ScheduleRow {
            id: uuid::Uuid::now_v7().to_string(),
            title: new.title.trim().to_string(),
            prompt: new.prompt.trim().to_string(),
            kind: new.kind.as_str().to_string(),
            spec: new.spec.to_json(),
            catch_up: new.catch_up,
            enabled: true,
            next_run_at: Some(next.to_rfc3339()),
            created_at: now.to_rfc3339(),
            created_by_job: new.created_by_job,
            user_id: user_id.to_string(),
            ..Default::default()
        };
        self.store.create_schedule(&row)?;
        Ok(ScheduleView::new(row))
    }

    pub async fn update(
        &self,
        user_id: &str,
        id: &str,
        patch: SchedulePatch,
    ) -> Result<ScheduleView> {
        let mut row = self
            .owned(user_id, id)?
            .context("no schedule with that id")?;
        let old_spec = row.spec.clone();
        let was_enabled = row.enabled;
        if let Some(t) = patch.title {
            row.title = t.trim().to_string();
        }
        if let Some(p) = patch.prompt {
            row.prompt = p.trim().to_string();
        }
        Self::check_text(&row.title, &row.prompt)?;
        if let Some(k) = patch.kind {
            row.kind = k.as_str().to_string();
        }
        if let Some(c) = patch.catch_up {
            row.catch_up = c;
        }
        if let Some(spec) = &patch.spec {
            row.spec = spec.to_json();
        }
        if patch.spec.is_some() || patch.kind.is_some() {
            self.validate_for(kind_from_str(&row.kind), &Spec::from_json(&row.spec)?)?;
        }
        if let Some(e) = patch.enabled {
            row.enabled = e;
        }
        // A new time, or resuming, starts counting from now.
        if row.spec != old_spec || (row.enabled && !was_enabled) {
            let spec = Spec::from_json(&row.spec)?;
            row.next_run_at = self
                .next_after(&spec, Utc::now())
                .await?
                .map(|t| t.to_rfc3339());
            if row.next_run_at.is_none() {
                bail!("the schedule would never run again");
            }
        }
        self.store.update_schedule(&row)?;
        Ok(ScheduleView::new(row))
    }

    pub fn delete(&self, user_id: &str, id: &str) -> Result<bool> {
        if self.owned(user_id, id)?.is_none() {
            return Ok(false);
        }
        self.store.delete_schedule(id)
    }

    pub fn get(&self, user_id: &str, id: &str) -> Result<Option<ScheduleView>> {
        Ok(self.owned(user_id, id)?.map(ScheduleView::new))
    }

    pub fn list(&self, user_id: &str) -> Result<Vec<ScheduleView>> {
        Ok(self
            .store
            .schedules(user_id)?
            .into_iter()
            .map(ScheduleView::new)
            .collect())
    }
}

#[cfg(test)]
mod tests;
