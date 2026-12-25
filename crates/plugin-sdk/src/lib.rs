//! `mini-harness-plugin-sdk` — Rust SDK for mini-harness plugins.
//!
//! A plugin is a separate process speaking JSON-RPC 2.0 over stdio (NDJSON,
//! protocol version 1). Implement [`Plugin`] and call [`run`]:
//!
//! ```ignore
//! struct MyPlugin { /* state */ }
//! impl Default for MyPlugin { fn default() -> Self { Self { /* .. */ } } }
//! impl Plugin for MyPlugin {
//!     fn initialize(&mut self, init: &Init) -> InitReply {
//!         InitReply::new().tool(ToolDef::new("echo", "Echo text", json!({"type":"object"})))
//!     }
//!     fn tool(&mut self, call: ToolCall, host: &Host) -> ToolOutcome {
//!         ToolOutcome::ok(format!("echo: {}", call.params))
//!     }
//! }
//! fn main() { mini_harness_plugin_sdk::run::<MyPlugin>() }
//! ```
//!
//! Rules for plugin authors:
//! * stdout is protocol-only; log with `eprintln!` (the kernel prefixes lines
//!   with `[<id>]`).
//! * Never call `std::process::exit` from a handler; return an outcome instead.
//! * Do not read environment variables directly. The kernel starts plugins with
//!   a whitelisted environment; per-plugin settings arrive in [`Init::settings`].
//! * `tool` output text is model-visible (English, following the established tool style);
//!   user-facing `ui_notify` messages are Chinese.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

/// Protocol version spoken by this SDK.
pub const PROTOCOL_VERSION: u64 = 1;

// ---------------------------------------------------------------------------
// Values shared with the kernel
// ---------------------------------------------------------------------------

/// Execution context passed with every tool/event/command call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Ctx {
    pub cwd: String,
    #[serde(default)]
    pub session_id: String,
    pub data_dir: String,
    pub mode: String,
}

/// `initialize` params from the kernel.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Init {
    pub protocol_version: u64,
    pub core_version: String,
    pub cwd: String,
    pub data_dir: String,
    #[serde(default)]
    pub session_id: String,
    pub mode: String,
    #[serde(rename = "hasUI")]
    pub has_ui: bool,
    #[serde(default)]
    pub settings: Value,
}

impl Init {
    /// Raw settings object for this plugin (from `plugin.json` + config).
    pub fn settings(&self) -> &Value {
        &self.settings
    }

    fn setting(&self, key: &str) -> Option<&Value> {
        self.settings.get(key)
    }

    /// Read a string setting; returns `default` when missing or not a string.
    pub fn setting_str(&self, key: &str, default: &str) -> String {
        self.setting(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| default.to_string())
    }

    /// Read an unsigned integer setting; returns `default` when missing/invalid.
    pub fn setting_u64(&self, key: &str, default: u64) -> u64 {
        self.setting(key)
            .and_then(|v| v.as_u64())
            .unwrap_or(default)
    }

    /// Read a floating-point setting; integers are accepted as well.
    pub fn setting_f64(&self, key: &str, default: f64) -> f64 {
        self.setting(key)
            .and_then(|v| v.as_f64())
            .unwrap_or(default)
    }

    /// Read a boolean setting; returns `default` when missing/invalid.
    pub fn setting_bool(&self, key: &str, default: bool) -> bool {
        self.setting(key).and_then(|v| v.as_bool()).unwrap_or(default)
    }

