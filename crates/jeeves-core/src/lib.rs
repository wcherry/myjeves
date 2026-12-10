//! Jeeves core: configuration, durable store, audit log, policy gate, tool
//! registry and the agent loop that ties them to the Claude Messages API.

pub mod accounts;
pub mod agent;
pub mod chat;
pub mod config;
pub mod dispatch;
pub mod notify;
pub mod policy;
pub mod pricing;
pub mod router;
pub mod rules;
pub mod schedule;
pub mod scheduler;
pub mod secrets;
pub mod store;
pub mod tool;

pub use agent::{
    Agent, JobKind, JobStatus, PreparedJob, RunOutcome, RunRequest, Turn, VOICE_SOURCE,
};
pub use chat::{ChatService, ChatSink, IncomingMessage};
pub use config::{
    ChatConfig, Config, EmailAccount, EmailConfig, HomeAssistantConfig, MatrixConfig,
    NeutrinoConfig, PushConfig, RulesConfig, SchedulerConfig, UserLocation, WebConfig,
};
pub use dispatch::{Ask, CHAT_PREFIX, Dispatched, Dispatcher, Start, new_chat, reply_conversation};
pub use notify::{Notice, Notifier};
pub use policy::{ConfirmRequest, Confirmer, Decision, DenyAll, PolicyConfig, ToolClass};
pub use pricing::PricingConfig;
pub use router::{Route, Router};
pub use rules::{
    EntitySnapshot, Firing, HomeRules, NewRule, RULE_SOURCE, RuleAction, RulePatch, RuleRunner,
    RuleView, Trigger,
};
pub use schedule::{NewSchedule, SchedulePatch, ScheduleView, Schedules, Spec, SunEvent, SunTimes};
pub use scheduler::Scheduler;
pub use secrets::{DriveAccess, EmailCreds, NeutrinoCreds, SecretBox, Secrets, UserSecrets};
pub use store::{
    InviteRow, NewUser, PushDevice, RuleRow, ScheduleRow, Store, UserPrefs, UserRow, WatchItem,
};
pub use tool::{SharedTools, Tool, ToolContext, ToolRegistry, ToolSource, usable_read_only};
