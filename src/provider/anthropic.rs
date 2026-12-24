//! Anthropic Messages transport. The request never carries a `system` field.

use super::{
    messages_url, reject_system_roles, truncate, ChatRequest, FunctionCall, Message, Provider,
    StreamEvent, ToolCall,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_MAX_TOKENS: u32 = 4096;
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    endpoint: String,
    api_key: Option<String>,
    timeout: Duration,
}

impl AnthropicProvider {
    pub fn new(base_url: &str, api_key: Option<String>) -> Self {
        Self {
            endpoint: messages_url(base_url),
            api_key,
            timeout: Duration::from_secs(180),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn post(&self, body: &str, stream: bool) -> Result<ureq::Response, String> {
        let mut request = ureq::post(&self.endpoint).timeout(self.timeout);
        if let Some(key) = &self.api_key {
            request = request.set("x-api-key", key);
        }
        request = request
            .set("anthropic-version", ANTHROPIC_VERSION)
            .set("Content-Type", "application/json");
        if stream {
            request = request.set("Accept", "text/event-stream");
        }
        match request.send_string(body) {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(status, response)) => {
                let text = response.into_string().unwrap_or_default();
                Err(format!(
                    "API returned HTTP {status}: {}",
                    truncate(text.trim(), 2000)
                ))
            }
            Err(ureq::Error::Transport(error)) => Err(format!("HTTP request failed: {error}")),
        }
    }
}

impl Provider for AnthropicProvider {
    fn chat(
        &self,
        request: ChatRequest<'_>,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<Message, String> {
        reject_system_roles(request.messages)?;
        let body = build_body(&request)?;
        let response = self.post(&body, request.stream)?;

        if request.stream {
            read_sse(response, request.cancel, on_event)
        } else {
            let text = response
                .into_string()
                .map_err(|error| format!("failed to read response: {error}"))?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid JSON response: {error}"))?;
            parse_completion(&value)
        }
    }
}

fn build_body(request: &ChatRequest<'_>) -> Result<String, String> {
    let messages = convert_messages(request.messages)?;
    let mut body = json!({
        "model": request.model,
        "max_tokens": request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "messages": messages,
        "stream": request.stream,
    });
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.function.name,
                    "description": tool.function.description,
                    "input_schema": tool.function.parameters,
                })
            })
            .collect();
        body["tools"] = json!(tools);
    }
    Ok(body.to_string())
}

/// Convert the shared history into Anthropic's block format:
/// - a `tool` message becomes a `user` message with a `tool_result` block,
/// - consecutive same-role messages are merged, as the API requires
///   alternating roles (parallel tool results must share one user message).
fn convert_messages(messages: &[Message]) -> Result<Vec<Value>, String> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "user" => push_blocks(
                &mut out,
                "user",
                vec![json!({"type": "text", "text": message.content.clone().unwrap_or_default()})],
            ),
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(text) = &message.content {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let input = call
                            .function
                            .arguments_json()
                            .unwrap_or_else(|_| json!({}));
                        let input = if input.is_object() {
                            input
                        } else {
                            json!({"value": input})
                        };
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.function.name,
                            "input": input,
                        }));
                    }
                }
                if !blocks.is_empty() {
                    push_blocks(&mut out, "assistant", blocks);
                }
            }
            "tool" => push_blocks(
                &mut out,
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content.clone().unwrap_or_default(),
                })],
            ),
            "system" => {
                return Err(
                    "system messages are not supported: this agent does not send system prompts"
                        .into(),
                )
            }
            other => return Err(format!("unsupported message role `{other}`")),
        }
    }
    Ok(out)
}

fn push_blocks(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = out.last_mut() {
        if last["role"] == role {
            if let Some(array) = last["content"].as_array_mut() {
                array.extend(blocks);
                return;
            }
        }
    }
    out.push(json!({"role": role, "content": blocks}));
}

