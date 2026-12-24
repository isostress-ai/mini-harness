//! Acceptance tests for context truncation, auto summary, `/compact`,
//! `--command compact` and `/compress` gating.
//!
//! All of these run the real binary against the official plugins and the local
//! mock OpenAI server.

mod common;

use common::*;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// ctx-truncate
// ---------------------------------------------------------------------------

/// `ctx-truncate` truncates oversized `tool_result` content to `maxChars`
/// Unicode scalar values, appends the Chinese truncation notice, patches the
/// tool message the model sees, stores the truncated copy in the session and
/// records `truncation` audit events with original/shown character counts.
/// Small results pass through untouched; counting is by chars, not bytes.
#[test]
fn ctx_truncate_truncates_large_tool_results() {
    let temp = TempDir::new("ctx-truncate");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let big = ws.join("big.txt");
    // "     1\t0123456789abcdef\n" = 7 prefix chars + 16 ascii + newline = 24.
    std::fs::write(&big, "0123456789abcdef\n").unwrap();
    write_config(
        &data,
        &json!({"plugins": {"settings": {"ctx-truncate": {"maxChars": 10}}}}),
    );

    // Call 1: bash 16 ASCII chars -> truncated to 10.
    // Call 2: bash 2 ASCII chars -> untouched.
    // Call 3: bash 12 CJK chars (36 bytes) -> truncated by chars to 10.
    // Call 4: read big.txt (24 chars incl. line-number prefix) -> truncated.
    let c1 = json!({"command": "printf '0123456789abcdef'"}).to_string();
    let c2 = json!({"command": "printf 'ok'"}).to_string();
    let c3 = json!({"command": "printf '中文测试内容中文测试内容'"}).to_string();
    let c4 = json!({"path": big.to_string_lossy()}).to_string();

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "bash", &c1)]),
        tool_calls_sse(&[("c2", "bash", &c2)]),
        tool_calls_sse(&[("c3", "bash", &c3)]),
        tool_calls_sse(&[("c4", "read", &c4)]),
        final_sse("truncation done"),
    ]);

    let output = run_official(&mock, &data, &["-p", "truncate please"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "truncation done\n");
    let err = stderr(&output);

    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    let tools = tool_messages(&requests[4]);
    let contents: Vec<&str> = tools
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            "0123456789\n\n[已截断：原始 16 字符，显示前 10 字符]",
            "ok",
            "中文测试内容中文测试\n\n[已截断：原始 12 字符，显示前 10 字符]",
            "     1\t012\n\n[已截断：原始 24 字符，显示前 10 字符]",
        ]
    );
    assert_eq!(tools[0]["tool_call_id"], "c1");
    assert_eq!(tools[1]["content"], "ok");

    // stderr progress log shows the patched content (whitespace collapsed).
    assert!(
        err.contains("[ok] bash: 0123456789 [已截断：原始 16 字符，显示前 10 字符]"),
        "stderr: {err}"
    );
    assert!(err.contains("[ok] bash: ok"), "stderr: {err}");

    // Session stores the truncated tool messages too.
    let sid = session_id_from_output(&err);
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    let tool_entries: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["message"]["role"] == "tool")
        .collect();
    assert_eq!(tool_entries.len(), 4);
    assert_eq!(tool_entries[0]["message"]["content"], contents[0]);
    assert_eq!(tool_entries[1]["message"]["content"], "ok");
    assert_eq!(tool_entries[2]["message"]["content"], contents[2]);
    assert_eq!(tool_entries[3]["message"]["content"], contents[3]);

    // Audit: only the three oversized results produce truncation events.
    let audit = read_audit(&data, &sid);
    let truncations: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "truncation")
        .collect();
    assert_eq!(truncations.len(), 3, "audit: {audit:?}");
    assert_eq!(
        truncations[0]["detail"],
        json!({"toolCallId": "c1", "toolName": "bash", "originalChars": 16, "shownChars": 10})
    );
    assert_eq!(
        truncations[1]["detail"],
        json!({"toolCallId": "c3", "toolName": "bash", "originalChars": 12, "shownChars": 10})
    );
    assert_eq!(
        truncations[2]["detail"],
        json!({"toolCallId": "c4", "toolName": "read", "originalChars": 24, "shownChars": 10})
    );

    // `/context` summarizes the truncation events.
    let context = run_official_offline(&data, &["--resume", &sid, "--command", "context"]);
    assert!(context.status.success(), "stderr: {}", stderr(&context));
    let out = stdout(&context);
    assert!(out.contains("truncation bash 输出 16→10 字符"), "context: {out}");
    assert!(out.contains("truncation bash 输出 12→10 字符"), "context: {out}");
    assert!(out.contains("truncation read 输出 24→10 字符"), "context: {out}");
}

