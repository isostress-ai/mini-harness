//! Plugin host: manifest discovery, process lifecycle, line-delimited
//! JSON-RPC 2.0 transport, timeouts and cancellation.
//!
//! One `Conn` wraps one plugin process. Requests from the kernel are
//! synchronous (a waiting thread per in-flight request is avoided: the caller
//! blocks on a channel fed by the reader thread). Requests from the plugin to
//! the kernel (`llm.complete`, `ctx.getContext`, ...) are handled on a helper
//! thread so the reader never stops draining responses.

use mini_harness_core::config::{merge_settings, PluginsConfig};
pub use mini_harness_protocol::{CommandInfo, PluginManifest, RpcError};
use mini_harness_protocol::{
    notification_line, request_line, valid_tool_name,
    ALLOWED_EVENTS, BUILTIN_COMMAND_NAMES, CORE_VERSION, ERR_CANCELLED, ERR_INTERNAL,
    ERR_UNAVAILABLE, MAX_LINE_BYTES, PROTOCOL_VERSION,
};
use mini_harness_provider::{ToolFunction, ToolSpec};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const INIT_TIMEOUT_MS: u64 = 10_000;
pub const TOOL_TIMEOUT_MS: u64 = 300_000;
pub const EVENT_TIMEOUT_MS: u64 = 180_000;
pub const SESSION_START_TIMEOUT_MS: u64 = 10_000;
pub const SESSION_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const COMMAND_TIMEOUT_MS: u64 = 60_000;
pub const SHUTDOWN_TIMEOUT_MS: u64 = 2_000;

/// Baseline environment variables inherited by each plugin process.
///
/// `allowed_env_keys` merges this list with manifest `env` names and then
/// filters out API-key, secret and token names.
const ENV_WHITELIST: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "USER",
    "LOGNAME",
    "SHELL",
];

#[cfg(windows)]
const ENV_WHITELIST_WINDOWS: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "NUMBER_OF_PROCESSORS",
];

/// Host-side callbacks used to answer plugin→kernel requests and to record
/// `plugin_error` audit events.
pub trait HostApi: Send + Sync + 'static {
    /// Answer a host request (`llm.complete`, `ctx.getContext`, ...).
    fn handle_request(&self, method: &str, params: &Value) -> Result<Value, RpcError>;
    /// Handle a host notification (`ui.notify`, `audit.logEvent`).
    fn handle_notification(&self, method: &str, params: &Value);
    /// Append an audit event (used by the host for `plugin_error`).
    fn audit_event(&self, kind: &str, detail: &Value);
}

/// Parameters for one plugin start/restart cycle.
#[derive(Debug, Clone)]
pub struct StartOptions {
    pub cwd: PathBuf,
    pub data_dir: PathBuf,
    pub session_id: String,
    pub mode: String,
    pub has_ui: bool,
}

/// A running (or failed) plugin process.
pub struct Conn {
    pub id: String,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, RpcError>>>>,
    next_id: AtomicU64,
    dead: AtomicBool,
}

