//! Official mini-harness plugin `ctx-truncate`.
//!
//! Subscribes to `tool_result` events and truncates oversized tool output to
//! `maxChars` characters (counted as Unicode scalar values, not bytes),
//! appending a Chinese truncation notice and recording a `truncation` audit
//! event.

use mini_harness_plugin_sdk::{
    run as sdk_run, Ctx, EventOutcome, Host, Init, InitReply, Plugin,
};
use serde_json::{json, Value};

/// Default `maxChars` setting.
const DEFAULT_MAX_CHARS: u64 = 30_000;

/// Result of truncating one oversized tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Truncation {
    /// The replacement text (kept prefix + notice).
    text: String,
    /// Character count of the original content.
    original_chars: u64,
    /// Character count actually shown from the original content.
    shown_chars: u64,
}

/// Truncate `content` to at most `max_chars` characters when it exceeds the
/// limit; returns `None` when no truncation is needed.
fn truncate_content(content: &str, max_chars: u64) -> Option<Truncation> {
    let original_chars = content.chars().count();
    if original_chars as u64 <= max_chars {
        return None;
    }
    let limit = usize::try_from(max_chars).unwrap_or(usize::MAX);
    let kept: String = content.chars().take(limit).collect();
    let shown_chars = kept.chars().count() as u64;
    let text = format!(
        "{kept}\n\n[已截断：原始 {original_chars} 字符，显示前 {shown_chars} 字符]"
    );
    Some(Truncation {
        text,
        original_chars: original_chars as u64,
        shown_chars,
    })
}

#[derive(Debug, Clone)]
struct TruncatePlugin {
    max_chars: u64,
}

impl Default for TruncatePlugin {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_MAX_CHARS,
        }
    }
}

impl Plugin for TruncatePlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.max_chars = init.setting_u64("maxChars", DEFAULT_MAX_CHARS);
        InitReply::new().event("tool_result")
    }

    fn event(&mut self, name: &str, event: &Value, _ctx: &Ctx, host: &Host) -> EventOutcome {
        if name != "tool_result" {
            return EventOutcome::none();
        }
        // Missing or non-string `content` is not a valid tool_result payload.
        let Some(content) = event.get("content").and_then(Value::as_str) else {
            return EventOutcome::none();
        };
        let Some(truncation) = truncate_content(content, self.max_chars) else {
            return EventOutcome::none();
        };
        let tool_call_id = event
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tool_name = event
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("");
        host.audit_log_event(
            "truncation",
            &json!({
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "originalChars": truncation.original_chars,
                "shownChars": truncation.shown_chars,
            }),
        );
        EventOutcome::patch(json!({"content": truncation.text}))
    }
}

