//! Official mini-harness plugin `ctx-summary`.
//!
//! Automatically summarizes older messages when context usage crosses
//! `thresholdPercent`, and exposes the `/compact [instructions]` command.
//! Compaction itself is applied by the kernel through `host.session_compact`;
//! this plugin only decides the cut point and produces the summary.

use mini_harness_plugin_sdk::{
    run as sdk_run, CommandCall, CommandDef, ContextSnapshot, Ctx, EventOutcome, Host, HostError,
    Init, InitReply, LlmMessage, LlmResponse, Plugin,
};
use serde_json::Value;

const DEFAULT_THRESHOLD_PERCENT: f64 = 80.0;
const DEFAULT_KEEP_RECENT_MESSAGES: u64 = 6;
const DEFAULT_SUMMARY_MAX_TOKENS: u64 = 1024;

/// Maximum characters kept from one message line when building the summary
/// input.
const MAX_LINE_CHARS: usize = 4000;
/// Maximum characters kept from the whole conversation excerpt.
const MAX_HISTORY_CHARS: usize = 20000;

const COMPACT_DESCRIPTION: &str = "Summarize older messages and compact the context";

/// Settings relevant to compaction.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SummaryConfig {
    threshold_percent: f64,
    keep_recent: u64,
    summary_max_tokens: u64,
}

/// Find the cut point `k` for `messages` / `seqs` (equal length), compressing
/// `messages[0..k]` and keeping `messages[k..]`.
///
/// Rules:
/// * `messages.len() <= keep_recent + 1` → no cut.
/// * A candidate `i` must satisfy `i >= 1`, `seqs[i].is_some()` and
///   `messages[i]["role"] == "user"`.
/// * Prefer the smallest candidate `i` with `i >= messages.len() - keep_recent`.
/// * Otherwise take the last candidate overall.
/// * No candidate → no cut.
fn find_cut(messages: &[Value], seqs: &[Option<u64>], keep_recent: u64) -> Option<usize> {
    let len = messages.len();
    if len as u64 <= keep_recent.saturating_add(1) {
        return None;
    }
    let is_candidate = |i: usize| -> bool {
        i >= 1
            && seqs.get(i).copied().flatten().is_some()
            && messages
                .get(i)
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("user")
    };
    let keep = usize::try_from(keep_recent).unwrap_or(usize::MAX);
    let window_start = len.saturating_sub(keep);
    if let Some(i) = (window_start..len).find(|&i| is_candidate(i)) {
        return Some(i);
    }
    (1..len).rev().find(|&i| is_candidate(i))
}

/// Pad or truncate `seqs` so it is aligned with `messages`.
fn normalize_seqs(mut seqs: Vec<Option<u64>>, len: usize) -> Vec<Option<u64>> {
    seqs.resize(len, None);
    seqs.truncate(len);
    seqs
}

/// Parse the `messageSeqs` field of a `context` event, aligned with `len`
/// messages; non-numeric / null entries become `None`.
fn parse_event_seqs(event: &Value, len: usize) -> Vec<Option<u64>> {
    let parsed: Vec<Option<u64>> = event
        .get("messageSeqs")
        .and_then(Value::as_array)
        .map(|values| values.iter().map(Value::as_u64).collect())
        .unwrap_or_default();
    normalize_seqs(parsed, len)
}