impl Conn {
    fn spawn(
        id: String,
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
        host: Arc<dyn HostApi>,
    ) -> Arc<Conn> {
        let conn = Arc::new(Conn {
            id: id.clone(),
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            dead: AtomicBool::new(false),
        });
        let stderr_id = id.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(|line| line.ok()) {
                eprintln!("[{stderr_id}] {line}");
            }
        });
        let reader_conn = Arc::clone(&conn);
        thread::spawn(move || reader_loop(reader_conn, host, id, stdout));
        conn
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    fn write_line(&self, line: &str) -> Result<(), String> {
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let stdin = guard.as_mut().ok_or_else(|| "plugin stdin is closed".to_string())?;
        stdin
            .write_all(line.as_bytes())
            .map_err(|error| format!("write failed: {error}"))?;
        stdin
            .flush()
            .map_err(|error| format!("flush failed: {error}"))
    }

    pub fn notify(&self, method: &str, params: &Value) -> Result<(), String> {
        if self.is_dead() {
            return Err("plugin process is not running".to_string());
        }
        self.write_line(&notification_line(method, params))
    }

    /// Send a request and wait up to `timeout_ms` for its response.
    ///
    /// On timeout the request is cancelled (`$/cancelRequest`), the kernel
    /// waits at most 200 ms more and then reports a timeout error.
    pub fn request(&self, method: &str, params: &Value, timeout_ms: u64) -> Result<Value, RpcError> {
        if self.is_dead() {
            return Err(RpcError::new(
                ERR_UNAVAILABLE,
                format!("plugin `{}` is not running", self.id),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(error) = self.write_line(&request_line(id, method, params)) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            self.dead.store(true, Ordering::SeqCst);
            return Err(RpcError::new(
                ERR_INTERNAL,
                format!("cannot write to plugin `{}`: {error}", self.id),
            ));
        }
        match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let _ = self.notify("$/cancelRequest", &json!({ "id": id }));
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => result,
                    Err(_) => Err(RpcError::new(
                        ERR_INTERNAL,
                        format!(
                            "plugin `{}`: request `{method}` timed out after {timeout_ms}ms",
                            self.id
                        ),
                    )),
                }
            }
            Err(RecvTimeoutError::Disconnected) => Err(RpcError::new(
                ERR_UNAVAILABLE,
                format!("plugin `{}` exited before replying", self.id),
            )),
        }
    }

    /// Like [`Conn::request`], but also honours an external cancel flag: when
    /// `cancel` flips while waiting, the kernel sends `$/cancelRequest` and
    /// waits at most 2s for the plugin to unwind, then reports `cancelled`.
    pub fn request_with_cancel(
        &self,
        method: &str,
        params: &Value,
        timeout_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<Value, RpcError> {
        if self.is_dead() {
            return Err(RpcError::new(
                ERR_UNAVAILABLE,
                format!("plugin `{}` is not running", self.id),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(error) = self.write_line(&request_line(id, method, params)) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            self.dead.store(true, Ordering::SeqCst);
            return Err(RpcError::new(
                ERR_INTERNAL,
                format!("cannot write to plugin `{}`: {error}", self.id),
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if cancel.load(Ordering::SeqCst) {
                let _ = self.notify("$/cancelRequest", &json!({ "id": id }));
                match rx.recv_timeout(Duration::from_millis(2000)) {
                    Ok(Ok(value)) => return Ok(value),
                    _ => {
                        self.pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        return Err(RpcError::new(ERR_CANCELLED, "cancelled"));
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let _ = self.notify("$/cancelRequest", &json!({ "id": id }));
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(result) => return result,
                    Err(_) => {
                        return Err(RpcError::new(
                            ERR_INTERNAL,
                            format!(
                                "plugin `{}`: request `{method}` timed out after {timeout_ms}ms",
                                self.id
                            ),
                        ))
                    }
                }
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(wait) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RpcError::new(
                        ERR_UNAVAILABLE,
                        format!("plugin `{}` exited before replying", self.id),
                    ))
                }
            }
        }
    }

    fn mark_dead(&self) {
        self.dead.store(true, Ordering::SeqCst);
        let pending = std::mem::take(
            &mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()),
        );
        for (_, sender) in pending {
            let _ = sender.send(Err(RpcError::new(
                ERR_UNAVAILABLE,
                format!("plugin `{}` process exited", self.id),
            )));
        }
    }

    fn reap(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let exited = matches!(child.try_wait(), Ok(Some(_)) | Err(_));
            if exited {
                *guard = None;
            }
        }
    }

    fn kill(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        *guard = None;
        self.mark_dead();
    }

    /// Close stdin, wait briefly for a graceful exit, then kill.
    fn close(&self) {
        self.stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let deadline = Instant::now() + Duration::from_millis(1000);
        loop {
            {
                let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
                let exited = match guard.as_mut() {
                    Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                    None => true,
                };
                if exited {
                    *guard = None;
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.mark_dead();
    }
}

fn reader_loop(conn: Arc<Conn>, host: Arc<dyn HostApi>, id: String, stdout: ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("[{id}] cannot read stdout: {error}");
                break;
            }
        }
        if line.len() > MAX_LINE_BYTES {
            eprintln!("[{id}] protocol line exceeds {MAX_LINE_BYTES} bytes; killing plugin");
            conn.kill();
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[{id}] invalid JSON from plugin: {error}");
                continue;
            }
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let request_id = message.get("id").cloned().unwrap_or(Value::Null);
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if request_id.is_null() {
                host.handle_notification(method, &params);
            } else {
                let conn_clone = Arc::clone(&conn);
                let host_clone = Arc::clone(&host);
                let method = method.to_string();
                let thread_id = id.clone();
                thread::spawn(move || {
                    let result = host_clone.handle_request(&method, &params);
                    let response = match result {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": request_id, "result": result}),
                        Err(error) => json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "error": {"code": error.code, "message": error.message},
                        }),
                    };
                    if let Err(error) = conn_clone.write_line(&format!("{response}\n")) {
                        eprintln!("[{thread_id}] cannot answer `{method}`: {error}");
                    }
                });
            }
        } else if let Some(request_id) = message.get("id").and_then(Value::as_u64) {
            let sender = conn
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&request_id);
            if let Some(sender) = sender {
                let result = if let Some(error) = message.get("error") {
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(ERR_INTERNAL);
                    let text = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("plugin error")
                        .to_string();
                    Err(RpcError::new(code, text))
                } else {
                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = sender.send(result);
            }
        }
    }
    conn.mark_dead();
    conn.reap();
}

/// Status of a plugin entry as shown by `/plugins`.
#[derive(Debug, Clone)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub default_enabled: bool,
    pub enabled: bool,
    pub status: &'static str,
    pub error: Option<String>,
    pub tools: usize,
    pub commands: Vec<String>,
    pub events: Vec<String>,
}

