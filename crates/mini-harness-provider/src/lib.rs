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

/// Build the classified error for a non-2xx response.
pub(crate) fn http_error(status: u16, retry_after: Option<&str>, body: &str) -> ProviderError {
    let text = truncate(body.trim(), 2000);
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
