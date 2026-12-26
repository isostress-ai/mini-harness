//! Plugin protocol constants, JSON-RPC envelopes, manifests and the RFC 7386
//! merge patch used for event patches.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Wire protocol version spoken by both the kernel and `plugin-sdk`.
pub const PROTOCOL_VERSION: u64 = 1;
/// Version string reported to plugins and shown in the REPL banner.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Maximum line length accepted from a plugin (32 MiB).
pub const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;

pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;
pub const ERR_CANCELLED: i64 = -32800;
pub const ERR_NO_UI: i64 = -32001;
pub const ERR_UNAVAILABLE: i64 = -32002;

/// Event names a plugin may subscribe to in `initialize`.
pub const ALLOWED_EVENTS: [&str; 8] = [
    "session_start",
    "context",
    "tool_call",
    "tool_result",
    "message_end",
    "provider_error",
    "turn_end",
    "session_shutdown",
];

/// Kernel built-in commands that plugins may not override.
pub const BUILTIN_COMMAND_NAMES: &[&str] = &[
    "help",
    "status",
    "sessions",
    "tools",
    "plugins",
    "new",
    "resume",
    "context",
    "export",
    "compress",
    "quit",
];

/// A JSON-RPC error object as used on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_PARAMS, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Command metadata advertised by a plugin.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// A plugin manifest as stored in `plugins/<id>/plugin.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_true")]
    pub default_enabled: bool,
    /// Load/dispatch order hint: lower runs first; ties break by directory name.
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub settings: Value,
    /// Directory containing `plugin.json` (not serialized).
    #[serde(skip)]
    pub base_dir: PathBuf,
}

fn default_version() -> String {
    "0.0.0".to_string()
}

fn default_true() -> bool {
    true
}

impl PluginManifest {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// Tool names must be 1–64 characters of `[A-Za-z0-9_-]`.
pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// RFC 7386 JSON merge patch: apply `patch` to `target` in place.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    match patch {
        Value::Object(patch_obj) => {
            if !target.is_object() {
                *target = Value::Object(serde_json::Map::new());
            }
            if let Some(target_obj) = target.as_object_mut() {
                for (key, value) in patch_obj {
                    if value.is_null() {
                        target_obj.remove(key);
                    } else {
                        let entry = target_obj.entry(key.clone()).or_insert(Value::Null);
                        merge_patch(entry, value);
                    }
                }
            }
        }
        _ => *target = patch.clone(),
    }
}

/// Build a JSON-RPC request line (with trailing newline).
pub fn request_line(id: u64, method: &str, params: &Value) -> String {
    let mut line = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    line.push('\n');
    line
}

/// Build a JSON-RPC notification line (with trailing newline).
pub fn notification_line(method: &str, params: &Value) -> String {
    let mut line = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
    .to_string();
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_patch_adds_replaces_and_removes_keys() {
        let mut target = json!({"a": 1, "b": {"c": 2, "d": 3}});
        merge_patch(
            &mut target,
            &json!({"a": 9, "b": {"c": null, "e": 4}, "f": null}),
        );
        assert_eq!(target, json!({"a": 9, "b": {"d": 3, "e": 4}}));
    }

    #[test]
    fn merge_patch_replaces_non_objects_and_creates_objects() {
        let mut target = json!("text");
        merge_patch(&mut target, &json!({"messages": []}));
        assert_eq!(target, json!({"messages": []}));

        let mut target = json!({"messages": [1, 2]});
        merge_patch(&mut target, &json!({"messages": [3]}));
        assert_eq!(target, json!({"messages": [3]}));
    }

    #[test]
    fn envelope_lines_are_single_line_json() {
        let line = request_line(3, "tool.execute", &json!({"name": "read"}));
        assert!(line.ends_with('\n'));
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["id"], 3);
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["method"], "tool.execute");

        let line = notification_line("initialized", &json!({}));
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert!(value.get("id").is_none());
        assert_eq!(value["method"], "initialized");
    }

    #[test]
    fn manifest_parses_camel_case_defaults() {
        let manifest: PluginManifest = serde_json::from_value(json!({
            "id": "tool-read",
            "command": "mini-harness-ext",
            "args": ["tool-read"],
            "defaultEnabled": false
        }))
        .unwrap();
        assert_eq!(manifest.id, "tool-read");
        assert_eq!(manifest.name, None);
        assert_eq!(manifest.version, "0.0.0");
        assert_eq!(manifest.default_enabled, false);
        assert_eq!(manifest.args, vec!["tool-read".to_string()]);
    }
}