    /// Read a string-array setting; returns an empty vector when missing/invalid.
    pub fn setting_string_array(&self, key: &str) -> Vec<String> {
        self.setting(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// A tool declaration returned from [`Plugin::initialize`].
#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolDef {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// A slash-command declaration returned from [`Plugin::initialize`].
#[derive(Debug, Clone, Serialize)]
pub struct CommandDef {
    pub name: String,
    pub description: String,
}

impl CommandDef {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
    }
}

/// The plugin's response to `initialize`.
#[derive(Debug, Clone, Default)]
pub struct InitReply {
    pub tools: Vec<ToolDef>,
    pub commands: Vec<CommandDef>,
    pub events: Vec<String>,
}

impl InitReply {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tool(mut self, tool: ToolDef) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn command(mut self, command: CommandDef) -> Self {
        self.commands.push(command);
        self
    }

    pub fn event(mut self, name: impl Into<String>) -> Self {
        self.events.push(name.into());
        self
    }
}

/// A `tool.execute` call from the kernel.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub name: String,
    pub params: Value,
    pub ctx: Ctx,
}

/// Result of a tool invocation.
#[derive(Debug, Clone, Serialize)]
pub struct ToolOutcome {
    pub content: String,
    #[serde(rename = "isError", skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ToolOutcome {
    /// Successful tool output.
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            details: None,
        }
    }

    /// Failed tool output; `content` should read like an error message.
    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            details: None,
        }
    }

    /// Convert `Ok(text)` / `Err(message)` into an outcome.
    pub fn from_result(result: Result<String, String>) -> Self {
        match result {
            Ok(text) => Self::ok(text),
            Err(message) => Self::err(message),
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({"content": self.content, "isError": self.is_error}))
    }
}

/// A `command.run` call from the kernel.
#[derive(Debug, Clone)]
pub struct CommandCall {
    pub name: String,
    /// Raw argument string, already trimmed by the kernel (may be empty).
    pub args: String,
}

/// Result of an `event` dispatch. Either `result` or `patch` (or both) may be
/// present; the kernel interprets them per event type.
#[derive(Debug, Clone, Default)]
pub struct EventOutcome {
    pub result: Option<Value>,
    pub patch: Option<Value>,
}

impl EventOutcome {
    /// Do nothing / no opinion.
    pub fn none() -> Self {
        Self::default()
    }

    /// Return an event result (`{"result": ...}`).
    pub fn result(value: Value) -> Self {
        Self {
            result: Some(value),
            patch: None,
        }
    }

    /// Return an RFC 7386 merge patch (`{"patch": ...}`).
    pub fn patch(value: Value) -> Self {
        Self {
            result: None,
            patch: Some(value),
        }
    }

    /// Return both result and patch.
    pub fn result_and_patch(result: Value, patch: Value) -> Self {
        Self {
            result: Some(result),
            patch: Some(patch),
        }
    }

    fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(r) = &self.result {
            map.insert("result".into(), r.clone());
        }
        if let Some(p) = &self.patch {
            map.insert("patch".into(), p.clone());
        }
        Value::Object(map)
    }
}

/// Error returned by a host method call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub code: i64,
    pub message: String,
}

impl HostError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "host error (code {})", self.code)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for HostError {}

/// Token usage reported by `llm.complete`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

/// One message for `llm.complete` (only user/assistant; no tools, no system).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LlmMessage {
    pub role: String,
    pub content: String,
}

impl LlmMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}

/// Result of `llm.complete`.
#[derive(Debug, Clone, Deserialize)]
pub struct LlmResponse {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// Context usage estimate returned by `ctx.getContextUsage` / event payloads.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub tokens: u64,
    pub context_window: u64,
    pub percent: f64,
}

/// Snapshot returned by `ctx.getContext`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSnapshot {
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub message_seqs: Vec<Option<u64>>,
    pub usage: ContextUsage,
}

// ---------------------------------------------------------------------------
// Plugin trait
// ---------------------------------------------------------------------------

/// Implement this trait and pass the type to [`run`].
///
/// All methods have defaults so a plugin only overrides what it needs:
/// * `initialize`: declare tools, commands and subscribed events.
/// * `tool`: handle `tool.execute`.
/// * `command`: handle `/command` (return `Err(message)` for an error).
/// * `event`: handle subscribed kernel events.
pub trait Plugin: Default + 'static {
    /// Called once during the handshake. Return the plugin's declarations.
    fn initialize(&mut self, init: &Init) -> InitReply;

    /// Handle a tool invocation.
    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        ToolOutcome::err(format!("unknown tool: {}", call.name))
    }

    /// Handle a slash command. Use `host.ui_notify(...)` for user output.
    fn command(&mut self, cmd: CommandCall, _host: &Host) -> Result<(), String> {
        Err(format!("unknown command: {}", cmd.name))
    }

    /// Handle a subscribed kernel event. `name` is the subscribed event name.
    fn event(&mut self, _name: &str, _event: &Value, _ctx: &Ctx, _host: &Host) -> EventOutcome {
        EventOutcome::none()
    }
}

