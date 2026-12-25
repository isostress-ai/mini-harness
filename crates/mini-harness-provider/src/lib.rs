//! Model providers: wire types shared by all transports.
//!
//! The crate never adds a system prompt. The CLI and agent only ever emit
//! `user`, `assistant` and `tool` messages, and both transports refuse a
//! `system` role instead of forwarding it.

pub mod anthropic;
pub mod openai;

pub use anthropic::AnthropicProvider;
pub use openai::OpenAiProvider;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::sync::atomic::AtomicBool;

/// Token accounting reported by a provider.
///
/// Serializes as `{"inputTokens": N, "outputTokens": N}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Classification of a provider failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Network,
    Http,
    Stream,
    Invalid,
    Cancelled,
}

/// A classified provider failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    pub kind: ErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    pub message: String,
}

impl ProviderError {
    /// The server answered with a non-2xx status.
    pub fn http(status: u16, message: impl Into<String>, retry_after_ms: Option<u64>) -> Self {
        Self {
            kind: ErrorKind::Http,
            status: Some(status),
            retry_after_ms,
            message: message.into(),
        }
    }

    /// The request could not be sent or completed at the transport level.
    pub fn network(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Network,
            status: None,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// The response stream broke off, lacked its terminator, or was malformed.
    pub fn stream(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Stream,
            status: None,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// The request or response violated the provider contract.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Invalid,
            status: None,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// The operation was cancelled through the request's `cancel` flag.
    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Cancelled,
            status: None,
            retry_after_ms: None,
            message: "cancelled".into(),
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Cancellation is a sentinel: the kernel and plugins compare the
        // exact text `cancelled`.
        if self.kind == ErrorKind::Cancelled {
            f.write_str("cancelled")
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for ProviderError {}

/// Result of one completed chat request.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    /// The assistant message assembled from text and tool calls.
    pub message: Message,
    /// Token usage reported by the provider (zero when absent).
    pub usage: Usage,
    /// Normalized stop reason: `"stop"`, `"tool_calls"`, `"length"`, or the
    /// provider's raw value.
    pub stop_reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self {
            role: "assistant".into(),
            content,
            tool_calls: tool_calls.filter(|calls| !calls.is_empty()),
            tool_call_id: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_type() -> String {
    "function".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

impl FunctionCall {
    /// The wire format normally carries JSON text, but some compatible
    /// servers send an object directly. Accept both.
    pub fn arguments_json(&self) -> Result<Value, String> {
        match &self.arguments {
            Value::Null => Ok(json!({})),
            Value::String(text) if text.trim().is_empty() => Ok(json!({})),
            Value::String(text) => serde_json::from_str(text)
                .map_err(|error| format!("tool arguments are not valid JSON: {error}; raw: {text}")),
            other => Ok(other.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// A delta emitted while a response streams in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
}

/// One chat request built by the agent.
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub cancel: &'a AtomicBool,
}

/// A blocking chat backend. Implementations must not add a system prompt.
pub trait Provider: Send + Sync {
    fn chat(
        &self,
        request: ChatRequest<'_>,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, ProviderError>;
}

/// Refuse any history that carries a `system` role.
pub fn reject_system_roles(messages: &[Message]) -> Result<(), ProviderError> {
    if messages.iter().any(|message| message.role == "system") {
        return Err(ProviderError::invalid(
            "system messages are not supported: this agent does not send system prompts",
        ));
    }
    Ok(())
}

/// Build the chat-completions URL from a base URL.
///
/// `https://api.deepseek.com` -> `https://api.deepseek.com/chat/completions`;
/// `https://api.openai.com/v1` -> `https://api.openai.com/v1/chat/completions`.
pub fn chat_completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

/// Build the Anthropic Messages URL from a base URL.
pub fn messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1/messages") || base.ends_with("/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

/// Parse a `Retry-After` header value (seconds) into milliseconds.
///
/// Integer seconds are the HTTP standard; a non-negative decimal is accepted
/// too for proxies that emit one. Anything else (for example an HTTP-date) is
/// ignored.
pub(crate) fn parse_retry_after(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<u64>() {
        return seconds.checked_mul(1000);
    }
    if let Ok(seconds) = value.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some((seconds * 1000.0).round() as u64);
        }
    }
    None
}

/// Key names whose value is redacted in a `key=value` or `key: value` pair.
const REDACT_KEYS: [&str; 7] = [
    "authorization",
    "x-api-key",
    "api-key",
    "api_key",
    "apikey",
    "token",
    "key",
];

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack[..needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn is_bearer_stop(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\''
                | b','
                | b';'
                | b'&'
                | b'}'
                | b']'
                | b')'
                | b'>'
                | b'<'
                | b'#'
                | b'\\'
        )
}

/// Locate a `Bearer <token>` sequence at the start of `bytes`.
///
/// Returns `(token_start, token_end)` relative to `bytes`, or `None` when the
/// text is not a bearer value.
fn bearer_token(bytes: &[u8]) -> Option<(usize, usize)> {
    if !starts_with_ignore_ascii_case(bytes, b"bearer") {
        return None;
    }
    let mut j = 6;
    if j >= bytes.len() || !bytes[j].is_ascii_whitespace() {
        return None;
    }
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    let token_start = j;
    while j < bytes.len() && !is_bearer_stop(bytes[j]) {
        j += 1;
    }
    if j > token_start {
        Some((token_start, j))
    } else {
        None
    }
}

/// Match a `key=value` / `key: value` pair starting at byte `i`.
///
/// Returns `(copy_end, resume_at)`: text up to `copy_end` is kept (the key
/// name, separator, quotes and an optional `Bearer ` label), the value is
/// replaced by `[REDACTED]`, and scanning resumes at `resume_at`.
fn match_key_value(bytes: &[u8], len: usize, i: usize) -> Option<(usize, usize)> {
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    let key_len = REDACT_KEYS.iter().find_map(|name| {
        let name = name.as_bytes();
        if !starts_with_ignore_ascii_case(&bytes[i..], name) {
            return None;
        }
        let end = i + name.len();
        if end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            None
        } else {
            Some(name.len())
        }
    })?;
    let mut j = i + key_len;
    // A closing quote may sit between the key name and the separator.
    if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
        j += 1;
    }
    while j < len && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= len || (bytes[j] != b'=' && bytes[j] != b':') {
        return None;
    }
    j += 1;
    while j < len && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= len {
        return None;
    }
    let quote = match bytes[j] {
        b'"' => Some(b'"'),
        b'\'' => Some(b'\''),
        _ => None,
    };
    if quote.is_none() {
        // An unquoted header value may be `Bearer <token>`; consume both parts
        // so the token cannot leak past the redacted scheme word.
        if let Some((token_start, token_end)) = bearer_token(&bytes[j..]) {
            return Some((j + token_start, j + token_end));
        }
    }
    let value_start = if quote.is_some() { j + 1 } else { j };
    if value_start >= len {
        return None;
    }
    let value_end = match quote {
        Some(q) => {
            let mut k = value_start;
            while k < len {
                if bytes[k] == b'\\' {
                    k += 2;
                    continue;
                }
                if bytes[k] == q {
                    break;
                }
                k += 1;
            }
            k.min(len)
        }
        None => {
            let mut k = value_start;
            while k < len && !is_bearer_stop(bytes[k]) {
                k += 1;
            }
            k
        }
    };
    if value_end <= value_start {
        return None;
    }
    // Keep an explicit `Bearer ` scheme label when the value carries one.
    if let Some((token_start, token_end)) = bearer_token(&bytes[value_start..value_end]) {
        return Some((value_start + token_start, value_start + token_end));
    }
    Some((value_start, value_end))
}

/// Match a provider token prefix (`sk-`, Google `AIza`, GitHub tokens) at `i`.
///
/// Returns `(copy_end, resume_at)` keeping the short prefix label.
fn match_prefixed_token(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && is_token_byte(bytes[i - 1]) {
        return None;
    }
    let rest = &bytes[i..];
    if rest.starts_with(b"sk-") {
        let mut j = 3;
        while j < rest.len() && is_token_byte(rest[j]) {
            j += 1;
        }
        if j - 3 >= 8 {
            return Some((i + 3, i + j));
        }
        return None;
    }
    if rest.starts_with(b"AIza") {
        let mut j = 4;
        while j < rest.len()
            && (rest[j].is_ascii_alphanumeric() || rest[j] == b'_' || rest[j] == b'-')
        {
            j += 1;
        }
        if j - 4 >= 20 {
            return Some((i + 4, i + j));
        }
        return None;
    }
    if rest.starts_with(b"github_pat_") {
        let mut j = 11;
        while j < rest.len() && (rest[j].is_ascii_alphanumeric() || rest[j] == b'_') {
            j += 1;
        }
        if j - 11 >= 16 {
            return Some((i + 11, i + j));
        }
        return None;
    }
    if rest.starts_with(b"ghp_") {
        let mut j = 4;
        while j < rest.len() && (rest[j].is_ascii_alphanumeric() || rest[j] == b'_') {
            j += 1;
        }
        if j - 4 >= 16 {
            return Some((i + 4, i + j));
        }
        return None;
    }
    None
}

/// Best-effort textual redaction of credentials in an HTTP response excerpt.
///
/// Recognizes `Bearer <token>`, `sk-` style tokens, Google/GitHub token
/// prefixes, and `key=value` / `key: value` pairs (headers, JSON bodies and
/// query strings). Ordinary error text is returned unchanged.
pub(crate) fn redact_secrets(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < len {
        let matched = match_key_value(bytes, len, i)
            .or_else(|| {
                if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
                    None
                } else {
                    // Ignore very short bearer-like words so prose such as
                    // `bearer of bad news` passes through unchanged.
                    bearer_token(&bytes[i..])
                        .filter(|(start, end)| end - start >= 3)
                        .map(|(start, end)| (i + start, i + end))
                }
            })
            .or_else(|| match_prefixed_token(bytes, i));
        if let Some((copy_end, resume_at)) = matched {
            out.push_str(&text[i..copy_end]);
            out.push_str("[REDACTED]");
            i = resume_at;
            continue;
        }
        // Copy one full character so multi-byte UTF-8 passes through intact.
        let ch = text[i..].chars().next().expect("i is a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Redact credentials from a transport-layer error message.
///
/// URL userinfo is removed first (`scheme://user:pass@host` becomes
/// `scheme://[REDACTED]@host`), then the general key/token rules from
/// [`redact_secrets`] cover query parameters such as `?api_key=...` and
/// embedded `Bearer` values, while the host and path stay readable.
pub(crate) fn redact_transport_error(text: &str) -> String {
    redact_secrets(&redact_url_userinfo(text))
}

fn scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

/// Find the end of a URL authority that starts at `start`.
///
/// The authority ends at the first path, query, fragment or wrapping
/// delimiter; IPv6 brackets stay inside the authority.
fn authority_end(bytes: &[u8], start: usize) -> usize {
    let mut j = start;
    while j < bytes.len() {
        let byte = bytes[j];
        if byte == b'/'
            || byte == b'?'
            || byte == b'#'
            || byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'"' | b'\'' | b'<' | b'>' | b')' | b'}' | b',' | b';'
            )
        {
            break;
        }
        j += 1;
    }
    j
}

/// Replace URL userinfo with `[REDACTED]` while keeping scheme, host and path.
///
/// `scheme://user:pass@host/path` becomes `scheme://[REDACTED]@host/path`. A
/// URL without userinfo is unchanged, and `@` outside the authority (in a path
/// or query) is not treated as userinfo.
fn redact_url_userinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < len {
        if !bytes[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < len && scheme_byte(bytes[j]) {
            j += 1;
        }
        if j + 2 >= len || bytes[j] != b':' || bytes[j + 1] != b'/' || bytes[j + 2] != b'/' {
            i += 1;
            continue;
        }
        let auth_start = j + 3;
        let auth_end = authority_end(bytes, auth_start);
        if let Some(relative) = bytes[auth_start..auth_end]
            .iter()
            .rposition(|&byte| byte == b'@')
        {
            let at = auth_start + relative;
            out.push_str(&text[copied..auth_start]);
            out.push_str("[REDACTED]@");
            copied = at + 1;
            i = auth_end;
            continue;
        }
        i = auth_end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Build the classified error for a non-2xx response.
pub(crate) fn http_error(status: u16, retry_after: Option<&str>, body: &str) -> ProviderError {
    let text = truncate(&redact_secrets(body.trim()), 2000);
    ProviderError::http(
        status,
        format!("API returned HTTP {status}: {text}"),
        retry_after.and_then(parse_retry_after),
    )
}

pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            chat_completions_url("https://api.deepseek.com"),
            "https://api.deepseek.com/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://localhost:8080/v1/chat/completions"),
            "http://localhost:8080/v1/chat/completions"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("http://localhost:8080/v1/messages"),
            "http://localhost:8080/v1/messages"
        );
    }

    #[test]
    fn arguments_accept_string_or_object() {
        let from_text: FunctionCall = serde_json::from_value(serde_json::json!({
            "name": "bash",
            "arguments": "{\"command\":\"ls\"}"
        }))
        .unwrap();
        assert_eq!(from_text.arguments_json().unwrap()["command"], "ls");

        let from_object: FunctionCall = serde_json::from_value(serde_json::json!({
            "name": "bash",
            "arguments": {"command": "ls"}
        }))
        .unwrap();
        assert_eq!(from_object.arguments_json().unwrap()["command"], "ls");
    }

    #[test]
    fn arguments_null_or_blank_become_empty_object() {
        let null: FunctionCall = serde_json::from_value(json!({
            "name": "read",
            "arguments": null
        }))
        .unwrap();
        assert_eq!(null.arguments_json().unwrap(), json!({}));

        let blank: FunctionCall = serde_json::from_value(json!({
            "name": "read",
            "arguments": "   "
        }))
        .unwrap();
        assert_eq!(blank.arguments_json().unwrap(), json!({}));
    }

    #[test]
    fn arguments_invalid_json_reports_raw_text() {
        let call: FunctionCall = serde_json::from_value(json!({
            "name": "read",
            "arguments": "{not json"
        }))
        .unwrap();
        let error = call.arguments_json().unwrap_err();
        assert!(error.contains("not valid JSON"), "error: {error}");
        assert!(error.contains("{not json"), "error: {error}");
    }

    #[test]
    fn usage_serializes_camel_case() {
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 34,
        };
        let value = serde_json::to_value(usage).unwrap();
        assert_eq!(value, json!({"inputTokens": 12, "outputTokens": 34}));

        let parsed: Usage =
            serde_json::from_value(json!({"inputTokens": 5, "outputTokens": 7})).unwrap();
        assert_eq!(
            parsed,
            Usage {
                input_tokens: 5,
                output_tokens: 7
            }
        );
    }

    #[test]
    fn error_kind_serializes_snake_case() {
        let cases = [
            (ErrorKind::Network, "network"),
            (ErrorKind::Http, "http"),
            (ErrorKind::Stream, "stream"),
            (ErrorKind::Invalid, "invalid"),
            (ErrorKind::Cancelled, "cancelled"),
        ];
        for (kind, expected) in cases {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(expected));
            let parsed: ErrorKind = serde_json::from_value(json!(expected)).unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn provider_error_constructors_and_display() {
        let http = ProviderError::http(429, "API returned HTTP 429: slow down", Some(1500));
        assert_eq!(http.kind, ErrorKind::Http);
        assert_eq!(http.status, Some(429));
        assert_eq!(http.retry_after_ms, Some(1500));
        assert_eq!(http.to_string(), "API returned HTTP 429: slow down");

        let network = ProviderError::network("HTTP request failed: timeout");
        assert_eq!(network.kind, ErrorKind::Network);
        assert_eq!(network.status, None);
        assert_eq!(network.retry_after_ms, None);
        assert_eq!(network.to_string(), "HTTP request failed: timeout");

        let stream = ProviderError::stream("stream ended before [DONE]");
        assert_eq!(stream.kind, ErrorKind::Stream);
        assert_eq!(stream.to_string(), "stream ended before [DONE]");

        let invalid = ProviderError::invalid("system messages are not supported");
        assert_eq!(invalid.kind, ErrorKind::Invalid);
        assert_eq!(invalid.to_string(), "system messages are not supported");

        let cancelled = ProviderError::cancelled();
        assert_eq!(cancelled.kind, ErrorKind::Cancelled);
        assert_eq!(cancelled.status, None);
        assert_eq!(cancelled.retry_after_ms, None);
        assert_eq!(cancelled.to_string(), "cancelled");
    }

    #[test]
    fn cancelled_display_stays_exact_even_with_custom_message() {
        // Display is pinned to `cancelled` whenever the kind is Cancelled.
        let error = ProviderError {
            kind: ErrorKind::Cancelled,
            status: None,
            retry_after_ms: None,
            message: "user interrupted".into(),
        };
        assert_eq!(error.to_string(), "cancelled");
    }

    #[test]
    fn retry_after_parses_seconds() {
        assert_eq!(parse_retry_after("2"), Some(2000));
        assert_eq!(parse_retry_after(" 3 "), Some(3000));
        assert_eq!(parse_retry_after("0"), Some(0));
        assert_eq!(parse_retry_after("1.5"), Some(1500));
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            None
        );
        assert_eq!(parse_retry_after(&u64::MAX.to_string()), None);
    }

    #[test]
    fn http_error_classifies_non_2xx() {
        let error = http_error(429, Some("2"), r#"{"error":{"message":"slow down"}}"#);
        assert_eq!(error.kind, ErrorKind::Http);
        assert_eq!(error.status, Some(429));
        assert_eq!(error.retry_after_ms, Some(2000));
        assert!(error.message.contains("429"), "message: {}", error.message);
        assert!(
            error.message.contains("slow down"),
            "message: {}",
            error.message
        );
        assert_eq!(error.to_string(), error.message);

        let server = http_error(500, None, "  boom  ");
        assert_eq!(server.kind, ErrorKind::Http);
        assert_eq!(server.status, Some(500));
        assert_eq!(server.retry_after_ms, None);
        assert_eq!(server.message, "API returned HTTP 500: boom");

        let no_retry_header = http_error(401, Some("not-a-date"), r#"{"error":"bad key"}"#);
        assert_eq!(no_retry_header.status, Some(401));
        assert_eq!(no_retry_header.retry_after_ms, None);
    }

    #[test]
    fn http_error_redacts_secrets_in_body() {
        let body = concat!(
            r#"{"error":{"message":"Incorrect API key provided: sk-proj-abcdefgh123456"}} "#,
            "Authorization: Bearer tok_abcdef123456 ",
            "?api_key=querysecret123&x=1"
        );
        let error = http_error(401, None, body);
        assert_eq!(error.kind, ErrorKind::Http);
        assert_eq!(error.status, Some(401));
        assert!(
            error.message.starts_with("API returned HTTP 401: "),
            "message: {}",
            error.message
        );
        assert!(
            error.message.contains("[REDACTED]"),
            "message: {}",
            error.message
        );
        for secret in ["abcdefgh123456", "tok_abcdef123456", "querysecret123"] {
            assert!(
                !error.message.contains(secret),
                "leaked {secret}: {}",
                error.message
            );
        }
    }

    #[test]
    fn http_error_preserves_readable_error_bodies() {
        let error = http_error(400, None, r#"{"error":{"message":"bad model"}}"#);
        assert_eq!(
            error.message,
            r#"API returned HTTP 400: {"error":{"message":"bad model"}}"#
        );

        let plain = http_error(503, None, "upstream temporarily unavailable");
        assert_eq!(
            plain.message,
            "API returned HTTP 503: upstream temporarily unavailable"
        );
    }

    #[test]
    fn http_error_redacts_before_truncating() {
        let body = format!("{} sk-abcdefgh1234567890", "a".repeat(1992));
        let error = http_error(500, None, &body);
        assert!(
            !error.message.contains("sk-abcd"),
            "secret prefix leaked past truncation: {}",
            error.message
        );
        assert!(
            error.message.chars().count() <= "API returned HTTP 500: ".len() + 2001,
            "message too long: {}",
            error.message.chars().count()
        );
    }

    #[test]
    fn redact_secrets_handles_key_value_forms() {
        let cases = [
            (
                r#"{"api_key":"sk-1234567890abcdef"}"#,
                r#"{"api_key":"[REDACTED]"}"#,
            ),
            (r#"{"api-key":"topsecret"}"#, r#"{"api-key":"[REDACTED]"}"#),
            (r#"{"apikey": "topsecret"}"#, r#"{"apikey": "[REDACTED]"}"#),
            ("api_key=topsecret&model=x", "api_key=[REDACTED]&model=x"),
            ("x-api-key: topsecret", "x-api-key: [REDACTED]"),
            (
                "Authorization: Bearer topsecret123",
                "Authorization: Bearer [REDACTED]",
            ),
            ("authorization=topsecret", "authorization=[REDACTED]"),
            ("token: topsecret", "token: [REDACTED]"),
            ("key=topsecret", "key=[REDACTED]"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secrets(input), expected, "input: {input}");
        }
    }

    #[test]
    fn redact_secrets_handles_provider_token_prefixes() {
        assert_eq!(
            redact_secrets("failed for sk-abcdefgh1234567890"),
            "failed for sk-[REDACTED]"
        );
        assert_eq!(
            redact_secrets("AIzaSyA1234567890abcdefghijk"),
            "AIza[REDACTED]"
        );
        assert_eq!(
            redact_secrets("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "ghp_[REDACTED]"
        );
        assert_eq!(
            redact_secrets("github_pat_abcdefghijklmnopqrstuvwxyz0123456789"),
            "github_pat_[REDACTED]"
        );
        // Short `sk-` fragments and letter-case words are not tokens.
        assert_eq!(redact_secrets("sk-short"), "sk-short");
        assert_eq!(redact_secrets("risk-assessment"), "risk-assessment");
    }

    #[test]
    fn redact_secrets_leaves_normal_text_intact() {
        let unchanged = [
            r#"{"error":{"message":"slow down"}}"#,
            "400 bad request: model not found",
            "token count exceeds the limit",
            "the bearer of bad news",
            "keyboard: layout",
        ];
        for text in unchanged {
            assert_eq!(redact_secrets(text), text, "text: {text}");
        }
    }

    #[test]
    fn redact_url_userinfo_only_touches_authority() {
        // Userinfo with and without a password is replaced; host and path stay.
        assert_eq!(
            redact_url_userinfo("http://user:pass@example.com:8080/v1/chat?x=1"),
            "http://[REDACTED]@example.com:8080/v1/chat?x=1"
        );
        assert_eq!(
            redact_url_userinfo("https://alice@host.example/path"),
            "https://[REDACTED]@host.example/path"
        );
        // Percent-encoded characters inside userinfo are removed with it.
        assert_eq!(
            redact_url_userinfo("https://user%40name:pa%40ss@host/path"),
            "https://[REDACTED]@host/path"
        );
        // No userinfo: unchanged, including `@` in a path or query.
        assert_eq!(
            redact_url_userinfo("https://example.com/v1/chat?token=abc"),
            "https://example.com/v1/chat?token=abc"
        );
        assert_eq!(
            redact_url_userinfo("https://example.com/users/@alice?x=1"),
            "https://example.com/users/@alice?x=1"
        );
        // No `scheme://` prefix means no authority to redact.
        assert_eq!(
            redact_url_userinfo("mailto:user@host"),
            "mailto:user@host"
        );
        assert_eq!(
            redact_url_userinfo("user:pass@host/path"),
            "user:pass@host/path"
        );
        // IPv6 brackets stay inside the authority.
        assert_eq!(
            redact_url_userinfo("post https://u:p@[::1]:8080/x failed"),
            "post https://[REDACTED]@[::1]:8080/x failed"
        );
        // Every URL in the text is handled.
        assert_eq!(
            redact_url_userinfo("a http://u1:p1@h1/x b http://u2:p2@h2/y"),
            "a http://[REDACTED]@h1/x b http://[REDACTED]@h2/y"
        );
    }

    #[test]
    fn redact_transport_error_combines_url_and_secret_redaction() {
        let raw = concat!(
            "https://user:pass@api.example.com:8443/v1/chat?api_key=querysecret123&x=1: ",
            "Connection Failed: Bearer tok_abcdef123456 sk-proj-abcdefgh123456"
        );
        let redacted = redact_transport_error(raw);
        assert_eq!(
            redacted,
            concat!(
                "https://[REDACTED]@api.example.com:8443/v1/chat?api_key=[REDACTED]&x=1: ",
                "Connection Failed: Bearer [REDACTED] sk-[REDACTED]"
            )
        );
        for secret in [
            "user:",
            "pass",
            "querysecret123",
            "tok_abcdef123456",
            "abcdefgh123456",
        ] {
            assert!(
                !redacted.contains(secret),
                "leaked {secret}: {redacted}"
            );
        }
        // Host and path remain available for diagnosis.
        assert!(
            redacted.contains("api.example.com:8443/v1/chat"),
            "diagnostic URL lost: {redacted}"
        );
    }

    #[test]
    fn redact_transport_error_leaves_plain_urls_and_prose_alone() {
        let clean = "http://127.0.0.1:1/: Connection Failed: Connection refused (os error 111)";
        assert_eq!(redact_transport_error(clean), clean);
        assert_eq!(
            redact_transport_error("https://api.example.com/v1/chat?api_key=abc123: timeout"),
            "https://api.example.com/v1/chat?api_key=[REDACTED] timeout"
        );
    }

    #[test]
    fn system_role_is_rejected() {
        let allowed = vec![
            Message::user("hi"),
            Message::assistant(Some("hello".into()), None),
            Message::tool("call_1", "result"),
        ];
        assert!(reject_system_roles(&allowed).is_ok());

        let messages = vec![Message {
            role: "system".into(),
            content: Some("be nice".into()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let error = reject_system_roles(&messages).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.status, None);
        assert!(error.to_string().contains("system"), "error: {error}");
    }

    #[test]
    fn message_and_tool_spec_wire_shape() {
        let message = Message::assistant(
            Some("calling".into()),
            Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                },
            }]),
        );
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["role"], "assistant");
        assert_eq!(value["tool_calls"][0]["type"], "function");
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read");
        assert!(value.get("tool_call_id").is_none());

        let spec = ToolSpec {
            kind: "function",
            function: ToolFunction {
                name: "read".into(),
                description: "read a file".into(),
                parameters: json!({"type": "object"}),
            },
        };
        let value = serde_json::to_value(spec).unwrap();
        assert_eq!(value["type"], "function");
        assert_eq!(value["function"]["name"], "read");
    }
}
