use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// A conversation message. Content blocks are raw JSON so unknown block types
/// round-trip untouched (the API requires thinking and server-tool blocks to be
/// sent back exactly as received).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Value>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::user_blocks(vec![text_block(text)])
    }

    pub fn user_blocks(content: Vec<Value>) -> Self {
        Self {
            role: Role::User,
            content,
        }
    }

    pub fn assistant(content: Vec<Value>) -> Self {
        Self {
            role: Role::Assistant,
            content,
        }
    }
}

pub fn text_block(text: impl Into<String>) -> Value {
    json!({ "type": "text", "text": text.into() })
}

pub fn tool_result_block(tool_use_id: &str, content: impl Into<String>, is_error: bool) -> Value {
    let mut block = json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": content.into(),
    });
    if is_error {
        block["is_error"] = json!(true);
    }
    block
}

/// A client-side tool call requested by the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// Client-side `tool_use` blocks in a response (server tools such as web
/// search arrive as `server_tool_use` and are executed by the API itself).
pub fn tool_uses(content: &[Value]) -> Vec<ToolUse> {
    content
        .iter()
        .filter(|b| block_type(b) == Some("tool_use"))
        .filter_map(|b| {
            Some(ToolUse {
                id: b.get("id")?.as_str()?.to_string(),
                name: b.get("name")?.as_str()?.to_string(),
                input: b.get("input").cloned().unwrap_or_else(|| json!({})),
            })
        })
        .collect()
}

/// Concatenated text of all `text` blocks. Cited answers arrive split into
/// several text blocks, so they are joined without a separator.
pub fn text_of(content: &[Value]) -> String {
    content
        .iter()
        .filter(|b| block_type(b) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect()
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub system: Vec<Value>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    /// Top-level automatic prompt caching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    /// Code-execution container to resume (set by web tools' dynamic filtering).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// Server-side refusal fallbacks (`"default"`), needs a beta header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallbacks: Option<Value>,
    /// Sent as the `anthropic-beta` header, not in the body.
    #[serde(skip)]
    pub betas: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    PauseTurn,
    Refusal,
    Other,
}

impl StopReason {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("end_turn") => Self::EndTurn,
            Some("max_tokens") => Self::MaxTokens,
            Some("stop_sequence") => Self::StopSequence,
            Some("tool_use") => Self::ToolUse,
            Some("pause_turn") => Self::PauseTurn,
            Some("refusal") => Self::Refusal,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Container {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MessagesResponse {
    pub id: String,
    pub model: String,
    pub content: Vec<Value>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_details: Option<Value>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub container: Option<Container>,
}

impl MessagesResponse {
    pub fn stop(&self) -> StopReason {
        StopReason::parse(self.stop_reason.as_deref())
    }

    /// Refusal category from `stop_details`, which may be absent even on a refusal.
    pub fn refusal_category(&self) -> Option<&str> {
        self.stop_details.as_ref()?.get("category")?.as_str()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_keeps_unknown_blocks_and_stop_reasons() {
        let resp: MessagesResponse = serde_json::from_value(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {"query": "x"}},
                {"type": "text", "text": "Hello, "},
                {"type": "text", "text": "world", "citations": []},
                {"type": "tool_use", "id": "tu_1", "name": "current_time", "input": {}}
            ],
            "stop_reason": "some_future_reason",
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 3},
            "container": {"id": "ctr_1", "expires_at": "2026-12-07T00:00:00Z"}
        }))
        .unwrap();

        assert_eq!(resp.content.len(), 5);
        assert_eq!(resp.content[0]["signature"], "sig");
        assert_eq!(resp.stop(), StopReason::Other);
        assert_eq!(text_of(&resp.content), "Hello, world");
        assert_eq!(
            tool_uses(&resp.content),
            vec![ToolUse {
                id: "tu_1".into(),
                name: "current_time".into(),
                input: json!({})
            }]
        );
        assert_eq!(resp.usage.cache_read_input_tokens, 3);
        assert_eq!(resp.container.unwrap().id, "ctr_1");
    }

    #[test]
    fn refusal_category_is_optional() {
        let mut resp: MessagesResponse = serde_json::from_value(json!({
            "id": "m", "model": "x", "content": [], "stop_reason": "refusal", "stop_details": null
        }))
        .unwrap();
        assert_eq!(resp.stop(), StopReason::Refusal);
        assert_eq!(resp.refusal_category(), None);
        resp.stop_details = Some(json!({"type": "refusal", "category": "cyber"}));
        assert_eq!(resp.refusal_category(), Some("cyber"));
    }

    #[test]
    fn request_omits_unset_fields_and_betas() {
        let req = MessagesRequest {
            model: "claude-haiku-5-5".into(),
            max_tokens: 256,
            messages: vec![Message::user_text("hi")],
            betas: vec!["some-beta".into()],
            ..Default::default()
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(
            v,
            json!({
                "model": "claude-haiku-5-5",
                "max_tokens": 256,
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })
        );
    }

    #[test]
    fn tool_result_marks_errors_only_when_failed() {
        assert!(
            tool_result_block("a", "ok", false)
                .get("is_error")
                .is_none()
        );
        assert_eq!(tool_result_block("a", "bad", true)["is_error"], true);
    }

    #[test]
    fn usage_accumulates() {
        let mut total = Usage::default();
        let one = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 4,
        };
        total.add(&one);
        total.add(&one);
        assert_eq!(total.output_tokens, 4);
        assert_eq!(total.cache_read_input_tokens, 8);
    }
}
