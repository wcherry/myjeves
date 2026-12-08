//! The policy gate: every tool call is classified and checked before it runs.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How consequential a tool call is. A tool declares a default class and can
/// escalate per call (e.g. a Home Assistant call that targets a lock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClass {
    /// Looks things up; changes nothing.
    Read,
    /// Changes something that is easy to undo (lights, own tasks and events).
    ReversibleWrite,
    /// Security-relevant devices: locks, garage doors, alarm panels.
    Sensitive,
    /// Deletes or overwrites things Jeeves did not create.
    Destructive,
    /// Visible to other people: messages, posts, purchases.
    ExternalFacing,
}

impl ToolClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReversibleWrite => "reversible_write",
            Self::Sensitive => "sensitive",
            Self::Destructive => "destructive",
            Self::ExternalFacing => "external_facing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Confirm,
    Deny,
}

impl Decision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Confirm => "confirm",
            Self::Deny => "deny",
        }
    }
}

/// What to do for each class. Defaults implement "mostly autonomous": act
/// freely on reads and reversible changes, ask before anything else.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyConfig {
    pub read: Decision,
    pub reversible_write: Decision,
    pub sensitive: Decision,
    pub destructive: Decision,
    pub external_facing: Decision,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            read: Decision::Allow,
            reversible_write: Decision::Allow,
            sensitive: Decision::Confirm,
            destructive: Decision::Confirm,
            external_facing: Decision::Confirm,
        }
    }
}

impl PolicyConfig {
    pub fn decide(&self, class: ToolClass) -> Decision {
        match class {
            ToolClass::Read => self.read,
            ToolClass::ReversibleWrite => self.reversible_write,
            ToolClass::Sensitive => self.sensitive,
            ToolClass::Destructive => self.destructive,
            ToolClass::ExternalFacing => self.external_facing,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfirmRequest {
    pub job_id: String,
    /// Whose job it is: only they may answer.
    pub user_id: String,
    pub tool: String,
    pub class: ToolClass,
    pub input: Value,
}

/// Asks the user to approve a tool call. The CLI prompts on the terminal;
/// later channels (Matrix reactions, the dashboard) implement the same trait.
#[async_trait]
pub trait Confirmer: Send + Sync {
    async fn confirm(&self, request: &ConfirmRequest) -> bool;
}

/// Declines every confirmation (used when nobody is there to ask).
pub struct DenyAll;

#[async_trait]
impl Confirmer for DenyAll {
    async fn confirm(&self, _request: &ConfirmRequest) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_mostly_autonomous() {
        let p = PolicyConfig::default();
        assert_eq!(p.decide(ToolClass::Read), Decision::Allow);
        assert_eq!(p.decide(ToolClass::ReversibleWrite), Decision::Allow);
        assert_eq!(p.decide(ToolClass::Sensitive), Decision::Confirm);
        assert_eq!(p.decide(ToolClass::Destructive), Decision::Confirm);
        assert_eq!(p.decide(ToolClass::ExternalFacing), Decision::Confirm);
    }
}
