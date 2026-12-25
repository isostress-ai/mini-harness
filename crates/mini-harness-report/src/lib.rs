//! `mini-harness-report`: audit-log I/O, context report JSON, `/context` terminal
//! summary and UTC ISO-8601 time helpers for mini-harness v0.2.
//!
//! This crate intentionally depends on nothing but `serde_json` and the Rust
//! standard library: all payloads cross the boundary as `serde_json::Value` so
//! the kernel does not have to share its provider/session types with us.
//!
//! Layout:
//!
//! * audit raw log: `<data-dir>/audit/<sessionId>.jsonl` (append-only NDJSON)
//! * report JSON: `mini-harness.context-report.v1`
//! * `/context`: plain-text Chinese summary
//! * session schema 2: `schema`, `id`, `provider`, `model`, `created_at`,
//!   `updated_at`, `entries`

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Time helpers (UTC, second precision, `YYYY-MM-DDTHH:MM:SSZ`)
// ---------------------------------------------------------------------------

/// Current UNIX time in whole seconds (0 if the clock is before the epoch).
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now_iso() -> String {
    iso8601(now_secs())
}

/// Format UNIX seconds as UTC `YYYY-MM-DDTHH:MM:SSZ` (proleptic Gregorian
/// calendar, implemented here so no third-party date crate is required).
pub fn iso8601(secs: u64) -> String {
    // u64::MAX / 86_400 fits comfortably in i64, so the cast never wraps.
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 -> (year, month, day).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    // Shift the epoch to 0000-03-01 so leap days land at the end of the cycle.
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // day of era, [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year, [0, 365]
    let mp = (5 * doy + 2) / 153; // month index, March = 0
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

/// One outgoing model request, as recorded by the kernel in the raw audit log.
///
/// Field names are snake_case here; the JSON written to disk is camelCase
/// (`sessionId`, `messageSeqs`, `maxTokens`, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct RequestRecord {
    pub session_id: String,
    pub purpose: String,
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub messages: Vec<Value>,
    pub message_seqs: Vec<Option<u64>>,
    pub tools: Vec<Value>,
}

impl RequestRecord {
    /// Convenience constructor mirroring the public field list.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        purpose: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint: impl Into<String>,
        stream: bool,
        max_tokens: Option<u32>,
        messages: Vec<Value>,
        message_seqs: Vec<Option<u64>>,
        tools: Vec<Value>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            purpose: purpose.into(),
            provider: provider.into(),
            model: model.into(),
            endpoint: endpoint.into(),
            stream,
            max_tokens,
            messages,
            message_seqs,
            tools,
        }
    }
}

/// Failure details attached to a `response` audit line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditError {
    /// `http` | `network` | `stream` | `invalid` | any other raw kind.
    pub kind: String,
    pub status: Option<u16>,
    pub message: String,
}

impl AuditError {
    pub fn new(kind: impl Into<String>, status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            status,
            message: message.into(),
        }
    }
}

/// Validate a session id before it is used in an audit-log path.
///
/// The rules match the kernel's `session::validate_id`: non-empty, at most 128
/// chars, and only `[A-Za-z0-9_-]`. This rejects path separators, `..` and
/// whitespace, so the audit log can only ever be created inside
/// `<data-dir>/audit/`.
pub fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty() {
        return Err("invalid session id: must not be empty".to_string());
    }
    if session_id.len() > 128 {
        return Err("invalid session id: too long (max 128 characters)".to_string());
    }
    if !session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid session id {session_id:?}: may only contain letters, digits, '-' and '_'"
        ));
    }
    Ok(())
}

struct AuditInner {
    file: File,
    next_seq: u64,
}

/// Append-only writer/reader for `<data-dir>/audit/<sessionId>.jsonl`.
///
/// Cloning shares the underlying file handle and request counter, so every
/// clone appends to the same log with globally unique `seq` numbers and all
/// methods are safe to call from multiple threads (`&self` + internal `Mutex`).
#[derive(Clone)]
pub struct AuditLog {
    inner: Arc<Mutex<AuditInner>>,
    path: PathBuf,
}

impl AuditLog {
    /// Create `data/audit/` if needed and open (or resume) `<sessionId>.jsonl`.
    ///
    /// When the file already exists, the request sequence continues after the
    /// largest `seq` found on an existing `request` line.
    pub fn create(data_dir: &Path, session_id: &str) -> Result<Self, String> {
        validate_session_id(session_id)?;
        let audit_dir = data_dir.join("audit");
        fs::create_dir_all(&audit_dir).map_err(|e| {
            format!(
                "创建审计目录失败 {}: {}",
                audit_dir.display(),
                e
            )
        })?;
        let path = audit_dir.join(format!("{session_id}.jsonl"));

        let existing = read_jsonl(&path)?;
        let mut max_seq = 0u64;
        for line in &existing {
            if line.get("type").and_then(Value::as_str) == Some("request") {
                if let Some(seq) = line.get("seq").and_then(Value::as_u64) {
                    if seq > max_seq {
                        max_seq = seq;
                    }
                }
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)
            .map_err(|e| format!("打开审计日志失败 {}: {}", path.display(), e))?;

        Ok(Self {
            inner: Arc::new(Mutex::new(AuditInner {
                file,
                next_seq: max_seq.saturating_add(1),
            })),
            path,
        })
    }

    /// Path of the underlying JSONL file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, AuditInner> {
        // A poisoned lock only means some caller panicked; the audit log is
        // append-only, so recovering the guard keeps logging functional.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write_line(&self, line: &Value) -> Result<(), String> {
        let mut text = serde_json::to_string(line)
            .map_err(|e| format!("序列化审计日志行失败: {}", e))?;
        text.push('\n');
        let mut inner = self.lock();
        append_all(&mut inner.file, &self.path, &text)
    }

    /// Append a `request` line and return its sequence number (starting at 1,
    /// continuing from the existing file on resume).
    pub fn append_request(&self, req: &RequestRecord) -> Result<u64, String> {
        let mut inner = self.lock();
        let seq = inner.next_seq;
        let line = request_to_value(seq, &now_iso(), req);
        let mut text = serde_json::to_string(&line)
            .map_err(|e| format!("序列化审计请求失败: {}", e))?;
        text.push('\n');
        append_all(&mut inner.file, &self.path, &text)?;
        inner.next_seq = seq.saturating_add(1);
        Ok(seq)
    }

    /// Append a `response` line for `request_seq`.
    ///
    /// `usage` is `(input_tokens, output_tokens)`; `None` writes `"usage": null`.
    pub fn append_response(
        &self,
        request_seq: u64,
        usage: Option<(u64, u64)>,
        duration_ms: u64,
        stop_reason: &str,
        error: Option<AuditError>,
    ) -> Result<(), String> {
        let usage_value = match usage {
            Some((input, output)) => json!({
                "inputTokens": input,
                "outputTokens": output,
            }),
            None => Value::Null,
        };
        let error_value = match error {
            Some(err) => {
                let mut obj = Map::new();
                obj.insert("kind".to_string(), Value::String(err.kind));
                if let Some(status) = err.status {
                    obj.insert("status".to_string(), Value::from(status));
                }
                obj.insert("message".to_string(), Value::String(err.message));
                Value::Object(obj)
            }
            None => Value::Null,
        };
        let line = json!({
            "type": "response",
            "requestSeq": request_seq,
            "ts": now_iso(),
            "usage": usage_value,
            "durationMs": duration_ms,
            "stopReason": stop_reason,
            "error": error_value,
        });
        self.write_line(&line)
    }