// ---------------------------------------------------------------------------
// Host (plugin -> kernel)
// ---------------------------------------------------------------------------

struct Shared {
    out: Mutex<io::Stdout>,
    pending: Mutex<HashMap<u64, Sender<Result<Value, HostError>>>>,
    next_id: AtomicU64,
    current_id: Mutex<Option<u64>>,
    cancel_flag: AtomicBool,
    disconnected: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            out: Mutex::new(io::stdout()),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            current_id: Mutex::new(None),
            cancel_flag: AtomicBool::new(false),
            disconnected: AtomicBool::new(false),
        }
    }

    fn write_line(&self, value: &Value) -> io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let text = serde_json::to_string(value)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        out.write_all(text.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()
    }
}

/// Handle given to plugin handlers for calling back into the kernel.
///
/// A `Host` is cheap to clone and can also be created with [`Host::dummy`] in
/// unit tests (all host calls fail with `-32002`, notifications are no-ops).
#[derive(Clone)]
pub struct Host {
    shared: Arc<Shared>,
    dummy: bool,
}

impl Host {
    /// A host that is not connected to a kernel; useful for unit tests of event
    /// handlers that do not need real host responses.
    pub fn dummy() -> Self {
        Self {
            shared: Arc::new(Shared::new()),
            dummy: true,
        }
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, HostError> {
        if self.dummy {
            return Err(HostError::new(-32002, "no host connection"));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.shared.disconnected.load(Ordering::SeqCst) {
                return Err(HostError::new(-32002, "kernel disconnected"));
            }
            pending.insert(id, tx);
        }
        if let Err(e) = self.shared.write_line(&message) {
            self.shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(HostError::new(-32002, format!("write failed: {e}")));
        }
        match rx.recv() {
            Ok(result) => result,
            Err(_) => Err(HostError::new(-32002, "kernel disconnected")),
        }
    }

    fn notify(&self, method: &str, params: Value) {
        if self.dummy {
            return;
        }
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.shared.write_line(&message);
    }

    /// Ask the kernel to run a one-off LLM completion.
    ///
    /// `purpose` should be `"compact"` for summarization calls. `messages` must
    /// contain only `user`/`assistant` roles (the kernel rejects `system`).
    pub fn llm_complete(
        &self,
        purpose: &str,
        messages: &[LlmMessage],
        max_tokens: Option<u32>,
    ) -> Result<LlmResponse, HostError> {
        let mut params = json!({
            "purpose": purpose,
            "messages": messages,
        });
        if let Some(limit) = max_tokens {
            params["maxTokens"] = json!(limit);
        }
        let value = self.request("llm.complete", params)?;
        serde_json::from_value(value)
            .map_err(|e| HostError::new(-32603, format!("invalid llm.complete result: {e}")))
    }

    /// Fetch the rendered messages and usage estimate from the kernel.
    pub fn get_context(&self) -> Result<ContextSnapshot, HostError> {
        let value = self.request("ctx.getContext", json!({}))?;
        serde_json::from_value(value)
            .map_err(|e| HostError::new(-32603, format!("invalid ctx.getContext result: {e}")))
    }

    /// Fetch only the context usage estimate.
    pub fn get_context_usage(&self) -> Result<ContextUsage, HostError> {
        let value = self.request("ctx.getContextUsage", json!({}))?;
        serde_json::from_value(value)
            .map_err(|e| HostError::new(-32603, format!("invalid ctx.getContextUsage result: {e}")))
    }

    /// Replace the conversation prefix with a summary, keeping messages from
    /// `kept_from_seq` (a `user` message seq) onward.
    pub fn session_compact(&self, summary: &str, kept_from_seq: u64) -> Result<(), HostError> {
        self.request(
            "session.compact",
            json!({"summary": summary, "keptFromSeq": kept_from_seq}),
        )?;
        Ok(())
    }

    /// Ask the user for confirmation (REPL only; other modes answer `false`).
    pub fn ui_confirm(&self, title: &str, message: Option<&str>) -> Result<bool, HostError> {
        let mut params = json!({"title": title});
        if let Some(text) = message {
            params["message"] = json!(text);
        }
        let value = self.request("ui.confirm", params)?;
        value
            .get("confirmed")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| HostError::new(-32603, "invalid ui.confirm result"))
    }

