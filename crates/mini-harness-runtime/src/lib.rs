//! Kernel agent loop: context assembly, provider requests with retry hooks,
//! tool dispatch, plugin events, audit logging and session persistence.
//!
//! The kernel owns invariants only: provider calls, the tool loop, sessions,
//! the audit log and plugin lifecycle. Tools, context management, retry
//! policy, permissions and usage statistics are contributed by plugins over
//! the JSON-RPC host protocol.

use mini_harness_core::config::PluginsConfig;
use mini_harness_core::estimate::{usage_value, DEFAULT_CONTEXT_WINDOW};
use mini_harness_host::{
    Conn, HostApi, Manager, PluginInfo, RpcError, StartOptions, COMMAND_TIMEOUT_MS,
    EVENT_TIMEOUT_MS, TOOL_TIMEOUT_MS,
};
use mini_harness_protocol::{
    merge_patch, BUILTIN_COMMAND_NAMES, ERR_CANCELLED, ERR_INTERNAL,
    ERR_METHOD_NOT_FOUND, PluginManifest,
};
use mini_harness_session::{save_session, SessionFile};
use mini_harness_core::util::{print_line, sanitize_endpoint};
use mini_harness_provider::{
    ChatRequest, ChatResponse, ErrorKind, Message, Provider, StreamEvent, ToolCall,
    ToolSpec, Usage,
};
use mini_harness_report::{
    build_report, format_context, read_audit_lines, AuditError, AuditLog, RequestRecord,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Kernel stops retrying a provider call after this many attempts.
pub const DEFAULT_MAX_RETRY_ATTEMPTS: usize = 10;
/// Upper bound for a plugin-requested retry delay.
const MAX_RETRY_DELAY_MS: u64 = 60_000;
/// How generously the kernel interprets `/context` data.
const DEFAULT_MAX_STEPS: usize = 50;

/// High-level events emitted by the agent loop (CLI prints these; library
/// callers can use them to drive any UI).
#[derive(Debug, Clone)]
pub enum Event {
    /// Assistant text: streamed deltas when streaming, or the complete text
    /// in one chunk when streaming is disabled.
    Text(String),
    /// The model asked to run a tool.
    ToolCall { name: String, arguments: String },
    /// A tool finished (or was blocked / failed).
    ToolResult { name: String, content: String, ok: bool },
    /// The turn finished without further tool calls.
    Done { message: String, steps: usize },
}

/// Construction options for the kernel runtime. Defaults match the CLI:
/// no plugins, no data directory, print mode, streaming on.
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub data_dir: Option<PathBuf>,
    pub cwd: PathBuf,
    pub mode: String,
    pub has_ui: bool,
    pub context_window: u64,
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub max_steps: usize,
    pub audit_enabled: bool,
    pub manifests: Vec<PluginManifest>,
    pub plugins_config: PluginsConfig,
    pub enable: Vec<String>,
    pub disable: Vec<String>,
    /// Environment variable names that must never be passed to a plugin.
    pub secret_env: Vec<String>,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            data_dir: None,
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            mode: "print".to_string(),
            has_ui: false,
            context_window: DEFAULT_CONTEXT_WINDOW,
            stream: true,
            max_tokens: None,
            max_steps: DEFAULT_MAX_STEPS,
            audit_enabled: false,
            manifests: Vec::new(),
            plugins_config: PluginsConfig::default(),
            enable: Vec::new(),
            disable: Vec::new(),
            secret_env: Vec::new(),
        }
    }
}

/// Mutable state shared between the agent loop and host callbacks.
struct HostState {
    session: SessionFile,
    data_dir: Option<PathBuf>,
    audit: Option<AuditLog>,
    provider: Arc<dyn Provider>,
    provider_name: String,
    model: String,
    endpoint: String,
    context_window: u64,
    stream: bool,
    max_tokens: Option<u32>,
    cancel: Arc<AtomicBool>,
    cwd: PathBuf,
    mode: String,
    has_ui: bool,
    /// Snapshot of what the next/current model request looks like.
    current_messages: Vec<Message>,
    current_seqs: Vec<Option<u64>>,
    current_tools: Vec<Value>,
    last_input_tokens: u64,
    compacted: bool,
}

impl HostState {
    /// Messages a plugin should see for `ctx.getContext`: during a turn this is
    /// the current request snapshot; before the first turn (e.g. `--command
    /// compact` on a resumed session) it is rendered from the session itself.
    fn visible_messages(&self) -> (Vec<Message>, Vec<Option<u64>>) {
        if self.current_messages.is_empty() && !self.session.entries.is_empty() {
            self.session.render_with_seqs()
        } else {
            (self.current_messages.clone(), self.current_seqs.clone())
        }
    }
}

/// Adapter used by [`mini_harness_host::Conn`] to call back into the kernel.
struct KernelHost {
    shared: Arc<Mutex<HostState>>,
}

impl KernelHost {
    fn state(&self) -> MutexGuard<'_, HostState> {
        self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn log_event(&self, kind: &str, detail: &Value) {
        let audit = self.state().audit.clone();
        append_audit_event(audit, kind, detail);
    }