fn all_seqs_none(seqs: &[Option<u64>]) -> bool {
    seqs.iter().all(Option::is_none)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Render `messages[0..k]` as `[mNNNNN] role: content` lines (4000 chars cap
/// per line, 20000 cap for the joined excerpt).
fn format_history(messages: &[Value], seqs: &[Option<u64>], k: usize) -> String {
    let end = k.min(messages.len());
    let mut lines: Vec<String> = Vec::with_capacity(end);
    for (i, message) in messages.iter().enumerate().take(end) {
        let label = match seqs.get(i).copied().flatten() {
            Some(seq) => format!("m{seq:05}"),
            None => "?".to_string(),
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let content = message.get("content").and_then(Value::as_str).unwrap_or("");
        let line = format!("[{label}] {role}: {content}");
        lines.push(truncate_chars(&line, MAX_LINE_CHARS));
    }
    let joined = lines.join("\n");
    truncate_chars(&joined, MAX_HISTORY_CHARS)
}

fn summary_instruction(summary_max_tokens: u64) -> String {
    format!(
        "You are compacting an older portion of a coding-agent conversation into a concise summary.\n\
         Read the conversation excerpt below and write a summary that preserves:\n\
         - the user's goals and explicit requirements;\n\
         - decisions made and the reasons behind them;\n\
         - files changed, with exact paths;\n\
         - verbatim error messages (do not paraphrase them);\n\
         - remaining work and open questions.\n\
         Write only the summary itself: no greeting, no preamble, no closing remarks.\n\
         Do not invent details that are not in the excerpt. Keep the summary under about {summary_max_tokens} tokens.\n"
    )
}

/// Build the full summary prompt: English instructions, the formatted history
/// excerpt, and optional user instructions (from `/compact <args>`).
fn build_prompt(
    messages: &[Value],
    seqs: &[Option<u64>],
    k: usize,
    summary_max_tokens: u64,
    user_instructions: Option<&str>,
) -> String {
    let mut prompt = String::new();
    prompt.push_str(&summary_instruction(summary_max_tokens));
    prompt.push_str("\nConversation excerpt:\n");
    prompt.push_str(&format_history(messages, seqs, k));
    if let Some(instructions) = user_instructions {
        let instructions = instructions.trim();
        if !instructions.is_empty() {
            prompt.push_str("\n\nUser instructions: ");
            prompt.push_str(instructions);
        }
    }
    prompt
}

fn max_tokens_arg(config: &SummaryConfig) -> Option<u32> {
    Some(u32::try_from(config.summary_max_tokens).unwrap_or(u32::MAX))
}

// ---------------------------------------------------------------------------
// Host abstraction (lets tests observe host calls without a kernel)
// ---------------------------------------------------------------------------

trait SummaryHost {
    fn llm_complete(
        &self,
        purpose: &str,
        messages: &[LlmMessage],
        max_tokens: Option<u32>,
    ) -> Result<LlmResponse, HostError>;
    fn session_compact(&self, summary: &str, kept_from_seq: u64) -> Result<(), HostError>;
    fn ui_notify(&self, message: &str, level: Option<&str>);
    fn get_context(&self) -> Result<ContextSnapshot, HostError>;
}

impl SummaryHost for Host {
    fn llm_complete(
        &self,
        purpose: &str,
        messages: &[LlmMessage],
        max_tokens: Option<u32>,
    ) -> Result<LlmResponse, HostError> {
        Host::llm_complete(self, purpose, messages, max_tokens)
    }

    fn session_compact(&self, summary: &str, kept_from_seq: u64) -> Result<(), HostError> {
        Host::session_compact(self, summary, kept_from_seq)
    }

    fn ui_notify(&self, message: &str, level: Option<&str>) {
        Host::ui_notify(self, message, level)
    }

    fn get_context(&self) -> Result<ContextSnapshot, HostError> {
        Host::get_context(self)
    }
}

// ---------------------------------------------------------------------------
// Event / command handling
// ---------------------------------------------------------------------------

fn handle_context_event<H: SummaryHost>(
    config: &SummaryConfig,
    event: &Value,
    host: &H,
) -> EventOutcome {
    let percent = event
        .get("usage")
        .and_then(|usage| usage.get("percent"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if percent < config.threshold_percent {
        return EventOutcome::none();
    }
    let Some(messages) = event.get("messages").and_then(Value::as_array) else {
        return EventOutcome::none();
    };
    let seqs = parse_event_seqs(event, messages.len());

    let Some(k) = find_cut(messages, &seqs, config.keep_recent) else {
        if messages.len() as u64 > config.keep_recent.saturating_add(1) && all_seqs_none(&seqs) {
            host.ui_notify("当前上下文由 ctx-compress 改写，无法自动压缩", None);
        }
        return EventOutcome::none();
    };

    let prompt = build_prompt(messages, &seqs, k, config.summary_max_tokens, None);
    let response = match host.llm_complete(
        "compact",
        &[LlmMessage::user(prompt)],
        max_tokens_arg(config),
    ) {
        Ok(response) => response,
        Err(err) => {
            host.ui_notify(&format!("上下文压缩失败：{err}"), Some("warn"));
            return EventOutcome::none();
        }
    };
    let summary = response.text.trim();
    if summary.is_empty() {
        host.ui_notify("上下文压缩失败：模型返回空摘要", Some("warn"));
        return EventOutcome::none();
    }
    let kept_seq = seqs[k].expect("cut point always has a sequence number");
    if let Err(err) = host.session_compact(summary, kept_seq) {
        host.ui_notify(&format!("上下文压缩失败：{err}"), Some("warn"));
        return EventOutcome::none();
    }
    host.ui_notify(
        &format!(
            "上下文已压缩：{} 条旧消息 → 摘要（保留最近 {} 条）",
            k,
            messages.len() - k
        ),
        None,
    );
    EventOutcome::none()
}

fn handle_compact_command<H: SummaryHost>(
    config: &SummaryConfig,
    args: &str,
    host: &H,
) -> Result<(), String> {
    let snapshot = match host.get_context() {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let message = format!("上下文压缩失败：{err}");
            host.ui_notify(&message, Some("warn"));
            return Err(message);
        }
    };
    let messages = &snapshot.messages;
    let seqs = normalize_seqs(snapshot.message_seqs, messages.len());

    let Some(k) = find_cut(messages, &seqs, config.keep_recent) else {
        if !messages.is_empty() && all_seqs_none(&seqs) {
            host.ui_notify("当前上下文由 ctx-compress 改写，无法自动压缩", None);
        } else {
            host.ui_notify("没有可压缩的对话", None);
        }
        return Ok(());
    };

    let instructions = args.trim();
    let prompt = build_prompt(
        messages,
        &seqs,
        k,
        config.summary_max_tokens,
        if instructions.is_empty() {
            None
        } else {
            Some(instructions)
        },
    );
    let response = match host.llm_complete(
        "compact",
        &[LlmMessage::user(prompt)],
        max_tokens_arg(config),
    ) {
        Ok(response) => response,
        Err(err) => {
            let message = format!("上下文压缩失败：{err}");
            host.ui_notify(&message, Some("warn"));
            return Err(message);
        }
    };
    let summary = response.text.trim();
    if summary.is_empty() {
        let message = "上下文压缩失败：模型返回空摘要".to_string();
        host.ui_notify(&message, Some("warn"));
        return Err(message);
    }
    let kept_seq = seqs[k].expect("cut point always has a sequence number");
    if let Err(err) = host.session_compact(summary, kept_seq) {
        let message = format!("上下文压缩失败：{err}");
        host.ui_notify(&message, Some("warn"));
        return Err(message);
    }
    host.ui_notify(
        &format!(
            "上下文已压缩：{} 条旧消息 → 摘要（保留最近 {} 条）",
            k,
            messages.len() - k
        ),
        None,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SummaryPlugin {
    config: SummaryConfig,
    /// Saved from `initialize`; `command.run` carries no `Ctx`.
    #[allow(dead_code)]
    data_dir: String,
    #[allow(dead_code)]
    session_id: String,
}

impl Default for SummaryPlugin {
    fn default() -> Self {
        Self {
            config: SummaryConfig {
                threshold_percent: DEFAULT_THRESHOLD_PERCENT,
                keep_recent: DEFAULT_KEEP_RECENT_MESSAGES,
                summary_max_tokens: DEFAULT_SUMMARY_MAX_TOKENS,
            },
            data_dir: String::new(),
            session_id: String::new(),
        }
    }
}

impl Plugin for SummaryPlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.config = SummaryConfig {
            threshold_percent: init.setting_f64("thresholdPercent", DEFAULT_THRESHOLD_PERCENT),
            keep_recent: init.setting_u64("keepRecentMessages", DEFAULT_KEEP_RECENT_MESSAGES),
            summary_max_tokens: init.setting_u64("summaryMaxTokens", DEFAULT_SUMMARY_MAX_TOKENS),
        };
        self.data_dir = init.data_dir.clone();
        self.session_id = init.session_id.clone();
        InitReply::new()
            .command(CommandDef::new("compact", COMPACT_DESCRIPTION))
            .event("context")
    }

    fn command(&mut self, cmd: CommandCall, host: &Host) -> Result<(), String> {
        if cmd.name != "compact" {
            return Err(format!("unknown command: {}", cmd.name));
        }
        handle_compact_command(&self.config, &cmd.args, host)
    }

    fn event(&mut self, name: &str, event: &Value, _ctx: &Ctx, host: &Host) -> EventOutcome {
        if name != "context" {
            return EventOutcome::none();
        }
        handle_context_event(&self.config, event, host)
    }
}

/// Binary entry point used by `mini-harness-ext ctx-summary`.
pub fn run() -> ! {
    sdk_run::<SummaryPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::ContextUsage;
    use serde_json::json;
    use std::cell::RefCell;

    // ---- helpers ---------------------------------------------------------

    fn user(content: &str) -> Value {
        json!({"role": "user", "content": content})
    }

    fn assistant(content: &str) -> Value {
        json!({"role": "assistant", "content": content})
    }

    fn all_some(start: u64, len: usize) -> Vec<Option<u64>> {
        (start..start + len as u64).map(Some).collect()
    }

    fn cfg(threshold: f64, keep_recent: u64, max_tokens: u64) -> SummaryConfig {
        SummaryConfig {
            threshold_percent: threshold,
            keep_recent,
            summary_max_tokens: max_tokens,
        }
    }

    fn context_event(messages: Vec<Value>, seqs: Vec<Option<u64>>, percent: f64) -> Value {
        json!({
            "type": "context",
            "messages": messages,
            "messageSeqs": seqs,
            "usage": {"tokens": 100, "contextWindow": 1000, "percent": percent}
        })
    }

    fn snapshot(
        messages: Vec<Value>,
        seqs: Vec<Option<u64>>,
        percent: f64,
    ) -> ContextSnapshot {
        ContextSnapshot {
            messages,
            message_seqs: seqs,
            usage: ContextUsage {
                tokens: 100,
                context_window: 1000,
                percent,
            },
        }
    }

    fn llm_ok(text: &str) -> Result<LlmResponse, HostError> {
        Ok(LlmResponse {
            text: text.to_string(),
            usage: None,
        })
    }

    fn init_json(settings: Value) -> Init {
        serde_json::from_value(json!({
            "protocolVersion": 1,
            "coreVersion": "0.2.0-alpha.1",
            "cwd": "work",
            "dataDir": "work/data",
            "sessionId": "sess-1",
            "mode": "repl",
            "hasUI": true,
            "settings": settings
        }))
        .unwrap()
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Llm {
            purpose: String,
            messages: Vec<LlmMessage>,
            max_tokens: Option<u32>,
        },
        Compact {
            summary: String,
            kept_from_seq: u64,
        },
        Notify {
            message: String,
            level: Option<String>,
        },
        GetContext,
    }

    struct MockHost {
        calls: RefCell<Vec<Call>>,
        llm: RefCell<Option<Result<LlmResponse, HostError>>>,
        compact: RefCell<Option<Result<(), HostError>>>,
        context: RefCell<Option<Result<ContextSnapshot, HostError>>>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                llm: RefCell::new(None),
                compact: RefCell::new(None),
                context: RefCell::new(None),
            }
        }

        fn with_llm(self, result: Result<LlmResponse, HostError>) -> Self {
            *self.llm.borrow_mut() = Some(result);
            self
        }

        fn with_compact(self, result: Result<(), HostError>) -> Self {
            *self.compact.borrow_mut() = Some(result);
            self
        }

        fn with_context(self, result: Result<ContextSnapshot, HostError>) -> Self {
            *self.context.borrow_mut() = Some(result);
            self
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl SummaryHost for MockHost {
        fn llm_complete(
            &self,
            purpose: &str,
            messages: &[LlmMessage],
            max_tokens: Option<u32>,
        ) -> Result<LlmResponse, HostError> {
            self.calls.borrow_mut().push(Call::Llm {
                purpose: purpose.to_string(),
                messages: messages.to_vec(),
                max_tokens,
            });
            self.llm
                .borrow()
                .clone()
                .unwrap_or_else(|| Err(HostError::new(-32002, "no host connection")))
        }

        fn session_compact(&self, summary: &str, kept_from_seq: u64) -> Result<(), HostError> {
            self.calls.borrow_mut().push(Call::Compact {
                summary: summary.to_string(),
                kept_from_seq,
            });
            self.compact
                .borrow()
                .clone()
                .unwrap_or_else(|| Err(HostError::new(-32002, "no host connection")))
        }

        fn ui_notify(&self, message: &str, level: Option<&str>) {
            self.calls.borrow_mut().push(Call::Notify {
                message: message.to_string(),
                level: level.map(str::to_string),
            });
        }

        fn get_context(&self) -> Result<ContextSnapshot, HostError> {
            self.calls.borrow_mut().push(Call::GetContext);
            self.context
                .borrow()
                .clone()
                .unwrap_or_else(|| Err(HostError::new(-32002, "no host connection")))
        }
    }

    fn notify(message: &str, level: Option<&str>) -> Call {
        Call::Notify {
            message: message.to_string(),
            level: level.map(str::to_string),
        }
    }

    // ---- cut point rules -------------------------------------------------

    #[test]
    fn picks_earliest_candidate_inside_window() {
        // len=8, keep=3 → window starts at 5. Users at 0,2,4,5,6; only 5,6∈window.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            user("u2"),
            assistant("a3"),
            user("u4"),
            user("u5"),
            user("u6"),
            assistant("a7"),
        ];
        let seqs = all_some(1, 8);
        assert_eq!(find_cut(&messages, &seqs, 3), Some(5));
    }

    #[test]
    fn window_candidate_requires_seq_and_user_role() {
        // len=8, keep=3 → window [5,8). index 5 is a user with null seq, index 6
        // is a user with a seq; index 7 is assistant. Must skip 5.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            user("u2"),
            assistant("a3"),
            user("u4"),
            user("u5"),
            user("u6"),
            assistant("a7"),
        ];
        let mut seqs = all_some(1, 8);
        seqs[5] = None;
        assert_eq!(find_cut(&messages, &seqs, 3), Some(6));
    }

    #[test]
    fn falls_back_to_last_candidate_when_window_has_none() {
        // len=8, keep=3 → window [5,8) all assistant. Last eligible user is 4.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            user("u2"),
            assistant("a3"),
            user("u4"),
            assistant("a5"),
            assistant("a6"),
            assistant("a7"),
        ];
        let seqs = all_some(1, 8);
        assert_eq!(find_cut(&messages, &seqs, 3), Some(4));
    }

    #[test]
    fn fallback_skips_candidates_with_null_seq() {
        // Users at 1,2,3; window [5,8) has none. seqs[1]=None, seqs[2]=Some,
        // seqs[3]=Some → last eligible is 3.
        let messages = vec![
            user("u0"),
            user("u1"),
            user("u2"),
            user("u3"),
            assistant("a4"),
            assistant("a5"),
            assistant("a6"),
            assistant("a7"),
        ];
        let mut seqs = all_some(1, 8);
        seqs[1] = None;
        assert_eq!(find_cut(&messages, &seqs, 3), Some(3));
    }

    #[test]
    fn no_cut_when_messages_too_short() {
        let messages = vec![user("u0"), assistant("a1"), user("u2")];
        let seqs = all_some(1, 3);
        // len == keep+1 → no cut.
        assert_eq!(find_cut(&messages, &seqs, 2), None);
        // len < keep+1 → no cut.
        assert_eq!(find_cut(&messages, &seqs, 6), None);
        // empty context → no cut.
        assert_eq!(find_cut(&[], &[], 6), None);
        // len == keep+2 but only one user at index 0 → no candidate.
        let messages = vec![user("u0"), assistant("a1"), assistant("a2"), assistant("a3")];
        let seqs = all_some(1, 4);
        assert_eq!(find_cut(&messages, &seqs, 2), None);
    }

    #[test]
    fn no_cut_when_all_seqs_are_none() {
        let messages = vec![
            user("u0"),
            assistant("a1"),
            user("u2"),
            assistant("a3"),
            user("u4"),
            user("u5"),
            user("u6"),
            assistant("a7"),
        ];
        let seqs = vec![None; 8];
        assert_eq!(find_cut(&messages, &seqs, 3), None);
    }

    #[test]
    fn index_zero_is_never_a_cut_point() {
        // len=5, keep=1 → window [4,5) is assistant; only user is index 0.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            assistant("a2"),
            assistant("a3"),
            assistant("a4"),
        ];
        let seqs = all_some(1, 5);
        assert_eq!(find_cut(&messages, &seqs, 1), None);
        // Same with keep=0: fallback range is 1..len only.
        assert_eq!(find_cut(&messages, &seqs, 0), None);
    }

    #[test]
    fn keep_zero_can_cut_at_last_user() {
        // len=3, keep=0: no window candidates; fallback last user is index 2,
        // keeping messages[2..] (one message).
        let messages = vec![user("u0"), assistant("a1"), user("u2")];
        let seqs = all_some(1, 3);
        assert_eq!(find_cut(&messages, &seqs, 0), Some(2));
    }

    #[test]
    fn cut_length_never_exceeds_keep_recent() {
        // With len=10, keep=4, window starts at 6. A user at 6 keeps 4 messages.
        let mut messages = vec![assistant("a"); 10];
        messages[6] = user("u6");
        let seqs = all_some(1, 10);
        let k = find_cut(&messages, &seqs, 4).unwrap();
        assert_eq!(k, 6);
        assert!(messages.len() - k <= 4);
    }

    // ---- seq parsing -----------------------------------------------------

    #[test]
    fn parse_event_seqs_aligns_with_messages() {
        let event = json!({"messageSeqs": [1, null, 3]});
        assert_eq!(
            parse_event_seqs(&event, 5),
            vec![Some(1), None, Some(3), None, None]
        );
        assert_eq!(parse_event_seqs(&event, 2), vec![Some(1), None]);
        assert_eq!(parse_event_seqs(&json!({}), 2), vec![None, None]);
        assert_eq!(
            parse_event_seqs(&json!({"messageSeqs": [1, "bad", null]}), 3),
            vec![Some(1), None, None]
        );
    }

    // ---- summary input construction --------------------------------------

    #[test]
    fn history_formats_refs_roles_and_content() {
        let messages = vec![
            user("hello"),
            assistant("hi there"),
            json!({"role": "tool", "content": "tool out"}),
        ];
        let seqs = vec![Some(2), None, Some(5)];
        assert_eq!(
            format_history(&messages, &seqs, 3),
            "[m00002] user: hello\n[?] assistant: hi there\n[m00005] tool: tool out"
        );
    }

    #[test]
    fn history_handles_missing_content_and_invalid_role() {
        let messages = vec![json!({"role": "assistant"}), json!({})];
        let seqs = vec![Some(1), None];
        assert_eq!(
            format_history(&messages, &seqs, 2),
            "[m00001] assistant: \n[?] unknown: "
        );
    }

    #[test]
    fn history_only_includes_messages_before_cut() {
        let messages = vec![user("old"), assistant("new")];
        let seqs = vec![Some(1), Some(2)];
        let history = format_history(&messages, &seqs, 1);
        assert!(history.contains("old"));
        assert!(!history.contains("new"));
    }

    #[test]
    fn each_line_is_truncated_to_4000_chars() {
        let big = "x".repeat(5000);
        let messages = vec![user(&big)];
        let seqs = vec![Some(1)];
        let history = format_history(&messages, &seqs, 1);
        assert_eq!(history.chars().count(), MAX_LINE_CHARS);
        assert_eq!(history, format!("[m00001] user: {}", "x".repeat(4000 - 15)));
    }

    #[test]
    fn joined_history_is_truncated_to_20000_chars() {
        let big = "y".repeat(4500);
        let messages: Vec<Value> = (0..6).map(|_| user(&big)).collect();
        let seqs = all_some(1, 6);
        let history = format_history(&messages, &seqs, 6);
        assert_eq!(history.chars().count(), MAX_HISTORY_CHARS);
        assert!(history.starts_with("[m00001] user: yyyy"));
        // Tail lost: only the first 5 full lines survive (5 * 4000 + 4 = 20004
        // would exceed; 4 full lines + 3996 chars of the 5th = 20000).
        assert!(!history.contains("m00006"));
    }

    #[test]
    fn history_is_char_safe_for_cjk() {
        let big = "中".repeat(5000);
        let messages = vec![user(&big)];
        let seqs = vec![Some(1)];
        let history = format_history(&messages, &seqs, 1);
        assert_eq!(history.chars().count(), 4000);
        assert!(history.starts_with("[m00001] user: 中中"));
    }

    #[test]
    fn prompt_contains_instruction_excerpt_and_optional_instructions() {
        let messages = vec![user("fix the bug"), assistant("done")];
        let seqs = vec![Some(3), Some(4)];
        let prompt = build_prompt(&messages, &seqs, 2, 1024, None);
        assert!(prompt.contains("coding-agent conversation"));
        assert!(prompt.contains("exact paths"));
        assert!(prompt.contains("verbatim error messages"));
        assert!(prompt.contains("remaining work"));
        assert!(prompt.contains("no greeting"));
        assert!(prompt.contains("1024 tokens"));
        assert!(prompt.contains("[m00003] user: fix the bug"));
        assert!(prompt.contains("[m00004] assistant: done"));
        assert!(!prompt.contains("User instructions:"));

        let with_instructions = build_prompt(
            &messages,
            &seqs,
            2,
            256,
            Some("  focus on failing tests  "),
        );
        assert!(with_instructions.ends_with("User instructions: focus on failing tests"));
        assert!(with_instructions.contains("256 tokens"));
    }

    #[test]
    fn prompt_omits_empty_user_instructions() {
        let messages = vec![user("hi")];
        let seqs = vec![Some(1)];
        let prompt = build_prompt(&messages, &seqs, 1, 512, Some("   "));
        assert!(!prompt.contains("User instructions:"));
    }

    // ---- context event handling ------------------------------------------

    fn eight_messages() -> (Vec<Value>, Vec<Option<u64>>) {
        // len=8, keep=3 → window [5,8); earliest candidate is index 5.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            user("u2"),
            assistant("a3"),
            user("u4"),
            user("u5"),
            user("u6"),
            assistant("a7"),
        ];
        let seqs = all_some(1, 8);
        (messages, seqs)
    }

    #[test]
    fn event_below_threshold_does_not_call_host() {
        let (messages, seqs) = eight_messages();
        let event = context_event(messages, seqs, 79.9);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        assert!(host.calls().is_empty());
    }

    #[test]
    fn event_at_threshold_compacts() {
        let (messages, seqs) = eight_messages();
        let event = context_event(messages, seqs, 80.0);
        let host = MockHost::new()
            .with_llm(llm_ok("  the summary  \n"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());

        let calls = host.calls();
        assert_eq!(calls.len(), 3, "calls: {calls:?}");
        match &calls[0] {
            Call::Llm {
                purpose,
                messages,
                max_tokens,
            } => {
                assert_eq!(purpose, "compact");
                assert_eq!(max_tokens, &Some(512));
                assert_eq!(messages.len(), 1);
                let prompt = &messages[0].content;
                // k=5 → history covers messages[0..5] (m00001..m00005).
                assert!(prompt.contains("[m00001] user: u0"));
                assert!(prompt.contains("[m00005] user: u4"));
                assert!(!prompt.contains("[m00006] user: u5"));
                assert!(!prompt.contains("[m00007] user: u6"));
                assert!(!prompt.contains("User instructions:"));
            }
            other => panic!("expected llm call, got {other:?}"),
        }
        assert_eq!(
            calls[1],
            Call::Compact {
                summary: "the summary".into(),
                kept_from_seq: 6,
            }
        );
        assert_eq!(
            calls[2],
            notify("上下文已压缩：5 条旧消息 → 摘要（保留最近 3 条）", None)
        );
    }

    #[test]
    fn event_all_seqs_null_notifies_ctx_compress_and_skips_llm() {
        let (messages, _) = eight_messages();
        let event = context_event(messages, vec![None; 8], 95.0);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        assert_eq!(
            host.calls(),
            vec![notify("当前上下文由 ctx-compress 改写，无法自动压缩", None)]
        );
    }

    #[test]
    fn event_all_seqs_null_short_context_is_silent() {
        let messages = vec![user("u0"), assistant("a1"), user("u2")];
        let event = context_event(messages, vec![None; 3], 95.0);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 6, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        assert!(host.calls().is_empty());
    }

    #[test]
    fn event_messages_too_short_does_not_call_host() {
        let messages = vec![user("u0"), assistant("a1"), user("u2")];
        let event = context_event(messages, all_some(1, 3), 99.0);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 6, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        assert!(host.calls().is_empty());
    }

    #[test]
    fn event_without_cut_point_does_not_call_host() {
        // len=8 but no user after index 0 → no cut, and seqs are not all null.
        let messages = vec![
            user("u0"),
            assistant("a1"),
            assistant("a2"),
            assistant("a3"),
            assistant("a4"),
            assistant("a5"),
            assistant("a6"),
            assistant("a7"),
        ];
        let event = context_event(messages, all_some(1, 8), 99.0);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        assert!(host.calls().is_empty());
    }

    #[test]
    fn event_llm_failure_notifies_warn_and_does_not_compact() {
        let (messages, seqs) = eight_messages();
        let event = context_event(messages, seqs, 90.0);
        let host = MockHost::new()
            .with_llm(Err(HostError::new(-32603, "provider boom")))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        let calls = host.calls();
        assert_eq!(calls.len(), 2, "calls: {calls:?}");
        assert!(matches!(calls[0], Call::Llm { .. }));
        assert_eq!(
            calls[1],
            notify("上下文压缩失败：provider boom", Some("warn"))
        );
    }

    #[test]
    fn event_empty_summary_is_treated_as_failure() {
        let (messages, seqs) = eight_messages();
        let event = context_event(messages, seqs, 90.0);
        let host = MockHost::new()
            .with_llm(llm_ok("   \n"))
            .with_compact(Ok(()));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        let calls = host.calls();
        assert_eq!(calls.len(), 2, "calls: {calls:?}");
        assert!(matches!(calls[0], Call::Llm { .. }));
        assert_eq!(
            calls[1],
            notify("上下文压缩失败：模型返回空摘要", Some("warn"))
        );
    }

    #[test]
    fn event_compact_failure_notifies_warn() {
        let (messages, seqs) = eight_messages();
        let event = context_event(messages, seqs, 90.0);
        let host = MockHost::new()
            .with_llm(llm_ok("summary"))
            .with_compact(Err(HostError::new(-32602, "not a user seq")));
        let outcome = handle_context_event(&cfg(80.0, 3, 512), &event, &host);
        assert!(outcome.patch.is_none() && outcome.result.is_none());
        let calls = host.calls();
        assert_eq!(calls.len(), 3, "calls: {calls:?}");
        assert!(matches!(calls[0], Call::Llm { .. }));
        assert!(matches!(calls[1], Call::Compact { .. }));
        assert_eq!(
            calls[2],
            notify("上下文压缩失败：not a user seq", Some("warn"))
        );
    }

    // ---- compact command --------------------------------------------------

    #[test]
    fn command_empty_context_notifies_nothing_to_compact() {
        let host = MockHost::new().with_context(Ok(snapshot(vec![], vec![], 10.0)));
        let result = handle_compact_command(&cfg(80.0, 6, 512), "", &host);
        assert_eq!(result, Ok(()));
        assert_eq!(
            host.calls(),
            vec![Call::GetContext, notify("没有可压缩的对话", None)]
        );
    }

    #[test]
    fn command_short_context_notifies_nothing_to_compact() {
        let messages = vec![user("u0"), assistant("a1"), user("u2")];
        let host = MockHost::new().with_context(Ok(snapshot(
            messages,
            all_some(1, 3),
            10.0,
        )));
        let result = handle_compact_command(&cfg(80.0, 6, 512), "", &host);
        assert_eq!(result, Ok(()));
        assert_eq!(
            host.calls(),
            vec![Call::GetContext, notify("没有可压缩的对话", None)]
        );
    }

    #[test]
    fn command_all_seqs_null_notifies_ctx_compress() {
        let (messages, _) = eight_messages();
        let host = MockHost::new().with_context(Ok(snapshot(messages, vec![None; 8], 10.0)));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "summarize it", &host);
        assert_eq!(result, Ok(()));
        assert_eq!(
            host.calls(),
            vec![
                Call::GetContext,
                notify("当前上下文由 ctx-compress 改写，无法自动压缩", None)
            ]
        );
    }

    #[test]
    fn command_success_includes_user_instructions() {
        let (messages, seqs) = eight_messages();
        let host = MockHost::new()
            .with_context(Ok(snapshot(messages, seqs, 20.0)))
            .with_llm(llm_ok("  command summary \n"))
            .with_compact(Ok(()));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "focus on tests", &host);
        assert_eq!(result, Ok(()));

        let calls = host.calls();
        assert_eq!(calls.len(), 4, "calls: {calls:?}");
        assert_eq!(calls[0], Call::GetContext);
        match &calls[1] {
            Call::Llm {
                purpose,
                messages,
                max_tokens,
            } => {
                assert_eq!(purpose, "compact");
                assert_eq!(max_tokens, &Some(512));
                let prompt = &messages[0].content;
                assert!(prompt.contains("[m00001] user: u0"));
                assert!(prompt.contains("[m00005] user: u4"));
                assert!(!prompt.contains("[m00006] user: u5"));
                assert!(prompt.ends_with("User instructions: focus on tests"));
            }
            other => panic!("expected llm call, got {other:?}"),
        }
        assert_eq!(
            calls[2],
            Call::Compact {
                summary: "command summary".into(),
                kept_from_seq: 6,
            }
        );
        assert_eq!(
            calls[3],
            notify("上下文已压缩：5 条旧消息 → 摘要（保留最近 3 条）", None)
        );
    }

    #[test]
    fn command_without_args_omits_user_instructions() {
        let (messages, seqs) = eight_messages();
        let host = MockHost::new()
            .with_context(Ok(snapshot(messages, seqs, 20.0)))
            .with_llm(llm_ok("summary"))
            .with_compact(Ok(()));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "   ", &host);
        assert_eq!(result, Ok(()));
        let calls = host.calls();
        match &calls[1] {
            Call::Llm { messages, .. } => {
                assert!(!messages[0].content.contains("User instructions:"));
            }
            other => panic!("expected llm call, got {other:?}"),
        }
    }

    #[test]
    fn command_llm_failure_returns_err_and_notifies_warn() {
        let (messages, seqs) = eight_messages();
        let host = MockHost::new()
            .with_context(Ok(snapshot(messages, seqs, 20.0)))
            .with_llm(Err(HostError::new(-32603, "boom")))
            .with_compact(Ok(()));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "", &host);
        assert_eq!(result, Err("上下文压缩失败：boom".to_string()));
        let calls = host.calls();
        assert_eq!(calls.len(), 3, "calls: {calls:?}");
        assert_eq!(calls[2], notify("上下文压缩失败：boom", Some("warn")));
    }

    #[test]
    fn command_compact_failure_returns_err_and_notifies_warn() {
        let (messages, seqs) = eight_messages();
        let host = MockHost::new()
            .with_context(Ok(snapshot(messages, seqs, 20.0)))
            .with_llm(llm_ok("summary"))
            .with_compact(Err(HostError::new(-32602, "bad keptFromSeq")));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "", &host);
        assert_eq!(result, Err("上下文压缩失败：bad keptFromSeq".to_string()));
        let calls = host.calls();
        assert_eq!(calls.len(), 4, "calls: {calls:?}");
        assert_eq!(
            calls[3],
            notify("上下文压缩失败：bad keptFromSeq", Some("warn"))
        );
    }

    #[test]
    fn command_empty_summary_returns_err() {
        let (messages, seqs) = eight_messages();
        let host = MockHost::new()
            .with_context(Ok(snapshot(messages, seqs, 20.0)))
            .with_llm(llm_ok("  \n"))
            .with_compact(Ok(()));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "", &host);
        assert_eq!(result, Err("上下文压缩失败：模型返回空摘要".to_string()));
        let calls = host.calls();
        assert_eq!(calls.len(), 3, "calls: {calls:?}");
        assert_eq!(
            calls[2],
            notify("上下文压缩失败：模型返回空摘要", Some("warn"))
        );
    }

    #[test]
    fn command_get_context_failure_returns_err() {
        let host = MockHost::new().with_context(Err(HostError::new(-32002, "no kernel")));
        let result = handle_compact_command(&cfg(80.0, 3, 512), "", &host);
        assert_eq!(result, Err("上下文压缩失败：no kernel".to_string()));
        assert_eq!(
            host.calls(),
            vec![Call::GetContext, notify("上下文压缩失败：no kernel", Some("warn"))]
        );
    }

    // ---- plugin wiring / initialize / Host::dummy -------------------------

    #[test]
    fn initialize_declares_command_event_and_reads_settings() {
        let mut plugin = SummaryPlugin::default();
        let reply = plugin.initialize(&init_json(json!({
            "thresholdPercent": 70,
            "keepRecentMessages": 4,
            "summaryMaxTokens": 256
        })));
        assert!(reply.tools.is_empty());
        assert_eq!(reply.commands.len(), 1);
        assert_eq!(reply.commands[0].name, "compact");
        assert_eq!(reply.commands[0].description, COMPACT_DESCRIPTION);
        assert_eq!(reply.events, vec!["context"]);
        assert_eq!(
            plugin.config,
            SummaryConfig {
                threshold_percent: 70.0,
                keep_recent: 4,
                summary_max_tokens: 256,
            }
        );
        assert_eq!(plugin.data_dir, "work/data");
        assert_eq!(plugin.session_id, "sess-1");
    }

    #[test]
    fn initialize_uses_defaults_when_settings_missing() {
        let mut plugin = SummaryPlugin::default();
        let reply = plugin.initialize(&init_json(json!({})));
        assert_eq!(reply.commands[0].name, "compact");
        assert_eq!(reply.events, vec!["context"]);
        assert_eq!(
            plugin.config,
            SummaryConfig {
                threshold_percent: 80.0,
                keep_recent: 6,
                summary_max_tokens: 1024,
            }
        );
    }

    #[test]
    fn dummy_host_event_short_circuits_without_host_calls() {
        let mut plugin = SummaryPlugin::default();
        plugin.initialize(&init_json(json!({})));
        let host = Host::dummy();
        let ctx = Ctx {
            cwd: "work".into(),
            session_id: "s1".into(),
            data_dir: "work/data".into(),
            mode: "repl".into(),
        };

        // Below threshold.
        let (messages, seqs) = eight_messages();
        let low = context_event(messages.clone(), seqs.clone(), 10.0);
        let out = plugin.event("context", &low, &ctx, &host);
        assert!(out.patch.is_none() && out.result.is_none());

        // Too few messages to compact.
        let short = context_event(
            vec![user("u0"), assistant("a1"), user("u2")],
            all_some(1, 3),
            99.0,
        );
        let out = plugin.event("context", &short, &ctx, &host);
        assert!(out.patch.is_none() && out.result.is_none());

        // Unrelated event name.
        let out = plugin.event("turn_end", &low, &ctx, &host);
        assert!(out.patch.is_none() && out.result.is_none());

        // With dummy, a would-be compaction cannot reach a kernel: the event
        // still returns none (and ui_notify is a no-op).
        let high = context_event(messages, seqs, 99.0);
        let out = plugin.event("context", &high, &ctx, &host);
        assert!(out.patch.is_none() && out.result.is_none());
    }

    #[test]
    fn dummy_host_command_and_unknown_command() {
        let mut plugin = SummaryPlugin::default();
        plugin.initialize(&init_json(json!({})));
        let host = Host::dummy();

        let unknown = plugin.command(
            CommandCall {
                name: "nope".into(),
                args: String::new(),
            },
            &host,
        );
        assert_eq!(unknown, Err("unknown command: nope".to_string()));

        // `ctx.getContext` fails against a dummy host → Err with the host error.
        let compact = plugin.command(
            CommandCall {
                name: "compact".into(),
                args: "focus".into(),
            },
            &host,
        );
        assert_eq!(
            compact,
            Err("上下文压缩失败：no host connection".to_string())
        );
    }
}