/// One discovered plugin.
pub struct PluginEntry {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub enabled: bool,
    pub settings: Value,
    pub conn: Option<Arc<Conn>>,
    pub error: Option<String>,
    pub tools: Vec<Value>,
    pub commands: Vec<CommandInfo>,
    pub events: Vec<String>,
}

impl PluginEntry {
    pub fn status(&self) -> &'static str {
        if !self.enabled {
            "disabled"
        } else if self.error.is_some() || self.conn.is_none() {
            "failed"
        } else {
            match &self.conn {
                Some(conn) if conn.is_dead() => "exited",
                Some(_) => "running",
                None => "failed",
            }
        }
    }

    fn is_running(&self) -> bool {
        self.enabled
            && match &self.conn {
                Some(conn) => !conn.is_dead(),
                None => false,
            }
    }
}

/// Owns all plugin entries for one kernel process.
pub struct Manager {
    entries: Vec<PluginEntry>,
    tool_index: HashMap<String, usize>,
    command_index: HashMap<String, usize>,
    session_id: String,
    ctx: Value,
    /// Environment variable names that must never be passed to a plugin.
    secret_env: Vec<String>,
}

impl Manager {
    /// Apply enable/disable precedence (`defaultEnabled` → config → CLI).
    pub fn new(
        manifests: Vec<PluginManifest>,
        config: &PluginsConfig,
        cli_enable: &[String],
        cli_disable: &[String],
        secret_env: Vec<String>,
    ) -> Result<Self, String> {
        let known: HashSet<&str> = manifests.iter().map(|m| m.id.as_str()).collect();
        for id in cli_enable.iter().chain(cli_disable.iter()) {
            if !known.contains(id.as_str()) {
                return Err(format!("unknown plugin id `{id}`"));
            }
        }
        for id in config.enable.iter().chain(config.disable.iter()) {
            if !known.contains(id.as_str()) {
                eprintln!("warning: unknown plugin id `{id}` in config");
            }
        }
        let mut entries = Vec::with_capacity(manifests.len());
        for manifest in manifests {
            let mut enabled = manifest.default_enabled;
            if config.enable.iter().any(|id| *id == manifest.id) {
                enabled = true;
            }
            if config.disable.iter().any(|id| *id == manifest.id) {
                enabled = false;
            }
            if cli_enable.iter().any(|id| *id == manifest.id) {
                enabled = true;
            }
            if cli_disable.iter().any(|id| *id == manifest.id) {
                enabled = false;
            }
            let settings = merge_settings(
                &manifest.settings,
                config.settings.get(&manifest.id).unwrap_or(&Value::Null),
            );
            let dir = manifest.base_dir.clone();
            entries.push(PluginEntry {
                manifest,
                dir,
                enabled,
                settings,
                conn: None,
                error: None,
                tools: Vec::new(),
                commands: Vec::new(),
                events: Vec::new(),
            });
        }
        let mut manager = Manager {
            entries,
            tool_index: HashMap::new(),
            command_index: HashMap::new(),
            session_id: String::new(),
            ctx: Value::Null,
            secret_env,
        };
        manager.reindex();
        Ok(manager)
    }

    pub fn entries(&self) -> &[PluginEntry] {
        &self.entries
    }

    pub fn total_count(&self) -> usize {
        self.entries.len()
    }

