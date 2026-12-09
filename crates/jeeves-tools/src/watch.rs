//! `watch_report`: a watcher's memory. A watcher run reports everything it
//! found; the tool records it and answers with what's new, so the user is
//! told about each item once.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use jeeves_core::{JobKind, Store, Tool, ToolClass, ToolContext, ToolRegistry};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_ITEMS: usize = 50;
const MAX_TITLE: usize = 200;
const MAX_URL: usize = 500;

pub fn register(registry: &mut ToolRegistry, store: Arc<Store>) -> Result<()> {
    registry.register(Arc::new(WatchReport(store)))
}

#[derive(Deserialize)]
struct Input {
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    title: String,
    #[serde(default)]
    url: Option<String>,
}

/// The same page however it was linked: lower-case scheme and host, no
/// fragment, no tracking parameters, no trailing slash.
pub fn item_key(title: &str, url: Option<&str>) -> String {
    let Some(url) = url.map(str::trim).filter(|u| !u.is_empty()) else {
        return format!(
            "title:{}",
            title
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        );
    };
    let url = url.split('#').next().unwrap_or(url);
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let base = match base.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = host.to_lowercase();
            let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
            format!("{}://{host}/{path}", scheme.to_lowercase())
        }
        None => base.to_string(),
    };
    let base = base.trim_end_matches('/');
    let query: Vec<&str> = query
        .split('&')
        .filter(|p| {
            let name = p.split('=').next().unwrap_or("");
            !p.is_empty()
                && !name.starts_with("utm_")
                && !matches!(name, "fbclid" | "gclid" | "ref" | "source")
        })
        .collect();
    if query.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", query.join("&"))
    }
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub struct WatchReport(pub Arc<Store>);

#[async_trait]
impl Tool for WatchReport {
    fn name(&self) -> &str {
        "watch_report"
    }

    fn description(&self) -> &str {
        "Report every relevant item this watcher check found (articles, episodes, books, events). \
         Returns which ones are new: only those go to the user. Call it once, after searching. \
         Items are matched by URL, so give each item its own page (the episode, the event). If you \
         only have a shared page (a ticket site's artist page, a podcast's main page), leave url out \
         and write the title as what, where and when (\"Talk, Huntington WV, 2027-03-31\"), reusing \
         the exact title from the already-reported list for an item seen before."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "maxItems": MAX_ITEMS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "What it is, with where and when if known, e.g. \"Talk, Austin TX, 2027-05-03\"."},
                            "url": {"type": "string", "description": "The item's own page; leave out if only a shared listing page is known."}
                        },
                        "required": ["title"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["items"],
            "additionalProperties": false
        })
    }

    /// Only writes the watcher's own list of reported items.
    fn class(&self) -> ToolClass {
        ToolClass::Read
    }

    fn only_for(&self) -> Option<JobKind> {
        Some(JobKind::Watch)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String> {
        let input: Input = serde_json::from_value(input).context("bad watch_report input")?;
        if input.items.len() > MAX_ITEMS {
            bail!("at most {MAX_ITEMS} items");
        }
        let job = self.0.job(&ctx.job_id)?.context("no such job")?;
        let schedule = job
            .schedule_id
            .context("watch_report is only for watcher runs")?;
        let mut items: Vec<(String, String, Option<String>)> = Vec::new();
        for item in input.items {
            let title = clip(item.title.trim(), MAX_TITLE);
            if title.is_empty() {
                continue;
            }
            let url = item
                .url
                .map(|u| clip(u.trim(), MAX_URL))
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
            let key = item_key(&title, url.as_deref());
            if !items.iter().any(|(k, _, _)| *k == key) {
                items.push((key, title, url));
            }
        }
        let new = self.0.record_watch_items(&schedule, &ctx.job_id, &items)?;
        let fresh: Vec<Value> = items
            .iter()
            .filter(|(k, _, _)| new.contains(k))
            .map(|(_, title, url)| json!({"title": title, "url": url}))
            .collect();
        Ok(json!({
            "new": fresh,
            "already_reported": items.len() - new.len(),
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_core::store::NewJob;

    #[test]
    fn keys_ignore_how_a_page_was_linked() {
        let k = |u: &str| item_key("x", Some(u));
        assert_eq!(
            k("https://WWW.Gladwell.com/events/?utm_source=x&id=3#top"),
            "https://gladwell.com/events?id=3"
        );
        assert_eq!(
            k("https://gladwell.com/events/"),
            k("https://gladwell.com/events")
        );
        assert_ne!(
            k("https://gladwell.com/events?id=3"),
            k("https://gladwell.com/events?id=4")
        );
        assert_eq!(
            item_key("New  Book", None),
            item_key("new book", Some("  "))
        );
    }

    #[tokio::test]
    async fn reports_each_item_once() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let tool = WatchReport(store.clone());
        for (job, schedule) in [("j1", Some("s1")), ("j2", Some("s1")), ("j3", None)] {
            store
                .create_job(&NewJob {
                    id: job,
                    user_id: "u",
                    kind: "watch",
                    source: "schedule",
                    role: "research",
                    prompt: "p",
                    conversation: None,
                    schedule_id: schedule,
                    retry_of: None,
                })
                .unwrap();
        }
        let ctx = |job: &str| ToolContext {
            job_id: job.into(),
            source: "schedule".into(),
            user_id: "u".into(),
        };
        let first = json!({"items": [
            {"title": "Revenge of the Tipping Point", "url": "https://gladwell.com/books/revenge"},
            {"title": "Talk in Austin", "url": "https://events.example/austin?utm_medium=x"},
            {"title": "Talk in Austin (dup)", "url": "https://events.example/austin"},
        ]});
        let out: Value =
            serde_json::from_str(&tool.call(first, &ctx("j1")).await.unwrap()).unwrap();
        assert_eq!(out["new"].as_array().unwrap().len(), 2);
        assert_eq!(store.watch_new_count("j1").unwrap(), 2);

        let second = json!({"items": [
            {"title": "Talk in Austin", "url": "https://www.events.example/austin/"},
            {"title": "New podcast episode", "url": "https://pushkin.fm/ep/12"},
            {"title": "Bad link", "url": "javascript:alert(1)"},
        ]});
        let out: Value =
            serde_json::from_str(&tool.call(second, &ctx("j2")).await.unwrap()).unwrap();
        assert_eq!(out["already_reported"], 1);
        let titles: Vec<_> = out["new"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].clone())
            .collect();
        assert_eq!(titles, [json!("New podcast episode"), json!("Bad link")]);
        assert_eq!(
            out["new"][1]["url"],
            Value::Null,
            "only http(s) links are kept"
        );
        assert_eq!(store.watch_items("s1", 10).unwrap().len(), 4);

        assert!(
            tool.call(json!({"items": []}), &ctx("j3")).await.is_err(),
            "not a watcher run"
        );
    }
}