    /// Append an `event` line (`{"type":"event","ts":...,"kind":...,"detail":...}`).
    pub fn append_event(&self, kind: &str, detail: &Value) -> Result<(), String> {
        let line = json!({
            "type": "event",
            "ts": now_iso(),
            "kind": kind,
            "detail": detail.clone(),
        });
        self.write_line(&line)
    }

    /// Read all audit lines, skipping blank (and unparseable, e.g. a partial
    /// line left by a crash) lines. A missing file yields an empty vector.
    pub fn read_lines(&self) -> Result<Vec<Value>, String> {
        let _guard = self.lock();
        read_jsonl(&self.path)
    }
}

/// Standalone reader used by the kernel for `/context` and `/export` when it
/// does not hold an `AuditLog` (or wants a fresh view of the file).
pub fn read_audit_lines(data_dir: &Path, session_id: &str) -> Result<Vec<Value>, String> {
    validate_session_id(session_id)?;
    let path = data_dir.join("audit").join(format!("{session_id}.jsonl"));
    read_jsonl(&path)
}

fn append_all(file: &mut File, path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("写入审计日志失败 {}: {}", path.display(), e))?;
    file.flush()
        .map_err(|e| format!("刷新审计日志失败 {}: {}", path.display(), e))?;
    Ok(())
}

fn request_to_value(seq: u64, ts: &str, req: &RequestRecord) -> Value {
    json!({
        "type": "request",
        "seq": seq,
        "ts": ts,
        "sessionId": req.session_id,
        "purpose": req.purpose,
        "provider": req.provider,
        "model": req.model,
        "endpoint": req.endpoint,
        "params": {
            "stream": req.stream,
            "maxTokens": req.max_tokens,
        },
        "messages": req.messages,
        "messageSeqs": req.message_seqs,
        "tools": req.tools,
    })
}

/// Read a JSONL file into values. Missing file -> empty. Blank lines are
/// ignored; lines that fail to parse (e.g. a half-written trailing line after a
/// crash) are skipped so that a damaged tail never bricks `/context` or
/// `/export` for the rest of the session.
fn read_jsonl(path: &Path) -> Result<Vec<Value>, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let mut lines = Vec::new();
            for raw in text.lines() {
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(raw) {
                    Ok(value) => lines.push(value),
                    Err(_) => continue,
                }
            }
            Ok(lines)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("读取审计日志失败 {}: {}", path.display(), err)),
    }
}

// ---------------------------------------------------------------------------
// Report JSON
// ---------------------------------------------------------------------------

