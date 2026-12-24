//! Model providers: wire types shared by all transports.
//!
//! The crate never adds a system prompt. The CLI and agent only ever emit
//! `user`, `assistant` and `tool` messages, and both transports refuse a
//! `system` role instead of forwarding it.

mod anthropic;
mod openai;

pub use anthropic::AnthropicProvider;
pub use openai::OpenAiProvider;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// A delta emitted while a response streams in.
#[derive(Debug, Clone, PartialEq)]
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
    ) -> Result<Message, String>;
}

fn reject_system_roles(messages: &[Message]) -> Result<(), String> {
    if messages.iter().any(|message| message.role == "system") {
        return Err("system messages are not supported: this agent does not send system prompts".into());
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
}
