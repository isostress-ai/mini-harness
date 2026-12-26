//! Mini Harness — plugin-based minimal agent runtime (facade + CLI).
//!
//! The crate is BOTH the `mini-harness` binary and the library facade
//! (`mini_harness`): the CLI and REPL in `main.rs` are a thin shell over
//! [`Agent`], and the public modules below re-export the workspace library
//! crates (`mini-harness-runtime`, `mini-harness-host`, `mini-harness-session`,
//! `mini-harness-protocol`, `mini-harness-core`). Tools, context management,
//! retry, permissions and usage live in plugins under `crates/plugins/`;
//! audit and report formatting live in `mini-harness-report`.

pub use mini_harness_runtime as agent;
pub use mini_harness_core::{config, estimate, util};
pub use mini_harness_host as plugin_host;
pub use mini_harness_protocol as protocol;
pub use mini_harness_session as session;

pub use agent::{Agent, Event, RuntimeOptions, DEFAULT_MAX_RETRY_ATTEMPTS};
pub use estimate::DEFAULT_CONTEXT_WINDOW;
pub use config::{effective_context_window, load_or_create, Config, PluginsConfig};
pub use plugin_host::{
    discover_plugins, load_manifest, resolve_command, Conn, HostApi, Manager, PluginInfo,
    PluginManifest, RpcError, StartOptions, COMMAND_TIMEOUT_MS, EVENT_TIMEOUT_MS,
    INIT_TIMEOUT_MS, SHUTDOWN_TIMEOUT_MS, TOOL_TIMEOUT_MS,
};
pub use protocol::{PluginManifest as Manifest, PROTOCOL_VERSION};
pub use session::{
    generate_id, list_sessions, load_session, save_session, SessionEntry, SessionFile,
    SessionSummary,
};
