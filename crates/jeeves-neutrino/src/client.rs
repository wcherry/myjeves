//! Neutrino REST client for calendar, tasks and reminders, authenticated
//! with a personal access token (`Authorization: Bearer ntp_…`). The token
//! only reaches the calendars and task lists it was given; anything else
//! answers 404.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde_json::Value;

pub struct NeutrinoClient {
    http: reqwest::Client,
    /// `https://host/api/v1`
    api: String,
    token: String,
}

impl NeutrinoClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let base = base_url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            bail!("Neutrino URL must start with http:// or https:// (got '{base}')");
        }
        let base = base.trim_end_matches("/api/v1");
        let token = token.trim();
        if !token.starts_with("ntp_") {
            bail!("the Neutrino token should be a personal access token starting with ntp_");
        }
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            api: format!("{base}/api/v1"),
            token: token.to_string(),
        })
    }

    /// Sends a request and returns the JSON body (`Null` for 204).
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let what = format!("{method} {path}");
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .query(query);
        if let Some(body) = body {
            req = req.json(body);
        }
        self.finish(&what, req).await
    }

    /// Sends a multipart form (Drive uploads).
    pub async fn upload(&self, path: &str, form: reqwest::multipart::Form) -> Result<Value> {
        let req = self
            .http
            .post(format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .multipart(form);
        self.finish(&format!("POST {path}"), req).await
    }

    async fn finish(&self, what: &str, req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = self.checked(what, req).await?;
        let text = resp.text().await.unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("Neutrino: {what}: bad JSON"))
    }

    /// Downloads a file's bytes, refusing more than `max` bytes.
    pub async fn download(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        let what = format!("GET {path}");
        let req = self
            .http
            .get(format!("{}{path}", self.api))
            .bearer_auth(&self.token);
        let mut resp = self.checked(&what, req).await?;
        if resp.content_length().is_some_and(|n| n > max as u64) {
            bail!("the file is too large to read ({} KB at most)", max / 1024);
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .with_context(|| format!("Neutrino: {what}"))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > max {
                bail!("the file is too large to read ({} KB at most)", max / 1024);
            }
        }
        Ok(body)
    }

    /// Sends a request; a non-2xx answer becomes an error the model can act on.
    async fn checked(&self, what: &str, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let resp = req
            .send()
            .await
            .with_context(|| format!("Neutrino: {what}"))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        let err: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let code = err["code"].as_str().unwrap_or("");
        let message = err["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| text.chars().take(300).collect());
        match (status.as_u16(), code) {
            (401, _) => bail!("Neutrino rejected the token (401): it may be expired or revoked"),
            (403, "PAT_SCOPE") => bail!(
                "the Neutrino access token doesn't have permission for this ({message}); \
                 the user can widen its scopes in Neutrino → Settings → Security → Access tokens"
            ),
            (403, "PAT_NOT_ALLOWED") => bail!("access tokens can't use {what}"),
            (404, _) => {
                bail!("not found (or outside the access token's reach): {what}")
            }
            (429, _) => bail!("Neutrino rate limit reached; try again in a minute"),
            (code, _) => bail!("Neutrino: {what}: HTTP {code} {message}"),
        }
    }

    pub async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    pub async fn send(&self, method: Method, path: &str, body: &Value) -> Result<Value> {
        self.request(method, path, &[], Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        self.request(Method::DELETE, path, &[], None).await?;
        Ok(())
    }
}

/// Path segment for an id from the model (ids are UUID-like).
pub fn id_segment(id: &str) -> Result<&str> {
    if !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(id)
    } else {
        bail!("invalid id '{id}'")
    }
}
