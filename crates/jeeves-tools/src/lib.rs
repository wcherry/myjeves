//! Built-in tools. Integrations (Home Assistant, Neutrino, notifications)
//! arrive in later phases as their own modules or crates.

pub mod schedule;
pub mod watch;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use jeeves_core::{Tool, ToolClass, ToolContext, ToolRegistry};
use serde_json::{Value, json};

/// Registers every built-in tool.
pub fn register_builtin(registry: &mut ToolRegistry) -> Result<()> {
    registry.register(Arc::new(CurrentTime))?;
    Ok(())
}

/// The current local time. The first message of a job already carries it;
/// this keeps long-running jobs from relying on a stale value.
pub struct CurrentTime;

#[async_trait]
impl Tool for CurrentTime {
    fn name(&self) -> &str {
        "current_time"
    }

    fn description(&self) -> &str {
        "Get the current local date, time, weekday and UTC offset of the user's home."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String> {
        let now = chrono::Local::now();
        Ok(json!({
            "local_time": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            "weekday": now.format("%A").to_string(),
            "utc_offset": now.format("%:z").to_string(),
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn current_time_returns_json() {
        let out = CurrentTime
            .call(
                json!({}),
                &ToolContext {
                    job_id: "j".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["local_time"].as_str().unwrap().contains('T'));
        assert!(!v["weekday"].as_str().unwrap().is_empty());
    }

    #[test]
    fn builtins_register_once() {
        let mut registry = ToolRegistry::new();
        register_builtin(&mut registry).unwrap();
        assert_eq!(registry.names().collect::<Vec<_>>(), ["current_time"]);
        assert!(register_builtin(&mut registry).is_err());
    }
}
