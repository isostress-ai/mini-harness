//! OpenAI-compatible chat completions transport (DeepSeek serves the same
//! shape). Supports streaming SSE assembly and non-streaming responses.

use super::{
    chat_completions_url, http_error, redact_secrets, redact_transport_error, reject_system_roles,
    truncate, ChatRequest, ChatResponse,
    FunctionCall, Message, Provider, ProviderError, StreamEvent, ToolCall, Usage,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct OpenAiProvider {
    endpoint: String,
    api_key: Option<String>,
    timeout: Duration,
}

impl OpenAiProvider {
    /// `base_url` may end in `/v1` or already include `/chat/completions`.
    pub fn new(base_url: &str, api_key: Option<String>) -> Self {
        Self {
            endpoint: chat_completions_url(base_url),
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
            request = request.set("Authorization", &format!("Bearer {key}"));
        }
        request = request.set("Content-Type", "application/json");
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

impl Provider for OpenAiProvider {
    fn chat(
        &self,
        request: ChatRequest<'_>,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<ChatResponse, ProviderError> {
        reject_system_roles(request.messages)?;
        if request.cancel.load(Ordering::SeqCst) {
            return Err(ProviderError::cancelled());
        }
        let body = build_body(&request);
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
            read_sse(response, request.cancel, on_event)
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

fn build_body(request: &ChatRequest<'_>) -> String {
    let messages: Vec<Value> = request.messages.iter().map(wire_message).collect();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": request.stream,
    });
    if request.stream {
        // Ask the server to append a final usage-only chunk to the stream.
        body["stream_options"] = json!({"include_usage": true});
    }
    if let Some(max_tokens) = request.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if !request.tools.is_empty() {
        body["tools"] = serde_json::to_value(request.tools).unwrap_or_else(|_| json!([]));
        body["tool_choice"] = json!("auto");
    }
    body.to_string()
}

fn wire_message(message: &Message) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("role".into(), json!(message.role));
    if let Some(content) = &message.content {
        object.insert("content".into(), json!(content));
    } else if message.tool_calls.is_some() {
        // OpenAI-compatible servers expect an explicit null content when the
        // assistant message only carries tool calls.
        object.insert("content".into(), Value::Null);
    }
    if let Some(calls) = &message.tool_calls {
        let calls: Vec<Value> = calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.function.name,
                        "arguments": arguments_text(&call.function.arguments),
                    }
                })
            })
            .collect();
        object.insert("tool_calls".into(), json!(calls));
    }
    if let Some(id) = &message.tool_call_id {
        object.insert("tool_call_id".into(), json!(id));
    }
    Value::Object(object)
}

fn arguments_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Normalize an OpenAI `finish_reason` into the shared stop-reason vocabulary.
fn normalize_stop_reason(raw: Option<&str>) -> String {
    match raw {
        Some("tool_calls") => "tool_calls".to_string(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "stop".to_string(),
    }
}

/// Update `target` from an OpenAI usage object, leaving absent fields alone.
fn apply_usage(target: &mut Usage, usage: &Value) {
    if let Some(tokens) = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
    {
        target.input_tokens = tokens;
    }
    if let Some(tokens) = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
    {
        target.output_tokens = tokens;
    }
}

fn parse_completion(value: &Value) -> Result<ChatResponse, ProviderError> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(ProviderError::invalid(format!(
            "API error: {}",
            truncate(&redact_secrets(&error.to_string()), 2000)
        )));
    }
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            ProviderError::invalid(format!(
                "response has no choices[0].message: {}",
                truncate(&redact_secrets(&value.to_string()), 1000)
            ))
        })?;
    let message = choice.get("message").ok_or_else(|| {
        ProviderError::invalid(format!(
            "response has no choices[0].message: {}",
            truncate(&redact_secrets(&value.to_string()), 1000)
        ))
    })?;

    let content = message
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut calls = Vec::new();
    if let Some(items) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            let name = item
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let arguments = item
                .get("function")
                .and_then(|function| function.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall { name, arguments },
            });
        }
    }

    let mut usage = Usage::default();
    if let Some(usage_value) = value.get("usage") {
        apply_usage(&mut usage, usage_value);
    }
    let stop_reason = normalize_stop_reason(choice.get("finish_reason").and_then(Value::as_str));

    Ok(ChatResponse {
        message: Message::assistant(
            content,
            if calls.is_empty() { None } else { Some(calls) },
        ),
        usage,
        stop_reason,
    })
}

