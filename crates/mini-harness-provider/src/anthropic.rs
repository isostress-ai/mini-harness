//! Anthropic Messages API transport. Supports streaming SSE assembly and
//! non-streaming responses, with the same internal tool-call wire format as
//! the OpenAI-compatible provider.

use super::{
    http_error, messages_url, redact_secrets, redact_transport_error, reject_system_roles,
    truncate, ChatRequest,
    ChatResponse, FunctionCall, Message, Provider, ProviderError, StreamEvent, ToolCall, Usage,
};
use serde_json::{json, Value};
use std::collections::HashMap;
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
    /// `base_url` may end in `/v1` or already include `/messages`.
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

    fn post(&self, body: &str, stream: bool) -> Result<ureq::Response, ProviderError> {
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
            Ok(response) => {
                let status = response.status();
                if (200..300).contains(&status) {
                    Ok(response)
                } else {
                    let retry_after = response.header("Retry-After").map(str::to_string);
                    let text = response.into_string().unwrap_or_default();
                    Err(http_error(status, retry_after.as_deref(), &text))
                }
            }
            Err(ureq::Error::Status(status, response)) => {
                let retry_after = response.header("Retry-After").map(str::to_string);
                let text = response.into_string().unwrap_or_default();
                Err(http_error(status, retry_after.as_deref(), &text))
            }
            Err(ureq::Error::Transport(error)) => Err(ProviderError::network(format!(
                "HTTP request failed: {}",
                redact_transport_error(&error.to_string())
            ))),
        }
    }
}

impl Provider for AnthropicProvider {
    fn chat(
        &self,
        request: ChatRequest<'_>,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, ProviderError> {
        reject_system_roles(request.messages)?;
        if request.cancel.load(Ordering::SeqCst) {
            return Err(ProviderError::cancelled());
        }
        let body = build_body(&request)?;
        let response = match self.post(&body, request.stream) {
            Ok(response) => response,
            Err(error) => {
                if request.cancel.load(Ordering::SeqCst) {
                    return Err(ProviderError::cancelled());
                }
                return Err(error);
            }
        };

        if request.stream {
            let mut reader = BufReader::new(response.into_reader());
            parse_sse_stream(&mut reader, request.cancel, on_event)
        } else {
            let text = response
                .into_string()
                .map_err(|error| ProviderError::network(format!("failed to read response: {error}")))?;
            if request.cancel.load(Ordering::SeqCst) {
                return Err(ProviderError::cancelled());
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| ProviderError::invalid(format!("invalid JSON response: {error}")))?;
            parse_completion(&value)
        }
    }
}

fn build_body(request: &ChatRequest<'_>) -> Result<String, ProviderError> {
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

fn convert_messages(messages: &[Message]) -> Result<Vec<Value>, ProviderError> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "user" => {
                let content = message.content.clone().unwrap_or_default();
                push_blocks(
                    &mut out,
                    "user",
                    vec![json!({"type": "text", "text": content})],
                );
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(content) = &message.content {
                    if !content.is_empty() {
                        blocks.push(json!({"type": "text", "text": content}));
                    }
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let input = match call.function.arguments_json() {
                            Ok(value) if value.is_object() => value,
                            Ok(value) => json!({"value": value}),
                            Err(_) => json!({}),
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
            "tool" => {
                push_blocks(
                    &mut out,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                        "content": message.content.clone().unwrap_or_default(),
                    })],
                );
            }
            "system" => {
                return Err(ProviderError::invalid(
                    "system messages are not supported: this agent does not send system prompts",
                ));
            }
            other => {
                return Err(ProviderError::invalid(format!(
                    "unsupported message role `{other}`"
                )));
            }
        }
    }
    Ok(out)
}

fn push_blocks(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
        }
    }
    out.push(json!({"role": role, "content": blocks}));
}

/// Normalize an Anthropic `stop_reason` into the shared stop-reason vocabulary.
fn normalize_stop_reason(raw: Option<&str>) -> String {
    match raw {
        Some("end_turn") | None | Some("") => "stop".to_string(),
        Some("tool_use") => "tool_calls".to_string(),
        Some("max_tokens") => "length".to_string(),
        Some(other) => other.to_string(),
    }
}

