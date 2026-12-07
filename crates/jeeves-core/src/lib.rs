//! Jeeves core: configuration, durable store, audit log, policy gate, tool
//! registry and the agent loop that ties them to the Claude Messages API.

pub mod agent;
pub mod config;
pub mod policy;
pub mod pricing;
pub mod store;
pub mod tool;

pub use agent::{Agent, JobStatus, RunOutcome, RunRequest};
pub use config::Config;
pub use policy::{ConfirmRequest, Confirmer, Decision, DenyAll, PolicyConfig, ToolClass};
pub use pricing::PricingConfig;
pub use store::Store;
pub use tool::{Tool, ToolContext, ToolRegistry};