    fn llm_complete(&self, params: &Value) -> Result<Value, RpcError> {
        let purpose = params
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_string();
        let raw_messages = params
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::invalid_params("llm.complete: `messages` must be an array"))?;
        let mut messages = Vec::with_capacity(raw_messages.len());
        for item in raw_messages {
            let role = item
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("llm.complete: message.role must be a string"))?;
            if role == "system" {
                return Err(RpcError::invalid_params(
                    "llm.complete: messages must not contain role `system`",
                ));
            }
            if role != "user" && role != "assistant" {
                return Err(RpcError::invalid_params(format!(
                    "llm.complete: unsupported message role `{role}`"
                )));
            }
            let content = item
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("llm.complete: message.content must be a string"))?;
            messages.push(if role == "user" {
                Message::user(content)
            } else {
                Message::assistant(Some(content.to_string()), None)
            });
        }
        let max_tokens = match params.get("maxTokens") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| {
                        RpcError::invalid_params("llm.complete: `maxTokens` must be a non-negative integer")
                    })?,
            ),
        };
        let (provider, provider_name, model, endpoint, session_id, audit, cancel) = {
            let st = self.state();
            (
                Arc::clone(&st.provider),
                st.provider_name.clone(),
                st.model.clone(),
                st.endpoint.clone(),
                st.session.id.clone(),
                st.audit.clone(),
                Arc::clone(&st.cancel),
            )
        };
        let message_values: Vec<Value> = messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .collect();
        let record = RequestRecord::new(
            session_id,
            purpose,
            provider_name,
            model.clone(),
            endpoint,
            false,
            max_tokens,
            message_values,
            vec![None; messages.len()],
            Vec::new(),
        );
        let request_seq = match &audit {
            Some(log) => Some(
                log.append_request(&record)
                    .map_err(|e| RpcError::internal(format!("cannot write audit log: {e}")))?,
            ),
            None => None,
        };
        let started = Instant::now();
        let empty_tools: Vec<ToolSpec> = Vec::new();
        let result = provider.chat(
            ChatRequest {
                model: &model,
                messages: &messages,
                tools: &empty_tools,
                stream: false,
                max_tokens,
                cancel: &cancel,
            },
            &mut |_event| {},
        );
        let duration_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(response) => {
                let usage = response.usage;
                if let (Some(log), Some(seq)) = (&audit, request_seq) {
                    let _ = log.append_response(
                        seq,
                        Some((usage.input_tokens, usage.output_tokens)),
                        duration_ms,
                        &response.stop_reason,
                        None,
                    );
                }
                Ok(json!({
                    "text": response.message.content.unwrap_or_default(),
                    "usage": {
                        "inputTokens": usage.input_tokens,
                        "outputTokens": usage.output_tokens,
                    },
                }))
            }
            Err(error) => {
                let kind = error_kind_str(error.kind);
                let stop_reason = if error.kind == ErrorKind::Cancelled {
                    "cancelled"
                } else {
                    "error"
                };
                if let (Some(log), Some(seq)) = (&audit, request_seq) {
                    let _ = log.append_response(
                        seq,
                        None,
                        duration_ms,
                        stop_reason,
                        Some(AuditError::new(kind, error.status, error.message.clone())),
                    );
                }
                if error.kind == ErrorKind::Cancelled {
                    Err(RpcError::new(ERR_CANCELLED, "cancelled"))
                } else {
                    Err(RpcError::new(
                        ERR_INTERNAL,
                        format!("llm.complete failed ({kind}): {}", error.message),
                    ))
                }
            }
        }
    }

    fn session_compact(&self, params: &Value) -> Result<Value, RpcError> {
        let summary = params
            .get("summary")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("session.compact: `summary` must be a string"))?;
        let kept_from_seq = params
            .get("keptFromSeq")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::invalid_params("session.compact: `keptFromSeq` must be a non-negative integer"))?;
        let (new_seq, removed, audit, log_summary) = {
            let mut st = self.state();
            let (new_seq, removed) = st
                .session
                .append_compaction(summary, kept_from_seq)
                .map_err(RpcError::invalid_params)?;
            if let Some(data_dir) = st.data_dir.clone() {
                save_session(&data_dir, &st.session).map_err(|e| {
                    RpcError::internal(format!("cannot save session after compaction: {e}"))
                })?;
            }
            st.compacted = true;
            (new_seq, removed, st.audit.clone(), summary)
        };
        append_audit_event(
            audit,
            "compaction",
            &json!({
                "keptFromSeq": kept_from_seq,
                "summaryChars": log_summary.chars().count(),
                "removedMessages": removed,
                "seq": new_seq,
            }),
        );
        Ok(Value::Null)
    }

    fn ui_confirm(&self, params: &Value) -> Result<Value, RpcError> {
        let title = params.get("title").and_then(Value::as_str).unwrap_or("");
        let message = params.get("message").and_then(Value::as_str);
        let mode = self.state().mode.clone();
        let confirmed = if mode == "repl" {
            print_line(title);
            if let Some(message) = message {
                if !message.is_empty() {
                    print_line(message);
                }
            }
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(_) => {
                    let answer = line.trim().to_lowercase();
                    answer == "y" || answer == "yes" || answer == "是"
                }
                Err(_) => false,
            }
        } else {
            false
        };
        Ok(json!({ "confirmed": confirmed }))
    }
}

impl HostApi for KernelHost {
    fn handle_request(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "llm.complete" => self.llm_complete(params),
            "ctx.getContext" => {
                let st = self.state();
                let (messages, seqs) = st.visible_messages();
                let usage = usage_value(
                    &messages,
                    &st.current_tools,
                    Some(st.last_input_tokens),
                    st.context_window,
                );
                let messages: Vec<Value> = messages
                    .iter()
                    .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
                    .collect();
                Ok(json!({
                    "messages": messages,
                    "messageSeqs": seqs,
                    "usage": usage,
                }))
            }
            "ctx.getContextUsage" => {
                let st = self.state();
                let (messages, _) = st.visible_messages();
                Ok(usage_value(
                    &messages,
                    &st.current_tools,
                    Some(st.last_input_tokens),
                    st.context_window,
                ))
            }
            "session.compact" => self.session_compact(params),
            "ui.confirm" => self.ui_confirm(params),
            other => Err(RpcError::new(
                ERR_METHOD_NOT_FOUND,
                format!("unknown host method `{other}`"),
            )),
        }
    }

    fn handle_notification(&self, method: &str, params: &Value) {
        match method {
            "ui.notify" => {
                let message = params.get("message").and_then(Value::as_str).unwrap_or("");
                let mode = self.state().mode.clone();
                if mode == "print" {
                    eprintln!("{message}");
                } else {
                    print_line(message);
                }
            }
            "audit.logEvent" => {
                let kind = params.get("kind").and_then(Value::as_str).unwrap_or("event");
                let detail = params.get("detail").cloned().unwrap_or(Value::Null);
                self.log_event(kind, &detail);
            }
            other => {
                eprintln!("warning: unknown host notification `{other}`");
            }
        }
    }

    fn audit_event(&self, kind: &str, detail: &Value) {
        self.log_event(kind, detail);
    }
}

fn append_audit_event(audit: Option<AuditLog>, kind: &str, detail: &Value) {
    if let Some(log) = audit {
        if let Err(error) = log.append_event(kind, detail) {
            eprintln!("warning: cannot append audit event `{kind}`: {error}");
        }
    }
}