    pub fn enabled_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.enabled).count()
    }

    pub fn running_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_running()).count()
    }

    fn reindex(&mut self) {
        self.tool_index.clear();
        self.command_index.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            for tool in &entry.tools {
                if let Some(name) = tool.get("name").and_then(Value::as_str) {
                    self.tool_index.entry(name.to_string()).or_insert(idx);
                }
            }
            for command in &entry.commands {
                self.command_index.entry(command.name.clone()).or_insert(idx);
            }
        }
    }

    /// Spawn and initialize every enabled plugin, then dispatch `session_start`.
    pub fn start(&mut self, host: Arc<dyn HostApi>, init: &StartOptions) {
        self.session_id = init.session_id.clone();
        self.ctx = json!({
            "cwd": init.cwd.display().to_string(),
            "sessionId": init.session_id,
            "dataDir": init.data_dir.display().to_string(),
            "mode": init.mode,
        });
        let enabled: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.enabled)
            .map(|(idx, _)| idx)
            .collect();
        self.tool_index.clear();
        self.command_index.clear();
        for idx in &enabled {
            self.entries[*idx].error = None;
            self.entries[*idx].tools.clear();
            self.entries[*idx].commands.clear();
            self.entries[*idx].events.clear();
        }
        for idx in &enabled {
            if let Err(error) = self.spawn_entry(*idx, &host, init) {
                eprintln!(
                    "error: plugin {}: {error}",
                    self.entries[*idx].manifest.id
                );
                host.audit_event(
                    "plugin_error",
                    &json!({"plugin": self.entries[*idx].manifest.id, "phase": "initialize", "message": error}),
                );
                self.entries[*idx].error = Some(error);
                self.entries[*idx].conn = None;
            }
        }
        self.reindex();
        let event = json!({"type": "session_start", "sessionId": self.session_id});
        let ctx = self.ctx.clone();
        for (plugin_id, conn) in self.subscribers("session_start") {
            if let Err(error) = conn.request(
                "event",
                &json!({"name": "session_start", "event": event, "ctx": ctx}),
                SESSION_START_TIMEOUT_MS,
            ) {
                eprintln!("warning: plugin {plugin_id}: session_start failed: {error}");
                host.audit_event(
                    "plugin_error",
                    &json!({"plugin": plugin_id, "phase": "session_start", "message": error.to_string()}),
                );
            }
        }
    }

    fn spawn_entry(
        &mut self,
        idx: usize,
        host: &Arc<dyn HostApi>,
        init: &StartOptions,
    ) -> Result<(), String> {
        let manifest = self.entries[idx].manifest.clone();
        let dir = self.entries[idx].dir.clone();
        let settings = self.entries[idx].settings.clone();
        let program = resolve_command(&manifest.command, &dir);
        let mut command = Command::new(&program);
        command.args(&manifest.args);
        command.current_dir(&init.cwd);
        command.env_clear();
        for key in allowed_env_keys(&manifest, &self.secret_env) {
            if let Ok(value) = std::env::var(&key) {
                command.env(key, value);
            }
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("cannot start `{}`: {error}", program.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "stdin pipe unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "stdout pipe unavailable".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "stderr pipe unavailable".to_string())?;
        let conn = Conn::spawn(
            manifest.id.clone(),
            child,
            stdin,
            stdout,
            stderr,
            Arc::clone(host),
        );
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "coreVersion": CORE_VERSION,
            "cwd": init.cwd.display().to_string(),
            "dataDir": init.data_dir.display().to_string(),
            "sessionId": init.session_id,
            "mode": init.mode,
            "hasUI": init.has_ui,
            "settings": settings,
        });
        let reply = match conn.request("initialize", &params, INIT_TIMEOUT_MS) {
            Ok(value) => value,
            Err(error) => {
                conn.close();
                return Err(format!("initialize failed: {error}"));
            }
        };
        let parsed = match parse_initialize_reply(
            &reply,
            &manifest.id,
            &self.tool_index,
            &self.command_index,
        ) {
            Ok(parsed) => parsed,
            Err(error) => {
                conn.close();
                return Err(error);
            }
        };
        for tool in &parsed.tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                self.tool_index.insert(name.to_string(), idx);
            }
        }
        for command in &parsed.commands {
            self.command_index.insert(command.name.clone(), idx);
        }
        // Protocol lifecycle: after a valid `initialize` reply the kernel sends
        // the `initialized` notification before any further requests/events.
        let _ = conn.notify("initialized", &json!({}));
        let entry = &mut self.entries[idx];
        entry.tools = parsed.tools;
        entry.commands = parsed.commands;
        entry.events = parsed.events;
        entry.conn = Some(conn);
        entry.error = None;
        Ok(())
    }

    /// Dispatch `session_shutdown`, gracefully stop every plugin and clear
    /// registered tools/commands. Safe to call repeatedly.
    pub fn shutdown(&mut self) {
        let event = json!({"type": "session_shutdown", "sessionId": self.session_id});
        let ctx = self.ctx.clone();
        for (plugin_id, conn) in self.subscribers("session_shutdown") {
            if let Err(error) = conn.request(
                "event",
                &json!({"name": "session_shutdown", "event": event, "ctx": ctx}),
                SESSION_SHUTDOWN_TIMEOUT_MS,
            ) {
                eprintln!("warning: plugin {plugin_id}: session_shutdown failed: {error}");
            }
        }
        for entry in self.entries.iter_mut() {
            if let Some(conn) = entry.conn.take() {
                if !conn.is_dead() {
                    let _ = conn.request("shutdown", &json!({}), SHUTDOWN_TIMEOUT_MS);
                    let _ = conn.notify("exit", &json!({}));
                }
                conn.close();
            }
        }
        self.tool_index.clear();
        self.command_index.clear();
    }

    /// Running subscribers of `event_name`, in load order.
    pub fn subscribers(&self, event_name: &str) -> Vec<(String, Arc<Conn>)> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.enabled && entry.events.iter().any(|name| name == event_name)
            })
            .filter_map(|entry| match &entry.conn {
                Some(conn) if !conn.is_dead() => {
                    Some((entry.manifest.id.clone(), Arc::clone(conn)))
                }
                _ => None,
            })
            .collect()
    }

    /// Find the process that owns a tool. Returns a helpful error when the
    /// plugin has exited.
    pub fn tool_conn(&self, name: &str) -> Result<Arc<Conn>, String> {
        let idx = self
            .tool_index
            .get(name)
            .copied()
            .ok_or_else(|| format!("unknown tool `{name}`"))?;
        let entry = &self.entries[idx];
        match &entry.conn {
            Some(conn) if !conn.is_dead() => Ok(Arc::clone(conn)),
            _ => Err(format!(
                "tool `{name}` is unavailable: plugin `{}` is not running",
                entry.manifest.id
            )),
        }
    }

    /// Find the process that owns a plugin command, if it is running.
    pub fn command_conn(&self, name: &str) -> Option<Arc<Conn>> {
        let idx = *self.command_index.get(name)?;
        let entry = &self.entries[idx];
        entry.is_running().then(|| Arc::clone(entry.conn.as_ref().unwrap()))
    }

    /// Tool specs for the model request (running plugins only).
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        let mut specs = Vec::new();
        for entry in &self.entries {
            if !entry.is_running() {
                continue;
            }
            for tool in &entry.tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                specs.push(ToolSpec {
                    kind: "function",
                    function: ToolFunction {
                        name: name.to_string(),
                        description: tool
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        parameters: tool
                            .get("parameters")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    },
                });
            }
        }
        specs
    }

    /// Raw tool declarations for `/tools` (running plugins only).
    pub fn tool_defs(&self) -> Vec<Value> {
        let mut defs = Vec::new();
        for entry in &self.entries {
            if !entry.is_running() {
                continue;
            }
            defs.extend(entry.tools.iter().cloned());
        }
        defs
    }

    /// Plugin commands (running plugins only).
    pub fn commands(&self) -> Vec<CommandInfo> {
        let mut commands = Vec::new();
        for entry in &self.entries {
            if entry.is_running() {
                commands.extend(entry.commands.iter().cloned());
            }
        }
        commands
    }

    /// Snapshot for `/plugins`.
    pub fn info(&self) -> Vec<PluginInfo> {
        self.entries
            .iter()
            .map(|entry| PluginInfo {
                id: entry.manifest.id.clone(),
                name: entry.manifest.display_name().to_string(),
                version: entry.manifest.version.clone(),
                description: entry.manifest.description.clone(),
                default_enabled: entry.manifest.default_enabled,
                enabled: entry.enabled,
                status: entry.status(),
                error: entry.error.clone(),
                tools: entry.tools.len(),
                commands: entry.commands.iter().map(|c| c.name.clone()).collect(),
                events: entry.events.clone(),
            })
            .collect()
    }
}