/// Update `target` from an Anthropic usage object, leaving absent fields alone.
fn apply_usage(target: &mut Usage, usage: &Value) {
    if let Some(tokens) = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
    {
        target.input_tokens = tokens;
    }
    if let Some(tokens) = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
    {
        target.output_tokens = tokens;
    }
}

fn parse_completion(value: &Value) -> Result<ChatResponse, ProviderError> {
    if value.get("type").and_then(Value::as_str) == Some("error")
        || value.get("error").is_some_and(|error| !error.is_null())
    {
        let detail = value.get("error").unwrap_or(value);
        return Err(ProviderError::invalid(format!(
            "API error: {}",
            truncate(&redact_secrets(&detail.to_string()), 2000)
        )));
    }
    let blocks = value.get("content").and_then(Value::as_array).ok_or_else(|| {
        ProviderError::invalid(format!(
            "response has no content blocks: {}",
            truncate(&redact_secrets(&value.to_string()), 1000)
        ))
    })?;
    let mut content = String::new();
    let mut calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    content.push_str(text);
                }
            }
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
    let mut usage = Usage::default();
    if let Some(usage_value) = value.get("usage") {
        apply_usage(&mut usage, usage_value);
    }
    let stop_reason = normalize_stop_reason(value.get("stop_reason").and_then(Value::as_str));

    Ok(ChatResponse {
        message: Message::assistant(
            if content.is_empty() && !calls.is_empty() {
                None
            } else {
                Some(content)
            },
            if calls.is_empty() { None } else { Some(calls) },
        ),
        usage,
        stop_reason,
    })
}

enum BlockAccum {
    Text(String),
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
}