/// Build the `mini-harness.context-report.v1` JSON document.
///
/// * `requests` merges each `request` audit line with its matching `response`
///   line (`requestSeq == request.seq`; the last matching response wins), under
///   a `response` key that is the raw response line or `null`.
/// * `events` are all raw `event` lines, in file order.
/// * `entries` are the session's raw entries, in order.
/// * `stats.toolCalls` counts `function.name` across assistant `tool_calls` in
///   `session.entries`.
/// * `stats.inputTokens` / `outputTokens` sum every response's `usage`.
pub fn build_report(
    session: &Value,
    audit_lines: &[Value],
    context_window: u64,
    generated_at: &str,
) -> Value {
    let mut request_lines: Vec<&Value> = Vec::new();
    let mut responses: HashMap<u64, &Value> = HashMap::new();
    let mut event_lines: Vec<Value> = Vec::new();
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;

    for line in audit_lines {
        match line.get("type").and_then(Value::as_str) {
            Some("request") => request_lines.push(line),
            Some("response") => {
                if let Some(usage) = line.get("usage") {
                    if usage.is_object() {
                        if let Some(input) = usage.get("inputTokens").and_then(Value::as_u64) {
                            input_tokens = input_tokens.saturating_add(input);
                        }
                        if let Some(output) = usage.get("outputTokens").and_then(Value::as_u64) {
                            output_tokens = output_tokens.saturating_add(output);
                        }
                    }
                }
                if let Some(req_seq) = line.get("requestSeq").and_then(Value::as_u64) {
                    responses.insert(req_seq, line);
                }
            }
            Some("event") => event_lines.push(line.clone()),
            _ => {}
        }
    }

    let requests: Vec<Value> = request_lines
        .iter()
        .map(|req| {
            let response = req
                .get("seq")
                .and_then(Value::as_u64)
                .and_then(|seq| responses.get(&seq).copied());
            request_report_entry(req, response)
        })
        .collect();

    let mut tool_calls: BTreeMap<String, u64> = BTreeMap::new();
    if let Some(entries) = session.get("entries").and_then(Value::as_array) {
        for entry in entries {
            let Some(message) = entry.get("message").and_then(Value::as_object) else {
                continue;
            };
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
                continue;
            };
            for call in calls {
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .or_else(|| call.get("name").and_then(Value::as_str));
                if let Some(name) = name {
                    *tool_calls.entry(name.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    let tool_calls_value = Value::Object(
        tool_calls
            .into_iter()
            .map(|(name, count)| (name, Value::from(count)))
            .collect(),
    );

    let session_obj = session.as_object();
    let session_field = |key: &str| -> Value {
        session_obj
            .and_then(|m| m.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let session_value = json!({
        "id": session_field("id"),
        "provider": session_field("provider"),
        "model": session_field("model"),
        "createdAt": session_obj
            .and_then(|m| m.get("created_at"))
            .cloned()
            .unwrap_or_else(|| json!(0)),
        "updatedAt": session_obj
            .and_then(|m| m.get("updated_at"))
            .cloned()
            .unwrap_or_else(|| json!(0)),
        "contextWindow": context_window,
    });

    let entries = session
        .get("entries")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));

    json!({
        "schema": "mini-harness.context-report.v1",
        "generatedAt": generated_at,
        "session": session_value,
        "stats": {
            "requests": request_lines.len(),
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "toolCalls": tool_calls_value,
        },
        "requests": requests,
        "events": event_lines,
        "entries": entries,
    })
}

/// Report entry for a request: the recorded request fields plus `response`.
/// (`type` and `sessionId` stay in the raw audit log; the report already
/// carries the session at the top level and the request under `requests`.)
fn request_report_entry(req: &Value, response: Option<&Value>) -> Value {
    fn field(req: &Value, key: &str, default: Value) -> Value {
        req.get(key).cloned().unwrap_or(default)
    }
    json!({
        "seq": field(req, "seq", Value::Null),
        "ts": field(req, "ts", Value::Null),
        "purpose": field(req, "purpose", Value::Null),
        "provider": field(req, "provider", Value::Null),
        "model": field(req, "model", Value::Null),
        "endpoint": field(req, "endpoint", Value::Null),
        "params": field(req, "params", json!({})),
        "messages": field(req, "messages", json!([])),
        "messageSeqs": field(req, "messageSeqs", json!([])),
        "tools": field(req, "tools", json!([])),
        "response": response.cloned().unwrap_or(Value::Null),
    })
}

// ---------------------------------------------------------------------------
// `/context` terminal summary
// ---------------------------------------------------------------------------

/// Render the `/context` summary from session data + audit lines.
///
/// Multi-line text joined with `\n`, no trailing newline (callers print it
/// with `println!`). When there is no session data at all, returns
/// `无会话上下文`.
///
/// Token estimate: active messages (those after the last
/// compaction, including the `[Earlier conversation summary]` user message)
/// plus the tools of the most recent `purpose == "agent"` request, serialized
/// as JSON and divided by 4 (rounded up), then `max`-ed with the `inputTokens`
/// of the last response that carries usage.
pub fn format_context(
    session: &Value,
    audit_lines: &[Value],
    context_window: u64,
    report_path: &str,
) -> String {
    if session_is_empty(session) {
        return "无会话上下文".to_string();
    }

    let active_value = Value::Array(session_active_messages(session));
    let active = active_value.as_array().map(Vec::as_slice).unwrap_or(&[]);

    // Most recent agent request drives the tool count, tool chars and the
    // "本轮请求" line. `compact` requests (llm.complete) are ignored here.
    let mut last_agent_request: Option<&Value> = None;
    for line in audit_lines {
        if line.get("type").and_then(Value::as_str) == Some("request")
            && line.get("purpose").and_then(Value::as_str) == Some("agent")
        {
            last_agent_request = Some(line);
        }
    }
    let tools_value = last_agent_request
        .and_then(|req| req.get("tools"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let tools_count = tools_value.as_array().map(Vec::len).unwrap_or(0);

    let messages_chars = json_chars(&active_value);
    let tools_chars = json_chars(&tools_value);
    let estimated_tokens = (messages_chars + tools_chars).div_ceil(4) as u64;
    let last_input_tokens = last_response_input_tokens(audit_lines);
    let tokens = estimated_tokens.max(last_input_tokens);
    let percent = if context_window > 0 {
        tokens as f64 * 100.0 / context_window as f64
    } else {
        0.0
    };

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "上下文：{} / {} tokens（{:.1}%）",
        tokens, context_window, percent
    ));

    let mut request_line = format!("消息 {} 条｜工具定义 {} 个", active.len(), tools_count);
    if let Some(req) = last_agent_request {
        if let Some(seq) = req.get("seq").and_then(Value::as_u64) {
            let ts = req.get("ts").and_then(Value::as_str).unwrap_or("");
            request_line.push_str(&format!("｜本轮请求 #{}（{}）", seq, ts));
        }
    }
    lines.push(request_line);

    // Per-role character counts over the active messages. The summary prefix
    // counts as a user message; characters are JSON-serialized message length so
    // the rows add up to the same measure used for the token estimate.
    let mut role_stats: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for message in active {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let entry = role_stats.entry(role.to_string()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += json_chars(message);
    }
    let mut roles: Vec<String> = vec!["user".into(), "assistant".into(), "tool".into()];
    for role in role_stats.keys() {
        if !roles.iter().any(|known| known == role) {
            roles.push(role.clone());
        }
    }
    for role in &roles {
        let (count, chars) = role_stats.get(role).copied().unwrap_or((0, 0));
        lines.push(format!("  {:<9} {} 条   {} 字符", role, count, chars));
    }

    lines.push(format_events_line(audit_lines));
    lines.push(format!("导出：/export json {}", report_path));
    lines.join("\n")
}

/// True when the kernel handed us no session at all (`null`, `{}` or an object
/// with neither `id` nor `entries`). A fresh session with an `id` and an empty
/// `entries` array is a real (empty) session and renders a zeroed summary.
fn session_is_empty(session: &Value) -> bool {
    let Some(obj) = session.as_object() else {
        return true;
    };
    if obj.is_empty() {
        return true;
    }
    !obj.contains_key("id") && !obj.contains_key("entries")
}

/// Active messages as rendered by the kernel for the current turn: after the
/// last `compaction` entry, the `[Earlier conversation summary]` user message
/// followed by all message entries with `seq >= keptFromSeq` (ascending).
/// Without a compaction, every message entry in order.
fn session_active_messages(session: &Value) -> Vec<Value> {
    let Some(entries) = session.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut last_compaction: Option<&Value> = None;
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) == Some("compaction") {
            last_compaction = Some(entry);
        }
    }

    fn message_of(entry: &Value) -> Option<&Value> {
        if entry.get("type").and_then(Value::as_str) == Some("compaction") {
            return None;
        }
        entry.get("message").filter(|m| m.is_object())
    }

    let mut active = Vec::new();
    match last_compaction {
        Some(compaction) => {
            let summary = compaction
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("");
            active.push(json!({
                "role": "user",
                "content": format!("[Earlier conversation summary]\n{}", summary),
            }));
            let kept_from = compaction
                .get("keptFromSeq")
                .or_else(|| compaction.get("kept_from_seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut kept: Vec<(u64, &Value)> = Vec::new();
            for entry in entries {
                let Some(message) = message_of(entry) else {
                    continue;
                };
                if let Some(seq) = entry.get("seq").and_then(Value::as_u64) {
                    if seq >= kept_from {
                        kept.push((seq, message));
                    }
                }
            }
            kept.sort_by_key(|(seq, _)| *seq);
            active.extend(kept.into_iter().map(|(_, message)| message.clone()));
        }
        None => {
            for entry in entries {
                if let Some(message) = message_of(entry) {
                    active.push(message.clone());
                }
            }
        }
    }
    active
}

/// `usage.inputTokens` of the last `response` line that has a usage object.
fn last_response_input_tokens(audit_lines: &[Value]) -> u64 {
    for line in audit_lines.iter().rev() {
        if line.get("type").and_then(Value::as_str) != Some("response") {
            continue;
        }
        if let Some(usage) = line.get("usage") {
            if usage.is_object() {
                if let Some(input) = usage.get("inputTokens").and_then(Value::as_u64) {
                    return input;
                }
            }
        }
    }
    0
}

/// Character count of a value's compact JSON serialization (`chars`, not bytes).
fn json_chars(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.chars().count())
        .unwrap_or(0)
}

fn format_events_line(audit_lines: &[Value]) -> String {
    const KINDS: [&str; 4] = ["compaction", "truncation", "retry", "message_end"];
    let mut events: Vec<&Value> = Vec::new();
    for line in audit_lines {
        if line.get("type").and_then(Value::as_str) != Some("event") {
            continue;
        }
        let kind = line.get("kind").and_then(Value::as_str).unwrap_or("");
        if KINDS.contains(&kind) {
            events.push(line);
        }
    }
    if events.is_empty() {
        return "事件：无".to_string();
    }
    let start = events.len().saturating_sub(10);
    let mut parts = Vec::with_capacity(events.len() - start);
    for line in &events[start..] {
        let kind = line.get("kind").and_then(Value::as_str).unwrap_or("");
        let ts = line.get("ts").and_then(Value::as_str).unwrap_or("");
        let detail = line.get("detail").unwrap_or(&Value::Null);
        parts.push(format!(
            "{} {} {}",
            hhmmss(ts),
            kind,
            event_brief(kind, detail)
        ));
    }
    format!("事件：{}", parts.join("｜"))
}

/// `HH:MM:SS` extracted from an ISO-8601 timestamp (falls back to `00:00:00`).
fn hhmmss(ts: &str) -> String {
    fn is_hms(text: &str) -> bool {
        text.len() == 8
            && text.as_bytes()[2] == b':'
            && text.as_bytes()[5] == b':'
            && text.as_bytes()[..2].iter().all(u8::is_ascii_digit)
            && text.as_bytes()[3..5].iter().all(u8::is_ascii_digit)
            && text.as_bytes()[6..].iter().all(u8::is_ascii_digit)
    }
    if let Some(text) = ts.get(11..19) {
        if is_hms(text) {
            return text.to_string();
        }
    }
    if let Some(text) = ts.get(0..8) {
        if is_hms(text) {
            return text.to_string();
        }
    }
    "00:00:00".to_string()
}

/// Short human-readable `brief` for the `/context` event line.
fn event_brief(kind: &str, detail: &Value) -> String {
    match kind {
        "compaction" => {
            let kept = detail.get("keptFromSeq").and_then(Value::as_u64);
            let removed = detail.get("removedMessages").and_then(Value::as_u64);
            match (kept, removed) {
                (Some(kept), Some(removed)) => {
                    format!("保留 seq {} 起（移除 {} 条）", kept, removed)
                }
                (Some(kept), None) => format!("保留 seq {} 起", kept),
                (None, Some(removed)) => format!("移除 {} 条", removed),
                (None, None) => "摘要已生成".to_string(),
            }
        }
        "truncation" => {
            let tool = detail
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let original = detail.get("originalChars").and_then(Value::as_u64);
            let shown = detail.get("shownChars").and_then(Value::as_u64);
            match (original, shown) {
                (Some(original), Some(shown)) => {
                    format!("{} 输出 {}→{} 字符", tool, original, shown)
                }
                _ => format!("{} 输出已截断", tool),
            }
        }
        "retry" => {
            let attempt = detail.get("attempt").and_then(Value::as_u64);
            let error_kind = detail
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("error");
            let status = detail.get("status").and_then(Value::as_u64);
            let delay = detail.get("delayMs").and_then(Value::as_u64);
            let mut parts = Vec::new();
            match attempt {
                Some(attempt) => parts.push(format!("第 {} 次", attempt)),
                None => parts.push("重试".to_string()),
            }
            match status {
                Some(status) => parts.push(format!("{} status={}", error_kind, status)),
                None => parts.push(error_kind.to_string()),
            }
            if let Some(delay) = delay {
                parts.push(format!("延迟 {}ms", delay));
            }
            parts.join(" ")
        }
        "message_end" => "assistant 消息已修改".to_string(),
        _ => truncate_chars(&detail.to_string(), 80),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Self-cleaning temporary directory (the crate is std-only, so no
    /// `tempfile` dev-dependency).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "mini-harness-report-test-{}-{}-{}-{}",
                label,
                std::process::id(),
                counter,
                nanos
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_request(session_id: &str) -> RequestRecord {
        RequestRecord {
            session_id: session_id.to_string(),
            purpose: "agent".to_string(),
            provider: "openai".to_string(),
            model: "deepseek-chat".to_string(),
            endpoint: "https://api.deepseek.com/chat/completions".to_string(),
            stream: true,
            max_tokens: Some(2048),
            messages: vec![json!({"role": "user", "content": "hi"})],
            message_seqs: vec![Some(1)],
            tools: vec![json!({
                "type": "function",
                "function": {"name": "read", "description": "read a file", "parameters": {}}
            })],
        }
    }

    // -- time ---------------------------------------------------------------

    #[test]
    fn iso8601_known_points() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(59), "1970-01-01T00:00:59Z");
        assert_eq!(iso8601(86_400), "1970-01-02T00:00:00Z");
        assert_eq!(iso8601(946_684_800), "2000-01-01T00:00:00Z");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(iso8601(1_704_067_199), "2023-12-31T23:59:59Z");
        assert_eq!(iso8601(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(iso8601(2_147_483_647), "2038-01-19T03:14:07Z");
        assert_eq!(iso8601(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn now_helpers_are_utc_iso8601() {
        let secs = now_secs();
        assert!(secs > 1_700_000_000, "clock should be after 2023");
        let iso = now_iso();
        assert_eq!(iso.len(), 20, "YYYY-MM-DDTHH:MM:SSZ is 20 chars: {iso}");
        assert!(iso.ends_with('Z'));
        let bytes = iso.as_bytes();
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b'T');
        assert_eq!(bytes[13], b':');
        assert_eq!(bytes[16], b':');
        assert_eq!(&iso[..2], "20");
        // now_iso() is sampled at the same second as now_secs() or one later.
        let reparsed = iso8601(now_secs());
        assert!(iso == reparsed || iso8601(secs) == iso);
    }

    // -- AuditLog -----------------------------------------------------------

    #[test]
    fn audit_log_append_and_read() {
        let tmp = TempDir::new("append");
        let log = AuditLog::create(tmp.path(), "s-1").expect("create audit log");

        let seq1 = log.append_request(&sample_request("s-1")).expect("req1");
        assert_eq!(seq1, 1);
        log.append_response(1, Some((120, 45)), 850, "stop", None)
            .expect("resp1");

        let mut compact = sample_request("s-1");
        compact.purpose = "compact".to_string();
        compact.stream = false;
        compact.max_tokens = None;
        compact.tools = vec![];
        compact.message_seqs = vec![None];
        let seq2 = log.append_request(&compact).expect("req2");
        assert_eq!(seq2, 2);
        let err = AuditError::new("http", Some(429), "rate limited");
        log.append_response(2, None, 300, "error", Some(err))
            .expect("resp2");

        // Error without status: the `status` key must be omitted entirely.
        log.append_response(
            2,
            None,
            15,
            "error",
            Some(AuditError::new("network", None, "connection reset")),
        )
        .expect("resp3");

        log.append_event(
            "compaction",
            &json!({"keptFromSeq": 3, "summaryChars": 42, "removedMessages": 2}),
        )
        .expect("event");

        let lines = log.read_lines().expect("read");
        assert_eq!(lines.len(), 6);

        let req1 = &lines[0];
        assert_eq!(req1["type"], "request");
        assert_eq!(req1["seq"], 1);
        assert_eq!(req1["sessionId"], "s-1");
        assert_eq!(req1["purpose"], "agent");
        assert_eq!(req1["provider"], "openai");
        assert_eq!(req1["model"], "deepseek-chat");
        assert_eq!(req1["endpoint"], "https://api.deepseek.com/chat/completions");
        assert_eq!(req1["params"]["stream"], true);
        assert_eq!(req1["params"]["maxTokens"], 2048);
        assert_eq!(req1["messages"][0]["content"], "hi");
        assert_eq!(req1["messageSeqs"], json!([1]));
        assert_eq!(req1["tools"][0]["function"]["name"], "read");
        let ts = req1["ts"].as_str().expect("request ts");
        assert!(ts.ends_with('Z') && ts.len() == 20, "unexpected ts: {ts}");

        let resp1 = &lines[1];
        assert_eq!(resp1["type"], "response");
        assert_eq!(resp1["requestSeq"], 1);
        assert_eq!(resp1["usage"]["inputTokens"], 120);
        assert_eq!(resp1["usage"]["outputTokens"], 45);
        assert_eq!(resp1["durationMs"], 850);
        assert_eq!(resp1["stopReason"], "stop");
        assert_eq!(resp1["error"], Value::Null);
        assert!(resp1["ts"].as_str().unwrap().ends_with('Z'));

        let req2 = &lines[2];
        assert_eq!(req2["seq"], 2);
        assert_eq!(req2["purpose"], "compact");
        assert_eq!(req2["params"]["stream"], false);
        assert!(req2["params"]["maxTokens"].is_null());
        assert!(req2["params"].get("maxTokens").is_some());
        assert_eq!(req2["messageSeqs"], json!([null]));
        assert_eq!(req2["tools"], json!([]));

        let resp2 = &lines[3];
        assert_eq!(resp2["requestSeq"], 2);
        assert!(resp2["usage"].is_null());
        assert_eq!(resp2["stopReason"], "error");
        assert_eq!(resp2["error"]["kind"], "http");
        assert_eq!(resp2["error"]["status"], 429);
        assert_eq!(resp2["error"]["message"], "rate limited");

        let resp3 = &lines[4];
        assert_eq!(resp3["error"]["kind"], "network");
        assert_eq!(resp3["error"]["message"], "connection reset");
        assert!(
            resp3["error"].get("status").is_none(),
            "status must be omitted when None"
        );

        let event = &lines[5];
        assert_eq!(event["type"], "event");
        assert_eq!(event["kind"], "compaction");
        assert_eq!(event["detail"]["keptFromSeq"], 3);
        assert!(event["ts"].as_str().unwrap().ends_with('Z'));

        // File lives where the kernel expects it, one JSON object per line.
        let path = tmp.path().join("audit").join("s-1.jsonl");
        assert_eq!(log.path(), path.as_path());
        let raw = fs::read_to_string(&path).expect("raw audit file");
        assert_eq!(raw.lines().count(), 6);
    }

    #[test]
    fn audit_create_creates_dir_and_empty_file() {
        let tmp = TempDir::new("create");
        let log = AuditLog::create(tmp.path(), "s-empty").expect("create");
        assert!(tmp.path().join("audit").is_dir());
        assert!(tmp.path().join("audit").join("s-empty.jsonl").is_file());
        assert!(log.read_lines().expect("read").is_empty());
    }

    #[test]
    fn validate_session_id_rules() {
        for id in ["s-1", "abc_1", "A-B_9", &"a".repeat(128)] {
            assert!(
                validate_session_id(id).is_ok(),
                "expected valid session id {id:?}"
            );
        }
        for id in [
            "",
            "../evil",
            "a/b",
            "x y",
            "..",
            "a.b",
            "a\\b",
            "s/../t",
            &"a".repeat(129),
        ] {
            let err = validate_session_id(id).expect_err("must reject invalid session id");
            assert!(
                err.contains("invalid session id"),
                "error for {id:?} must mention invalid session id: {err}"
            );
        }
    }

    #[test]
    fn audit_create_rejects_invalid_session_ids_without_creating_paths() {
        let tmp = TempDir::new("bad-id");
        for id in ["../evil", "a/b", "", "x y", "..", "s/../t"] {
            let err = match AuditLog::create(tmp.path(), id) {
                Ok(_) => panic!("AuditLog::create must reject {id:?}"),
                Err(err) => err,
            };
            assert!(
                err.contains("invalid session id"),
                "unexpected error for {id:?}: {err}"
            );
            assert!(
                !tmp.path().join("audit").exists(),
                "rejected id {id:?} must not create the audit directory"
            );
            assert!(
                !tmp.path().join("evil.jsonl").exists(),
                "rejected id {id:?} must not create any audit file"
            );
        }
    }

    #[test]
    fn read_audit_lines_rejects_invalid_session_ids() {
        let tmp = TempDir::new("bad-read");
        for id in ["../evil", "a/b", "", "x y"] {
            let err = read_audit_lines(tmp.path(), id)
                .expect_err("read_audit_lines must reject invalid session id");
            assert!(
                err.contains("invalid session id"),
                "unexpected error for {id:?}: {err}"
            );
        }
    }

    #[test]
    fn audit_resumes_request_seq_and_ignores_blank_lines() {
        let tmp = TempDir::new("resume");
        {
            let log = AuditLog::create(tmp.path(), "s-resume").expect("create");
            assert_eq!(log.append_request(&sample_request("s-resume")).unwrap(), 1);
            assert_eq!(log.append_request(&sample_request("s-resume")).unwrap(), 2);
            log.append_event("retry", &json!({"attempt": 1, "kind": "http", "status": 500, "delayMs": 1000}))
                .unwrap();
        }

        // Simulate blank lines / a partial trailing line in the file.
        let path = tmp.path().join("audit").join("s-resume.jsonl");
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("\n\n");
        fs::write(&path, raw).unwrap();

        let reopened = AuditLog::create(tmp.path(), "s-resume").expect("reopen");
        assert_eq!(
            reopened.append_request(&sample_request("s-resume")).unwrap(),
            3,
            "sequence must continue after the largest existing request seq"
        );
        let lines = reopened.read_lines().unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3]["seq"], 3);

        // Standalone reader gives the same view and tolerates missing sessions.
        let via_reader = read_audit_lines(tmp.path(), "s-resume").unwrap();
        assert_eq!(via_reader, lines);
        assert_eq!(via_reader[2]["kind"], "retry");
        assert!(read_audit_lines(tmp.path(), "no-such-session")
            .unwrap()
            .is_empty());
        assert!(read_audit_lines(&tmp.path().join("missing-data-dir"), "x")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn audit_clone_shares_seq_counter_across_threads() {
        let tmp = TempDir::new("threads");
        let log = AuditLog::create(tmp.path(), "s-thread").expect("create");
        let mut handles = Vec::new();
        for i in 0..8u64 {
            let clone = log.clone();
            handles.push(std::thread::spawn(move || {
                let mut req = sample_request("s-thread");
                req.messages = vec![json!({"role": "user", "content": format!("msg {i}")})];
                clone.append_request(&req).expect("thread append")
            }));
        }
        let mut seqs: Vec<u64> = handles
            .into_iter()
            .map(|h| h.join().expect("join thread"))
            .collect();
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=8).collect::<Vec<u64>>());

        let lines = log.read_lines().unwrap();
        assert_eq!(lines.len(), 8);
        let contents: std::collections::BTreeSet<String> = lines
            .iter()
            .map(|l| l["messages"][0]["content"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(contents.len(), 8, "all appended payloads survived");
    }

    // -- build_report -------------------------------------------------------

    fn sample_session() -> Value {
        json!({
            "schema": 2,
            "id": "s-1",
            "provider": "openai",
            "model": "deepseek-chat",
            "created_at": 1_700_000_000u64,
            "updated_at": 1_700_000_100u64,
            "entries": [
                {"type": "message", "seq": 1, "message": {"role": "user", "content": "read a file"}},
                {"type": "message", "seq": 2, "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}},
                        {"id": "c2", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"b\"}"}},
                        {"id": "c3", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}}
                    ]
                }},
                {"type": "message", "seq": 3, "message": {"role": "tool", "tool_call_id": "c1", "content": "file a"}},
                {"type": "compaction", "seq": 4, "summary": "summary text", "keptFromSeq": 3},
                {"type": "message", "seq": 5, "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "c4", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                    ]
                }}
            ]
        })
    }

    fn sample_audit() -> Vec<Value> {
        vec![
            json!({
                "type": "request", "seq": 1, "ts": "2023-11-14T22:13:20Z", "sessionId": "s-1",
                "purpose": "agent", "provider": "openai", "model": "deepseek-chat",
                "endpoint": "https://api.deepseek.com/chat/completions",
                "params": {"stream": true, "maxTokens": 2048},
                "messages": [{"role": "user", "content": "read a file"}],
                "messageSeqs": [1],
                "tools": [{"type": "function", "function": {"name": "read", "description": "r", "parameters": {}}}]
            }),
            json!({
                "type": "response", "requestSeq": 1, "ts": "2023-11-14T22:13:21Z",
                "usage": {"inputTokens": 100, "outputTokens": 20},
                "durationMs": 900, "stopReason": "tool_calls", "error": null
            }),
            json!({
                "type": "event", "ts": "2023-11-14T22:13:22Z", "kind": "truncation",
                "detail": {"toolCallId": "c3", "toolName": "bash", "originalChars": 100, "shownChars": 50}
            }),
            json!({
                "type": "request", "seq": 2, "ts": "2023-11-14T22:13:23Z", "sessionId": "s-1",
                "purpose": "compact", "provider": "openai", "model": "deepseek-chat",
                "endpoint": "https://api.deepseek.com/chat/completions",
                "params": {"stream": false, "maxTokens": 1024},
                "messages": [], "messageSeqs": [], "tools": []
            }),
            json!({
                "type": "response", "requestSeq": 2, "ts": "2023-11-14T22:13:24Z",
                "usage": {"inputTokens": 50, "outputTokens": 10},
                "durationMs": 400, "stopReason": "stop", "error": null
            }),
            json!({
                "type": "event", "ts": "2023-11-14T22:13:25Z", "kind": "compaction",
                "detail": {"keptFromSeq": 3, "summaryChars": 12, "removedMessages": 2}
            }),
            json!({
                "type": "request", "seq": 3, "ts": "2023-11-14T22:13:26Z", "sessionId": "s-1",
                "purpose": "agent", "provider": "openai", "model": "deepseek-chat",
                "endpoint": "https://api.deepseek.com/chat/completions",
                "params": {"stream": true, "maxTokens": 2048},
                "messages": [], "messageSeqs": [], "tools": []
            }),
        ]
    }

    #[test]
    fn build_report_structure() {
        let session = sample_session();
        let audit = sample_audit();
        let report = build_report(&session, &audit, 128_000, "2023-11-14T22:14:00Z");

        assert_eq!(report["schema"], "mini-harness.context-report.v1");
        assert_eq!(report["generatedAt"], "2023-11-14T22:14:00Z");
        assert_eq!(
            report["session"],
            json!({
                "id": "s-1",
                "provider": "openai",
                "model": "deepseek-chat",
                "createdAt": 1_700_000_000u64,
                "updatedAt": 1_700_000_100u64,
                "contextWindow": 128_000u64
            })
        );

        // stats: requests = request lines (agent + compact + agent); token sums
        // over every response usage; toolCalls over assistant tool_calls.
        assert_eq!(report["stats"]["requests"], 3);
        assert_eq!(report["stats"]["inputTokens"], 150);
        assert_eq!(report["stats"]["outputTokens"], 30);
        assert_eq!(report["stats"]["toolCalls"], json!({"bash": 2, "read": 2}));

        let requests = report["requests"].as_array().expect("requests array");
        assert_eq!(requests.len(), 3);
        // seq 1: merged with response 1; report entry omits raw `type`/`sessionId`.
        let req1 = &requests[0];
        assert_eq!(req1["seq"], 1);
        assert_eq!(req1["ts"], "2023-11-14T22:13:20Z");
        assert_eq!(req1["purpose"], "agent");
        assert_eq!(req1["provider"], "openai");
        assert_eq!(req1["model"], "deepseek-chat");
        assert_eq!(req1["endpoint"], "https://api.deepseek.com/chat/completions");
        assert_eq!(req1["params"]["stream"], true);
        assert_eq!(req1["params"]["maxTokens"], 2048);
        assert_eq!(req1["messages"][0]["content"], "read a file");
        assert_eq!(req1["messageSeqs"], json!([1]));
        assert_eq!(req1["tools"][0]["function"]["name"], "read");
        assert!(req1.get("type").is_none());
        assert!(req1.get("sessionId").is_none());
        assert_eq!(req1["response"]["type"], "response");
        assert_eq!(req1["response"]["requestSeq"], 1);
        assert_eq!(req1["response"]["usage"]["inputTokens"], 100);
        assert_eq!(req1["response"]["durationMs"], 900);

        // seq 2: compact request, still included, matched with response 2.
        let req2 = &requests[1];
        assert_eq!(req2["seq"], 2);
        assert_eq!(req2["purpose"], "compact");
        assert_eq!(req2["response"]["requestSeq"], 2);
        assert_eq!(req2["response"]["usage"]["inputTokens"], 50);

        // seq 3: no response yet -> key present and null.
        let req3 = &requests[2];
        assert_eq!(req3["seq"], 3);
        assert!(req3.get("response").is_some());
        assert!(req3["response"].is_null());

        // events: raw event lines in order.
        let events = report["events"].as_array().expect("events array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "event");
        assert_eq!(events[0]["kind"], "truncation");
        assert_eq!(events[0]["detail"]["toolName"], "bash");
        assert_eq!(events[1]["kind"], "compaction");
        assert_eq!(events[1]["detail"]["keptFromSeq"], 3);

        // entries: raw session entries; nothing dropped before compaction.
        assert_eq!(report["entries"], session["entries"]);
        assert_eq!(report["entries"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn build_report_last_response_wins_and_ignores_unmatched_usage() {
        let session = json!({"schema": 2, "id": "s-2", "provider": "p", "model": "m", "created_at": 1, "updated_at": 2, "entries": []});
        let audit = vec![
            json!({"type": "request", "seq": 1, "ts": "2023-11-14T22:13:20Z", "sessionId": "s-2", "purpose": "agent", "provider": "p", "model": "m", "endpoint": "e", "params": {"stream": true, "maxTokens": null}, "messages": [], "messageSeqs": [], "tools": []}),
            json!({"type": "response", "requestSeq": 1, "ts": "2023-11-14T22:13:21Z", "usage": {"inputTokens": 10, "outputTokens": 1}, "durationMs": 5, "stopReason": "error", "error": {"kind": "http", "status": 500, "message": "boom"}}),
            json!({"type": "response", "requestSeq": 1, "ts": "2023-11-14T22:13:22Z", "usage": {"inputTokens": 30, "outputTokens": 3}, "durationMs": 7, "stopReason": "stop", "error": null}),
            json!({"type": "response", "requestSeq": 99, "ts": "2023-11-14T22:13:23Z", "usage": {"inputTokens": 5, "outputTokens": 5}, "durationMs": 1, "stopReason": "stop", "error": null}),
        ];
        let report = build_report(&session, &audit, 1000, "2023-11-14T22:14:00Z");
        // Last matching response wins for the merged request entry.
        let req = &report["requests"][0];
        assert_eq!(req["response"]["ts"], "2023-11-14T22:13:22Z");
        assert_eq!(req["response"]["usage"]["inputTokens"], 30);
        // Every response's usage is summed, including the unmatched one.
        assert_eq!(report["stats"]["inputTokens"], 45);
        assert_eq!(report["stats"]["outputTokens"], 9);
        assert_eq!(report["stats"]["requests"], 1);
        assert_eq!(report["stats"]["toolCalls"], json!({}));
    }

    #[test]
    fn build_report_handles_empty_inputs() {
        let report = build_report(&Value::Null, &[], 128_000, "2023-11-14T22:14:00Z");
        assert_eq!(report["schema"], "mini-harness.context-report.v1");
        assert_eq!(report["stats"]["requests"], 0);
        assert_eq!(report["stats"]["inputTokens"], 0);
        assert_eq!(report["stats"]["outputTokens"], 0);
        assert_eq!(report["stats"]["toolCalls"], json!({}));
        assert_eq!(report["requests"], json!([]));
        assert_eq!(report["events"], json!([]));
        assert_eq!(report["entries"], json!([]));
        assert_eq!(report["session"]["contextWindow"], 128_000);
        assert_eq!(report["session"]["createdAt"], 0);
        assert_eq!(report["session"]["updatedAt"], 0);
    }

    // -- format_context -----------------------------------------------------

    #[test]
    fn format_context_basic_with_compaction_and_events() {
        let session = sample_session();
        let audit = sample_audit();
        let report_path = "data/audit/s-1.report.json";
        let text = format_context(&session, &audit, 128_000, report_path);
        let lines: Vec<&str> = text.lines().collect();

        // Active messages: summary user message + seq 3 (tool) + seq 5 (assistant)
        // => 3 active; user 1, assistant 1, tool 1. Seq 1/2 were compacted away.
        // Tools: from the latest agent request (seq 3), which has 0 tools here.
        assert!(text.ends_with("导出：/export json data/audit/s-1.report.json"));
        assert!(!text.ends_with('\n'), "no trailing newline; caller uses println!()");

        assert_eq!(
            lines[1],
            "消息 3 条｜工具定义 0 个｜本轮请求 #3（2023-11-14T22:13:26Z）"
        );
        // Role rows: user = summary message only; assistant = seq 5; tool = seq 3.
        let summary_msg = json!({
            "role": "user",
            "content": "[Earlier conversation summary]\nsummary text",
        });
        let tool_msg = json!({"role": "tool", "tool_call_id": "c1", "content": "file a"});
        let assistant_msg = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                {"id": "c4", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]
        });
        assert_eq!(
            lines[2],
            format!("  user      1 条   {} 字符", json_chars(&summary_msg))
        );
        assert_eq!(
            lines[3],
            format!("  assistant 1 条   {} 字符", json_chars(&assistant_msg))
        );
        assert_eq!(
            lines[4],
            format!("  tool      1 条   {} 字符", json_chars(&tool_msg))
        );

        // Tokens: max(ceil((chars(json(active)) + chars(json(tools)))/4), last usage input=50).
        let active = vec![summary_msg, tool_msg, assistant_msg];
        let expected_estimate =
            (json_chars(&Value::Array(active)) + json_chars(&json!([]))).div_ceil(4) as u64;
        let expected_tokens = expected_estimate.max(50);
        let expected_percent = expected_tokens as f64 * 100.0 / 128_000.0;
        // Percent is one decimal: 64 / 128000 = 0.05% -> 0.1%
        assert_eq!(
            lines[0],
            format!(
                "上下文：{} / 128000 tokens（{:.1}%）",
                expected_tokens, expected_percent
            )
        );

        // events line: only the 4 relevant kinds, HH:MM:SS + kind + brief, in order.
        assert_eq!(
            lines[5],
            "事件：22:13:22 truncation bash 输出 100→50 字符｜22:13:25 compaction 保留 seq 3 起（移除 2 条）"
        );
        assert_eq!(lines[6], "导出：/export json data/audit/s-1.report.json");
        assert_eq!(lines.len(), 7);
    }

    #[test]
    fn format_context_tokens_use_tools_and_last_usage() {
        let session = json!({
            "schema": 2, "id": "s-2", "provider": "openai", "model": "m",
            "created_at": 1, "updated_at": 2,
            "entries": [
                {"type": "message", "seq": 1, "message": {"role": "user", "content": "hi"}}
            ]
        });
        let tools = json!([
            {"type": "function", "function": {"name": "read", "description": "read a file with line numbers", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}
        ]);
        let audit = vec![
            json!({"type": "request", "seq": 1, "ts": "2023-11-14T22:13:20Z", "sessionId": "s-2", "purpose": "agent", "provider": "openai", "model": "m", "endpoint": "e", "params": {"stream": true, "maxTokens": 100}, "messages": [], "messageSeqs": [], "tools": tools}),
            json!({"type": "response", "requestSeq": 1, "ts": "2023-11-14T22:13:21Z", "usage": {"inputTokens": 2000, "outputTokens": 10}, "durationMs": 10, "stopReason": "stop", "error": null}),
            // A later compact request must NOT replace "latest agent request".
            json!({"type": "request", "seq": 2, "ts": "2023-11-14T22:13:22Z", "sessionId": "s-2", "purpose": "compact", "provider": "openai", "model": "m", "endpoint": "e", "params": {"stream": false, "maxTokens": 100}, "messages": [], "messageSeqs": [], "tools": []}),
            json!({"type": "response", "requestSeq": 2, "ts": "2023-11-14T22:13:23Z", "usage": {"inputTokens": 40, "outputTokens": 5}, "durationMs": 5, "stopReason": "stop", "error": null}),
        ];
        let text = format_context(&session, &audit, 128_000, "r.json");
        let lines: Vec<&str> = text.lines().collect();
        // The compact request is later, but tool count / 本轮请求 still come
        // from the latest *agent* request.
        assert_eq!(
            lines[1],
            "消息 1 条｜工具定义 1 个｜本轮请求 #1（2023-11-14T22:13:20Z）"
        );
        // tokens = max(estimate(messages + agent tools), last response usage).
        // The last response here is the compact one (inputTokens 40), so the
        // estimate wins; the agent's 2000 is not the last response.
        let messages = json!([{"role": "user", "content": "hi"}]);
        let estimate = (json_chars(&messages) + json_chars(&tools)).div_ceil(4) as u64;
        let tokens = estimate.max(40);
        let percent = tokens as f64 * 100.0 / 128_000.0;
        assert_eq!(
            lines[0],
            format!("上下文：{} / 128000 tokens（{:.1}%）", tokens, percent)
        );

        // Latest agent response carries the usage -> max(estimate, 2000) = 2000.
        let agent_only: Vec<Value> = audit[..2].to_vec();
        let text_agent = format_context(&session, &agent_only, 128_000, "r.json");
        assert_eq!(
            text_agent.lines().next().unwrap(),
            "上下文：2000 / 128000 tokens（1.6%）"
        );

        // Without any usage, the estimate counts messages + agent tools.
        let audit_no_usage = vec![audit[0].clone()];
        let text2 = format_context(&session, &audit_no_usage, 128_000, "r.json");
        assert_eq!(
            text2.lines().next().unwrap(),
            format!(
                "上下文：{} / 128000 tokens（{:.1}%）",
                estimate,
                estimate as f64 * 100.0 / 128_000.0
            )
        );
    }

    #[test]
    fn format_context_without_compaction_counts_all_messages() {
        let session = json!({
            "schema": 2, "id": "s-3", "provider": "p", "model": "m",
            "created_at": 1, "updated_at": 2,
            "entries": [
                {"type": "message", "seq": 1, "message": {"role": "user", "content": "one"}},
                {"type": "message", "seq": 2, "message": {"role": "assistant", "content": "two"}},
                {"type": "message", "seq": 3, "message": {"role": "tool", "tool_call_id": "x", "content": "three"}}
            ]
        });
        let text = format_context(&session, &[], 1000, "r.json");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 7);
        assert_eq!(lines[1], "消息 3 条｜工具定义 0 个");
        assert!(lines[2].starts_with("  user      1 条   "));
        assert!(lines[3].starts_with("  assistant 1 条   "));
        assert!(lines[4].starts_with("  tool      1 条   "));
        assert_eq!(lines[5], "事件：无");
        assert_eq!(lines[6], "导出：/export json r.json");
        // No compaction: all three messages count; estimate = ceil(chars/4),
        // 32 tokens over a 1000 window -> 3.2%.
        let messages = json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "two"},
            {"role": "tool", "tool_call_id": "x", "content": "three"}
        ]);
        let estimate = (json_chars(&messages) + 2).div_ceil(4) as u64;
        assert_eq!(
            lines[0],
            format!(
                "上下文：{} / 1000 tokens（{:.1}%）",
                estimate,
                estimate as f64 * 100.0 / 1000.0
            )
        );
    }

    #[test]
    fn format_context_without_session_data() {
        assert_eq!(format_context(&Value::Null, &[], 128_000, "r.json"), "无会话上下文");
        assert_eq!(format_context(&json!({}), &[], 128_000, "r.json"), "无会话上下文");
        assert_eq!(
            format_context(&json!({"schema": 2}), &[], 128_000, "r.json"),
            "无会话上下文"
        );
    }

    #[test]
    fn format_context_events_limit_and_kinds() {
        let session = json!({
            "schema": 2, "id": "s-4", "provider": "p", "model": "m",
            "created_at": 1, "updated_at": 2, "entries": []
        });
        let mut audit: Vec<Value> = Vec::new();
        // 12 relevant events interleaved with irrelevant ones.
        for i in 0..12u32 {
            let ts = format!("2023-11-14T22:13:{:02}Z", i);
            let kind = match i % 4 {
                0 => "compaction",
                1 => "truncation",
                2 => "retry",
                _ => "message_end",
            };
            audit.push(json!({"type": "event", "ts": ts, "kind": kind, "detail": {}}));
            audit.push(json!({"type": "event", "ts": ts, "kind": "hook_error", "detail": {"message": "nope"}}));
            audit.push(json!({"type": "event", "ts": ts, "kind": "plugin_error", "detail": {"message": "nope"}}));
        }
        let text = format_context(&session, &audit, 128_000, "r.json");
        let event_line = text
            .lines()
            .find(|l| l.starts_with("事件："))
            .expect("events line");
        let parts: Vec<&str> = event_line
            .trim_start_matches("事件：")
            .split('｜')
            .collect();
        assert_eq!(parts.len(), 10, "at most 10 events: {event_line}");
        // Last 10 of the 12 events => indices 2..=11, first one is index 2 ("22:13:02").
        assert!(parts[0].starts_with("22:13:02 retry "), "first part: {}", parts[0]);
        assert!(parts[9].starts_with("22:13:11 message_end "), "last part: {}", parts[9]);
        assert!(!event_line.contains("hook_error"));
        assert!(!event_line.contains("plugin_error"));
        // No trailing junk; each part is "HH:MM:SS kind brief".
        for part in &parts {
            let mut fields = part.splitn(3, ' ');
            let time = fields.next().unwrap();
            assert_eq!(time.len(), 8, "HH:MM:SS expected: {part}");
            assert!(time.as_bytes()[2] == b':' && time.as_bytes()[5] == b':');
            assert!(!fields.next().unwrap().is_empty());
            assert!(!fields.next().unwrap().is_empty(), "missing brief: {part}");
        }
    }

    #[test]
    fn format_context_event_briefs_cover_all_kinds() {
        let session = json!({
            "schema": 2, "id": "s-5", "provider": "p", "model": "m",
            "created_at": 1, "updated_at": 2, "entries": []
        });
        let audit = vec![
            json!({"type": "event", "ts": "2023-11-14T22:13:01Z", "kind": "compaction", "detail": {"keptFromSeq": 4, "summaryChars": 30, "removedMessages": 3}}),
            json!({"type": "event", "ts": "2023-11-14T22:13:02Z", "kind": "truncation", "detail": {"toolCallId": "c", "toolName": "bash", "originalChars": 100000, "shownChars": 30000}}),
            json!({"type": "event", "ts": "2023-11-14T22:13:03Z", "kind": "retry", "detail": {"attempt": 2, "kind": "http", "status": 429, "delayMs": 2000}}),
            json!({"type": "event", "ts": "2023-11-14T22:13:04Z", "kind": "message_end", "detail": {"original": {"role": "assistant", "content": "a"}, "final": {"role": "assistant", "content": "b"}}}),
        ];
        let text = format_context(&session, &audit, 1000, "r.json");
        let event_line = text.lines().find(|l| l.starts_with("事件：")).unwrap();
        assert_eq!(
            event_line,
            "事件：22:13:01 compaction 保留 seq 4 起（移除 3 条）｜22:13:02 truncation bash 输出 100000→30000 字符｜22:13:03 retry 第 2 次 http status=429 延迟 2000ms｜22:13:04 message_end assistant 消息已修改"
        );
    }

    #[test]
    fn format_context_retry_without_status_or_attempt() {
        assert_eq!(
            event_brief("retry", &json!({"kind": "network", "delayMs": 500})),
            "重试 network 延迟 500ms"
        );
        assert_eq!(
            event_brief("compaction", &json!({"keptFromSeq": 7})),
            "保留 seq 7 起"
        );
        assert_eq!(
            event_brief("truncation", &json!({"toolName": "read"})),
            "read 输出已截断"
        );
        // Known kind with an unexpected detail shape degrades gracefully.
        assert_eq!(event_brief("compaction", &json!("weird")), "摘要已生成");
        // Unknown kind falls back to compact JSON.
        assert_eq!(event_brief("custom", &json!({"a": 1})), "{\"a\":1}");
    }

    #[test]
    fn format_context_compaction_keeps_summary_and_seq_order() {
        let session = json!({
            "schema": 2, "id": "s-6", "provider": "p", "model": "m",
            "created_at": 1, "updated_at": 2,
            "entries": [
                {"type": "message", "seq": 1, "message": {"role": "user", "content": "old user"}},
                {"type": "message", "seq": 2, "message": {"role": "assistant", "content": "old reply"}},
                {"type": "compaction", "seq": 3, "summary": "first summary", "keptFromSeq": 2},
                {"type": "message", "seq": 4, "message": {"role": "user", "content": "mid"}},
                {"type": "compaction", "seq": 5, "summary": "second summary", "keptFromSeq": 6},
                {"type": "message", "seq": 6, "message": {"role": "user", "content": "kept user"}},
                {"type": "message", "seq": 7, "message": {"role": "assistant", "content": "kept reply"}}
            ]
        });
        let text = format_context(&session, &[], 128_000, "r.json");
        let lines: Vec<&str> = text.lines().collect();
        // Only the last compaction applies: summary + seq 6 + seq 7 = 3 messages.
        assert_eq!(lines[1], "消息 3 条｜工具定义 0 个");
        let summary = json!({"role": "user", "content": "[Earlier conversation summary]\nsecond summary"});
        let kept_user = json!({"role": "user", "content": "kept user"});
        let kept_assistant = json!({"role": "assistant", "content": "kept reply"});
        assert_eq!(
            lines[2],
            format!(
                "  user      2 条   {} 字符",
                json_chars(&summary) + json_chars(&kept_user)
            )
        );
        assert_eq!(
            lines[3],
            format!("  assistant 1 条   {} 字符", json_chars(&kept_assistant))
        );
        assert_eq!(lines[4], "  tool      0 条   0 字符");
        // Token estimate uses only the active messages.
        let active = Value::Array(vec![summary, kept_user, kept_assistant]);
        let expected = (json_chars(&active) + 2).div_ceil(4) as u64;
        assert!(
            lines[0].starts_with(&format!("上下文：{} / 128000 tokens", expected)),
            "line: {}",
            lines[0]
        );
    }

    #[test]
    fn hhmmss_parsing() {
        assert_eq!(hhmmss("2023-11-14T22:13:20Z"), "22:13:20");
        assert_eq!(hhmmss("22:13:20"), "22:13:20");
        assert_eq!(hhmmss(""), "00:00:00");
        assert_eq!(hhmmss("garbage"), "00:00:00");
        assert_eq!(hhmmss("2023-11-14T2"), "00:00:00");
    }

    #[test]
    fn percent_rounds_to_one_decimal() {
        let session = json!({
            "schema": 2, "id": "s-7", "provider": "p", "model": "m",
            "created_at": 1, "updated_at": 2, "entries": []
        });
        let audit = vec![
            json!({"type": "response", "requestSeq": 1, "ts": "2023-11-14T22:13:21Z", "usage": {"inputTokens": 104500, "outputTokens": 1}, "durationMs": 1, "stopReason": "stop", "error": null}),
        ];
        let text = format_context(&session, &audit, 128_000, "r.json");
        let first = text.lines().next().unwrap();
        // 104500 / 128000 = 81.640625% -> 81.6%
        assert_eq!(first, "上下文：104500 / 128000 tokens（81.6%）");
    }
}