    /// Print one line to the kernel's stdout.
    pub fn ui_notify(&self, message: &str, level: Option<&str>) {
        let mut params = json!({"message": message});
        if let Some(lvl) = level {
            params["level"] = json!(lvl);
        }
        self.notify("ui.notify", params);
    }

    /// Append an `event` line to the session's audit log.
    pub fn audit_log_event(&self, kind: &str, detail: &Value) {
        self.notify("audit.logEvent", json!({"kind": kind, "detail": detail}));
    }

    /// Whether the kernel asked the in-flight request to cancel.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel_flag.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Protocol loop
// ---------------------------------------------------------------------------

enum ReaderMsg {
    Request(Value),
    Exit,
}

fn write_error(shared: &Shared, id: Value, code: i64, message: &str) {
    let _ = shared.write_line(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    }));
}

fn reader_loop(shared: Arc<Shared>, tx: Sender<ReaderMsg>) {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                write_error(&shared, Value::Null, -32700, "parse error");
                continue;
            }
        };
        if message.get("method").is_some() {
            if message.get("id").map(|id| !id.is_null()).unwrap_or(false) {
                if tx.send(ReaderMsg::Request(message)).is_err() {
                    return;
                }
            } else {
                let method = message
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                match method {
                    "$/cancelRequest" => {
                        let id = message.pointer("/params/id").and_then(|v| v.as_u64());
                        if let Some(id) = id {
                            let current = *shared.current_id.lock().unwrap_or_else(|e| e.into_inner());
                            if current == Some(id) {
                                shared.cancel_flag.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    "exit" => {
                        let _ = tx.send(ReaderMsg::Exit);
                        return;
                    }
                    _ => {}
                }
            }
        } else if let Some(id) = message.get("id").and_then(|v| v.as_u64()) {
            let sender = shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(sender) = sender {
                let result = if let Some(err) = message.get("error") {
                    let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(-32603);
                    let text = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("host error")
                        .to_string();
                    Err(HostError::new(code, text))
                } else {
                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = sender.send(result);
            }
        }
    }
    // EOF from the kernel: fail any in-flight host calls, then let the loop end.
    shared.disconnected.store(true, Ordering::SeqCst);
    let _ = tx.send(ReaderMsg::Exit);
    let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(HostError::new(-32002, "kernel disconnected")));
    }
}

fn required_str(params: &Value, key: &str) -> Result<String, (i64, String)> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| (-32602, format!("missing string field `{key}`")))
}

fn handle_request<P: Plugin>(
    plugin: &mut P,
    host: &Host,
    method: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let init: Init = serde_json::from_value(params.clone())
                .map_err(|e| (-32602, format!("invalid initialize params: {e}")))?;
            let reply = plugin.initialize(&init);
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "tools": reply.tools,
                "commands": reply.commands,
                "events": reply.events,
            }))
        }
        "tool.execute" => {
            let tool_call_id = required_str(params, "toolCallId")?;
            let name = required_str(params, "name")?;
            let call_params = params.get("params").cloned().unwrap_or(Value::Null);
            let ctx: Ctx = serde_json::from_value(
                params.get("ctx").cloned().unwrap_or(Value::Null),
            )
            .map_err(|e| (-32602, format!("invalid ctx: {e}")))?;
            let call = ToolCall {
                tool_call_id,
                name,
                params: call_params,
                ctx,
            };
            let outcome = plugin.tool(call, host);
            Ok(outcome.to_json())
        }
        "event" => {
            let name = required_str(params, "name")?;
            let event = params.get("event").cloned().unwrap_or(Value::Null);
            let ctx: Ctx = serde_json::from_value(
                params.get("ctx").cloned().unwrap_or(Value::Null),
            )
            .map_err(|e| (-32602, format!("invalid ctx: {e}")))?;
            let outcome = plugin.event(&name, &event, &ctx, host);
            Ok(outcome.to_json())
        }
        "command.run" => {
            let name = required_str(params, "name")?;
            let args = params
                .get("args")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            plugin
                .command(CommandCall { name, args }, host)
                .map_err(|e| (-32603, e))?;
            Ok(Value::Null)
        }
        "shutdown" => Ok(Value::Null),
        other => Err((-32601, format!("method not found: {other}"))),
    }
}

