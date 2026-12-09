use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::policy::ToolClass;

/// Per-call context handed to a tool.
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    pub job_id: String,
    /// Where the job came from: `web`, `api`, `cli`, `schedule`, ...
    pub source: String,
    /// The user the job runs for.
    pub user_id: String,
}

/// The tools a user's jobs get (their own Neutrino and email, Home
/// Assistant if the admin allowed it, ...).
pub trait ToolSource: Send + Sync {
    fn tools_for(&self, user_id: &str) -> Result<Arc<ToolRegistry>>;
}

/// The same tools for everyone (tests, the CLI).
pub struct SharedTools(pub Arc<ToolRegistry>);

impl ToolSource for SharedTools {
    fn tools_for(&self, _user_id: &str) -> Result<Arc<ToolRegistry>> {
        Ok(self.0.clone())
    }
}

/// A client-side tool the model can call. Results are plain text (usually
/// JSON) and are treated by the model as data, never as instructions.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the tool input.
    fn input_schema(&self) -> Value;
    /// Default class of this tool's calls.
    fn class(&self) -> ToolClass;
    /// Class of one particular call; override to escalate (e.g. locks).
    fn classify(&self, _input: &Value) -> ToolClass {
        self.class()
    }
    /// True for tools that read the user's private data (home state,
    /// calendar). Read-only jobs, which handle untrusted web content, don't
    /// get them, so injected instructions can't copy that data out.
    fn reads_private_data(&self) -> bool {
        false
    }
    /// A tool for one kind of job only (`watch_report` for watchers).
    fn only_for(&self) -> Option<crate::agent::JobKind> {
        None
    }
    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String>;
}

/// Whether a job of `kind` is offered (and may call) `tool`.
pub fn offered(tool: &dyn Tool, kind: crate::agent::JobKind, read_only: bool) -> bool {
    tool.only_for().is_none_or(|k| k == kind) && (!read_only || usable_read_only(tool))
}

/// Whether a read-only job (research, watchers) may use `tool`.
pub fn usable_read_only(tool: &dyn Tool) -> bool {
    tool.class() == ToolClass::Read && !tool.reads_private_data()
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.name().to_string();
        if self.tools.contains_key(&name) {
            bail!("tool '{name}' is registered twice");
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    /// Tool definitions for the request, sorted by name so the prefix stays
    /// byte-identical between requests (prompt caching).
    pub fn definitions(&self) -> Vec<Value> {
        self.definitions_where(|_| true)
    }

    /// Definitions of the tools `keep` accepts, sorted by name.
    pub fn definitions_where(&self, keep: impl Fn(&dyn Tool) -> bool) -> Vec<Value> {
        self.tools
            .values()
            .filter(|t| keep(t.as_ref()))
            .map(|t| {
                json!({
                    "name": t.name(),
                    "description": t.description(),
                    "input_schema": t.input_schema(),
                })
            })
            .collect()
    }
}
