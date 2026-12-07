//! Minimal Claude Messages API client.
//!
//! There is no official Anthropic SDK for Rust, so this talks to
//! `POST /v1/messages` directly. Content blocks are kept as raw JSON so that
//! everything the API returns (thinking blocks, server tool use, web search
//! results, ...) is replayed back unchanged on the next request.

pub mod client;
pub mod types;

pub use client::{
    API_VERSION, ClaudeClient, ClientOptions, DEFAULT_BASE_URL, LlmBackend, LlmError,
};
pub use types::*;
