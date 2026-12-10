//! Decides how to handle an incoming message: answer it now (interactive) or
//! start a background research job. One small call to the triage model with
//! a JSON-schema response; anything that goes wrong falls back to interactive.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use jeeves_llm::{LlmBackend, Message, MessagesRequest, StopReason, text_of};
use serde::Deserialize;
use serde_json::json;

use crate::agent::{JobKind, Turn};
use crate::config::Config;
use crate::store::Store;

const ROUTER_PROMPT: &str = "\
You route messages sent to Jeeves, a personal assistant. Decide how each message should be handled.

- \"interactive\": answer now, while the user waits. Questions with a short answer, quick lookups, small talk, follow-ups, and actions such as controlling devices or managing reminders. Also anything that sets up future or repeated work: watching for news (\"tell me when…\", \"keep an eye out for…\", \"let me know if…\"), recurring digests, check-ins and coaching, alerts about the home (\"tell me when the printer finishes\", \"if the garage door is left open…\"), and managing those schedules and rules, even when the work itself involves research. Also questions about the user's own saved documents and past reports (\"what did the Kyoto report say?\", \"save that to Neutrino\"). When unsure, choose this.
- \"research\": a background job that reads many sources and produces a substantial written result, such as a trip plan, a report, a comparison of options, or a learning plan. The user is told it has started and gets the result later.

Also give a short title (at most 8 words) describing the task.

Earlier messages, if shown, are only context for interpreting the last one.";

/// Explicit prefix that skips the router and starts a research job.
const RESEARCH_PREFIX: &str = "research:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub kind: JobKind,
    pub title: String,
    /// The message to run, with any routing prefix removed.
    pub prompt: String,
}

#[derive(Deserialize)]
struct RouterOutput {
    kind: String,
    title: String,
}

pub struct Router {
    llm: Arc<dyn LlmBackend>,
    store: Arc<Store>,
    config: Arc<Config>,
}

impl Router {
    pub fn new(llm: Arc<dyn LlmBackend>, store: Arc<Store>, config: Arc<Config>) -> Self {
        Self { llm, store, config }
    }

    /// Routes a message. Never fails: errors are logged and the message is
    /// handled interactively.
    pub async fn route(&self, user_id: &str, text: &str, history: &[Turn]) -> Route {
        let trimmed = text.trim();
        if let Some(rest) = strip_prefix_ci(trimmed, RESEARCH_PREFIX) {
            let prompt = rest.trim().to_string();
            return Route {
                kind: JobKind::Research,
                title: short_title(&prompt),
                prompt,
            };
        }
        match self.classify(user_id, trimmed, history).await {
            Ok(route) => route,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "router failed; handling interactively");
                Route {
                    kind: JobKind::Interactive,
                    title: short_title(trimmed),
                    prompt: trimmed.to_string(),
                }
            }
        }
    }

    async fn classify(&self, user_id: &str, text: &str, history: &[Turn]) -> Result<Route> {
        let role_name = &self.config.chat.router_role;
        let role = self
            .config
            .llm
            .roles
            .get(role_name)
            .ok_or_else(|| anyhow!("router role '{role_name}' is not configured"))?;

        let mut context = String::new();
        // The last couple of exchanges are enough to resolve "do the same for Gozo".
        for turn in history.iter().rev().take(2).rev() {
            context.push_str(&format!(
                "User: {}\nJeeves: {}\n\n",
                clip(&turn.user, 300),
                clip(&turn.assistant, 300)
            ));
        }
        let content = if context.is_empty() {
            format!("<message>\n{text}\n</message>")
        } else {
            format!("<earlier>\n{context}</earlier>\n\n<message>\n{text}\n</message>")
        };

        let request = MessagesRequest {
            model: role.model.clone(),
            max_tokens: 1024,
            system: vec![json!({"type": "text", "text": ROUTER_PROMPT})],
            messages: vec![Message::user_text(content)],
            output_config: Some(json!({
                "effort": "low",
                "format": {
                    "type": "json_schema",
                    "schema": {
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "enum": ["interactive", "research"]},
                            "title": {"type": "string"}
                        },
                        "required": ["kind", "title"],
                        "additionalProperties": false
                    }
                }
            })),
            ..Default::default()
        };

        let resp = self.llm.create(&request).await.context("router call")?;
        let cost = self.config.pricing.call_cost(&resp.model, &resp.usage);
        if let Err(e) =
            self.store
                .record_llm_call(None, Some(user_id).filter(|u| !u.is_empty()), &resp, cost)
        {
            tracing::error!(error = %e, "could not record router call");
        }
        if resp.stop() != StopReason::EndTurn {
            return Err(anyhow!(
                "router stopped with {:?}",
                resp.stop_reason.as_deref().unwrap_or("none")
            ));
        }
        let out: RouterOutput =
            serde_json::from_str(&text_of(&resp.content)).context("parsing router output")?;
        let kind = match out.kind.as_str() {
            "research" => JobKind::Research,
            _ => JobKind::Interactive,
        };
        let title = match out.title.trim() {
            "" => short_title(text),
            t => clip(t, 80),
        };
        tracing::debug!(kind = kind.as_str(), title, "routed message");
        Ok(Route {
            kind,
            title,
            prompt: text.to_string(),
        })
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// At most `max` characters, with an ellipsis when cut.
pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>().trim_end())
    }
}