// ---------------------------------------------------------------------------
// auto summary compaction
// ---------------------------------------------------------------------------

/// With `thresholdPercent: 0`, the ctx-summary plugin compacts once the
/// conversation is long enough (`len > keepRecentMessages + 1`). On the 5th
/// turn (9 messages: 4 user/assistant pairs + the new user message) it cuts at
/// `u3`, asks the provider (non-stream, purpose `compact`) to summarize
/// `u1..a2`, appends a `compaction` entry (`keptFromSeq: 5`), and the model
/// request for that same turn then starts with the synthetic summary message.
#[test]
fn auto_summary_compacts_once_threshold_reached() {
    let temp = TempDir::new("auto-summary");
    let data = temp.data_dir();
    write_config(
        &data,
        &json!({"plugins": {"settings": {"ctx-summary": {"thresholdPercent": 0}}}}),
    );

    let mock = MockServer::start(vec![
        final_sse("a1"),
        final_sse("a2"),
        final_sse("a3"),
        final_sse("a4"),
        nonstream_json("SUMMARY TEXT"),
        final_sse("a5"),
    ]);

    let output = run_official_repl(
        &mock,
        &data,
        &[],
        "u1\nu2\nu3\nu4\nu5\n/quit\n",
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    let err = stderr(&output);
    for expected in ["a1", "a2", "a3", "a4", "a5", "SUMMARY TEXT"] {
        // "SUMMARY TEXT" itself is never printed as assistant text.
        if expected != "SUMMARY TEXT" {
            assert!(out.contains(expected), "stdout: {out}");
        }
    }
    assert!(
        out.contains("上下文已压缩：4 条旧消息 → 摘要（保留最近 5 条）"),
        "stdout: {out}"
    );
    assert_eq!(
        out.matches("上下文已压缩：").count(),
        1,
        "compaction must happen exactly once: {out}"
    );

    // Requests: turns 1-4 (streaming), then the compact completion (non-stream),
    // then turn 5 (streaming).
    let requests = mock.requests();
    assert_eq!(requests.len(), 6, "requests: {requests:?}");

    // Turns 1-4 are plain exchanges.
    for (index, (user, assistant)) in [("u1", "a1"), ("u2", "a2"), ("u3", "a3"), ("u4", "a4")]
        .iter()
        .enumerate()
    {
        let body = requests[index].json();
        assert_eq!(body["stream"], true, "turn {index}: {body}");
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), index * 2 + 1, "turn {index}: {messages:?}");
        assert_eq!(messages.last().unwrap()["content"], *user);
        assert_eq!(messages[0]["content"], "u1");
        let _ = assistant;
    }

    // The compact prompt: non-stream, one user message with the excerpt of
    // u1..a2 and no u3.
    let compact_body = requests[4].json();
    assert_eq!(compact_body["stream"], false, "compact body: {compact_body}");
    assert!(
        compact_body.get("tools").map_or(true, |tools| tools
            .as_array()
            .map_or(true, |list| list.is_empty())),
        "compact request must not advertise tools: {:?}",
        compact_body.get("tools")
    );
    let compact_messages = compact_body["messages"].as_array().unwrap();
    assert_eq!(compact_messages.len(), 1);
    assert_eq!(compact_messages[0]["role"], "user");
    let prompt = compact_messages[0]["content"].as_str().unwrap();
    assert!(prompt.contains("You are compacting an older portion"), "prompt: {prompt}");
    assert!(prompt.contains("Conversation excerpt:\n"), "prompt: {prompt}");
    for expected in ["[m00001] user: u1", "[m00002] assistant: a1", "[m00003] user: u2", "[m00004] assistant: a2"] {
        assert!(prompt.contains(expected), "prompt missing {expected}: {prompt}");
    }
    assert!(!prompt.contains("[m00005]"), "prompt must not include u3: {prompt}");
    assert!(!prompt.contains("User instructions:"), "auto summary has no instructions: {prompt}");

    // Turn 5 after compaction: summary first, then u3..u5.
    let turn5_body = requests[5].json();
    assert_eq!(turn5_body["stream"], true);
    let turn5_messages = turn5_body["messages"].as_array().unwrap();
    assert_eq!(turn5_messages.len(), 6, "turn5: {turn5_messages:?}");
    assert_eq!(turn5_messages[0]["role"], "user");
    assert_eq!(
        turn5_messages[0]["content"],
        "[Earlier conversation summary]\nSUMMARY TEXT"
    );
    let rest: Vec<&str> = turn5_messages[1..]
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(rest, vec!["u3", "a3", "u4", "a4", "u5"]);

    // Audit: 5 agent requests + 1 compact request, one compaction event.
    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    let requests_audit: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    let responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(requests_audit.len(), 6, "audit: {audit:?}");
    assert_eq!(responses.len(), 6, "audit: {audit:?}");
    let purposes: Vec<&str> = requests_audit
        .iter()
        .map(|line| line["purpose"].as_str().unwrap())
        .collect();
    assert_eq!(purposes, vec!["agent", "agent", "agent", "agent", "compact", "agent"]);
    for (index, request) in requests_audit.iter().enumerate() {
        assert_eq!(request["seq"], index as u64 + 1, "audit request seqs");
    }
    // Compact request record: one message with null seq, no tools.
    let compact_audit = requests_audit[4];
    assert_eq!(compact_audit["messageSeqs"], json!([null]));
    assert_eq!(compact_audit["messages"].as_array().unwrap().len(), 1);
    assert_eq!(compact_audit["tools"], json!([]));
    // Turn 5 audit: rebuilt message list with null seq for the summary.
    assert_eq!(
        requests_audit[5]["messageSeqs"],
        json!([null, 5, 6, 7, 8, 9]),
        "turn5 seqs"
    );
    // Response records carry `requestSeq` (not `purpose`); responses[4] belongs
    // to the compact request #5.
    assert_eq!(responses[4]["requestSeq"], 5);
    assert_eq!(requests_audit[4]["seq"], 5);
    assert_eq!(responses[4]["stopReason"], "stop");
    assert_eq!(responses[4]["usage"], json!({"inputTokens": 7, "outputTokens": 3}));

    let compact_events: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "compaction")
        .collect();
    assert_eq!(compact_events.len(), 1, "audit: {audit:?}");
    assert_eq!(
        compact_events[0]["detail"],
        json!({"keptFromSeq": 5, "summaryChars": 12, "removedMessages": 4, "seq": 10})
    );
    assert_eq!(compact_events[0]["detail"]["seq"], 10);

    // Session: 10 message entries + the compaction entry. Compaction happens
    // before the 5th assistant answer, so the compaction entry gets seq 10 and
    // a5 becomes seq 11.
    let session = read_session(&data, &sid);
    assert_eq!(session["schema"], 2);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 11, "entries: {entries:?}");
    assert_eq!(entries[8]["seq"], 9);
    assert_eq!(entries[8]["message"]["content"], "u5");
    assert_eq!(entries[9]["type"], "compaction");
    assert_eq!(entries[9]["seq"], 10);
    assert_eq!(entries[9]["keptFromSeq"], 5);
    assert_eq!(entries[9]["summary"], "SUMMARY TEXT");
    assert_eq!(entries[10]["seq"], 11);
    assert_eq!(entries[10]["message"]["content"], "a5");

    // `/context` reflects the compacted view: 7 active messages (summary +
    // u3..a5), compaction event, and a last agent request of #6.
    let context = run_official_offline(&data, &["--resume", &sid, "--command", "context"]);
    assert!(context.status.success(), "stderr: {}", stderr(&context));
    let context_out = stdout(&context);
    assert!(context_out.contains("消息 7 条｜工具定义 4 个｜本轮请求 #6"), "context: {context_out}");
    assert!(context_out.contains("  user      4 条"), "context: {context_out}");
    assert!(context_out.contains("  assistant 3 条"), "context: {context_out}");
    assert!(context_out.contains("  tool      0 条"), "context: {context_out}");
    assert!(
        context_out.contains("compaction 保留 seq 5 起（移除 4 条）"),
        "context: {context_out}"
    );

    // Report: compaction visible in events, entries and request purposes.
    let report_output = run_official_offline(&data, &["--resume", &sid, "--command", "export json -"]);
    assert!(report_output.status.success(), "stderr: {}", stderr(&report_output));
    let report: Value = serde_json::from_str(&stdout(&report_output)).expect("report json");
    assert_eq!(report["schema"], "mini-harness.context-report.v1");
    assert_eq!(report["session"]["id"], sid);
    assert_eq!(report["stats"]["requests"], 6);
    assert_eq!(report["stats"]["toolCalls"], json!({}));
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
    assert_eq!(report["events"][0]["kind"], "compaction");
    assert_eq!(report["entries"].as_array().unwrap().len(), 11);
    let report_purposes: Vec<&str> = report["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| request["purpose"].as_str().unwrap())
        .collect();
    assert_eq!(report_purposes, vec!["agent", "agent", "agent", "agent", "compact", "agent"]);
    assert_eq!(report["requests"][4]["messageSeqs"], json!([null]));
    assert_eq!(report["requests"][4]["response"]["stopReason"], "stop");
}

