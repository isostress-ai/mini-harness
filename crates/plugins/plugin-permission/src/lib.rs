//! `plugin-permission` — confirmation gate for selected tools.
//!
//! Subscribes to `tool_call`: tools listed in `allow` pass silently, tools
//! listed in `ask` require `ui.confirm` (fail-closed when the user declines or
//! no UI is available), and every other tool passes untouched.

use mini_harness_plugin_sdk::{run as sdk_run, Ctx, EventOutcome, Host, Init, InitReply, Plugin};
use serde_json::{json, Value};

const DEFAULT_ASK: &[&str] = &["bash", "write", "edit"];
const SUMMARY_MAX_CHARS: usize = 300;
const DENY_REASON: &str = "denied by permission plugin (user declined)";

/// Permission policy settings (`ask`, `allow`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionSettings {
    pub ask: Vec<String>,
    pub allow: Vec<String>,
}

impl PermissionSettings {
    /// Read the settings from `initialize`. A missing or non-array `ask` falls
    /// back to the default list (`bash`, `write`, `edit`); a missing or
    /// non-array `allow` falls back to empty. An explicitly empty array is
    /// respected rather than replaced by the default.
    pub fn from_init(init: &Init) -> Self {
        Self {
            ask: string_list_setting(init, "ask", DEFAULT_ASK),
            allow: string_list_setting(init, "allow", &[]),
        }
    }
}

fn string_list_setting(init: &Init, key: &str, default: &[&str]) -> Vec<String> {
    match init.settings().get(key) {
        Some(Value::Array(_)) => init.setting_string_array(key),
        _ => default.iter().map(|s| s.to_string()).collect(),
    }
}

/// Policy class for one tool name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Explicitly allowed; never prompts.
    Allow,
    /// Must be confirmed via `ui.confirm` before running.
    Ask,
    /// Not mentioned in either list; passes untouched.
    None,
}

/// Classify a tool name. `allow` takes precedence over `ask` when a tool
/// appears in both lists.
pub fn classify(tool_name: &str, settings: &PermissionSettings) -> Class {
    if settings.allow.iter().any(|name| name == tool_name) {
        Class::Allow
    } else if settings.ask.iter().any(|name| name == tool_name) {
        Class::Ask
    } else {
        Class::None
    }
}

/// Serialize `input` as JSON and keep at most 300 characters (Unicode scalar
/// values, not bytes) for the confirmation prompt.
pub fn summarize_input(input: &Value) -> String {
    let text = serde_json::to_string(input).unwrap_or_else(|_| "null".to_string());
    text.chars().take(SUMMARY_MAX_CHARS).collect()
}

/// Title and summary passed to `ui.confirm` for an ask-listed tool.
pub fn confirm_prompt(tool_name: &str, input: &Value) -> (String, String) {
    (format!("允许执行 {tool_name}？"), summarize_input(input))
}

/// The `tool_call` result that blocks the tool after a decline (or when
/// confirmation could not be obtained).
pub fn denied() -> EventOutcome {
    EventOutcome::result(json!({
        "block": true,
        "reason": DENY_REASON,
    }))
}

#[derive(Default)]
struct PermissionPlugin {
    settings: PermissionSettings,
}

impl Plugin for PermissionPlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.settings = PermissionSettings::from_init(init);
        InitReply::new().event("tool_call")
    }

    fn event(&mut self, name: &str, event: &Value, _ctx: &Ctx, host: &Host) -> EventOutcome {
        if name != "tool_call" {
            return EventOutcome::none();
        }
        let tool_name = event.get("toolName").and_then(Value::as_str).unwrap_or("");
        match classify(tool_name, &self.settings) {
            Class::Allow | Class::None => EventOutcome::none(),
            Class::Ask => {
                let input = event.get("input").cloned().unwrap_or_else(|| json!({}));
                let (title, summary) = confirm_prompt(tool_name, &input);
                match host.ui_confirm(&title, Some(&summary)) {
                    Ok(true) => EventOutcome::none(),
                    // Declined, no UI (print/command modes), or any host error:
                    // fail closed and block the tool.
                    Ok(false) | Err(_) => denied(),
                }
            }
        }
    }
}

