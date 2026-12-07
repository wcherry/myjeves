use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use serde::Deserialize;

use crate::types::{MessagesRequest, MessagesResponse};

/// API version sent in the `anthropic-version` header.
pub const API_VERSION: &str = "2026-10-21";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("Claude API error {status} ({kind}): {message}")]
    Api {
        status: u16,
        kind: String,
        message: String,
    },
    #[error("request to the Claude API failed: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("could not decode the Claude API response: {0}")]
    Decode(#[from] serde_json::Error),
}

/// Anything that can answer a Messages request. Implemented by
/// [`ClaudeClient`]; tests substitute a scripted backend.
#[async_trait]
pub trait LlmBackend: Send + Sync {
    async fn create(&self, request: &MessagesRequest) -> Result<MessagesResponse, LlmError>;
}

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub base_url: String,
    /// Retries for 408/409/429/5xx responses and connection failures.
    pub max_retries: u32,
    pub timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            max_retries: 3,
            timeout: Duration::from_secs(600),
        }
    }
}

pub struct ClaudeClient {
    http: reqwest::Client,
    api_key: String,
    opts: ClientOptions,
}

impl ClaudeClient {
    pub fn new(api_key: impl Into<String>, opts: ClientOptions) -> Result<Self, LlmError> {
        let http = reqwest::Client::builder()
            .timeout(opts.timeout)
            .user_agent(concat!("jeeves/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            api_key: api_key.into(),
            opts,
        })
    }

    fn url(&self) -> String {
        format!("{}/v1/messages", self.opts.base_url.trim_end_matches('/'))
    }
}

fn is_retryable(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 409 | 429) || status.is_server_error()
}

fn backoff(attempt: u32, retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or_else(|| Duration::from_millis(500 * 2u64.pow(attempt.min(6))))
        .min(Duration::from_secs(60))
}

/// Extracts `(type, message)` from an API error body, falling back to the raw text.
fn parse_error(body: &[u8]) -> (String, String) {
    #[derive(Deserialize)]
    struct Envelope {
        error: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        #[serde(rename = "type")]
        kind: String,
        message: String,
    }
    match serde_json::from_slice::<Envelope>(body) {
        Ok(e) => (e.error.kind, e.error.message),
        Err(_) => (
            "unknown".into(),
            String::from_utf8_lossy(body).chars().take(500).collect(),
        ),
    }
}

#[async_trait]
impl LlmBackend for ClaudeClient {
    async fn create(&self, request: &MessagesRequest) -> Result<MessagesResponse, LlmError> {
        let url = self.url();
        let mut attempt = 0;
        loop {
            let mut builder = self
                .http
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", API_VERSION)
                .header(CONTENT_TYPE, "application/json")
                .json(request);
            if !request.betas.is_empty() {
                builder = builder.header("anthropic-beta", request.betas.join(","));
            }

            match builder.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after = resp
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let body = resp.bytes().await?;
                    if status.is_success() {
                        return Ok(serde_json::from_slice(&body)?);
                    }
                    let (kind, message) = parse_error(&body);
                    if is_retryable(status) && attempt < self.opts.max_retries {
                        let wait = backoff(attempt, retry_after);
                        tracing::warn!(%status, %kind, ?wait, attempt, "Claude API error, retrying");
                        tokio::time::sleep(wait).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(LlmError::Api {
                        status: status.as_u16(),
                        kind,
                        message,
                    });
                }
                Err(e) if (e.is_connect() || e.is_timeout()) && attempt < self.opts.max_retries => {
                    let wait = backoff(attempt, None);
                    tracing::warn!(error = %e, ?wait, attempt, "Claude API unreachable, retrying");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_api_error_envelope() {
        let body =
            br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(
            parse_error(body),
            ("overloaded_error".into(), "Overloaded".into())
        );
        assert_eq!(parse_error(b"<html>bad gateway</html>").0, "unknown");
    }

    #[test]
    fn retry_policy() {
        assert!(is_retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable(StatusCode::from_u16(529).unwrap()));
        assert!(!is_retryable(StatusCode::BAD_REQUEST));
        assert!(!is_retryable(StatusCode::UNAUTHORIZED));
        assert_eq!(backoff(0, None), Duration::from_millis(500));
        assert_eq!(
            backoff(2, Some(Duration::from_secs(7))),
            Duration::from_secs(7)
        );
        assert_eq!(backoff(20, None), Duration::from_secs(32));
        assert_eq!(
            backoff(0, Some(Duration::from_secs(600))),
            Duration::from_secs(60)
        );
    }
}