fn short_title(text: &str) -> String {
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jeeves_llm::{LlmError, MessagesResponse};
    use std::sync::Mutex;

    struct OneShot {
        reply: Mutex<Option<Result<serde_json::Value, LlmError>>>,
        seen: Mutex<Vec<MessagesRequest>>,
    }

    #[async_trait]
    impl LlmBackend for OneShot {
        async fn create(&self, r: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
            self.seen.lock().unwrap().push(r.clone());
            let reply = self.reply.lock().unwrap().take().expect("one call only");
            reply.map(|v| serde_json::from_value(v).unwrap())
        }
    }

    fn router(reply: Result<serde_json::Value, LlmError>) -> (Router, Arc<OneShot>, Arc<Store>) {
        let llm = Arc::new(OneShot {
            reply: Mutex::new(Some(reply)),
            seen: Mutex::new(vec![]),
        });
        let store = Arc::new(Store::open_in_memory().unwrap());
        let r = Router::new(llm.clone(), store.clone(), Arc::new(Config::default()));
        (r, llm, store)
    }

    fn answer(json_text: &str) -> serde_json::Value {
        json!({
            "id": "msg", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": json_text}],
            "usage": {"input_tokens": 200, "output_tokens": 20}
        })
    }

    #[tokio::test]
    async fn research_route_with_title() {
        let (r, llm, store) = router(Ok(answer(
            r#"{"kind":"research","title":"Malta 10-day trip plan"}"#,
        )));
        let route = r
            .route("u", "Write a summary of visiting Malta for 10 days", &[])
            .await;
        assert_eq!(route.kind, JobKind::Research);
        assert_eq!(route.title, "Malta 10-day trip plan");

        let req = &llm.seen.lock().unwrap()[0];
        assert_eq!(req.model, "claude-haiku-5-5");
        assert!(req.tools.is_empty());
        let format = &req.output_config.as_ref().unwrap()["format"];
        assert_eq!(format["type"], "json_schema");
        assert_eq!(
            format["schema"]["properties"]["kind"]["enum"],
            json!(["interactive", "research"])
        );
        // Router calls are costed but belong to no job.
        let totals = store.usage_totals(None, None).unwrap();
        assert_eq!((totals.calls, totals.unpriced_calls), (1, 0));
    }

    #[tokio::test]
    async fn includes_recent_history_as_context() {
        let (r, llm, _) = router(Ok(answer(r#"{"kind":"interactive","title":"t"}"#)));
        let history = vec![
            Turn {
                user: "old".into(),
                assistant: "old reply".into(),
            },
            Turn {
                user: "plan Malta".into(),
                assistant: "here it is".into(),
            },
            Turn {
                user: "thanks".into(),
                assistant: "welcome".into(),
            },
        ];
        r.route("u", "and for Gozo?", &history).await;
        let text = text_of(&llm.seen.lock().unwrap()[0].messages[0].content);
        assert!(!text.contains("old reply"), "only the last two exchanges");
        assert!(text.contains("User: plan Malta"));
        assert!(text.contains("<message>\nand for Gozo?\n</message>"));
    }

    #[tokio::test]
    async fn prefix_skips_the_model() {
        let (r, llm, _) = router(Ok(answer("unused")));
        let route = r.route("u", "Research: best ferries to Gozo", &[]).await;
        assert_eq!(route.kind, JobKind::Research);
        assert_eq!(route.prompt, "best ferries to Gozo");
        assert!(llm.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failures_fall_back_to_interactive() {
        let (r, _, _) = router(Err(LlmError::Api {
            status: 529,
            kind: "overloaded_error".into(),
            message: "busy".into(),
        }));
        assert_eq!(r.route("u", "hi", &[]).await.kind, JobKind::Interactive);

        let (r, _, _) = router(Ok(answer("not json")));
        let route = r.route("u", "turn on the lights", &[]).await;
        assert_eq!(route.kind, JobKind::Interactive);
        assert_eq!(route.prompt, "turn on the lights");
    }

    #[test]
    fn clip_counts_characters() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert_eq!(clip("héllo wörld", 5), "héllo…");
    }
}