// ---------------------------------------------------------------------------
// manual `/compact` with instructions
// ---------------------------------------------------------------------------

/// `/compact <instructions>` in the REPL summarizes the older half of a 4-turn
/// conversation (cut at `u2`), passes the instructions to the summarizer,
/// prints the completion notice, and the next model request (after resume)
/// starts with the summary. `/context` shows the compacted view.
#[test]
fn manual_compact_with_instructions() {
    let temp = TempDir::new("manual-compact");
    let data = temp.data_dir();

    let mock = MockServer::start(vec![
        final_sse("a1"),
        final_sse("a2"),
        final_sse("a3"),
        final_sse("a4"),
        nonstream_json("MANUAL SUMMARY"),
    ]);

    let output = run_official_repl(
        &mock,
        &data,
        &[],
        "u1\nu2\nu3\nu4\n/compact focus on decisions\n/context\n/quit\n",
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    let err = stderr(&output);
    assert!(
        out.contains("上下文已压缩：2 条旧消息 → 摘要（保留最近 6 条）"),
        "stdout: {out}"
    );
    // `/context` ran after `/compact`: summary + u2..a4 = 7 active messages,
    // role counts user 4 (summary, u2, u3, u4), assistant 3 (a2, a3, a4).
    assert!(out.contains("消息 7 条｜工具定义 4 个｜本轮请求 #4"), "stdout: {out}");
    assert!(out.contains("  user      4 条"), "stdout: {out}");
    assert!(out.contains("  assistant 3 条"), "stdout: {out}");
    assert!(out.contains("  tool      0 条"), "stdout: {out}");
    assert!(
        out.contains("compaction 保留 seq 3 起（移除 2 条）"),
        "stdout: {out}"
    );

    // Requests: four agent turns, then one compact completion.
    let requests = mock.requests();
    assert_eq!(requests.len(), 5, "requests: {requests:?}");
    for index in 0..4 {
        assert_eq!(requests[index].json()["stream"], true, "turn {index}");
    }
    let compact_body = requests[4].json();
    assert_eq!(compact_body["stream"], false);
    let prompt = compact_body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("[m00001] user: u1"), "prompt: {prompt}");
    assert!(prompt.contains("[m00002] assistant: a1"), "prompt: {prompt}");
    assert!(!prompt.contains("[m00003]"), "u2 must not be in the excerpt: {prompt}");
    assert!(
        prompt.contains("\n\nUser instructions: focus on decisions"),
        "prompt: {prompt}"
    );

    let sid = session_id_from_output(&err);
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 9, "entries: {entries:?}");
    assert_eq!(entries[8]["type"], "compaction");
    assert_eq!(entries[8]["seq"], 9);
    assert_eq!(entries[8]["keptFromSeq"], 3);
    assert_eq!(entries[8]["summary"], "MANUAL SUMMARY");

    let audit = read_audit(&data, &sid);
    let requests_audit: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_audit.len(), 5);
    assert_eq!(requests_audit[4]["purpose"], "compact");
    assert_eq!(requests_audit[4]["messageSeqs"], json!([null]));
    let compact_events: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "compaction")
        .collect();
    assert_eq!(compact_events.len(), 1);
    assert_eq!(
        compact_events[0]["detail"],
        json!({"keptFromSeq": 3, "summaryChars": 14, "removedMessages": 2, "seq": 9})
    );

    // Resume and send u5: the request starts with the summary, then u2..u4.
    let mock = MockServer::start(vec![final_sse("a5")]);
    let output = run_official(&mock, &data, &["--resume", &sid, "-p", "u5"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "a5\n");
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let messages = requests[0].json()["messages"].as_array().unwrap().to_vec();
    let contents: Vec<&str> = messages
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            "[Earlier conversation summary]\nMANUAL SUMMARY",
            "u2", "a2", "u3", "a3", "u4", "a4", "u5",
        ]
    );
    let audit = read_audit(&data, &sid);
    let requests_audit: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_audit.len(), 6);
    // u5 was appended after the compaction entry (seq 9) -> seq 10.
    assert_eq!(
        requests_audit[5]["messageSeqs"],
        json!([null, 3, 4, 5, 6, 7, 8, 10])
    );
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 11);
    assert_eq!(entries[9]["seq"], 10);
    assert_eq!(entries[10]["seq"], 11);
    assert_eq!(entries[10]["message"]["content"], "a5");
}