/// Binary entry point used by `mini-harness-ext permission`.
pub fn run() -> ! {
    sdk_run::<PermissionPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_with(settings: Value) -> Init {
        Init {
            protocol_version: 1,
            core_version: "0.1.0-alpha.1".into(),
            cwd: "work".into(),
            data_dir: "work/data".into(),
            session_id: "s1".into(),
            mode: "repl".into(),
            has_ui: true,
            settings,
        }
    }

    fn ctx() -> Ctx {
        Ctx {
            cwd: "work".into(),
            session_id: "s1".into(),
            data_dir: "work/data".into(),
            mode: "repl".into(),
        }
    }

    fn plugin_with(settings: Value) -> PermissionPlugin {
        let mut plugin = PermissionPlugin::default();
        plugin.initialize(&init_with(settings));
        plugin
    }

    fn tool_call(tool_name: &str, input: Value) -> Value {
        json!({
            "type": "tool_call",
            "toolCallId": "call-1",
            "toolName": tool_name,
            "input": input,
        })
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn assert_none(outcome: &EventOutcome) {
        assert_eq!(outcome.result, None);
        assert_eq!(outcome.patch, None);
    }

    fn assert_blocked(outcome: &EventOutcome) {
        assert_eq!(outcome.patch, None);
        assert_eq!(
            outcome.result,
            Some(json!({
                "block": true,
                "reason": "denied by permission plugin (user declined)",
            }))
        );
    }

    #[test]
    fn defaults_are_bash_write_edit_with_empty_allow() {
        let settings = PermissionSettings::from_init(&init_with(json!({})));
        assert_eq!(settings.ask, strings(&["bash", "write", "edit"]));
        assert!(settings.allow.is_empty());
    }

    #[test]
    fn settings_are_read_from_init() {
        let settings = PermissionSettings::from_init(&init_with(json!({
            "ask": ["bash", "custom"],
            "allow": ["read", "write"],
        })));
        assert_eq!(settings.ask, strings(&["bash", "custom"]));
        assert_eq!(settings.allow, strings(&["read", "write"]));

        // An explicit empty array is respected (no default substitution).
        let empty = PermissionSettings::from_init(&init_with(json!({"ask": []})));
        assert!(empty.ask.is_empty());

        // Non-array values fall back to the defaults.
        let malformed = PermissionSettings::from_init(&init_with(json!({
            "ask": "bash",
            "allow": null,
        })));
        assert_eq!(malformed.ask, strings(&["bash", "write", "edit"]));
        assert!(malformed.allow.is_empty());

        // Non-string entries inside an array are ignored.
        let mixed = PermissionSettings::from_init(&init_with(json!({
            "ask": ["bash", 7, null, "foo"],
        })));
        assert_eq!(mixed.ask, strings(&["bash", "foo"]));
    }

    #[test]
    fn classify_allow_wins_over_ask_and_unknown_is_none() {
        let settings = PermissionSettings {
            ask: strings(&["bash", "write"]),
            allow: strings(&["bash", "read"]),
        };
        assert_eq!(classify("bash", &settings), Class::Allow);
        assert_eq!(classify("read", &settings), Class::Allow);
        assert_eq!(classify("write", &settings), Class::Ask);
        assert_eq!(classify("ls", &settings), Class::None);
        assert_eq!(classify("", &settings), Class::None);
    }

    #[test]
    fn summarize_input_keeps_short_json_unchanged() {
        assert_eq!(
            summarize_input(&json!({"command": "ls -la"})),
            r#"{"command":"ls -la"}"#
        );
        assert_eq!(summarize_input(&json!({})), "{}");
        assert_eq!(summarize_input(&Value::Null), "null");
    }

    #[test]
    fn summarize_input_truncates_to_300_chars() {
        let input = json!({"content": "x".repeat(1000)});
        let full = serde_json::to_string(&input).unwrap();
        assert!(full.chars().count() > 300);
        let summary = summarize_input(&input);
        assert_eq!(summary.chars().count(), 300);
        assert_eq!(summary, full.chars().take(300).collect::<String>());
    }

    #[test]
    fn summarize_input_boundary_at_exactly_300_chars() {
        // `{"a":"` (6) + 292 + `"}` (2) = 300 characters: not truncated.
        let exact = json!({"a": "x".repeat(292)});
        let full = serde_json::to_string(&exact).unwrap();
        assert_eq!(full.chars().count(), 300);
        assert_eq!(summarize_input(&exact), full);

        // 301 characters: last character dropped.
        let one_over = json!({"a": "x".repeat(293)});
        let full_over = serde_json::to_string(&one_over).unwrap();
        assert_eq!(full_over.chars().count(), 301);
        let summary = summarize_input(&one_over);
        assert_eq!(summary.chars().count(), 300);
        assert_eq!(summary, full_over.chars().take(300).collect::<String>());
    }

    #[test]
    fn summarize_input_counts_unicode_characters_not_bytes() {
        let input = json!({"content": "中".repeat(400)});
        let full = serde_json::to_string(&input).unwrap();
        // `{"content":"` (12) + 400 + `"}` (2) = 414 characters.
        assert_eq!(full.chars().count(), 414);
        let summary = summarize_input(&input);
        assert_eq!(summary.chars().count(), 300);
        // 12 ASCII bytes + 288 three-byte characters = 876 bytes, far more than
        // 300 bytes but exactly 300 characters.
        assert_eq!(summary.len(), 876);
        assert!(summary.starts_with(r#"{"content":""#));
    }

    #[test]
    fn confirm_prompt_uses_chinese_title_and_300_char_summary() {
        let (title, summary) = confirm_prompt("bash", &json!({"command": "rm -rf tmp"}));
        assert_eq!(title, "允许执行 bash？");
        assert_eq!(summary, r#"{"command":"rm -rf tmp"}"#);

        let long_input = json!({"content": "y".repeat(500)});
        let (title, summary) = confirm_prompt("write", &long_input);
        assert_eq!(title, "允许执行 write？");
        assert_eq!(summary.chars().count(), 300);
    }

    #[test]
    fn allow_and_unlisted_tools_pass_without_confirm() {
        let mut plugin = plugin_with(json!({
            "ask": ["bash", "write", "edit"],
            "allow": ["read"],
        }));
        let host = Host::dummy();
        let ctx = ctx();

        // allow-listed tool: no confirm needed even though Host::dummy cannot confirm.
        let out = plugin.event(
            "tool_call",
            &tool_call("read", json!({"path": "a.txt"})),
            &ctx,
            &host,
        );
        assert_none(&out);

        // Unlisted tool: untouched.
        let out = plugin.event(
            "tool_call",
            &tool_call("ls", json!({"path": "."})),
            &ctx,
            &host,
        );
        assert_none(&out);
    }

    #[test]
    fn ask_tools_block_when_confirm_fails_fail_closed() {
        let mut plugin = plugin_with(json!({}));
        let host = Host::dummy(); // ui_confirm returns Err → fail closed
        let ctx = ctx();

        for tool in ["bash", "write", "edit"] {
            let out = plugin.event(
                "tool_call",
                &tool_call(tool, json!({"path": "x"})),
                &ctx,
                &host,
            );
            assert_blocked(&out);
        }
    }

    #[test]
    fn allow_overrides_ask_in_event_handler() {
        let mut plugin = plugin_with(json!({
            "ask": ["bash"],
            "allow": ["bash"],
        }));
        let host = Host::dummy();
        // Without the allow override this would have been blocked by the dummy
        // confirm failure; with it, the event passes silently.
        let out = plugin.event(
            "tool_call",
            &tool_call("bash", json!({"command": "ls"})),
            &ctx(),
            &host,
        );
        assert_none(&out);
    }

    #[test]
    fn custom_ask_list_controls_prompting() {
        let mut plugin = plugin_with(json!({"ask": ["foo"], "allow": []}));
        let host = Host::dummy();

        let out = plugin.event(
            "tool_call",
            &tool_call("bash", json!({"command": "ls"})),
            &ctx(),
            &host,
        );
        assert_none(&out);

        let out = plugin.event(
            "tool_call",
            &tool_call("foo", json!({"x": 1})),
            &ctx(),
            &host,
        );
        assert_blocked(&out);
    }

    #[test]
    fn missing_input_still_blocks_ask_tools() {
        let mut plugin = plugin_with(json!({}));
        let host = Host::dummy();
        let event = json!({
            "type": "tool_call",
            "toolCallId": "call-2",
            "toolName": "bash",
        });
        let out = plugin.event("tool_call", &event, &ctx(), &host);
        assert_blocked(&out);
        // The prompt helpers treat a missing input as `{}`.
        assert_eq!(confirm_prompt("bash", &json!({})).1, "{}");
    }

    #[test]
    fn non_tool_call_events_and_unknown_tools_are_ignored() {
        let mut plugin = plugin_with(json!({}));
        let host = Host::dummy();
        let ctx = ctx();

        let out = plugin.event(
            "tool_result",
            &json!({"type": "tool_result", "toolName": "bash", "content": "x"}),
            &ctx,
            &host,
        );
        assert_none(&out);

        let out = plugin.event(
            "tool_call",
            &json!({"type": "tool_call", "toolCallId": "c", "input": {}}),
            &ctx,
            &host,
        );
        assert_none(&out);
    }

    #[test]
    fn initialize_declares_only_tool_call_event() {
        let mut plugin = PermissionPlugin::default();
        let reply = plugin.initialize(&init_with(json!({})));
        assert_eq!(reply.events, vec!["tool_call"]);
        assert!(reply.tools.is_empty());
        assert!(reply.commands.is_empty());
        assert_eq!(plugin.settings.ask, strings(&["bash", "write", "edit"]));
    }
}