fn error_kind_str(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Network => "network",
        ErrorKind::Http => "http",
        ErrorKind::Stream => "stream",
        ErrorKind::Invalid => "invalid",
        ErrorKind::Cancelled => "cancelled",
    }
}

fn message_to_value(message: &Message) -> Value {
    serde_json::to_value(message).unwrap_or(Value::Null)
}

/// Split an event response `{result?, patch?}` into a payload object for
/// `context`/`tool_call`/`tool_result`/`provider_error` style outcomes.
fn event_payload(response: &Value) -> Option<Value> {
    if let Some(result) = response.get("result") {
        if result.is_object() {
            return Some(result.clone());
        }
        if !result.is_null() {
            return Some(result.clone());
        }
    }
    if let Some(patch) = response.get("patch") {
        if patch.is_object() {
            let mut base = Value::Object(serde_json::Map::new());
            merge_patch(&mut base, patch);
            return Some(base);
        }
    }
    None
}

fn parse_context_messages(payload: &Value) -> Result<(Vec<Message>, Vec<Option<u64>>), String> {
    let raw_messages = payload
        .get("messages")
        .ok_or_else(|| "context result has no `messages`".to_string())?;
    let array = raw_messages
        .as_array()
        .ok_or_else(|| "`messages` must be an array".to_string())?;
    let mut messages = Vec::with_capacity(array.len());
    for item in array {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" {
            return Err("context messages must not contain role `system`".to_string());
        }
        let message: Message =
            serde_json::from_value(item.clone()).map_err(|e| format!("invalid message: {e}"))?;
        if message.role != "user" && message.role != "assistant" && message.role != "tool" {
            return Err(format!("invalid message role `{}`", message.role));
        }
        messages.push(message);
    }
    let seqs = match payload.get("messageSeqs") {
        None | Some(Value::Null) => vec![None; messages.len()],
        Some(Value::Array(items)) => {
            if items.len() != messages.len() {
                return Err(format!(
                    "messageSeqs length {} does not match messages length {}",
                    items.len(),
                    messages.len()
                ));
            }
            let mut seqs = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Null => seqs.push(None),
                    value => match value.as_u64() {
                        Some(seq) => seqs.push(Some(seq)),
                        None => {
                            return Err("messageSeqs entries must be non-negative integers or null"
                                .to_string())
                        }
                    },
                }
            }
            seqs
        }
        Some(_) => return Err("`messageSeqs` must be an array".to_string()),
    };
    Ok((messages, seqs))
}

/// The kernel agent runtime.
///
/// Holds the provider, session, audit log, plugin manager and the tool loop.
/// Create one with [`Agent::new`] (no data dir, no plugins) or
/// [`Agent::with_options`] (full CLI configuration), then call [`Agent::run`]
/// per user turn. Plugins keep running across turns; call
/// [`Agent::shutdown`] before dropping (or drop, which shuts them down).
pub struct Agent {
    shared: Arc<Mutex<HostState>>,
    host: Arc<KernelHost>,
    manager: Manager,
    cancel: Arc<AtomicBool>,
    max_steps: usize,
    audit_enabled: bool,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.manager.shutdown();
    }
}

impl Agent {
    /// Minimal library constructor: no data directory, no plugins, print mode.
    pub fn new(provider: Box<dyn Provider>, provider_name: &str, model: &str) -> Self {
        let session = SessionFile::new("", provider_name, model);
        Self::with_options(
            provider,
            provider_name,
            model,
            "",
            session,
            RuntimeOptions::default(),
        )
        .unwrap_or_else(|error| panic!("cannot create agent: {error}"))
    }