// ---------------------------------------------------------------------------
// `--command compact`
// ---------------------------------------------------------------------------

/// `--command "compact <instructions>"` is owned by the **ctx-summary** plugin
/// (enabled by default) — it does not need `--enable ctx-compress`. It compacts
/// a resumed session, prints the completion notice to stdout, records the
/// compaction event, and appends the compaction entry to the session file.
#[test]
fn command_mode_compact_compacts_resumed_session() {
    let temp = TempDir::new("cmd-compact");
    let data = temp.data_dir();

    // Build a 4-turn session (8 messages) first; no auto compaction.
    let mock = MockServer::start(vec![
        final_sse("a1"),
        final_sse("a2"),
        final_sse("a3"),
        final_sse("a4"),
    ]);
    let output = run_official_repl(&mock, &data, &[], "u1\nu2\nu3\nu4\n/quit\n");
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let sid = session_id_from_output(&stderr(&output));
    assert_eq!(read_session(&data, &sid)["entries"].as_array().unwrap().len(), 8);

    // `--command compact` with the default plugin set.
    let mock = MockServer::start(vec![nonstream_json("CMD SUMMARY")]);
    let output = run_official(
        &mock,
        &data,
        &["--resume", &sid, "--command", "compact focus on decisions"],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "上下文已压缩：2 条旧消息 → 摘要（保留最近 6 条）\n"
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "only the compact completion is requested");
    let body = requests[0].json();
    assert_eq!(body["stream"], false);
    let prompt = body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("[m00001] user: u1"), "prompt: {prompt}");
    assert!(prompt.contains("[m00002] assistant: a1"), "prompt: {prompt}");
    assert!(!prompt.contains("[m00003]"), "u2 excluded: {prompt}");
    assert!(prompt.contains("\n\nUser instructions: focus on decisions"), "prompt: {prompt}");

    // Session gets the compaction entry; audit gets the event.
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 9, "entries: {entries:?}");
    assert_eq!(entries[8]["type"], "compaction");
    assert_eq!(entries[8]["seq"], 9);
    assert_eq!(entries[8]["keptFromSeq"], 3);
    assert_eq!(entries[8]["summary"], "CMD SUMMARY");
    let audit = read_audit(&data, &sid);
    let requests_audit: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_audit.len(), 5);
    assert_eq!(requests_audit[4]["purpose"], "compact");
    let compact_events: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "compaction")
        .collect();
    assert_eq!(compact_events.len(), 1);
    assert_eq!(
        compact_events[0]["detail"],
        json!({"keptFromSeq": 3, "summaryChars": 11, "removedMessages": 2, "seq": 9})
    );

    // A follow-up turn sees the summary and the 6 kept messages.
    let mock = MockServer::start(vec![final_sse("a5")]);
    let output = run_official(&mock, &data, &["--resume", &sid, "-p", "u5"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let requests = mock.requests();
    let messages = requests[0].json()["messages"].as_array().unwrap().to_vec();
    let contents: Vec<&str> = messages
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            "[Earlier conversation summary]\nCMD SUMMARY",
            "u2", "a2", "u3", "a3", "u4", "a4", "u5",
        ]
    );
}