fn serve<P: Plugin>() -> i32 {
    let shared = Arc::new(Shared::new());
    let (tx, rx) = mpsc::channel();
    let reader_shared = Arc::clone(&shared);
    let reader = std::thread::Builder::new()
        .name("plugin-sdk-reader".into())
        .spawn(move || reader_loop(reader_shared, tx));
    if reader.is_err() {
        eprintln!("mini-harness-plugin-sdk: failed to start stdin reader thread");
        return 1;
    }

    let host = Host {
        shared: Arc::clone(&shared),
        dummy: false,
    };
    let mut plugin = P::default();

    while let Ok(message) = rx.recv() {
        match message {
            ReaderMsg::Exit => break,
            ReaderMsg::Request(request) => {
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let method = request
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let params = request.get("params").cloned().unwrap_or(Value::Null);

                if let Some(numeric) = id.as_u64() {
                    *shared.current_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(numeric);
                    shared.cancel_flag.store(false, Ordering::SeqCst);
                }
                let result = handle_request::<P>(&mut plugin, &host, &method, &params);
                let cancelled = shared.cancel_flag.load(Ordering::SeqCst);
                if id.as_u64().is_some() {
                    *shared.current_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }

                let response = match result {
                    Ok(_) if cancelled => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32800, "message": "cancelled"},
                    }),
                    Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": code, "message": message},
                    }),
                };
                if shared.write_line(&response).is_err() {
                    break;
                }
            }
        }
    }
    0
}