#[derive(Default)]
struct CallAccum {
    id: Option<String>,
    name: String,
    arguments: String,
}

fn read_sse(
    response: ureq::Response,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<ChatResponse, ProviderError> {
    let mut reader = BufReader::new(response.into_reader());
    parse_sse_stream(&mut reader, cancel, on_event)
}

/// Assemble a full response from an OpenAI SSE stream reader.
///
/// The stream must terminate with `data: [DONE]`; reaching EOF without it (or
/// any malformed `data:` payload) is a `Stream` error. A cancel flag hit at
/// any point returns `Cancelled`.
fn parse_sse_stream<R: BufRead>(
    reader: &mut R,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<ChatResponse, ProviderError> {
    let mut line = String::new();
    let mut content = String::new();
    let mut calls: Vec<CallAccum> = Vec::new();
    let mut usage = Usage::default();
    let mut finish_reason: Option<String> = None;
    let mut saw_done = false;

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
        if data.trim() == "[DONE]" {
            saw_done = true;
            break;
        }
        let value: Value = serde_json::from_str(data).map_err(|error| {
            ProviderError::stream(format!(
                "invalid SSE JSON: {error}; raw: {}",
                truncate(&redact_secrets(data), 400)
            ))
        })?;
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            return Err(ProviderError::stream(format!(
                "API error: {}",
                truncate(&redact_secrets(&error.to_string()), 2000)
            )));
        }
        if let Some(usage_value) = value.get("usage").filter(|usage| usage.is_object()) {
            apply_usage(&mut usage, usage_value);
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            if !reason.is_empty() {
                finish_reason = Some(reason.to_string());
            }
        }
        let Some(delta) = choice.get("delta") else {
            continue;
        };
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                content.push_str(text);
                on_event(StreamEvent::TextDelta(text.to_string()));
            }
        }
        if let Some(fragments) = delta.get("tool_calls").and_then(Value::as_array) {
            for fragment in fragments {
                let index = fragment
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if calls.len() <= index {
                    calls.resize_with(index + 1, CallAccum::default);
                }
                let accum = &mut calls[index];
                if let Some(id) = fragment.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        accum.id = Some(id.to_string());
                    }
                }
                if let Some(function) = fragment.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        accum.name.push_str(name);
                    }
                    if let Some(arguments) = function.get("arguments") {
                        match arguments {
                            Value::String(text) => accum.arguments.push_str(text),
                            other => accum.arguments.push_str(&other.to_string()),
                        }
                    }
                }
            }
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(ProviderError::cancelled());
    }
    if !saw_done {
        return Err(ProviderError::stream("stream ended before [DONE]"));
    }

    let calls: Vec<ToolCall> = calls
        .into_iter()
        .enumerate()
        .filter(|(_, accum)| !accum.name.is_empty() || !accum.arguments.is_empty())
        .map(|(index, accum)| ToolCall {
            id: accum.id.unwrap_or_else(|| format!("call_{index}")),
            kind: "function".into(),
            function: FunctionCall {
                name: accum.name,
                arguments: Value::String(accum.arguments),
            },
        })
        .collect();

    let content = if content.is_empty() && !calls.is_empty() {
        None
    } else {
        Some(content)
    };
    Ok(ChatResponse {
        message: Message::assistant(content, if calls.is_empty() { None } else { Some(calls) }),
        usage,
        stop_reason: normalize_stop_reason(finish_reason.as_deref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ErrorKind, ToolFunction, ToolSpec,
    };
    use std::io::BufReader;

    fn sample_request<'a>(
        messages: &'a [Message],
        tools: &'a [ToolSpec],
        stream: bool,
        cancel: &'a AtomicBool,
    ) -> ChatRequest<'a> {
        ChatRequest {
            model: "m",
            messages,
            tools,
            stream,
            max_tokens: Some(128),
            cancel,
        }
    }

    fn mini_tool_spec() -> ToolSpec {
        ToolSpec {
            kind: "function",
            function: ToolFunction {
                name: "read".into(),
                description: "read a file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            },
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
    fn body_never_contains_a_system_role_or_field() {
        let cancel = AtomicBool::new(false);
        let messages = vec![Message::user("hi")];
        let tools = vec![mini_tool_spec()];
        let request = sample_request(&messages, &tools, false, &cancel);
        let body = build_body(&request);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert!(value.get("system").is_none());
        assert_eq!(value["messages"][0]["role"], "user");
        assert!(value["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["role"] != "system"));
    }

    #[test]
    fn stream_body_requests_usage_and_non_stream_does_not() {
        let cancel = AtomicBool::new(false);
        let messages = vec![Message::user("hi")];

        let stream_request = sample_request(&messages, &[], true, &cancel);
        let stream_body: Value = serde_json::from_str(&build_body(&stream_request)).unwrap();
        assert_eq!(stream_body["stream"], true);
        assert_eq!(stream_body["stream_options"]["include_usage"], true);

        let plain_request = sample_request(&messages, &[], false, &cancel);
        let plain_body: Value = serde_json::from_str(&build_body(&plain_request)).unwrap();
        assert_eq!(plain_body["stream"], false);
        assert!(plain_body.get("stream_options").is_none());
    }

    #[test]
    fn body_serializes_tool_arguments_as_json_text() {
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
            Message::tool("call_1", "contents"),
        ];
        let request = sample_request(&messages, &[], false, &cancel);
        let body: Value = serde_json::from_str(&build_body(&request)).unwrap();
        assert!(body["messages"][1]["content"].is_null());
        assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(body["messages"][1]["tool_calls"][0]["type"], "function");
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"a.txt"}"#
        );
        assert_eq!(body["messages"][2]["role"], "tool");
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
    }

    #[test]
    fn parse_non_stream_usage_stop_reason_and_tool_calls() {
        let value = json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_7",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 22, "total_tokens": 33}
        });
        let response = parse_completion(&value).unwrap();
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 11,
                output_tokens: 22
            }
        );
        assert_eq!(response.stop_reason, "tool_calls");
        assert_eq!(response.message.role, "assistant");
        assert!(response.message.content.is_none());
        let calls = response.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_7");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(
            calls[0].function.arguments_json().unwrap()["path"],
            "a.txt"
        );
    }

    #[test]
    fn parse_non_stream_defaults_stop_and_usage() {
        let value = json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello"}
            }]
        });
        let response = parse_completion(&value).unwrap();
        assert_eq!(response.stop_reason, "stop");
        assert_eq!(response.usage, Usage::default());
        assert_eq!(response.message.content.as_deref(), Some("hello"));
        assert!(response.message.tool_calls.is_none());

        let length = json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "cut"},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let response = parse_completion(&length).unwrap();
        assert_eq!(response.stop_reason, "length");
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 3,
                output_tokens: 4
            }
        );

        let filter = json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": ""},
                "finish_reason": "content_filter"
            }]
        });
        assert_eq!(
            parse_completion(&filter).unwrap().stop_reason,
            "content_filter"
        );
    }

    #[test]
    fn parse_non_stream_error_payload_and_missing_choices_are_invalid() {
        let error = parse_completion(&json!({"error": {"message": "bad key"}})).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("bad key"), "error: {error}");

        let missing = parse_completion(&json!({"choices": []})).unwrap_err();
        assert_eq!(missing.kind, ErrorKind::Invalid);
        assert!(missing.to_string().contains("choices[0].message"));
    }

    #[test]
    fn parse_non_stream_error_payload_redacts_secrets() {
        let error = parse_completion(&json!({
            "error": {"message": "bad key", "api_key": "sk-proj-abcdefgh123456"}
        }))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("bad key"), "error: {error}");
        assert!(
            !error.to_string().contains("abcdefgh123456"),
            "error: {error}"
        );
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn parse_non_stream_missing_choices_echo_is_redacted() {
        let error =
            parse_completion(&json!({"api_key": "sk-abcdefgh1234567890"})).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert!(error.to_string().contains("choices[0].message"), "error: {error}");
        assert!(!error.to_string().contains("abcdefgh"), "error: {error}");
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn parse_stream_text_usage_and_stop_reason() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":5,\"total_tokens\":14}}\n\n",
            "data: [DONE]\n\n",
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
                input_tokens: 9,
                output_tokens: 5
            }
        );
        assert_eq!(response.stop_reason, "stop");
    }

    #[test]
    fn parse_stream_assembles_tool_calls_with_usage_and_tool_stop_reason() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"calling\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_7\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x.txt\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":6}}\n\n",
            "data: [DONE]\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, events) = collect(body, &cancel);
        let response = result.unwrap();
        assert_eq!(text_deltas(&events), vec!["calling"]);
        assert_eq!(response.message.content.as_deref(), Some("calling"));
        let calls = response.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_7");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(
            calls[0].function.arguments_json().unwrap(),
            json!({"path": "x.txt"})
        );
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 20,
                output_tokens: 6
            }
        );
        assert_eq!(response.stop_reason, "tool_calls");
    }

    #[test]
    fn parse_stream_tool_only_response_has_no_content() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let response = result.unwrap();
        assert!(response.message.content.is_none());
        assert_eq!(response.stop_reason, "stop");
    }

    #[test]
    fn stream_missing_done_marker_is_a_stream_error() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("[DONE]"), "error: {error}");
    }

    #[test]
    fn stream_malformed_sse_json_is_a_stream_error() {
        let body = "data: {not json}\n\ndata: [DONE]\n\n";
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("invalid SSE JSON"), "error: {error}");
        assert!(error.to_string().contains("{not json"), "error: {error}");
    }

    #[test]
    fn stream_error_payload_is_a_stream_error() {
        let body = concat!(
            "data: {\"error\":{\"message\":\"overloaded\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("overloaded"), "error: {error}");
    }

    #[test]
    fn stream_malformed_sse_raw_is_redacted() {
        let body = "data: {not json api_key=topsecret123}\n\ndata: [DONE]\n\n";
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("invalid SSE JSON"), "error: {error}");
        assert!(!error.to_string().contains("topsecret123"), "error: {error}");
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn stream_error_payload_redacts_secrets() {
        let body = concat!(
            "data: {\"error\":{\"message\":\"overloaded\",\"api_key\":\"sk-abcdefgh1234567890\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let cancel = AtomicBool::new(false);
        let (result, _) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Stream);
        assert!(error.to_string().contains("overloaded"), "error: {error}");
        assert!(!error.to_string().contains("abcdefgh"), "error: {error}");
        assert!(error.to_string().contains("[REDACTED]"), "error: {error}");
    }

    #[test]
    fn cancel_flag_cancels_stream_and_returns_exact_cancelled_display() {
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
        let cancel = AtomicBool::new(true);
        let (result, events) = collect(body, &cancel);
        let error = result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.to_string(), "cancelled");
        assert!(events.is_empty());
    }

    #[test]
    fn cancel_flag_short_circuits_before_network() {
        // Port 1 is never contacted: the cancel flag is checked first.
        let provider = OpenAiProvider::new("http://127.0.0.1:1/v1", None);
        let cancel = AtomicBool::new(true);
        let messages = vec![Message::user("hi")];
        let request = sample_request(&messages, &[], false, &cancel);
        let error = provider.chat(request, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.to_string(), "cancelled");
    }

    #[test]
    fn system_role_is_rejected_before_network() {
        let provider = OpenAiProvider::new("http://127.0.0.1:1/v1", None);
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
    fn endpoint_appends_chat_completions() {
        assert_eq!(
            OpenAiProvider::new("https://api.deepseek.com/v1/", None).endpoint(),
            "https://api.deepseek.com/v1/chat/completions"
        );
    }

    #[test]
    fn transport_error_redacts_url_userinfo() {
        // Port 1 refuses immediately, so this never leaves loopback.
        let provider = OpenAiProvider::new(
            "http://user:supersecret@127.0.0.1:1/v1",
            Some("sk-test-abcdefgh123456".into()),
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
