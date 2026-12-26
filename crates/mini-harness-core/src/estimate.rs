//! Rough token estimation for context-window usage reporting.
//!
//! The estimate intentionally matches `mini-harness-report`:
//! `ceil((chars(json(messages)) + chars(json(tools))) / 4)`, never lower than
//! the last reported input-token count.

use mini_harness_provider::Message;
use serde_json::{json, Value};

/// Default context window when neither the CLI nor `data/config.json` sets one.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// Character count of the compact JSON encoding of `value`.
pub fn json_chars(value: &Value) -> u64 {
    serde_json::to_string(value)
        .map(|text| text.chars().count() as u64)
        .unwrap_or(0)
}

/// Estimate tokens from rendered messages and tool specs.
pub fn estimate_tokens(messages: &[Message], tools: &[Value], last_input_tokens: Option<u64>) -> u64 {
    let messages_value = serde_json::to_value(messages).unwrap_or(Value::Null);
    let tools_value = Value::Array(tools.to_vec());
    let estimated = (json_chars(&messages_value) + json_chars(&tools_value)).div_ceil(4);
    estimated.max(last_input_tokens.unwrap_or(0))
}

/// Build the `usage` object used by context events and host methods:
/// `{tokens, contextWindow, percent}`.
pub fn usage_value(
    messages: &[Message],
    tools: &[Value],
    last_input_tokens: Option<u64>,
    context_window: u64,
) -> Value {
    let tokens = estimate_tokens(messages, tools, last_input_tokens);
    let percent = if context_window > 0 {
        tokens as f64 * 100.0 / context_window as f64
    } else {
        0.0
    };
    json!({
        "tokens": tokens,
        "contextWindow": context_window,
        "percent": percent,
    })
}