/// Entry point for plugin binaries.
///
/// Calls [`serve`] with `P` and exits the process with its return code.
pub fn run<P: Plugin>() -> ! {
    let code = serve::<P>();
    std::process::exit(code)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct EchoPlugin {
        max_chars: u64,
    }

    impl Plugin for EchoPlugin {
        fn initialize(&mut self, init: &Init) -> InitReply {
            self.max_chars = init.setting_u64("maxChars", 10);
            InitReply::new()
                .tool(ToolDef::new(
                    "echo",
                    "Echo text",
                    json!({"type": "object", "properties": {"text": {"type": "string"}}}),
                ))
                .command(CommandDef::new("ping", "Ping"))
                .event("tool_result")
        }

        fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
            if call.name == "echo" {
                let text = call.params.get("text").and_then(|v| v.as_str()).unwrap_or("");
                ToolOutcome::ok(format!("echo: {text}"))
            } else {
                ToolOutcome::err(format!("unknown tool: {}", call.name))
            }
        }

        fn command(&mut self, cmd: CommandCall, host: &Host) -> Result<(), String> {
            if cmd.name == "ping" {
                host.ui_notify(&format!("pong {}", cmd.args), None);
                Ok(())
            } else {
                Err(format!("unknown command: {}", cmd.name))
            }
        }

        fn event(
            &mut self,
            name: &str,
            event: &Value,
            _ctx: &Ctx,
            _host: &Host,
        ) -> EventOutcome {
            if name == "tool_result" {
                let content = event.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let suffix = format!("[{}]", self.max_chars);
                EventOutcome::patch(json!({"content": format!("{content}{suffix}")}))
            } else {
                EventOutcome::none()
            }
        }
    }

    fn init_params() -> Value {
        json!({
            "protocolVersion": 1,
            "coreVersion": "0.1.0-alpha.1",
            "cwd": "work",
            "dataDir": "work/data",
            "sessionId": "s1",
            "mode": "repl",
            "hasUI": true,
            "settings": {"maxChars": 42}
        })
    }

    fn ctx() -> Value {
        json!({"cwd": "work", "sessionId": "s1", "dataDir": "work/data", "mode": "repl"})
    }

    #[test]
    fn initialize_declares_tools_commands_events() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        let result = handle_request(&mut plugin, &host, "initialize", &init_params()).unwrap();
        assert_eq!(result["protocolVersion"], json!(1));
        assert_eq!(result["tools"][0]["name"], json!("echo"));
        assert_eq!(result["commands"][0]["name"], json!("ping"));
        assert_eq!(result["events"], json!(["tool_result"]));
        assert_eq!(plugin.max_chars, 42);
    }

    #[test]
    fn tool_execute_returns_content_and_error_flag() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        handle_request(&mut plugin, &host, "initialize", &init_params()).unwrap();

        let params = json!({
            "toolCallId": "c1",
            "name": "echo",
            "params": {"text": "hi"},
            "ctx": ctx()
        });
        let ok = handle_request(&mut plugin, &host, "tool.execute", &params).unwrap();
        assert_eq!(ok["content"], json!("echo: hi"));
        assert!(ok.get("isError").is_none());

        let bad = json!({
            "toolCallId": "c2",
            "name": "nope",
            "params": {},
            "ctx": ctx()
        });
        let err = handle_request(&mut plugin, &host, "tool.execute", &bad).unwrap();
        assert_eq!(err["isError"], json!(true));
        assert!(err["content"].as_str().unwrap().contains("unknown tool"));
    }

    #[test]
    fn event_dispatch_returns_patch() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        handle_request(&mut plugin, &host, "initialize", &init_params()).unwrap();
        let params = json!({
            "name": "tool_result",
            "event": {"type": "tool_result", "content": "hello"},
            "ctx": ctx()
        });
        let out = handle_request(&mut plugin, &host, "event", &params).unwrap();
        assert_eq!(out["patch"]["content"], json!("hello[42]"));
        assert!(out.get("result").is_none());
    }

    #[test]
    fn unknown_method_and_bad_params_are_errors() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        let err = handle_request(&mut plugin, &host, "nope", &json!({})).unwrap_err();
        assert_eq!(err.0, -32601);
        let err = handle_request(&mut plugin, &host, "tool.execute", &json!({})).unwrap_err();
        assert_eq!(err.0, -32602);
    }

    #[test]
    fn command_unknown_returns_internal_error() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        let params = json!({"name": "nope", "args": ""});
        let err = handle_request(&mut plugin, &host, "command.run", &params).unwrap_err();
        assert_eq!(err.0, -32603);
    }

    #[test]
    fn shutdown_returns_null() {
        let mut plugin = EchoPlugin::default();
        let host = Host::dummy();
        let out = handle_request(&mut plugin, &host, "shutdown", &json!({})).unwrap();
        assert!(out.is_null());
    }

    #[test]
    fn init_settings_accessors() {
        let init: Init = serde_json::from_value(json!({
            "protocolVersion": 1,
            "coreVersion": "0.1.0-alpha.1",
            "cwd": "work",
            "dataDir": "work/data",
            "sessionId": "",
            "mode": "print",
            "hasUI": false,
            "settings": {"s": "x", "n": 7, "f": 2.5, "b": true, "arr": ["a", 3, "b"]}
        }))
        .unwrap();
        assert_eq!(init.setting_str("s", "d"), "x");
        assert_eq!(init.setting_str("missing", "d"), "d");
        assert_eq!(init.setting_u64("n", 1), 7);
        assert_eq!(init.setting_u64("s", 1), 1);
        assert_eq!(init.setting_f64("f", 0.0), 2.5);
        assert_eq!(init.setting_f64("n", 0.0), 7.0);
        assert!(init.setting_bool("b", false));
        assert!(!init.setting_bool("missing", false));
        assert_eq!(init.setting_string_array("arr"), vec!["a", "b"]);
    }

    #[test]
    fn host_dummy_errors_are_reported() {
        let host = Host::dummy();
        let err = host.get_context_usage().unwrap_err();
        assert_eq!(err.code, -32002);
        assert!(!host.is_cancelled());
        host.ui_notify("ignored", None);
        host.audit_log_event("x", &json!({}));
    }

    #[test]
    fn outcome_json_shapes() {
        assert_eq!(
            ToolOutcome::ok("done").to_json(),
            json!({"content": "done"})
        );
        assert_eq!(
            ToolOutcome::err("bad").to_json(),
            json!({"content": "bad", "isError": true})
        );
        assert_eq!(EventOutcome::none().to_json(), json!({}));
        assert_eq!(
            EventOutcome::result(json!({"block": true})).to_json(),
            json!({"result": {"block": true}})
        );
        assert_eq!(
            EventOutcome::patch(json!({"content": "x"})).to_json(),
            json!({"patch": {"content": "x"}})
        );
    }
}
