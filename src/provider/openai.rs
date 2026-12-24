//! OpenAI-compatible chat completions transport (DeepSeek serves the same
//! shape). Supports streaming SSE assembly and non-streaming responses.

use super::{
    chat_completions_url, reject_system_roles, truncate, ChatRequest, FunctionCall, Message,
    Provider, StreamEvent, ToolCall,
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

    fn post(&self, body: &str, stream: bool) -> Result<ureq::Response, String> {
        let mut request = ureq::post(&self.endpoint).timeout(self.timeout);
        if let Some(key) = &self.api_key {
            request = request.set("Authorization", &format!("Bearer {key}"));
        }
        request = request.set("Content-Type", "application/json");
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

impl Provider for OpenAiProvider {
    fn chat(
        &self,
        request: ChatRequest<'_>,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<Message, String> {
        reject_system_roles(request.messages)?;
        let body = build_body(&request);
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

fn build_body(request: &ChatRequest<'_>) -> String {
    let messages: Vec<Value> = request.messages.iter().map(wire_message).collect();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": request.stream,
    });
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

fn parse_completion(value: &Value) -> Result<Message, String> {
    if let Some(error) = value.get("error") {
        return Err(format!(
            "API error: {}",
            truncate(&error.to_string(), 2000)
        ));
    }
    let message = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| {
            format!(
                "response has no choices[0].message: {}",
                truncate(&value.to_string(), 1000)
            )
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
    Ok(Message::assistant(
        content,
        if calls.is_empty() { None } else { Some(calls) },
    ))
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
) -> Result<Message, String> {
    let reader = response.into_reader();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut content = String::new();
    let mut calls: Vec<CallAccum> = Vec::new();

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
        if data == "[DONE]" {
            break;
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| format!("invalid SSE JSON: {error}; raw: {}", truncate(data, 400)))?;
        if let Some(error) = value.get("error") {
            return Err(format!(
                "API error: {}",
                truncate(&error.to_string(), 2000)
            ));
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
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
    Ok(Message::assistant(
        content,
        if calls.is_empty() { None } else { Some(calls) },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_never_contains_a_system_role_or_field() {
        let cancel = AtomicBool::new(false);
        let messages = vec![Message::user("hi")];
        let tools = vec![mini_tool_spec()];
        let request = ChatRequest {
            model: "m",
            messages: &messages,
            tools: &tools,
            stream: false,
            max_tokens: Some(128),
            cancel: &cancel,
        };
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

    fn mini_tool_spec() -> super::super::ToolSpec {
        super::super::ToolSpec {
            kind: "function",
            function: super::super::ToolFunction {
                name: "read".into(),
                description: "read a file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            },
        }
    }
}