fn parse_completion(value: &Value) -> Result<Message, String> {
    if value.get("type").and_then(Value::as_str) == Some("error") {
        return Err(format!(
            "API error: {}",
            truncate(&value.to_string(), 2000)
        ));
    }
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!(
                "response has no content blocks: {}",
                truncate(&value.to_string(), 1000)
            )
        })?;
    let mut content = String::new();
    let mut calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => content.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                calls.push(ToolCall {
                    id,
                    kind: "function".into(),
                    function: FunctionCall {
                        name,
                        arguments: Value::String(input.to_string()),
                    },
                });
            }
            _ => {}
        }
    }
    let content = if content.is_empty() && !calls.is_empty() {
        None
    } else {
        Some(content)
    };
    Ok(Message::assistant(
        content,
        if calls.is_empty() { None } else { Some(calls) },
    ))
}

enum BlockAccum {
    Text(String),
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
}

fn read_sse(
    response: ureq::Response,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<Message, String> {
    let reader = response.into_reader();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut blocks: Vec<Option<BlockAccum>> = Vec::new();

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("stream read failed: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim_start();
        if data.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| format!("invalid SSE JSON: {error}; raw: {}", truncate(data, 400)))?;
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "error" => {
                return Err(format!(
                    "API error: {}",
                    truncate(&value.to_string(), 2000)
                ))
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if blocks.len() <= index {
                    blocks.resize_with(index + 1, || None);
                }
                let block = value.get("content_block").cloned().unwrap_or(Value::Null);
                blocks[index] = match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                        if !text.is_empty() {
                            on_event(StreamEvent::TextDelta(text.clone()));
                        }
                        Some(BlockAccum::Text(text))
                    }
                    Some("tool_use") => Some(BlockAccum::Tool {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        arguments: String::new(),
                    }),
                    _ => None,
                };
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = value.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(Some(BlockAccum::Text(text))) = blocks.get_mut(index) {
                            if let Some(piece) = delta.get("text").and_then(Value::as_str) {
                                if !piece.is_empty() {
                                    text.push_str(piece);
                                    on_event(StreamEvent::TextDelta(piece.to_string()));
                                }
                            }
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(Some(BlockAccum::Tool { arguments, .. })) =
                            blocks.get_mut(index)
                        {
                            if let Some(piece) = delta.get("partial_json").and_then(Value::as_str) {
                                arguments.push_str(piece);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_stop" => break,
            _ => {}
        }
    }

    let mut content = String::new();
    let mut calls = Vec::new();
    for block in blocks.into_iter().flatten() {
        match block {
            BlockAccum::Text(text) => content.push_str(&text),
            BlockAccum::Tool {
                id,
                name,
                arguments,
            } => calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall {
                    name,
                    arguments: Value::String(arguments),
                },
            }),
        }
    }
    let content = if content.is_empty() && !calls.is_empty() {
        None
    } else {
        Some(content)
    };
    Ok(Message::assistant(
        content,
        if calls.is_empty() { None } else { Some(calls) },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_has_no_system_field_and_converts_tool_results() {
        let cancel = AtomicBool::new(false);
        let messages = vec![
            Message::user("hi"),
            Message::assistant(
                None,
                Some(vec![ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "read".into(),
                        arguments: json!({"path": "a.txt"}),
                    },
                }]),
            ),
            Message::tool("call_1", "hello"),
            Message::tool("call_2", "world"),
        ];
        let request = ChatRequest {
            model: "claude-test",
            messages: &messages,
            tools: &[],
            stream: true,
            max_tokens: None,
            cancel: &cancel,
        };
        let body: Value = serde_json::from_str(&build_body(&request).unwrap()).unwrap();
        assert!(body.get("system").is_none());
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        // Both tool results share one user message.
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn system_role_is_rejected() {
        let cancel = AtomicBool::new(false);
        let mut messages = vec![Message::user("hi")];
        messages.push(Message {
            role: "system".into(),
            content: Some("nope".into()),
            tool_calls: None,
            tool_call_id: None,
        });
        let request = ChatRequest {
            model: "m",
            messages: &messages,
            tools: &[],
            stream: false,
            max_tokens: None,
            cancel: &cancel,
        };
        let error = build_body(&request).unwrap_err();
        assert!(error.contains("system"));
    }
}
