//! Read-only check against a real Home Assistant: loads the index, runs a
//! few searches, and shows how sample calls would be classified. Calls no
//! services. `cargo run -p jeeves-ha --example ha_probe [query]`
use std::sync::Arc;

use jeeves_core::{HomeAssistantConfig, Tool, ToolContext};
use jeeves_ha::{FindEntities, Ha};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv_override();
    let config = HomeAssistantConfig::default();
    let ha = Arc::new(Ha::from_env(&config)?.expect("set JEEVES_HA_URL and JEEVES_HA_TOKEN"));
    let index = ha.load().await?;
    println!("{} entities", index.len());
    let ctx = ToolContext {
        job_id: "probe".into(),
        ..Default::default()
    };
    let find = FindEntities(ha.clone());
    let overview: Value = serde_json::from_str(&find.call(json!({}), &ctx).await?)?;
    println!("areas: {}", overview["areas"]);
    println!("counts: {}", overview["entity_counts"]);
    for q in std::env::args().skip(1).chain([
        "den reading".into(),
        "lady's light".into(),
        "patio".into(),
    ]) {
        let out: Value =
            serde_json::from_str(&find.call(json!({"query": q, "limit": 5}), &ctx).await?)?;
        let names: Vec<String> = out["entities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                format!(
                    "{} [{}] {}",
                    e["entity_id"].as_str().unwrap(),
                    e["area"].as_str().unwrap_or("-"),
                    e["state"].as_str().unwrap()
                )
            })
            .collect();
        println!("find {q:?}: total {} -> {names:?}", out["total"]);
    }
    Ok(())
}