/// Assemble a full response from an Anthropic Messages SSE stream reader.
///
/// `message_start` supplies input tokens; `message_delta` supplies output
/// tokens and the stop reason. The stream must terminate with `message_stop`;
/// EOF before it (or a malformed `data:` payload) is a `Stream` error.
fn parse_sse_stream<R: BufRead>(
    reader: &mut R,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<ChatResponse, ProviderError> {
    let mut line = String::new();
    let mut blocks: HashMap<u64, BlockAccum> = HashMap::new();
    let mut block_order: Vec<u64> = Vec::new();
    let mut usage = Usage::default();
    let mut stop_reason: Option<String> = None;
    let mut saw_stop = false;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(ProviderError::cancelled());
        }
        line.clear();
        let read = match reader.read_line(&mut line) {
            Ok(read) => read,
            Err(error) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(ProviderError::cancelled());
                }
                return Err(ProviderError::stream(format!(
                    "stream read failed: {error}"
                )));
            }
        };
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
        let value: Value = serde_json::from_str(data).map_err(|error| {
            ProviderError::stream(format!(
                "invalid SSE JSON: {error}; raw: {}",
                truncate(&redact_secrets(data), 400)
            ))
        })?;
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(message) = value.get("message") {
                    if let Some(usage_value) = message.get("usage") {
                        apply_usage(&mut usage, usage_value);
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .or_else(|| value.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    if !reason.is_empty() {
                        stop_reason = Some(reason.to_string());
                    }
                }
                if let Some(usage_value) = value.get("usage") {
                    apply_usage(&mut usage, usage_value);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").cloned().unwrap_or(Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !text.is_empty() {
                            on_event(StreamEvent::TextDelta(text.clone()));
                        }
                        blocks.insert(index, BlockAccum::Text(text));
                        block_order.push(index);
                    }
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
                        blocks.insert(
                            index,
                            BlockAccum::Tool {
                                id,
                                name,
                                arguments: String::new(),
                            },
                        );
                        block_order.push(index);
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(delta) = value.get("delta") else {
                    continue;
                };
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if text.is_empty() {
                            continue;
                        }
                        match blocks.get_mut(&index) {
                            Some(BlockAccum::Text(existing)) => existing.push_str(&text),
                            _ => {
                                blocks.insert(index, BlockAccum::Text(text.clone()));
                                block_order.push(index);
                            }
                        }
                        on_event(StreamEvent::TextDelta(text));
                    }
                    "input_json_delta" => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if let Some(BlockAccum::Tool { arguments, .. }) = blocks.get_mut(&index) {
                            arguments.push_str(&partial);
                        }
                    }
                    _ => {}
                }
            }
            "error" => {
                let detail = value.get("error").unwrap_or(&value);
                return Err(ProviderError::stream(format!(
                    "API error: {}",
                    truncate(&redact_secrets(&detail.to_string()), 2000)
                )));
            }
            "message_stop" => {
                saw_stop = true;
                break;
            }
            _ => {}
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(ProviderError::cancelled());
    }
    if !saw_stop {
        return Err(ProviderError::stream("stream ended before message_stop"));
    }

    let mut content = String::new();
    let mut calls = Vec::new();
    for index in block_order {
        match blocks.remove(&index) {
            Some(BlockAccum::Text(text)) => content.push_str(&text),
            Some(BlockAccum::Tool {
                id,
                name,
                arguments,
            }) => calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall {
                    name,
                    arguments: Value::String(arguments),
                },
            }),
            None => {}
        }
    }

    Ok(ChatResponse {
        message: Message::assistant(
            if content.is_empty() && !calls.is_empty() {
                None
            } else {
                Some(content)
            },
            if calls.is_empty() { None } else { Some(calls) },
        ),
        usage,
        stop_reason: normalize_stop_reason(stop_reason.as_deref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErrorKind, ToolFunction, ToolSpec};
    use std::sync::atomic::AtomicBool;

    fn sample_request<'a>(
        messages: &'a [Message],
        tools: &'a [ToolSpec],
        stream: bool,
        cancel: &'a AtomicBool,
    ) -> ChatRequest<'a> {
        ChatRequest {
            model: "claude-test",
            messages,
            tools,
            stream,
            max_tokens: None,
            cancel,
        }
    }

    fn collect(
        body: &str,
        cancel: &AtomicBool,
    ) -> (Result<ChatResponse, ProviderError>, Vec<StreamEvent>) {
        let mut reader = BufReader::new(body.as_bytes());
        let mut deltas = Vec::new();
        let result = parse_sse_stream(&mut reader, cancel, &mut |event| deltas.push(event));
        (result, deltas)
    }

    fn text_deltas(events: &[StreamEvent]) -> Vec<&str> {
        events
            .iter()
            .map(|event| match event {
                StreamEvent::TextDelta(text) => text.as_str(),
            })
            .collect()
    }

    #[test]
    fn request_body_has_no_system_field_and_merges_tool_results() {
        let cancel = AtomicBool::new(false);
        let messages = vec![
            Message::user("read two files"),
            Message::assistant(
                None,
                Some(vec![
                    ToolCall {
                        id: "call_a".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "read".into(),
                            arguments: json!({"path": "a.txt"}),
                        },
                    },
                    ToolCall {
                        id: "call_b".into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: "read".into(),
                            arguments: json!({"path": "b.txt"}),
                        },
                    },
                ]),
            ),
            Message::tool("call_a", "A"),
            Message::tool("call_b", "B"),
        ];
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolFunction {
                name: "read".into(),
                description: "read a file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            },
        }];
        let request = sample_request(&messages, &tools, true, &cancel);
        let body = build_body(&request).unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        assert!(value.get("system").is_none());
        assert_eq!(value["model"], "claude-test");
        assert_eq!(value["max_tokens"], 4096);
        assert_eq!(value["stream"], true);
        let wire = value["messages"].as_array().unwrap();
        // The two consecutive tool results merge into one user message.
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[1]["role"], "assistant");
        assert_eq!(wire[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(wire[1]["content"][0]["type"], "tool_use");
        assert_eq!(wire[1]["content"][0]["input"]["path"], "a.txt");
        assert_eq!(wire[1]["content"][1]["input"]["path"], "b.txt");
        assert_eq!(wire[2]["role"], "user");
        assert_eq!(wire[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(wire[2]["content"][0]["type"], "tool_result");
        assert_eq!(wire[2]["content"][0]["tool_use_id"], "call_a");
        assert_eq!(wire[2]["content"][1]["tool_use_id"], "call_b");
        let wire_tools = value["tools"].as_array().unwrap();
        assert_eq!(wire_tools.len(), 1);
        assert_eq!(wire_tools[0]["name"], "read");
        assert!(wire_tools[0].get("input_schema").is_some());
        assert!(wire_tools[0].get("function").is_none());
    }

    #[test]
    fn request_body_serializes_tool_arguments_as_json_text() {
        let cancel = AtomicBool::new(false);
        let messages = vec![Message::tool("call_1", "contents")];
        let request = sample_request(&messages, &[], false, &cancel);
        let body: Value = serde_json::from_str(&build_body(&request).unwrap()).unwrap();
        assert_eq!(body["messages"][0]["role"], "user");
        let block = &body["messages"][0]["content"][0];
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], "call_1");
        assert_eq!(block["content"], "contents");
    }

    #[test]
    fn system_role_is_rejected_before_network() {
        let provider = AnthropicProvider::new("http://127.0.0.1:1/v1", None);
        let cancel = AtomicBool::new(false);
        let messages = vec![Message {
            role: "system".into(),
            content: Some("nope".into()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let request = sample_request(&messages, &[], false, &cancel);
        let error = provider.chat(request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("system"), "error: {error}");
    }

    #[test]
    fn cancel_flag_short_circuits_before_network() {
        let provider = AnthropicProvider::new("http://127.0.0.1:1/v1", None);
        let cancel = AtomicBool::new(true);
        let messages = vec![Message::user("hi")];
        let request = sample_request(&messages, &[], true, &cancel);
        let error = provider.chat(request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.to_string(), "cancelled");
    }

    #[test]
    fn endpoint_appends_messages() {
        assert_eq!(
            AnthropicProvider::new("https://api.anthropic.com/v1/", None).endpoint(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            AnthropicProvider::new("https://proxy.example/messages", None).endpoint(),
            "https://proxy.example/messages"
        );
    }

    #[test]
    fn parse_non_stream_usage_stop_reason_and_tool_use() {
        let value = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Let me read it."},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a.txt"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 14, "output_tokens": 7}
        });
        let response = parse_completion(&value).unwrap();
        assert_eq!(response.stop_reason, "tool_calls");
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 14,
                output_tokens: 7
            }
        );
        assert_eq!(
            response.message.content.as_deref(),
            Some("Let me read it.")
        );
        let calls = response.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(
            calls[0].function.arguments_json().unwrap(),
            json!({"path": "a.txt"})
        );
    }

    #[test]
    fn parse_non_stream_stop_reason_variants_and_defaults() {
        let base = |stop: Option<&str>| {
            let mut value = json!({
                "content": [{"type": "text", "text": "hi"}],
                "usage": {"input_tokens": 2, "output_tokens": 1}
            });
            if let Some(stop) = stop {
                value["stop_reason"] = json!(stop);
            }
            parse_completion(&value).unwrap()
        };
        assert_eq!(base(Some("end_turn")).stop_reason, "stop");
        assert_eq!(base(Some("max_tokens")).stop_reason, "length");
        assert_eq!(base(Some("stop_sequence")).stop_reason, "stop_sequence");
        assert_eq!(base(None).stop_reason, "stop");
        assert_eq!(base(Some("")).stop_reason, "stop");
    }

    #[test]
    fn parse_non_stream_tool_only_has_no_content() {
        let value = json!({
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 5, "output_tokens": 3}
        });
        let response = parse_completion(&value).unwrap();
        assert!(response.message.content.is_none());
        let calls = response.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments_json().unwrap(), json!({}));
    }

    #[test]
    fn parse_non_stream_error_and_missing_content_are_invalid() {
        let error = parse_completion(&json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "bad request"}
        }))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("bad request"), "error: {error}");

        let missing = parse_completion(&json!({"id": "msg_2"})).unwrap_err();
        assert_eq!(missing.kind, ErrorKind::Invalid);
        assert!(missing.to_string().contains("content"), "error: {missing}");
    }

    #[test]
    fn parse_non_stream_error_payload_redacts_secrets() {
        let error = parse_completion(&json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "bad request",
                "api_key": "sk-ant-abcdefgh123456"
            }
        }))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("bad request"), "error: {error}");
        assert!(
            !error.to_string().contains("abcdefgh123456"),
            "error: {error}"
        );
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn parse_non_stream_missing_content_echo_is_redacted() {
        let error = parse_completion(&json!({
            "id": "msg_2",
            "api_key": "sk-ant-abcdefgh123456"
        }))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("content"), "error: {error}");
        assert!(
            !error.to_string().contains("abcdefgh123456"),
            "error: {error}"
        );
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn parse_stream_text_usage_and_stop_reason() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, events) = collect(body, &cancel);
        let response = result.unwrap();
        assert_eq!(text_deltas(&events), vec!["Hel", "lo"]);
        assert_eq!(response.message.content.as_deref(), Some("Hello"));
        assert!(response.message.tool_calls.is_none());
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 12,
                output_tokens: 7
            }
        );
        assert_eq!(response.stop_reason, "stop");
    }

    #[test]
    fn parse_stream_tool_use_assembly_and_stop_reason() {
        let body = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":1}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_9\",\"name\":\"read\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"b.txt\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":18}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, events) = collect(body, &cancel);
        let response = result.unwrap();
        assert!(events.is_empty());
        assert!(response.message.content.is_none());
        let calls = response.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_9");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(
            calls[0].function.arguments_json().unwrap(),
            json!({"path": "b.txt"})
        );
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 30,
                output_tokens: 18
            }
        );
        assert_eq!(response.stop_reason, "tool_calls");
    }

    #[test]
    fn parse_stream_terminal_stop_reason_mapping() {
        let body = |stop: &str| {
            format!(
                "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{stop}\"}},\"usage\":{{\"output_tokens\":2}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
            )
        };
        let cancel = AtomicBool::new(false);
        for (raw, expected) in [
            ("end_turn", "stop"),
            ("tool_use", "tool_calls"),
            ("max_tokens", "length"),
            ("stop_sequence", "stop_sequence"),
        ] {
            let (result, _) = collect(&body(raw), &cancel);
            assert_eq!(
                result.unwrap().stop_reason,
                expected,
                "raw stop reason {raw}"
            );
        }
    }

    #[test]
    fn stream_missing_message_stop_is_a_stream_error() {
        let body = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(
            error.to_string().contains("message_stop"),
            "error: {error}"
        );
    }

    #[test]
    fn stream_malformed_sse_json_is_a_stream_error() {
        let body = "data: {not json}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(
            error.to_string().contains("invalid SSE JSON"),
            "error: {error}"
        );
    }

    #[test]
    fn stream_error_event_is_a_stream_error() {
        let body = concat!(
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("overloaded"), "error: {error}");
    }

    #[test]
    fn stream_malformed_sse_raw_is_redacted() {
        let body = "data: {not json api_key=topsecret123}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(
            error.to_string().contains("invalid SSE JSON"),
            "error: {error}"
        );
        assert!(!error.to_string().contains("topsecret123"), "error: {error}");
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn stream_error_event_redacts_secrets() {
        let body = concat!(
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\",\"api_key\":\"sk-ant-abcdefgh123456\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("overloaded"), "error: {error}");
        assert!(
            !error.to_string().contains("abcdefgh123456"),
            "error: {error}"
        );
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn cancel_flag_cancels_stream_with_exact_cancelled_display() {
        let body = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let cancel = AtomicBool::new(true);
        let (result, events) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.to_string(), "cancelled");
        assert!(events.is_empty());
    }

    #[test]
    fn transport_error_redacts_url_userinfo() {
        // Port 1 refuses immediately, so this never leaves loopback.
        let provider = AnthropicProvider::new(
            "http://user:supersecret@127.0.0.1:1/v1",
            Some("sk-ant-abcdefgh123456".into()),
        )
        .with_timeout(std::time::Duration::from_secs(2));
        let cancel = AtomicBool::new(false);
        let messages = vec![Message::user("hi")];
        let request = sample_request(&messages, &[], false, &cancel);
        let error = provider.chat(request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Network);
        assert!(
            !error.message.contains("supersecret"),
            "password leaked: {}",
            error.message
        );
        assert!(
            !error.message.contains("user:supersecret"),
            "userinfo leaked: {}",
            error.message
        );
        assert!(
            error.message.contains("[REDACTED]"),
            "error: {}",
            error.message
        );
        assert!(
            error.message.contains("127.0.0.1:1"),
            "host lost: {}",
            error.message
        );
    }
}