/// Parsed `initialize` result after validation and conflict filtering.
struct InitReplyParsed {
    tools: Vec<Value>,
    commands: Vec<CommandInfo>,
    events: Vec<String>,
}

fn parse_initialize_reply(
    reply: &Value,
    plugin_id: &str,
    tool_index: &HashMap<String, usize>,
    command_index: &HashMap<String, usize>,
) -> Result<InitReplyParsed, String> {
    let protocol_version = reply
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if protocol_version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
        ));
    }
    let mut events: Vec<String> = Vec::new();
    if let Some(items) = reply.get("events").and_then(Value::as_array) {
        for item in items {
            let name = item
                .as_str()
                .ok_or_else(|| "events must be an array of strings".to_string())?;
            if !ALLOWED_EVENTS.contains(&name) {
                return Err(format!("unknown event `{name}`"));
            }
            if !events.iter().any(|known| known == name) {
                events.push(name.to_string());
            }
        }
    }
    let mut tools: Vec<Value> = Vec::new();
    let mut seen_tools: HashSet<String> = HashSet::new();
    if let Some(items) = reply.get("tools").and_then(Value::as_array) {
        for item in items {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            if !valid_tool_name(name) {
                return Err(format!("invalid tool name `{name}`"));
            }
            if !seen_tools.insert(name.to_string()) || tool_index.contains_key(name) {
                eprintln!("warning: plugin {plugin_id}: duplicate tool `{name}` ignored");
                continue;
            }
            tools.push(json!({
                "name": name,
                "description": item.get("description").and_then(Value::as_str).unwrap_or(""),
                "parameters": item.get("parameters").cloned().unwrap_or_else(|| json!({})),
            }));
        }
    }
    let mut commands: Vec<CommandInfo> = Vec::new();
    if let Some(items) = reply.get("commands").and_then(Value::as_array) {
        for item in items {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                return Err("command with an empty name".to_string());
            }
            if BUILTIN_COMMAND_NAMES.contains(&name)
                || command_index.contains_key(name)
                || commands.iter().any(|known| known.name == name)
            {
                eprintln!("warning: plugin {plugin_id}: command `{name}` conflicts and is ignored");
                continue;
            }
            commands.push(CommandInfo {
                name: name.to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    Ok(InitReplyParsed {
        tools,
        commands,
        events,
    })
}

/// Load a manifest from a `plugin.json` path or a directory containing one.
pub fn load_manifest(path: &Path) -> Result<PluginManifest, String> {
    let manifest_path = if path.is_dir() {
        path.join("plugin.json")
    } else {
        path.to_path_buf()
    };
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let mut manifest: PluginManifest = serde_json::from_str(&text)
        .map_err(|error| format!("invalid manifest {}: {error}", manifest_path.display()))?;
    if manifest.id.trim().is_empty() {
        return Err(format!(
            "manifest {} has an empty id",
            manifest_path.display()
        ));
    }
    if manifest.command.trim().is_empty() {
        return Err(format!(
            "manifest {} has an empty command",
            manifest_path.display()
        ));
    }
    manifest.base_dir = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    Ok(manifest)
}

/// Discover plugins: explicit `--plugin` paths first, then scanned directories.
///
/// Scanned directories default to `$MINI_HARNESS_PLUGIN_DIR` or
/// `<exe_dir>/plugins`; entries are sorted by `(manifest.order, dir name)`.
pub fn discover_plugins(
    cli_explicit: &[PathBuf],
    cli_dirs: &[PathBuf],
    no_plugins: bool,
) -> Result<Vec<PluginManifest>, String> {
    if no_plugins {
        return Ok(Vec::new());
    }
    let mut manifests: Vec<PluginManifest> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for path in cli_explicit {
        let manifest = load_manifest(path)?;
        if seen.insert(manifest.id.clone()) {
            manifests.push(manifest);
        } else {
            eprintln!(
                "warning: duplicate plugin id `{}` ignored: {}",
                manifest.id,
                path.display()
            );
        }
    }
    let dirs: Vec<PathBuf> = if !cli_dirs.is_empty() {
        cli_dirs.to_vec()
    } else if let Ok(value) = std::env::var("MINI_HARNESS_PLUGIN_DIR") {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            default_plugin_dirs()
        } else {
            vec![PathBuf::from(trimmed)]
        }
    } else {
        default_plugin_dirs()
    };
    let mut scanned: Vec<(i64, String, PluginManifest)> = Vec::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("warning: plugin dir not found: {}", dir.display());
                continue;
            }
            Err(error) => {
                return Err(format!("cannot read plugin dir {}: {error}", dir.display()));
            }
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir() && path.join("plugin.json").is_file())
            .collect();
        children.sort();
        for child in children {
            let manifest_path = child.join("plugin.json");
            match load_manifest(&manifest_path) {
                Ok(manifest) => {
                    let dir_name = child
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default();
                    scanned.push((manifest.order, dir_name, manifest));
                }
                Err(error) => eprintln!(
                    "warning: skipping plugin at {}: {error}",
                    manifest_path.display()
                ),
            }
        }
    }
    scanned.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, manifest) in scanned {
        if seen.insert(manifest.id.clone()) {
            manifests.push(manifest);
        } else {
            eprintln!("warning: duplicate plugin id `{}` ignored", manifest.id);
        }
    }
    Ok(manifests)
}

