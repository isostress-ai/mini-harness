//! A minimal tool-only agent.
//!
//! The crate never adds a system prompt, never reads AGENTS.md/CLAUDE.md and
//! has no skill discovery. The model sees only `user`, `assistant` and `tool`
//! messages; both provider transports reject a `system` role outright.

pub mod agent;
pub mod context;
pub mod provider;
pub mod session;
pub mod tools;

pub use agent::{Agent, Event, SessionRef};
pub use context::Context;
pub use provider::{
    AnthropicProvider, ChatRequest, ChatRequest as ProviderRequest, FunctionCall, Message,
    OpenAiProvider, Provider, StreamEvent, ToolCall, ToolSpec,
};
pub use session::{
    generate_id, list_sessions, load_session, save_session, SessionFile, SessionSummary,
};
pub use tools::{Tool, ToolRegistry};