/// `compact` belongs to ctx-summary: disabling that plugin makes the command
/// unknown (exit 2), even when ctx-compress is enabled.
#[test]
fn compact_command_requires_ctx_summary_plugin() {
    let temp = TempDir::new("compact-owner");
    let data = temp.data_dir();

    let output = run_official_offline(
        &data,
        &[
            "--enable",
            "ctx-compress",
            "--disable",
            "ctx-summary",
            "--command",
            "compact",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("error: unknown command `compact` (try /help)"),
        "stderr: {}",
        stderr(&output)
    );
}

// ---------------------------------------------------------------------------
// `/compress` gating
// ---------------------------------------------------------------------------

/// `/compress` is provided by ctx-compress: without `--enable ctx-compress` it
/// fails with the "tool unavailable" message; with the plugin but without a
/// session it demands `--resume`; with both, it starts a model turn that
/// advertises the five ctx-compress tools and carries the compress instruction
/// with the requested range.
#[test]
fn compress_command_gating_and_turn() {
    let temp = TempDir::new("compress-gating");
    let data = temp.data_dir();

    // 1. Default plugin set: ctx-compress off -> tool unavailable.
    let output = run_official_offline(&data, &["--command", "compress"]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        "error: compress 工具不可用：ctx-compress 插件未启用\n"
    );

    // 2. ctx-compress enabled but no session -> session required.
    let output = run_official_offline(&data, &["--enable", "ctx-compress", "--command", "compress"]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "error: compress 需要会话：请用 --resume <id>（或先 /new）\n"
    );

    // 3. Create a session (one plain turn, default plugins).
    let mock = MockServer::start(vec![final_sse("hello")]);
    let output = run_official(&mock, &data, &["-p", "hi"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let sid = session_id_from_output(&stderr(&output));

    // 4. `--command "compress m00001-m00001"` on the resumed session: one model
    // turn whose request advertises the 5 ctx-compress tools.
    let mock = MockServer::start(vec![final_sse("folded")]);
    let output = run_official(
        &mock,
        &data,
        &[
            "--enable",
            "ctx-compress",
            "--resume",
            &sid,
            "--command",
            "compress m00001-m00001",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "folded\n");
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    // The core tool set (bash/edit/read/write) stays available; the five
    // ctx-compress tools are appended to it.
    assert_eq!(
        advertised_tools(&requests[0]),
        vec![
            "bash", "edit", "read", "write", "context_status", "compress", "decompress", "absorb",
            "search_context"
        ]
    );
    let messages = body["messages"].as_array().unwrap();
    // The resumed session (hi, hello) is replayed and the compress instruction
    // is appended as the new user message.
    assert_eq!(messages.len(), 3, "messages: {messages:?}");
    assert_eq!(messages[0]["content"], "hi");
    assert_eq!(messages[1]["content"], "hello");
    assert_eq!(messages[2]["role"], "user");
    let prompt = messages[2]["content"].as_str().unwrap();
    assert!(
        prompt.contains("Call the compress tool for the range m00001-m00001"),
        "prompt: {prompt}"
    );
    assert!(prompt.contains("Keep facts, decisions, file paths"), "prompt: {prompt}");

    // The turn's instruction and assistant answer are appended to the session.
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "entries: {entries:?}");
    assert_eq!(entries[2]["message"]["role"], "user");
    assert_eq!(entries[3]["message"]["role"], "assistant");
    assert_eq!(entries[3]["message"]["content"], "folded");
}