/// Binary entry point used by `mini-harness-ext ctx-truncate`.
pub fn run() -> ! {
    sdk_run::<TruncatePlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> Ctx {
        Ctx {
            cwd: "work".into(),
            session_id: "s1".into(),
            data_dir: "work/data".into(),
            mode: "repl".into(),
        }
    }

    #[test]
    fn under_limit_is_untouched() {
        assert_eq!(truncate_content("hello", 10), None);
    }

    #[test]
    fn exactly_at_limit_is_untouched() {
        assert_eq!(truncate_content("0123456789", 10), None);
    }

    #[test]
    fn over_limit_keeps_prefix_and_appends_notice() {
        let out = truncate_content("0123456789abc", 10).unwrap();
        assert_eq!(out.original_chars, 13);
        assert_eq!(out.shown_chars, 10);
        assert_eq!(out.text, "0123456789\n\n[已截断：原始 13 字符，显示前 10 字符]");
    }

    #[test]
    fn counts_cjk_characters_not_bytes() {
        // 6 characters, 18 bytes in UTF-8.
        let content = "中文测试内容";
        assert_eq!(content.len(), 18);
        assert_eq!(content.chars().count(), 6);
        // Byte-based logic would truncate; char-based logic must not.
        assert_eq!(truncate_content(content, 6), None);

        let out = truncate_content(content, 3).unwrap();
        assert_eq!(out.original_chars, 6);
        assert_eq!(out.shown_chars, 3);
        assert_eq!(out.text, "中文测\n\n[已截断：原始 6 字符，显示前 3 字符]");
    }

    #[test]
    fn truncation_never_splits_multibyte_characters() {
        let content = "a中b文c测d试";
        let out = truncate_content(content, 4).unwrap();
        assert_eq!(out.shown_chars, 4);
        assert!(out.text.starts_with("a中b文\n\n"));
    }

    #[test]
    fn zero_limit_shows_empty_prefix() {
        let out = truncate_content("abc", 0).unwrap();
        assert_eq!(out.original_chars, 3);
        assert_eq!(out.shown_chars, 0);
        assert_eq!(out.text, "\n\n[已截断：原始 3 字符，显示前 0 字符]");
    }

    #[test]
    fn initialize_declares_only_tool_result_event() {
        let mut plugin = TruncatePlugin::default();
        let init: Init = serde_json::from_value(json!({
            "protocolVersion": 1,
            "coreVersion": "0.2.0-alpha.1",
            "cwd": "work",
            "dataDir": "work/data",
            "sessionId": "s1",
            "mode": "repl",
            "hasUI": true,
            "settings": {"maxChars": 5}
        }))
        .unwrap();
        let reply = plugin.initialize(&init);
        assert!(reply.tools.is_empty());
        assert!(reply.commands.is_empty());
        assert_eq!(reply.events, vec!["tool_result"]);
        assert_eq!(plugin.max_chars, 5);
    }

    #[test]
    fn event_patches_oversized_content() {
        let mut plugin = TruncatePlugin {
            max_chars: 10,
        };
        let host = Host::dummy();
        let out = plugin.event(
            "tool_result",
            &json!({
                "type": "tool_result",
                "toolCallId": "c1",
                "toolName": "bash",
                "input": {"command": "echo hi"},
                "content": "0123456789abc",
                "isError": false
            }),
            &ctx(),
            &host,
        );
        assert_eq!(
            out.patch,
            Some(json!({"content": "0123456789\n\n[已截断：原始 13 字符，显示前 10 字符]"}))
        );
        assert!(out.result.is_none());
    }

    #[test]
    fn event_returns_none_for_short_content() {
        let mut plugin = TruncatePlugin {
            max_chars: 10,
        };
        let host = Host::dummy();
        let out = plugin.event(
            "tool_result",
            &json!({"content": "short", "toolCallId": "c1", "toolName": "bash"}),
            &ctx(),
            &host,
        );
        assert!(out.patch.is_none());
        assert!(out.result.is_none());
    }

    #[test]
    fn event_returns_none_for_missing_or_invalid_content() {
        let mut plugin = TruncatePlugin {
            max_chars: 2,
        };
        let host = Host::dummy();
        for event in [
            json!({"toolCallId": "c1", "toolName": "bash"}),
            json!({"content": null, "toolCallId": "c1", "toolName": "bash"}),
            json!({"content": 123, "toolCallId": "c1", "toolName": "bash"}),
            json!({"content": ["a"], "toolCallId": "c1", "toolName": "bash"}),
        ] {
            let out = plugin.event("tool_result", &event, &ctx(), &host);
            assert!(out.patch.is_none(), "event: {event}");
            assert!(out.result.is_none(), "event: {event}");
        }
    }

    #[test]
    fn event_ignores_other_events() {
        let mut plugin = TruncatePlugin {
            max_chars: 2,
        };
        let host = Host::dummy();
        let out = plugin.event(
            "message_end",
            &json!({"content": "oversized content"}),
            &ctx(),
            &host,
        );
        assert!(out.patch.is_none());
        assert!(out.result.is_none());
    }
}
