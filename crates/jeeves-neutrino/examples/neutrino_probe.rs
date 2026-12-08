//! Read-only check against a real Neutrino: lists what the access token
//! can see. Changes nothing. `cargo run -p jeeves-neutrino --example neutrino_probe`
use std::sync::Arc;

use jeeves_core::{NeutrinoConfig, Store, Tool, ToolContext};
use jeeves_neutrino::{CalendarEvents, ListReminders, ListTasks, Neutrino};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv_override();
    let store = Arc::new(Store::open_in_memory()?);
    let n = Arc::new(
        Neutrino::from_env(&NeutrinoConfig::default(), store, "probe")?
            .expect("set JEEVES_NEUTRINO_URL and JEEVES_NEUTRINO_TOKEN"),
    );
    let ctx = ToolContext::default();
    let show = |label: &str, r: anyhow::Result<String>| match r {
        Ok(out) => {
            let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
            let count = |k: &str| v[k].as_array().map_or(0, Vec::len);
            println!(
                "{label}: ok (events {}, tasks {}, reminders {}) calendars/lists: {}",
                count("events"),
                count("tasks"),
                count("reminders"),
                v["calendars"]
                    .as_str()
                    .or(v["lists"].as_str())
                    .unwrap_or("-")
            );
        }
        Err(e) => println!("{label}: {e:#}"),
    };
    show(
        "calendar (next 7 days)",
        CalendarEvents(n.clone()).call(json!({}), &ctx).await,
    );
    show("tasks", ListTasks(n.clone()).call(json!({}), &ctx).await);
    show("reminders", ListReminders(n).call(json!({}), &ctx).await);
    Ok(())
}