    /// Full constructor used by the CLI and by embedding callers.
    #[allow(clippy::too_many_arguments)]
    pub fn with_options(
        provider: Box<dyn Provider>,
        provider_name: &str,
        model: &str,
        endpoint: &str,
        session: SessionFile,
        options: RuntimeOptions,
    ) -> Result<Self, String> {
        if !session.id.is_empty() {
            mini_harness_session::validate_id(&session.id)?;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let data_dir = options.data_dir.clone();
        let audit = if options.audit_enabled && !session.id.is_empty() {
            match &data_dir {
                Some(dir) => Some(AuditLog::create(dir, &session.id)?),
                None => None,
            }
        } else {
            None
        };
        let shared = Arc::new(Mutex::new(HostState {
            session,
            data_dir: data_dir.clone(),
            audit,
            provider: Arc::from(provider),
            provider_name: provider_name.to_string(),
            model: model.to_string(),
            endpoint: sanitize_endpoint(endpoint),
            context_window: options.context_window,
            stream: options.stream,
            max_tokens: options.max_tokens,
            cancel: Arc::clone(&cancel),
            cwd: options.cwd.clone(),
            mode: options.mode.clone(),
            has_ui: options.has_ui,
            current_messages: Vec::new(),
            current_seqs: Vec::new(),
            current_tools: Vec::new(),
            last_input_tokens: 0,
            compacted: false,
        }));
        let host = Arc::new(KernelHost {
            shared: Arc::clone(&shared),
        });
        let manager = Manager::new(
            options.manifests,
            &options.plugins_config,
            &options.enable,
            &options.disable,
            options.secret_env,
        )?;
        let mut agent = Self {
            shared,
            host,
            manager,
            cancel,
            max_steps: options.max_steps.max(1),
            audit_enabled: options.audit_enabled,
        };
        {
            let st = agent.state();
            if let Some(dir) = &st.data_dir {
                if !st.session.id.is_empty() {
                    save_session(dir, &st.session)?;
                }
            }
        }
        agent.start_plugins();
        Ok(agent)
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ctx_value(&self) -> Value {
        let st = self.state();
        json!({
            "cwd": st.cwd.display().to_string(),
            "sessionId": st.session.id,
            "dataDir": st.data_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            "mode": st.mode,
        })
    }

    fn session_id(&self) -> String {
        self.state().session.id.clone()
    }

    fn audit_handle(&self) -> Option<AuditLog> {
        self.state().audit.clone()
    }

    fn log_event(&self, kind: &str, detail: &Value) {
        let audit = self.audit_handle();
        append_audit_event(audit, kind, detail);
    }

    fn hook_error(&self, hook: &str, plugin: &str, error: &str) {
        self.log_event(
            "hook_error",
            &json!({ "event": hook, "plugin": plugin, "error": error }),
        );
    }

    fn start_plugins(&mut self) {
        let st = self.state();
        let init = StartOptions {
            cwd: st.cwd.clone(),
            data_dir: st.data_dir.clone().unwrap_or_default(),
            session_id: st.session.id.clone(),
            mode: st.mode.clone(),
            has_ui: st.has_ui,
        };
        drop(st);
        let host: Arc<dyn HostApi> = self.host.clone();
        self.manager.start(host, &init);
    }

    fn snapshot_usage(&self, messages: &[Message], seqs: &[Option<u64>], tools: &[Value]) -> Value {
        let mut st = self.state();
        st.current_messages = messages.to_vec();
        st.current_seqs = seqs.to_vec();
        st.current_tools = tools.to_vec();
        usage_value(
            &st.current_messages,
            &st.current_tools,
            Some(st.last_input_tokens),
            st.context_window,
        )
    }

    /// Switch the active session reusing the current provider.
    pub fn start_new_session(&mut self, id: &str) -> Result<(), String> {
        let (provider_name, model) = {
            let st = self.state();
            (st.provider_name.clone(), st.model.clone())
        };
        let session = SessionFile::new(id, &provider_name, &model);
        self.activate_session(session, None)
    }

    /// Switch to a saved session, optionally replacing the provider/model.
    pub fn resume_session(
        &mut self,
        session: SessionFile,
        provider: Box<dyn Provider>,
        provider_name: &str,
        model: &str,
        endpoint: &str,
    ) -> Result<(), String> {
        self.activate_session(
            session,
            Some((provider, provider_name.to_string(), model.to_string(), endpoint.to_string())),
        )
    }

    fn activate_session(
        &mut self,
        session: SessionFile,
        provider: Option<(Box<dyn Provider>, String, String, String)>,
    ) -> Result<(), String> {
        self.manager.shutdown();
        let session_id_for_audit = session.id.clone();
        // A session that exists (created explicitly or resumed) always gets an
        // audit log, even when the agent itself started session-free.
        let audit_enabled = self.audit_enabled || !session_id_for_audit.is_empty();
        {
            let mut st = self.state();
            if let Some((provider, provider_name, model, endpoint)) = provider {
                st.provider = Arc::from(provider);
                st.provider_name = provider_name;
                st.model = model;
                st.endpoint = sanitize_endpoint(&endpoint);
            }
            st.session = session;
            st.compacted = false;
            st.current_messages.clear();
            st.current_seqs.clear();
            st.current_tools.clear();
            st.last_input_tokens = 0;
            let data_dir = st.data_dir.clone();
            let session_id = st.session.id.clone();
            if let Some(dir) = &data_dir {
                save_session(dir, &st.session)?;
            }
            st.audit = if audit_enabled && !session_id.is_empty() {
                match &data_dir {
                    Some(dir) => Some(AuditLog::create(dir, &session_id)?),
                    None => None,
                }
            } else {
                None
            };
        }
        self.start_plugins();
        Ok(())
    }

    /// Stop all plugins gracefully (idempotent).
    pub fn shutdown(&mut self) {
        self.manager.shutdown();
    }

    /// Whether the current turn has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Shared cancellation flag (install a Ctrl-C handler that sets it).
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// A clone of the active session file.
    pub fn session(&self) -> SessionFile {
        self.state().session.clone()
    }

    /// Effective model name.
    pub fn model(&self) -> String {
        self.state().model.clone()
    }

    /// Effective provider name.
    pub fn provider_name(&self) -> String {
        self.state().provider_name.clone()
    }

    /// Plugin status snapshot for `/plugins`.
    pub fn plugins_info(&self) -> Vec<PluginInfo> {
        self.manager.info()
    }

    /// Raw registered tool declarations (`{name, description, parameters}`) for `/tools`.
    pub fn tool_defs(&self) -> Vec<Value> {
        self.manager.tool_defs()
    }

    /// Tool names in registration order.
    pub fn tool_names(&self) -> Vec<String> {
        self.manager
            .tool_defs()
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    /// Plugin commands (name, description) for `/help`.
    pub fn plugin_commands(&self) -> Vec<(String, String)> {
        self.manager
            .commands()
            .into_iter()
            .map(|command| (command.name, command.description))
            .collect()
    }

    /// Whether a command name is registered by a plugin.
    pub fn has_plugin_command(&self, name: &str) -> bool {
        self.manager.command_conn(name).is_some()
    }

    /// Whether a tool name is registered by a plugin.
    pub fn has_tool(&self, name: &str) -> bool {
        self.manager.tool_conn(name).is_ok()
    }

    /// Execute one plugin command; output is delivered via `ui.notify`.
    pub fn run_plugin_command(&mut self, name: &str, args: &str) -> Result<(), String> {
        let Some(conn) = self.manager.command_conn(name) else {
            return Err(format!("unknown command `/{name}` (try /help)"));
        };
        let ctx = self.ctx_value();
        let params = json!({
            "name": name,
            "args": args,
            "ctx": ctx,
        });
        match conn.request_with_cancel("command.run", &params, COMMAND_TIMEOUT_MS, &self.cancel) {
            Ok(_) => Ok(()),
            Err(error) if error.code == ERR_CANCELLED => Err("cancelled".to_string()),
            Err(error) => Err(format!("command failed: {}", error.message)),
        }
    }

    /// Current context summary text (for `/context`).
    pub fn render_context(&self) -> String {
        let st = self.state();
        let report_path = default_report_path(&st);
        let audit_lines = match &st.data_dir {
            Some(dir) if !st.session.id.is_empty() => {
                read_audit_lines(dir, &st.session.id).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        format_context(
            &st.session.to_value(),
            &audit_lines,
            st.context_window,
            &report_path.display().to_string(),
        )
    }

    /// Build the report JSON (`/export json`).
    pub fn build_report_value(&self) -> Value {
        let st = self.state();
        let audit_lines = match &st.data_dir {
            Some(dir) if !st.session.id.is_empty() => {
                read_audit_lines(dir, &st.session.id).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        build_report(
            &st.session.to_value(),
            &audit_lines,
            st.context_window,
            &mini_harness_core::util::now_iso(),
        )
    }

    /// Default path used by `/export json` (without an explicit path).
    pub fn default_export_path(&self) -> Result<PathBuf, String> {
        let st = self.state();
        let dir = st
            .data_dir
            .as_ref()
            .ok_or_else(|| "no data directory; pass an explicit export path".to_string())?;
        if st.session.id.is_empty() {
            return Err("no active session to export".to_string());
        }
        Ok(dir.join("audit").join(format!("{}.report.json", st.session.id)))
    }

    /// Write the report JSON to `out_path` (or the default path) and return
    /// the path and value.
    pub fn export(&self, out_path: Option<&Path>) -> Result<(PathBuf, Value), String> {
        let path = match out_path {
            Some(path) => path.to_path_buf(),
            None => self.default_export_path()?,
        };
        let value = self.build_report_value();
        let text = serde_json::to_string_pretty(&value)
            .map_err(|error| format!("cannot serialize report: {error}"))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            }
        }
        std::fs::write(&path, format!("{text}\n"))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok((path, value))
    }

    /// Status snapshot for `/status`.
    pub fn status(&self) -> Value {
        let st = self.state();
        let usage = usage_value(
            &st.current_messages,
            &st.current_tools,
            Some(st.last_input_tokens),
            st.context_window,
        );
        json!({
            "session": st.session.id,
            "provider": st.provider_name,
            "model": st.model,
            "dataDir": st.data_dir.as_ref().map(|p| p.display().to_string()),
            "mode": st.mode,
            "contextWindow": st.context_window,
            "usage": usage,
            "plugins": {
                "enabled": self.manager.enabled_count(),
                "running": self.manager.running_count(),
                "total": self.manager.total_count(),
            },
            "tools": self.tool_names(),
            "commands": self.plugin_commands().into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
        })
    }

    /// Whether the current provider stream is enabled.
    pub fn is_streaming(&self) -> bool {
        self.state().stream
    }

    // ------------------------------------------------------------------
    // Event dispatch
    // ------------------------------------------------------------------

    fn dispatch_context(
        &self,
        messages: &mut Vec<Message>,
        seqs: &mut Vec<Option<u64>>,
        tools: &[Value],
    ) -> Result<(), String> {
        let subscribers = self.manager.subscribers("context");
        if subscribers.is_empty() {
            self.snapshot_usage(messages, seqs, tools);
            return Ok(());
        }
        let ctx = self.ctx_value();
        for (plugin_id, conn) in subscribers {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            let usage = self.snapshot_usage(messages, seqs, tools);
            let messages_json: Vec<Value> = messages.iter().map(message_to_value).collect();
            let event = json!({
                "type": "context",
                "sessionId": self.session_id(),
                "messages": messages_json,
                "messageSeqs": seqs,
                "toolsCount": tools.len(),
                "usage": usage,
            });
            let request = json!({ "name": "context", "event": event, "ctx": ctx });
            let response = match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                Ok(value) => value,
                Err(error) => {
                    self.hook_error("context", &plugin_id, &error.message);
                    continue;
                }
            };
            let payload = event_payload(&response);
            // A plugin may have compacted the session while handling the event;
            // in that case the kernel rebuilds the message list from the session.
            let compacted = {
                let mut st = self.state();
                let flag = st.compacted;
                st.compacted = false;
                flag
            };
            if compacted {
                let st = self.state();
                let (new_messages, new_seqs) = st.session.render_with_seqs();
                drop(st);
                *messages = new_messages;
                *seqs = new_seqs;
                continue;
            }
            if let Some(payload) = payload {
                if payload.get("messages").is_some() {
                    match parse_context_messages(&payload) {
                        Ok((new_messages, new_seqs)) => {
                            *messages = new_messages;
                            *seqs = new_seqs;
                        }
                        Err(error) => self.hook_error("context", &plugin_id, &error),
                    }
                }
            }
        }
        self.snapshot_usage(messages, seqs, tools);
        Ok(())
    }

    fn dispatch_tool_call(&self, call: &ToolCall, args: &Value) -> Result<Option<String>, String> {
        let subscribers = self.manager.subscribers("tool_call");
        if subscribers.is_empty() {
            return Ok(None);
        }
        let ctx = self.ctx_value();
        for (plugin_id, conn) in subscribers {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            let event = json!({
                "type": "tool_call",
                "toolCallId": call.id,
                "toolName": call.function.name,
                "input": args,
            });
            let request = json!({ "name": "tool_call", "event": event, "ctx": ctx });
            let response = match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                Ok(value) => value,
                Err(error) => {
                    self.hook_error("tool_call", &plugin_id, &error.message);
                    continue;
                }
            };
            if let Some(payload) = event_payload(&response) {
                if payload.get("block").and_then(Value::as_bool) == Some(true) {
                    let reason = payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or("blocked by plugin");
                    return Ok(Some(reason.to_string()));
                }
            }
        }
        Ok(None)
    }

    fn dispatch_tool_result(
        &self,
        call: &ToolCall,
        args: &Value,
        content: &str,
        is_error: bool,
    ) -> Result<(String, bool), String> {
        let subscribers = self.manager.subscribers("tool_result");
        if subscribers.is_empty() {
            return Ok((content.to_string(), is_error));
        }
        let ctx = self.ctx_value();
        let mut content = content.to_string();
        let mut is_error = is_error;
        for (plugin_id, conn) in subscribers {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            let event = json!({
                "type": "tool_result",
                "toolCallId": call.id,
                "toolName": call.function.name,
                "input": args,
                "content": content,
                "isError": is_error,
            });
            let request = json!({ "name": "tool_result", "event": event, "ctx": ctx });
            let response = match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                Ok(value) => value,
                Err(error) => {
                    self.hook_error("tool_result", &plugin_id, &error.message);
                    continue;
                }
            };
            let mut state = json!({ "content": content, "isError": is_error });
            if let Some(result) = response.get("result") {
                if result.is_object() {
                    merge_patch(&mut state, result);
                }
            }
            if let Some(patch) = response.get("patch") {
                if patch.is_object() {
                    merge_patch(&mut state, patch);
                }
            }
            match state.get("content").and_then(Value::as_str) {
                Some(new_content) => content = new_content.to_string(),
                None => {
                    self.hook_error(
                        "tool_result",
                        &plugin_id,
                        "tool_result result must keep `content` as a string",
                    );
                    continue;
                }
            }
            match state.get("isError").and_then(Value::as_bool) {
                Some(new_is_error) => is_error = new_is_error,
                None => {
                    self.hook_error(
                        "tool_result",
                        &plugin_id,
                        "tool_result result must keep `isError` as a boolean",
                    );
                    continue;
                }
            }
        }
        Ok((content, is_error))
    }

    fn dispatch_message_end(
        &self,
        message: &Message,
        usage: &Usage,
        stop_reason: &str,
    ) -> (Message, bool) {
        let subscribers = self.manager.subscribers("message_end");
        if subscribers.is_empty() {
            return (message.clone(), false);
        }
        let ctx = self.ctx_value();
        let mut current = message.clone();
        let mut changed = false;
        for (plugin_id, conn) in subscribers {
            if self.cancel.load(Ordering::SeqCst) {
                break;
            }
            let event = json!({
                "type": "message_end",
                "message": message_to_value(&current),
                "usage": {
                    "inputTokens": usage.input_tokens,
                    "outputTokens": usage.output_tokens,
                },
                "stopReason": stop_reason,
            });
            let request = json!({ "name": "message_end", "event": event, "ctx": ctx });
            let response = match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                Ok(value) => value,
                Err(error) => {
                    self.hook_error("message_end", &plugin_id, &error.message);
                    continue;
                }
            };
            let patch = response
                .get("result")
                .and_then(|result| result.get("patch"))
                .filter(|patch| patch.is_object())
                .or_else(|| response.get("patch").filter(|patch| patch.is_object()));
            let Some(patch) = patch else {
                continue;
            };
            let previous = current.clone();
            let mut value = message_to_value(&previous);
            merge_patch(&mut value, patch);
            let valid = value.get("role").and_then(Value::as_str) == Some("assistant")
                && match value.get("content") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(_)) => true,
                    _ => false,
                };
            if !valid {
                self.hook_error(
                    "message_end",
                    &plugin_id,
                    "patched message must keep role `assistant` and content string or null",
                );
                continue;
            }
            match serde_json::from_value::<Message>(value) {
                Ok(new_message) => {
                    if new_message != previous {
                        changed = true;
                        current = new_message;
                    }
                }
                Err(error) => {
                    self.hook_error(
                        "message_end",
                        &plugin_id,
                        &format!("invalid patched message: {error}"),
                    );
                }
            }
        }
        (current, changed)
    }

    fn dispatch_turn_end(&self, message: &Message, usage: &Usage, stop_reason: &str) {
        let subscribers = self.manager.subscribers("turn_end");
        if subscribers.is_empty() {
            return;
        }
        let ctx = self.ctx_value();
        let event = json!({
            "type": "turn_end",
            "message": message_to_value(message),
            "usage": {
                "inputTokens": usage.input_tokens,
                "outputTokens": usage.output_tokens,
            },
            "stopReason": stop_reason,
        });
        let request = json!({ "name": "turn_end", "event": event, "ctx": ctx });
        for (plugin_id, conn) in subscribers {
            match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                Ok(_) => {}
                Err(error) => self.hook_error("turn_end", &plugin_id, &error.message),
            }
        }
    }

    // ------------------------------------------------------------------
    // Provider call with retry hooks
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn call_provider(
        &mut self,
        messages: &[Message],
        seqs: &[Option<u64>],
        specs: &[ToolSpec],
        emit: &mut dyn FnMut(Event),
    ) -> Result<ChatResponse, String> {
        let mut attempt: usize = 0;
        loop {
            attempt += 1;
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            let (provider, provider_name, model, endpoint, session_id, stream, max_tokens, cancel, audit) = {
                let st = self.state();
                (
                    Arc::clone(&st.provider),
                    st.provider_name.clone(),
                    st.model.clone(),
                    st.endpoint.clone(),
                    st.session.id.clone(),
                    st.stream,
                    st.max_tokens,
                    Arc::clone(&st.cancel),
                    st.audit.clone(),
                )
            };
            let message_values: Vec<Value> = messages.iter().map(message_to_value).collect();
            let tool_values: Vec<Value> = specs
                .iter()
                .map(|spec| serde_json::to_value(spec).unwrap_or(Value::Null))
                .collect();
            let record = RequestRecord::new(
                session_id,
                "agent",
                provider_name,
                model.clone(),
                endpoint,
                stream,
                max_tokens,
                message_values,
                seqs.to_vec(),
                tool_values,
            );
            let request_seq = match &audit {
                Some(log) => Some(
                    log.append_request(&record)
                        .map_err(|error| format!("cannot write audit log: {error}"))?,
                ),
                None => None,
            };
            let started = Instant::now();
            let mut on_event = |event: StreamEvent| {
                let StreamEvent::TextDelta(text) = event;
                emit(Event::Text(text));
            };
            let result = provider.chat(
                ChatRequest {
                    model: &model,
                    messages,
                    tools: specs,
                    stream,
                    max_tokens,
                    cancel: &cancel,
                },
                &mut on_event,
            );
            let duration_ms = started.elapsed().as_millis() as u64;
            match result {
                Ok(response) => {
                    let usage = response.usage;
                    let response_source = response.stop_reason.clone();
                    if let (Some(log), Some(seq)) = (&audit, request_seq) {
                        let _ = log.append_response(
                            seq,
                            Some((usage.input_tokens, usage.output_tokens)),
                            duration_ms,
                            &response_source,
                            None,
                        );
                    }
                    return Ok(response);
                }
                Err(error) => {
                    let _ = duration_ms;
                    let cancelled = error.kind == ErrorKind::Cancelled
                        || self.cancel.load(Ordering::SeqCst);
                    let stop_reason = if cancelled { "cancelled" } else { "error" };
                    let kind = error_kind_str(error.kind);
                    if let (Some(log), Some(seq)) = (&audit, request_seq) {
                        let _ = log.append_response(
                            seq,
                            None,
                            duration_ms,
                            stop_reason,
                            Some(AuditError::new(kind, error.status, error.message.clone())),
                        );
                    }
                    if cancelled {
                        return Err("cancelled".to_string());
                    }
                    // Ask subscribers whether to retry this failure.
                    let mut retry_delay: Option<u64> = None;
                    let mut failed = false;
                    let subscribers = self.manager.subscribers("provider_error");
                    if subscribers.is_empty() || attempt >= DEFAULT_MAX_RETRY_ATTEMPTS {
                        failed = true;
                    } else {
                        let ctx = self.ctx_value();
                        let mut event = json!({
                            "type": "provider_error",
                            "attempt": attempt,
                            "kind": kind,
                            "message": error.message,
                        });
                        if let Some(status) = error.status {
                            event["status"] = json!(status);
                        }
                        if let Some(retry_after_ms) = error.retry_after_ms {
                            event["retryAfterMs"] = json!(retry_after_ms);
                        }
                        let request = json!({ "name": "provider_error", "event": event, "ctx": ctx });
                        for (plugin_id, conn) in subscribers {
                            if self.cancel.load(Ordering::SeqCst) {
                                return Err("cancelled".to_string());
                            }
                            let response =
                                match conn.request("event", &request, EVENT_TIMEOUT_MS) {
                                    Ok(value) => value,
                                    Err(conn_error) => {
                                        self.hook_error("provider_error", &plugin_id, &conn_error.message);
                                        continue;
                                    }
                                };
                            let Some(payload) = event_payload(&response) else {
                                continue;
                            };
                            match payload.get("action").and_then(Value::as_str) {
                                Some("retry") => {
                                    let delay = payload
                                        .get("delayMs")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0)
                                        .min(MAX_RETRY_DELAY_MS);
                                    retry_delay = Some(delay);
                                    break;
                                }
                                Some("fail") => {
                                    failed = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        if retry_delay.is_none() {
                            failed = true;
                        }
                    }
                    let Some(delay_ms) = retry_delay else {
                        return Err(error.message);
                    };
                    if failed {
                        return Err(error.message);
                    }
                    self.log_event(
                        "retry",
                        &json!({
                            "attempt": attempt,
                            "kind": kind,
                            "status": error.status,
                            "delayMs": delay_ms,
                        }),
                    );
                    self.sleep_cancellable(delay_ms)?;
                }
            }
        }
    }

    fn sleep_cancellable(&self, delay_ms: u64) -> Result<(), String> {
        let mut remaining = delay_ms;
        while remaining > 0 {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            let step = remaining.min(50);
            std::thread::sleep(Duration::from_millis(step));
            remaining -= step;
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err("cancelled".to_string());
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Public turn entry point
    // ------------------------------------------------------------------

    /// Run one user turn: append the user message, loop over model calls and
    /// tool executions, and return once the model stops calling tools.
    pub fn run(&mut self, input: &str, emit: &mut dyn FnMut(Event)) -> Result<(), String> {
        self.cancel.store(false, Ordering::SeqCst);
        {
            let mut st = self.state();
            st.session.append_message(Message::user(input));
            let data_dir = st.data_dir.clone();
            if let Some(dir) = &data_dir {
                save_session(dir, &st.session)?;
            }
            let (messages, seqs) = st.session.render_with_seqs();
            st.current_messages = messages;
            st.current_seqs = seqs;
            st.current_tools.clear();
        }
        let mut steps = 0usize;
        let final_text: String;
        loop {
            if steps >= self.max_steps {
                return Err(format!("max steps ({}) reached", self.max_steps));
            }
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            steps += 1;

            // Assemble the model request (session render + context hooks).
            let tools = self.manager.tool_defs();
            let (mut messages, mut seqs) = {
                let st = self.state();
                st.session.render_with_seqs()
            };
            self.dispatch_context(&mut messages, &mut seqs, &tools)?;
            let specs = self.manager.tool_specs();
            self.snapshot_usage(&messages, &seqs, &tools);

            let streamed = self.is_streaming();
            let response = self.call_provider(&messages, &seqs, &specs, emit)?;
            let usage = response.usage;
            let stop_reason = response.stop_reason.clone();
            let original_message = response.message;
            let (message, message_changed) =
                self.dispatch_message_end(&original_message, &usage, &stop_reason);
            if message_changed {
                self.log_event(
                    "message_end",
                    &json!({
                        "original": message_to_value(&original_message),
                        "final": message_to_value(&message),
                    }),
                );
            }
            let text = message.content.clone().unwrap_or_default();
            if !streamed && !text.is_empty() {
                emit(Event::Text(text.clone()));
            }

            // Store the assistant message, save the session and update the
            // snapshot before turn_end hooks run.
            {
                let mut st = self.state();
                let seq = st.session.append_message(message.clone());
                let data_dir = st.data_dir.clone();
                if let Some(dir) = &data_dir {
                    save_session(dir, &st.session)?;
                }
                st.last_input_tokens = usage.input_tokens;
                st.current_messages = messages.clone();
                st.current_seqs = seqs.clone();
                st.current_tools = tools.clone();
                st.current_messages.push(message.clone());
                st.current_seqs.push(Some(seq));
            }
            self.dispatch_turn_end(&message, &usage, &stop_reason);

            let calls = message.tool_calls.clone().unwrap_or_default();
            if calls.is_empty() {
                final_text = text;
                break;
            }
            // Execute tool calls in order.
            let ctx = self.ctx_value();
            for call in &calls {
                if self.cancel.load(Ordering::SeqCst) {
                    return Err("cancelled".to_string());
                }
                let name = call.function.name.clone();
                emit(Event::ToolCall {
                    name: name.clone(),
                    arguments: call.function.arguments.to_string(),
                });
                let parsed_args = call.function.arguments_json();
                let (content, is_error) = match &parsed_args {
                    Err(error) => (
                        format!("invalid arguments for tool `{name}`: {error}"),
                        true,
                    ),
                    Ok(args) => match self.dispatch_tool_call(call, args)? {
                        Some(reason) => (reason, true),
                        None => {
                            let conn: Result<Arc<Conn>, String> = self.manager.tool_conn(&name);
                            match conn {
                                Err(_) => (format!("unknown tool `{name}`"), true),
                                Ok(conn) => {
                                    let params = json!({
                                        "toolCallId": call.id,
                                        "name": name,
                                        "params": args,
                                        "ctx": ctx,
                                    });
                                    match conn.request_with_cancel(
                                        "tool.execute",
                                        &params,
                                        TOOL_TIMEOUT_MS,
                                        &self.cancel,
                                    ) {
                                        Ok(reply) => {
                                            let content = reply
                                                .get("content")
                                                .and_then(Value::as_str)
                                                .unwrap_or("")
                                                .to_string();
                                            let is_error = reply
                                                .get("isError")
                                                .and_then(Value::as_bool)
                                                .unwrap_or(false);
                                            (content, is_error)
                                        }
                                        Err(error) if error.code == ERR_CANCELLED => {
                                            return Err("cancelled".to_string())
                                        }
                                        Err(error) => {
                                            (format!("tool `{name}` failed: {}", error.message), true)
                                        }
                                    }
                                }
                            }
                        }
                    },
                };
                let (content, is_error) = match &parsed_args {
                    Ok(args) => self.dispatch_tool_result(call, args, &content, is_error)?,
                    Err(_) => (content, is_error),
                };
                let tool_message = Message::tool(call.id.clone(), content.clone());
                {
                    let mut st = self.state();
                    let seq = st.session.append_message(tool_message.clone());
                    let data_dir = st.data_dir.clone();
                    if let Some(dir) = &data_dir {
                        save_session(dir, &st.session)?;
                    }
                    st.current_messages.push(tool_message);
                    st.current_seqs.push(Some(seq));
                }
                emit(Event::ToolResult {
                    name,
                    content,
                    ok: !is_error,
                });
            }
        }
        emit(Event::Done {
            message: final_text,
            steps,
        });
        Ok(())
    }
}

fn default_report_path(st: &HostState) -> PathBuf {
    match &st.data_dir {
        Some(dir) => dir
            .join("audit")
            .join(format!("{}.report.json", st.session.id)),
        None => PathBuf::from(format!("{}.report.json", st.session.id)),
    }
}

/// Resolve a `--command` / REPL command text into `(name, args)`.
pub fn split_command(text: &str) -> (&str, &str) {
    let text = text.trim();
    let mut parts = text.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let args = parts.next().unwrap_or("").trim();
    (name, args)
}

/// Whether `name` is a kernel built-in command (slash form or `--command`).
pub fn is_builtin_command(name: &str) -> bool {
    BUILTIN_COMMAND_NAMES.contains(&name)
}

/// Convenience: extract the first byte index of an ASCII command prefix.
pub fn is_reserved_command(name: &str) -> bool {
    BUILTIN_COMMAND_NAMES.contains(&name) || name.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_handles_whitespace_and_args() {
        assert_eq!(split_command("  export json - "), ("export", "json -"));
        assert_eq!(split_command("compact"), ("compact", ""));
        assert_eq!(split_command(""), ("", ""));
        assert_eq!(split_command("usage"), ("usage", ""));
    }

    #[test]
    fn parse_context_messages_rejects_system_and_bad_seqs() {
        let system = json!({"messages": [{"role": "system", "content": "x"}], "messageSeqs": [null]});
        assert!(parse_context_messages(&system).is_err());
        let minimal = json!({"messages": [{"role": "user", "content": "hi"}]});
        let (messages, seqs) = parse_context_messages(&minimal).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(seqs, vec![None]);
        let bad = json!({"messages": [{"role": "user", "content": "hi"}], "messageSeqs": [1, 2]});
        assert!(parse_context_messages(&bad).is_err());
        let good = json!({"messages": [{"role": "user", "content": "hi"}], "messageSeqs": [3]});
        let (_, seqs) = parse_context_messages(&good).unwrap();
        assert_eq!(seqs, vec![Some(3)]);
    }

    #[test]
    fn event_payload_reads_result_and_patch() {
        assert_eq!(event_payload(&json!({})), None);
        assert_eq!(event_payload(&json!({"result": null})), None);
        assert_eq!(
            event_payload(&json!({"result": {"block": true}})),
            Some(json!({"block": true}))
        );
        assert_eq!(
            event_payload(&json!({"patch": {"content": "x"}})),
            Some(json!({"content": "x"}))
        );
    }

    struct NoopProvider;

    impl Provider for NoopProvider {
        fn chat(
            &self,
            _request: ChatRequest<'_>,
            _on_event: &mut dyn FnMut(StreamEvent),
        ) -> Result<ChatResponse, mini_harness_provider::ProviderError> {
            Err(mini_harness_provider::ProviderError::invalid("not used"))
        }
    }

    fn agent_options() -> RuntimeOptions {
        RuntimeOptions::default()
    }

    #[test]
    fn with_options_rejects_invalid_non_empty_session_id() {
        let result = Agent::with_options(
            Box::new(NoopProvider),
            "mock",
            "mock",
            "http://localhost/v1",
            SessionFile::new("../escape", "mock", "mock"),
            agent_options(),
        );
        assert!(result.is_err(), "path-like session id must be rejected");
    }

    #[test]
    fn with_options_keeps_empty_session_id_usable_without_audit() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mini-harness-agent-empty-id-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let options = RuntimeOptions {
            data_dir: Some(dir.clone()),
            audit_enabled: true,
            ..RuntimeOptions::default()
        };
        let agent = Agent::with_options(
            Box::new(NoopProvider),
            "mock",
            "mock",
            "http://localhost/v1",
            SessionFile::new("", "mock", "mock"),
            options,
        )
        .expect("empty session id must remain usable");
        assert!(agent.state().audit.is_none());
        assert!(!dir.join("audit").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_options_sanitizes_endpoint_before_storing() {
        let agent = Agent::with_options(
            Box::new(NoopProvider),
            "mock",
            "mock",
            "https://user:secret@api.example.com:8443/v1/chat?key=abc#frag",
            SessionFile::new("", "mock", "mock"),
            agent_options(),
        )
        .expect("empty session id must remain usable");
        assert_eq!(
            agent.state().endpoint,
            "https://api.example.com:8443/v1/chat"
        );
    }

    #[test]
    fn resume_session_sanitizes_endpoint() {
        let mut agent = Agent::with_options(
            Box::new(NoopProvider),
            "mock",
            "mock",
            "http://localhost/v1",
            SessionFile::new("", "mock", "mock"),
            agent_options(),
        )
        .expect("empty session id must remain usable");
        agent
            .resume_session(
                SessionFile::new("sess-1", "mock", "mock"),
                Box::new(NoopProvider),
                "mock",
                "mock",
                "https://user:secret@api.example.com/v1?token=x",
            )
            .expect("valid session id must resume");
        assert_eq!(agent.state().endpoint, "https://api.example.com/v1");
    }
}