fn default_plugin_dirs() -> Vec<PathBuf> {
    match std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .map(|dir| dir.join("plugins"))
    {
        Some(dir) if dir.is_dir() => vec![dir],
        _ => Vec::new(),
    }
}

/// Resolve a manifest `command`:
/// - absolute → unchanged;
/// - contains `/`, `\` or starts with `.` → relative to the manifest dir;
/// - bare name → `<exe_dir>/<name>` when it exists, else left to `PATH`.
pub fn resolve_command(command: &str, base_dir: &Path) -> PathBuf {
    let path = Path::new(command);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if command.contains('/') || command.contains('\\') || command.starts_with('.') {
        return base_dir.join(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(command);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(command)
}

/// Environment variable names passed to a plugin (whitelist + manifest `env`),
/// with API keys, secrets and tokens excluded.
fn allowed_env_keys(manifest: &PluginManifest, secret_env: &[String]) -> Vec<String> {
    let mut keys: Vec<String> = ENV_WHITELIST.iter().map(|key| key.to_string()).collect();
    #[cfg(windows)]
    keys.extend(ENV_WHITELIST_WINDOWS.iter().map(|key| key.to_string()));
    for key in &manifest.env {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys.retain(|key| !is_secret_env_name(key, secret_env));
    keys
}

/// Whether an environment variable name must never be forwarded to a plugin.
fn is_secret_env_name(name: &str, secret_env: &[String]) -> bool {
    const ALWAYS_SECRET: &[&str] = &[
        "MINI_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
    ];
    let upper = name.to_ascii_uppercase();
    ALWAYS_SECRET.iter().any(|secret| upper == *secret)
        || secret_env.iter().any(|secret| secret.eq_ignore_ascii_case(name))
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_TOKEN")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_core::config::PluginsConfig;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "mini-harness-plugin-host-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_manifest(dir: &Path, id: &str, extra: Value) {
        std::fs::create_dir_all(dir).unwrap();
        let mut value = json!({
            "id": id,
            "command": "mini-harness-ext",
            "args": [id],
            "defaultEnabled": false,
        });
        if let (Some(target), Some(source)) = (value.as_object_mut(), extra.as_object()) {
            for (key, item) in source {
                target.insert(key.clone(), item.clone());
            }
        }
        std::fs::write(dir.join("plugin.json"), value.to_string()).unwrap();
    }

    fn manifest(id: &str, order: i64, dir: &str) -> PluginManifest {
        PluginManifest {
            id: id.to_string(),
            name: None,
            version: "0.1.0-alpha.1".to_string(),
            description: String::new(),
            command: "mini-harness-ext".to_string(),
            args: vec![id.to_string()],
            default_enabled: true,
            order,
            env: Vec::new(),
            settings: json!({}),
            base_dir: PathBuf::from(dir),
        }
    }

    #[test]
    fn discovery_orders_by_order_then_dir_name_and_dedupes() {
        let root = temp_dir("discover");
        write_manifest(&root.join("zz"), "late", json!({"order": 10}));
        write_manifest(&root.join("aa"), "mid", json!({"order": 0}));
        write_manifest(&root.join("mm"), "early", json!({"order": -10}));
        write_manifest(&root.join("bb"), "late", json!({"order": 5})); // duplicate id
        let manifests = discover_plugins(&[], &[root.clone()], false).unwrap();
        let ids: Vec<&str> = manifests.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["early", "mid", "late"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_plugins_come_first() {
        let root = temp_dir("explicit");
        write_manifest(&root.join("one"), "one", json!({"order": 10}));
        write_manifest(&root.join("two"), "two", json!({"order": -10}));
        let explicit = root.join("one");
        let manifests = discover_plugins(&[explicit], &[root.clone()], false).unwrap();
        let ids: Vec<&str> = manifests.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["one", "two"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_plugins_returns_empty() {
        let manifests = discover_plugins(&[], &[PathBuf::from("no-such-plugins-dir")], true).unwrap();
        assert!(manifests.is_empty());
    }

    #[test]
    fn enable_precedence_config_then_cli() {
        let manifests = vec![
            manifest("a", 0, "plugins/a"), // default on
            manifest("b", 0, "plugins/b"), // default on
            manifest("c", 0, "plugins/c"), // default on
        ];
        let mut config = PluginsConfig::default();
        config.disable = vec!["a".to_string(), "nope".to_string()];
        config.enable = vec!["b".to_string()];
        let manager = Manager::new(
            manifests,
            &config,
            &["c".to_string()],
            &["b".to_string()],
            Vec::new(),
        )
        .unwrap();
        let info = manager.info();
        assert_eq!(info[0].status, "disabled"); // a disabled by config
        assert_eq!(info[1].status, "disabled"); // b enabled by config, disabled by CLI -> disabled
        assert_eq!(info[1].enabled, false);
        assert_eq!(info[2].enabled, true);
        assert_eq!(manager.enabled_count(), 1);
        assert_eq!(manager.total_count(), 3);
    }

    #[test]
    fn unknown_cli_ids_are_errors() {
        let manifests = vec![manifest("a", 0, "plugins/a")];
        let config = PluginsConfig::default();
        let err = Manager::new(
            manifests.clone(),
            &config,
            &["missing".to_string()],
            &[],
            Vec::new(),
        )
        .err()
        .unwrap();
        assert!(err.contains("missing"), "unexpected error: {err}");
        let err = Manager::new(
            manifests,
            &config,
            &[],
            &["missing".to_string()],
            Vec::new(),
        )
        .err()
        .unwrap();
        assert!(err.contains("missing"), "unexpected error: {err}");
    }

    #[test]
    fn command_resolution_rules() {
        let base = Path::new("plugins/demo");
        let abs = std::env::temp_dir().join("x");
        assert_eq!(resolve_command(abs.to_str().unwrap(), base), abs);
        assert_eq!(
            resolve_command("./ext", base),
            PathBuf::from("plugins/demo/./ext")
        );
        assert_eq!(
            resolve_command("sub/ext", base),
            PathBuf::from("plugins/demo/sub/ext")
        );
        let bare = resolve_command("definitely-not-a-real-binary-xyz", base);
        assert_eq!(bare, PathBuf::from("definitely-not-a-real-binary-xyz"));
    }

    #[test]
    fn env_whitelist_excludes_api_keys_and_adds_manifest_env() {
        let mut m = manifest("a", 0, "plugins/a");
        m.env = vec![
            "CUSTOM_VAR".to_string(),
            "PATH".to_string(),
            "SAFE_PLUGIN_VAR".to_string(),
            "DEEPSEEK_API_KEY".to_string(),
            "MINI_API_KEY".to_string(),
            "OPENAI_API_KEY".to_string(),
            "ANTHROPIC_API_KEY".to_string(),
            "CUSTOM_API_KEY".to_string(),
            "MY_SECRET".to_string(),
            "SESSION_TOKEN".to_string(),
            "lowercase_token".to_string(),
            "MY_PLUGIN_VALUE".to_string(),
        ];
        let keys = allowed_env_keys(
            &m,
            &["my_plugin_value".to_string(), "OTHER_SECRET_NAME".to_string()],
        );
        let has = |name: &str| keys.iter().any(|key| key.eq_ignore_ascii_case(name));
        assert!(has("PATH"));
        assert!(has("HOME"));
        assert!(has("CUSTOM_VAR"));
        assert!(has("SAFE_PLUGIN_VAR"));
        for secret in [
            "DEEPSEEK_API_KEY",
            "MINI_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "CUSTOM_API_KEY",
            "MY_SECRET",
            "SESSION_TOKEN",
            "lowercase_token",
            "MY_PLUGIN_VALUE",
        ] {
            assert!(!has(secret), "secret env name leaked: {secret}");
        }
        let path_count = keys.iter().filter(|key| *key == "PATH").count();
        assert_eq!(path_count, 1);
    }

    #[test]
    fn is_secret_env_name_is_case_insensitive() {
        let extra = vec!["My_Custom_Key".to_string()];
        assert!(is_secret_env_name("mini_api_key", &extra));
        assert!(is_secret_env_name("deepseek_api_key", &extra));
        assert!(is_secret_env_name("some_api_key", &extra));
        assert!(is_secret_env_name("my_custom_key", &extra));
        assert!(is_secret_env_name("SOME_SECRET", &extra));
        assert!(is_secret_env_name("some_token", &extra));
        assert!(!is_secret_env_name("PATH", &extra));
        assert!(!is_secret_env_name("SAFE_PLUGIN_VAR", &extra));
    }

    #[test]
    fn invalid_initialize_reply_rejected() {
        let empty = HashMap::new();
        let err = parse_initialize_reply(&json!({"protocolVersion": 2}), "p", &empty, &empty)
            .err()
            .unwrap();
        assert!(err.contains("protocol version"), "unexpected error: {err}");
        let err = parse_initialize_reply(
            &json!({"protocolVersion": 1, "events": ["nope"]}),
            "p",
            &empty,
            &empty,
        )
        .err()
        .unwrap();
        assert!(err.contains("unknown event"), "unexpected error: {err}");
        let err = parse_initialize_reply(
            &json!({"protocolVersion": 1, "tools": [{"name": "bad name"}]}),
            "p",
            &empty,
            &empty,
        )
        .err()
        .unwrap();
        assert!(err.contains("invalid tool name"), "unexpected error: {err}");
    }

    #[test]
    fn initialize_reply_filters_conflicts() {
        let mut tool_index = HashMap::new();
        tool_index.insert("read".to_string(), 0);
        let mut command_index = HashMap::new();
        command_index.insert("usage".to_string(), 1);
        let parsed = parse_initialize_reply(
            &json!({
                "protocolVersion": 1,
                "tools": [
                    {"name": "read", "description": "dupe"},
                    {"name": "new_tool", "description": "ok", "parameters": {"type": "object"}},
                    {"name": "new_tool", "description": "dupe"}
                ],
                "commands": [
                    {"name": "help", "description": "builtin"},
                    {"name": "usage", "description": "taken"},
                    {"name": "compact", "description": "ok"}
                ],
                "events": ["context", "context"]
            }),
            "p",
            &tool_index,
            &command_index,
        )
        .unwrap();
        assert_eq!(parsed.tools.len(), 1);
        assert_eq!(parsed.tools[0]["name"], "new_tool");
        assert_eq!(parsed.commands.len(), 1);
        assert_eq!(parsed.commands[0].name, "compact");
        assert_eq!(parsed.events, vec!["context".to_string()]);
    }

    struct DummyHost;
    impl HostApi for DummyHost {
        fn handle_request(&self, _method: &str, _params: &Value) -> Result<Value, RpcError> {
            Err(RpcError::new(ERR_UNAVAILABLE, "no host"))
        }
        fn handle_notification(&self, _method: &str, _params: &Value) {}
        fn audit_event(&self, _kind: &str, _detail: &Value) {}
    }

    #[test]
    fn spawn_failure_marks_plugin_failed() {
        let dir = temp_dir("failed");
        write_manifest(
            &dir.join("broken"),
            "broken",
            json!({"defaultEnabled": true, "command": "definitely-not-a-real-binary-xyz"}),
        );
        let manifests = discover_plugins(&[], &[dir.clone()], false).unwrap();
        let mut manager =
            Manager::new(manifests, &PluginsConfig::default(), &[], &[], Vec::new()).unwrap();
        let init = StartOptions {
            cwd: dir.clone(),
            data_dir: dir.clone(),
            session_id: "s1".to_string(),
            mode: "print".to_string(),
            has_ui: false,
        };
        manager.start(Arc::new(DummyHost), &init);
        let info = manager.info();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].status, "failed");
        assert!(info[0].error.as_deref().unwrap_or("").contains("cannot start"));
        manager.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
