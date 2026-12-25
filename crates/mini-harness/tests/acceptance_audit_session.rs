//! Acceptance tests for the audit report and
//! `/context`, session v2 (resume, `--session`, `/sessions`, `--list-sessions`,
//! `/new`, v1 migration) and the session-free `--command` mode.
//!
//! Everything here drives the real `mini-harness` binary against the official
//! plugin directory (`<repo>/plugins`) and a local mock OpenAI server.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use serde_json::{json, Value};

fn abs(workspace: &Path, name: &str) -> String {
    workspace.join(name).to_string_lossy().to_string()
}

/// Names of the entries directly inside `data` (sorted).
fn data_entries(data: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(data)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Write `<data>/sessions/<id>.json` (creating the sessions dir).
fn write_session_file(data: &Path, id: &str, value: &Value) {
    let dir = data.join("sessions");
    fs::create_dir_all(&dir).expect("create sessions dir");
    fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_string_pretty(value).expect("serialize session"),
    )
    .expect("write session file");
}

/// A schema-2 session fixture with simple user/assistant messages.
fn session_fixture(
    id: &str,
    updated_at: u64,
    provider: &str,
    model: &str,
    messages: &[(&str, &str)],
) -> Value {
    let entries: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(index, (role, content))| {
            json!({
                "type": "message",
                "seq": index as u64 + 1,
                "message": {"role": role, "content": content},
            })
        })
        .collect();
    json!({
        "schema": 2,
        "id": id,
        "provider": provider,
        "model": model,
        "created_at": 1,
        "updated_at": updated_at,
        "entries": entries,
    })
}

/// Run `--resume <sid> --command "export json -"` and parse the report.
fn export_stdout(data: &Path, sid: &str) -> Value {
    let output = run_official_offline(data, &["--resume", sid, "--command", "export json -"]);
    assert!(
        output.status.success(),
        "export failed: status={:?} stderr={}",
        output.status.code(),
        stderr(&output)
    );
    assert_eq!(stderr(&output), "", "export must not write to stderr");
    serde_json::from_str(&stdout(&output))
        .unwrap_or_else(|error| panic!("bad report JSON ({error}):\n{}", stdout(&output)))
}

/// Run `--resume <sid> --command context` and return stdout.
fn context_text(data: &Path, sid: &str) -> String {
    let output = run_official_offline(data, &["--resume", sid, "--command", "context"]);
    assert!(
        output.status.success(),
        "context failed: status={:?} stderr={}",
        output.status.code(),
        stderr(&output)
    );
    assert_eq!(stderr(&output), "", "context must not write to stderr");
    stdout(&output)
}

fn tool_names(request: &Value) -> Vec<String> {
    let mut names: Vec<String> = request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool.pointer("/function/name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn parse_prefixed_line(text: &str, prefix: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix).map(|rest| rest.trim().to_string()))
        .unwrap_or_else(|| panic!("no line starting with {prefix:?} in:\n{text}"))
}

// ---------------------------------------------------------------------------
// audit report + /context
// ---------------------------------------------------------------------------

/// A tool-using agent turn produces a complete report: two agent requests
/// (the first ends in `tool_calls`, the second in `stop`), the response
/// records, token/tool stats, events, and raw session entries. `/context`
/// renders the same facts in text form. `export json -` matches the audit log.
#[test]
fn report_covers_requests_responses_events_entries_and_stats() {
    let temp = TempDir::new("report-tool");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let note = abs(&ws, "note.txt");
    fs::write(&note, "hello report\n").expect("write note");

    let mock = MockServer::start(vec![
        tool_calls_sse(&[(
            "call_report_1",
            "read",
            &json!({"path": note}).to_string(),
        )]),
        final_sse("read it"),
    ]);
    let output = run_official(&mock, &data, &["-p", "read the file"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "read it\n");
    let sid = session_id_from_output(&stderr(&output));

    let audit = read_audit(&data, &sid);
    assert_eq!(audit.len(), 4, "audit: {audit:?}");
    let audit_types: Vec<&str> = audit
        .iter()
        .map(|line| line["type"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(audit_types, ["request", "response", "request", "response"]);

    let report = export_stdout(&data, &sid);
    assert_eq!(report["schema"], "mini-harness.context-report.v1");
    let generated_at = report["generatedAt"].as_str().expect("generatedAt");
    assert!(
        generated_at.contains('T') && generated_at.ends_with('Z'),
        "generatedAt should be an ISO-8601 UTC timestamp: {generated_at}"
    );

    // -- session -----------------------------------------------------------
    let session = &report["session"];
    assert_eq!(session["id"], sid);
    assert_eq!(session["provider"], "openai");
    assert_eq!(session["model"], "mock");
    let created_at = session["createdAt"].as_u64().expect("createdAt");
    let updated_at = session["updatedAt"].as_u64().expect("updatedAt");
    assert!(created_at > 0, "createdAt: {created_at}");
    assert!(updated_at >= created_at);
    assert_eq!(session["contextWindow"], 128_000);

    // -- stats -------------------------------------------------------------
    assert_eq!(
        report["stats"],
        json!({
            "requests": 2,
            "inputTokens": 20,
            "outputTokens": 10,
            "toolCalls": {"read": 1},
        })
    );

    // -- requests ----------------------------------------------------------
    let requests = report["requests"].as_array().expect("requests");
    assert_eq!(requests.len(), 2, "requests: {requests:?}");

    // Request #1: user turn, tools advertised, model answers with a tool call.
    let first = &requests[0];
    assert_eq!(first["seq"], 1);
    assert_eq!(first["purpose"], "agent");
    assert_eq!(first["provider"], "openai");
    assert_eq!(first["model"], "mock");
    assert!(
        first["endpoint"]
            .as_str()
            .unwrap_or("")
            .ends_with("/v1/chat/completions"),
        "endpoint: {}",
        first["endpoint"]
    );
    assert_eq!(first["params"], json!({"stream": true, "maxTokens": null}));
    assert_eq!(
        first["messages"],
        json!([{"role": "user", "content": "read the file"}])
    );
    assert_eq!(first["messageSeqs"], json!([1]));
    assert_eq!(tool_names(first), ["bash", "edit", "read", "write"]);
    assert!(first["ts"].as_str().is_some_and(|ts| !ts.is_empty()));

    let first_response = &first["response"];
    assert_eq!(first_response["type"], "response");
    assert_eq!(first_response["requestSeq"], 1);
    assert_eq!(first_response["stopReason"], "tool_calls");
    assert!(first_response["error"].is_null(), "{first_response}");
    assert_eq!(
        first_response["usage"],
        json!({"inputTokens": 10, "outputTokens": 5})
    );
    assert!(first_response["durationMs"].is_u64(), "{first_response}");
    assert!(first_response["ts"].is_string(), "{first_response}");

    // Request #2: history with the assistant tool call + tool result; the
    // final assistant message is not part of the request.
    let second = &requests[1];
    assert_eq!(second["seq"], 2);
    assert_eq!(second["purpose"], "agent");
    assert_eq!(second["messageSeqs"], json!([1, 2, 3]));
    let second_messages = second["messages"].as_array().expect("messages");
    assert_eq!(second_messages.len(), 3, "{second_messages:?}");
    assert_eq!(second_messages[0]["role"], "user");
    assert_eq!(second_messages[1]["role"], "assistant");
    assert_eq!(
        second_messages[1]["tool_calls"][0]["id"],
        "call_report_1",
        "{:?}",
        second_messages[1]
    );
    assert_eq!(
        second_messages[1]["tool_calls"][0]["function"]["name"],
        "read"
    );
    assert_eq!(second_messages[2]["role"], "tool");
    assert_eq!(second_messages[2]["tool_call_id"], "call_report_1");
    assert!(
        second_messages[2]["content"]
            .as_str()
            .unwrap_or("")
            .contains("hello report"),
        "tool content must carry the file body: {}",
        second_messages[2]["content"]
    );
    assert_eq!(tool_names(second), ["bash", "edit", "read", "write"]);
    assert_eq!(second["response"]["requestSeq"], 2);
    assert_eq!(second["response"]["stopReason"], "stop");
    assert!(second["response"]["error"].is_null());
    assert_eq!(
        second["response"]["usage"],
        json!({"inputTokens": 10, "outputTokens": 5})
    );

    // -- events + entries --------------------------------------------------
    assert_eq!(report["events"], json!([]));

    let session_file = read_session(&data, &sid);
    let entries = session_file["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 4, "entries: {entries:?}");
    assert_eq!(report["entries"], session_file["entries"]);
    let roles: Vec<&str> = entries
        .iter()
        .map(|entry| entry["message"]["role"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    let seqs: Vec<u64> = entries.iter().map(|entry| entry["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    for entry in entries {
        assert_eq!(entry["type"], "message", "{entry}");
    }
    assert_eq!(entries[0]["message"]["content"], "read the file");
    assert_eq!(entries[1]["message"]["tool_calls"][0]["id"], "call_report_1");
    assert_eq!(entries[2]["message"]["tool_call_id"], "call_report_1");
    assert_eq!(entries[3]["message"]["content"], "read it");

    // Report == audit: each request entry embeds exactly the recorded
    // request/response pair.
    let audit_requests: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    let audit_responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(audit_requests.len(), 2);
    assert_eq!(audit_responses.len(), 2);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["messages"], audit_requests[index]["messages"]);
        assert_eq!(request["tools"], audit_requests[index]["tools"]);
        assert_eq!(request["messageSeqs"], audit_requests[index]["messageSeqs"]);
        assert_eq!(request["response"], *audit_responses[index]);
    }

    // -- /context ----------------------------------------------------------
    let context = context_text(&data, &sid);
    let lines: Vec<&str> = context.lines().collect();
    assert!(
        lines[0].starts_with("上下文：")
            && lines[0].contains(" / 128000 tokens（")
            && lines[0].ends_with('）'),
        "context line: {}",
        lines[0]
    );
    assert!(
        context.contains("消息 4 条｜工具定义 4 个｜本轮请求 #2（"),
        "context: {context}"
    );
    assert!(context.contains(&format!("  {:<9} {} 条", "user", 1)), "context: {context}");
    assert!(
        context.contains(&format!("  {:<9} {} 条", "assistant", 2)),
        "context: {context}"
    );
    assert!(context.contains(&format!("  {:<9} {} 条", "tool", 1)), "context: {context}");
    assert!(context.contains("事件：无"), "context: {context}");
    assert!(
        context.contains(&format!(
            "导出：/export json {}/audit/{sid}.report.json",
            data.display()
        )),
        "context: {context}"
    );
}

/// `/export` writes the default report path, an explicit path, and
/// `export json -` prints the same report to stdout. Unsupported formats are
/// rejected with exit code 1.
#[test]
fn export_default_explicit_and_stdout_are_consistent() {
    let temp = TempDir::new("export-paths");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![final_sse("ok")]);

    let explicit = temp.path().join("reports").join("nested").join("out.json");
    let stdin = format!("hi\n/export\n/export json {}\n/quit\n", explicit.display());
    let output = run_official_repl(&mock, &data, &[], &stdin);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let sid = session_id_from_output(&stderr(&output));
    let default_path = data.join("audit").join(format!("{sid}.report.json"));

    let out = stdout(&output);
    assert!(out.starts_with("ok\n"), "stdout: {out}");
    assert!(
        out.contains(&format!("已写出 {}\n", default_path.display())),
        "stdout: {out}"
    );
    assert!(
        out.contains(&format!("已写出 {}\n", explicit.display())),
        "stdout: {out}"
    );

    let default_text = read_text(&default_path);
    assert!(default_text.ends_with('\n'));
    let default_report: Value = serde_json::from_str(&default_text).expect("default report JSON");
    let explicit_report: Value = serde_json::from_str(&read_text(&explicit)).expect("explicit report JSON");
    assert_eq!(default_report["schema"], "mini-harness.context-report.v1");
    assert_eq!(default_report["stats"]["requests"], 1);
    assert_eq!(default_report["session"]["id"], sid);
    assert_eq!(default_report["entries"].as_array().unwrap().len(), 2);

    // Generated timestamps may differ; everything else must be identical.
    let mut a = default_report.clone();
    let mut b = explicit_report.clone();
    a.as_object_mut().unwrap().remove("generatedAt");
    b.as_object_mut().unwrap().remove("generatedAt");
    assert_eq!(a, b, "default and explicit export must match");

    // `export json -` prints the same report to stdout.
    let printed = export_stdout(&data, &sid);
    assert_eq!(printed["generatedAt"].as_str().is_some(), true);
    for key in ["schema", "session", "stats", "requests", "events", "entries"] {
        assert_eq!(printed[key], default_report[key], "field {key} differs");
    }

    // Unsupported format: rejected before any file is written.
    let rejected = run_official_offline(&data, &["--resume", &sid, "--command", "export md"]);
    assert_eq!(rejected.status.code(), Some(1));
    assert_eq!(stdout(&rejected), "");
    assert_eq!(
        stderr(&rejected),
        "error: unsupported export format `md`: only `json` is supported\n"
    );
}

/// `/context` and `/export` refuse to run without a session and do not create
/// one.
#[test]
fn context_and_export_require_a_session() {
    let temp = TempDir::new("needs-session");
    let data = temp.data_dir();

    let context = run_official_offline(&data, &["--command", "context"]);
    assert_eq!(context.status.code(), Some(1));
    assert_eq!(stdout(&context), "");
    assert_eq!(
        stderr(&context),
        "error: context 需要会话：请用 --resume <id>（或先 /new）\n"
    );

    for command in ["export", "export json -"] {
        let export = run_official_offline(&data, &["--command", command]);
        assert_eq!(export.status.code(), Some(1), "command: {command}");
        assert_eq!(stdout(&export), "");
        assert_eq!(
            stderr(&export),
            "error: export 需要会话：请用 --resume <id>（或先 /new）\n"
        );
    }

    assert_eq!(data_entries(&data), ["config.json"]);
    assert!(!data.join("sessions").exists());
    assert!(!data.join("audit").exists());
}

/// Retry events are recorded in the report (`events`) and summarized by
/// `/context`; a failed attempt still consumes a request/response pair in the
/// audit but adds no session message.
#[test]
fn report_and_context_include_retry_events() {
    let temp = TempDir::new("report-retry");
    let data = temp.data_dir();
    write_config(
        &data,
        &json!({"plugins": {"settings": {"retry": {"baseDelayMs": 5, "maxDelayMs": 20}}}}),
    );

    let mock = MockServer::start(vec![
        rate_limit_json(0, "slow down"),
        final_sse("after retry"),
    ]);
    let output = run_official(&mock, &data, &["-p", "retry me"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "after retry\n");
    let sid = session_id_from_output(&stderr(&output));

    let report = export_stdout(&data, &sid);
    assert_eq!(
        report["stats"],
        json!({"requests": 2, "inputTokens": 10, "outputTokens": 5, "toolCalls": {}})
    );
    let requests = report["requests"].as_array().expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["messages"],
        json!([{"role": "user", "content": "retry me"}])
    );
    assert_eq!(requests[0]["response"]["stopReason"], "error");
    assert_eq!(requests[0]["response"]["error"]["kind"], "http");
    assert_eq!(requests[0]["response"]["error"]["status"], 429);
    assert!(requests[0]["response"]["usage"].is_null(), "{:?}", requests[0]["response"]);
    assert_eq!(requests[1]["response"]["stopReason"], "stop");
    assert!(requests[1]["response"]["error"].is_null());
    assert_eq!(
        requests[1]["response"]["usage"],
        json!({"inputTokens": 10, "outputTokens": 5})
    );

    let events = report["events"].as_array().expect("events");
    assert_eq!(events.len(), 1, "events: {events:?}");
    assert_eq!(events[0]["type"], "event");
    assert_eq!(events[0]["kind"], "retry");
    assert_eq!(
        events[0]["detail"],
        json!({"attempt": 1, "kind": "http", "status": 429, "delayMs": 0})
    );

    // Errors never become session messages: only the final user/assistant pair.
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2, "entries: {entries:?}");
    assert_eq!(entries[0]["message"]["role"], "user");
    assert_eq!(entries[1]["message"]["content"], "after retry");

    let context = context_text(&data, &sid);
    assert!(
        context.contains("消息 2 条｜工具定义 4 个｜本轮请求 #2（"),
        "context: {context}"
    );
    assert!(
        context.contains("事件："),
        "context: {context}"
    );
    assert!(
        context.contains("retry 第 1 次 http status=429 延迟 0ms"),
        "context: {context}"
    );
}

// ---------------------------------------------------------------------------
// session v2
// ---------------------------------------------------------------------------

/// `--resume` (and its alias `--session`) continues the stored conversation:
/// the model sees the prior messages, session seqs and audit request seqs keep
/// increasing, and the audit log is appended to rather than replaced.
#[test]
fn resume_continues_session_message_and_audit_sequence() {
    let temp = TempDir::new("resume-seq");
    let data = temp.data_dir();

    let mock1 = MockServer::start(vec![final_sse("one")]);
    let first = run_official(&mock1, &data, &["-p", "first"]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert_eq!(stdout(&first), "one\n");
    let sid = session_id_from_output(&stderr(&first));
    let after_first = read_session(&data, &sid);
    assert_eq!(after_first["schema"], 2);
    assert_eq!(after_first["entries"].as_array().unwrap().len(), 2);
    assert_eq!(read_audit(&data, &sid).len(), 2);

    // Second turn through `--resume`: same session id, history carried over.
    let mock2 = MockServer::start(vec![final_sse("two")]);
    let second = run_official(&mock2, &data, &["--resume", &sid, "-p", "second"]);
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert_eq!(stdout(&second), "two\n");
    assert_eq!(session_id_from_output(&stderr(&second)), sid);
    let request2 = mock2.requests().remove(0).json();
    assert_eq!(
        request2["messages"],
        json!([
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "one"},
            {"role": "user", "content": "second"},
        ])
    );
    let after_second = read_session(&data, &sid);
    let entries = after_second["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 4, "entries: {entries:?}");
    let seqs: Vec<u64> = entries.iter().map(|entry| entry["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    assert_eq!(entries[1]["message"]["content"], "one");
    assert_eq!(entries[2]["message"]["content"], "second");
    assert_eq!(entries[3]["message"]["content"], "two");
    assert_eq!(after_second["created_at"], after_first["created_at"]);
    assert!(after_second["updated_at"].as_u64().unwrap() >= after_first["updated_at"].as_u64().unwrap());
    assert_eq!(after_second["id"], sid);
    assert_eq!(after_second["provider"], "openai");
    assert_eq!(after_second["model"], "mock");

    let audit2 = read_audit(&data, &sid);
    assert_eq!(audit2.len(), 4, "audit: {audit2:?}");
    let request_seqs: Vec<u64> = audit2
        .iter()
        .filter(|line| line["type"] == "request")
        .map(|line| line["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(request_seqs, [1, 2]);
    let responses: Vec<&Value> = audit2.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["requestSeq"], 1);
    assert_eq!(responses[1]["requestSeq"], 2);
    let requests2: Vec<&Value> = audit2.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests2[1]["messages"], request2["messages"]);
    assert_eq!(requests2[1]["messageSeqs"], json!([1, 2, 3]));

    // Third turn through the `--session` alias.
    let mock3 = MockServer::start(vec![final_sse("three")]);
    let third = run_official(&mock3, &data, &["--session", &sid, "-p", "third"]);
    assert!(third.status.success(), "stderr: {}", stderr(&third));
    assert_eq!(stdout(&third), "three\n");
    assert_eq!(session_id_from_output(&stderr(&third)), sid);
    let request3 = mock3.requests().remove(0).json();
    assert_eq!(
        request3["messages"],
        json!([
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "one"},
            {"role": "user", "content": "second"},
            {"role": "assistant", "content": "two"},
            {"role": "user", "content": "third"},
        ])
    );
    let after_third = read_session(&data, &sid);
    let entries3 = after_third["entries"].as_array().expect("entries");
    assert_eq!(entries3.len(), 6, "entries: {entries3:?}");
    assert_eq!(entries3[5]["message"]["content"], "three");

    let audit3 = read_audit(&data, &sid);
    let request_seqs3: Vec<u64> = audit3
        .iter()
        .filter(|line| line["type"] == "request")
        .map(|line| line["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(request_seqs3, [1, 2, 3]);
    let requests3: Vec<&Value> = audit3.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests3[2]["messages"], request3["messages"]);
    assert_eq!(requests3[2]["messageSeqs"], json!([1, 2, 3, 4, 5]));
    assert!(
        audit3.iter().all(|line| line["type"] != "event"),
        "no events expected: {audit3:?}"
    );

    let context = context_text(&data, &sid);
    assert!(
        context.contains("消息 6 条｜工具定义 4 个｜本轮请求 #3（"),
        "context: {context}"
    );
    assert!(context.contains(&format!("  {:<9} {} 条", "user", 3)), "context: {context}");
    assert!(
        context.contains(&format!("  {:<9} {} 条", "assistant", 3)),
        "context: {context}"
    );
}

/// `--resume` wins when both `--resume` and `--session` are given; the other
/// session is left untouched.
#[test]
fn resume_takes_precedence_over_session_flag() {
    let temp = TempDir::new("resume-precedence");
    let data = temp.data_dir();

    let mock_a = MockServer::start(vec![final_sse("a1")]);
    let run_a = run_official(&mock_a, &data, &["-p", "alpha"]);
    assert!(run_a.status.success(), "stderr: {}", stderr(&run_a));
    let sid_a = session_id_from_output(&stderr(&run_a));

    let mock_b = MockServer::start(vec![final_sse("b1")]);
    let run_b = run_official(&mock_b, &data, &["-p", "beta"]);
    assert!(run_b.status.success(), "stderr: {}", stderr(&run_b));
    let sid_b = session_id_from_output(&stderr(&run_b));
    assert_ne!(sid_a, sid_b);

    let session_b_before = read_session(&data, &sid_b);
    let audit_b_before = read_audit(&data, &sid_b);

    let mock = MockServer::start(vec![final_sse("a2")]);
    let output = run_official(
        &mock,
        &data,
        &["--resume", &sid_a, "--session", &sid_b, "-p", "gamma"],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "a2\n");
    assert_eq!(session_id_from_output(&stderr(&output)), sid_a);

    let request = mock.requests().remove(0).json();
    assert_eq!(
        request["messages"],
        json!([
            {"role": "user", "content": "alpha"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": "gamma"},
        ]),
        "the request must continue session A, not B"
    );
    let audit_a = read_audit(&data, &sid_a);
    let requests_a: Vec<&Value> = audit_a.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_a.len(), 2, "audit A: {audit_a:?}");
    assert_eq!(requests_a[1]["seq"], 2);
    assert_eq!(requests_a[1]["messageSeqs"], json!([1, 2, 3]));

    let session_a = read_session(&data, &sid_a);
    assert_eq!(session_a["entries"].as_array().unwrap().len(), 4);
    assert_eq!(
        session_a["entries"][3]["message"]["content"],
        "a2"
    );

    // Session B is untouched.
    assert_eq!(read_session(&data, &sid_b), session_b_before);
    assert_eq!(read_audit(&data, &sid_b), audit_b_before);

    // `--session` alone also honours the flag (matching `--resume`).
    let mock_alias = MockServer::start(vec![final_sse("b2")]);
    let alias = run_official(&mock_alias, &data, &["--session", &sid_b, "-p", "delta"]);
    assert!(alias.status.success(), "stderr: {}", stderr(&alias));
    assert_eq!(session_id_from_output(&stderr(&alias)), sid_b);
    let session_b_after = read_session(&data, &sid_b);
    assert_eq!(session_b_after["entries"].as_array().unwrap().len(), 4);
    assert_eq!(session_b_after["entries"][3]["message"]["content"], "b2");
}

/// Resuming a missing, malformed, future-schema or traversal session id fails
/// cleanly with exit code 1 before any provider request or audit write.
#[test]
fn resume_error_paths() {
    let temp = TempDir::new("resume-errors");
    let data = temp.data_dir();
    let sessions = data.join("sessions");
    fs::create_dir_all(&sessions).expect("create sessions dir");
    fs::write(
        sessions.join("future.json"),
        r#"{"schema":3,"id":"future","provider":"openai","model":"mock","created_at":1,"updated_at":1,"entries":[]}"#,
    )
    .expect("write future session");
    fs::write(sessions.join("bad.json"), "{not json").expect("write bad session");

    // Missing session file.
    let missing = run_official_offline(&data, &["--resume", "missing", "-p", "hi"]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(stdout(&missing), "");
    let missing_stderr = stderr(&missing);
    assert!(
        missing_stderr.starts_with(&format!(
            "error: cannot read session {}/sessions/missing.json: ",
            data.display()
        )),
        "stderr: {missing_stderr}"
    );
    assert!(missing_stderr.contains("No such file"), "stderr: {missing_stderr}");

    // The `--session` alias takes the same error path.
    let alias_missing = run_official_offline(&data, &["--session", "missing", "-p", "hi"]);
    assert_eq!(alias_missing.status.code(), Some(1));
    assert!(stderr(&alias_missing).starts_with("error: cannot read session "));

    // Path traversal is rejected by session id validation.
    let evil = run_official_offline(&data, &["--resume", "../evil", "-p", "hi"]);
    assert_eq!(evil.status.code(), Some(1));
    assert_eq!(stdout(&evil), "");
    assert_eq!(
        stderr(&evil),
        "error: session id may only contain letters, digits, '-' and '_'\n"
    );
    assert!(!data.join("evil.json").exists(), "traversal must not write outside sessions/");
    assert!(!temp.path().join("evil.json").exists());

    // Commands that open an explicit session validate the id before anything
    // else, so context/export cannot be used to probe arbitrary paths either.
    for args in [
        ["--resume", "../evil", "--command", "context"],
        ["--resume", "../evil", "--command", "export json -"],
        ["--session", "../evil", "--command", "context"],
        ["--session", "../evil", "--command", "export json -"],
    ] {
        let out = run_official_offline(&data, &args);
        assert_eq!(out.status.code(), Some(1), "args: {args:?}");
        assert_eq!(stdout(&out), "", "args: {args:?}");
        assert_eq!(
            stderr(&out),
            "error: session id may only contain letters, digits, '-' and '_'\n",
            "args: {args:?}"
        );
    }
    assert!(!data.join("evil.json").exists());
    assert!(!temp.path().join("evil.json").exists());

    // Future schema is refused rather than silently misread.
    let future = run_official_offline(&data, &["--resume", "future", "-p", "hi"]);
    assert_eq!(future.status.code(), Some(1));
    assert_eq!(stdout(&future), "");
    assert_eq!(
        stderr(&future),
        "error: session future uses schema 3 but this build understands up to 2\n"
    );

    // Malformed JSON is reported with the file path.
    let bad = run_official_offline(&data, &["--resume", "bad", "-p", "hi"]);
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(stdout(&bad), "");
    let bad_stderr = stderr(&bad);
    assert!(
        bad_stderr.starts_with(&format!(
            "error: invalid session file {}/sessions/bad.json: ",
            data.display()
        )),
        "stderr: {bad_stderr}"
    );

    // None of the failed resumes created an audit log or a session.
    assert!(!data.join("audit").exists(), "audit dir must not be created");
    let mut names: Vec<String> = fs::read_dir(&sessions)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["bad.json", "future.json"]);
}

/// `--list-sessions` and `/sessions` share one format: newest first, with a
/// 60-character preview of the first user message. Invalid files are skipped
/// with a warning; invalid ids and non-session files are ignored silently.
#[test]
fn list_sessions_ordering_format_and_warnings() {
    let temp = TempDir::new("list-sessions");
    let data = temp.data_dir();

    write_session_file(
        &data,
        "s-old",
        &session_fixture(
            "s-old",
            100,
            "openai",
            "mock",
            &[("user", "older question"), ("assistant", "older answer")],
        ),
    );
    write_session_file(
        &data,
        "s-new",
        &session_fixture(
            "s-new",
            300,
            "openai",
            "mock",
            &[
                ("user", "newer\nquestion  with   spaces"),
                ("assistant", "newer answer"),
            ],
        ),
    );
    let long_prompt = format!("{}{}", "a".repeat(60), "b".repeat(20));
    write_session_file(
        &data,
        "s-long",
        &session_fixture(
            "s-long",
            200,
            "openai",
            "mock",
            &[("user", &long_prompt)],
        ),
    );
    write_session_file(
        &data,
        "s-mid",
        &session_fixture(
            "s-mid",
            250,
            "openai",
            "mock",
            &[("user", "middle prompt"), ("assistant", "middle answer")],
        ),
    );
    fs::write(data.join("sessions").join("broken.json"), "{not json").expect("write broken");
    write_session_file(
        &data,
        "future",
        &json!({
            "schema": 3, "id": "future", "provider": "openai", "model": "mock",
            "created_at": 1, "updated_at": 1, "entries": [],
        }),
    );
    fs::write(
        data.join("sessions").join("bad name.json"),
        serde_json::to_string(&session_fixture("bad name", 400, "openai", "mock", &[("user", "x")])).unwrap(),
    )
    .expect("write bad-name session");
    fs::write(data.join("sessions").join("notes.txt"), "ignore me").expect("write notes");
    fs::write(data.join("sessions").join(".hidden.json"), "{}").expect("write hidden");

    let listed = run_official_offline(&data, &["--list-sessions"]);
    assert!(listed.status.success(), "stderr: {}", stderr(&listed));

    let long_preview = format!("{}…", "a".repeat(60));
    let expected_stdout = format!(
        "s-new  openai  mock  2 messages  newer question with spaces\n\
         s-mid  openai  mock  2 messages  middle prompt\n\
         s-long  openai  mock  1 messages  {long_preview}\n\
         s-old  openai  mock  2 messages  older question\n"
    );
    assert_eq!(stdout(&listed), expected_stdout);

    let warnings_text = stderr(&listed);
    let warnings: Vec<&str> = warnings_text.lines().collect();
    assert_eq!(warnings.len(), 2, "warnings: {warnings:?}");
    let expected_broken = format!(
        "warning: skipping {}/sessions/broken.json: invalid session file ",
        data.display()
    );
    let expected_future = format!(
        "warning: skipping {}/sessions/future.json: session future uses schema 3 but this build understands up to 2",
        data.display()
    );
    assert!(
        warnings.iter().any(|line| line.starts_with(&expected_broken)),
        "warnings: {warnings:?}"
    );
    assert!(warnings.contains(&expected_future.as_str()), "warnings: {warnings:?}");

    // `--command sessions` is the same listing.
    let command = run_official_offline(&data, &["--command", "sessions"]);
    assert!(command.status.success(), "stderr: {}", stderr(&command));
    assert_eq!(stdout(&command), expected_stdout);
    assert_eq!(
        stderr(&command).lines().count(),
        2,
        "warnings: {}",
        stderr(&command)
    );

    // `/sessions` in the REPL lists the freshly created current session first
    // (0 messages, empty preview), then the saved sessions newest-first.
    let repl = run_official_repl(&MockServer::start(vec![]), &data, &[], "/sessions\n/quit\n");
    assert!(repl.status.success(), "stderr: {}", stderr(&repl));
    let repl_sid = session_id_from_output(&stderr(&repl));
    let repl_stdout = stdout(&repl);
    let repl_lines: Vec<&str> = repl_stdout.lines().collect();
    assert_eq!(repl_lines.len(), 5, "stdout: {repl_stdout}");
    assert_eq!(repl_lines[0], format!("{repl_sid}  openai  mock  0 messages  "));
    assert_eq!(repl_lines[1], "s-new  openai  mock  2 messages  newer question with spaces");
    assert_eq!(repl_lines[2], "s-mid  openai  mock  2 messages  middle prompt");
    assert_eq!(
        repl_lines[3],
        format!("s-long  openai  mock  1 messages  {long_preview}")
    );
    assert_eq!(repl_lines[4], "s-old  openai  mock  2 messages  older question");
}

/// `/new` starts a fresh session, turns after it go to the new session, and
/// `/resume <id>` switches back so subsequent turns continue the old session
/// (and its audit sequence) rather than the new one.
#[test]
fn repl_new_and_resume_switch_sessions() {
    let temp = TempDir::new("repl-switch");
    let data = temp.data_dir();

    let mock_first = MockServer::start(vec![final_sse("a1")]);
    let first = run_official(&mock_first, &data, &["-p", "u1"]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    let sid_a = session_id_from_output(&stderr(&first));

    // u2 -> A, /new -> B, b1 -> B, /resume A, a3 -> A.
    let mock = MockServer::start(vec![
        final_sse("a2"),
        final_sse("b-answer"),
        final_sse("a4"),
    ]);
    let stdin = format!("u2\n/new\nb1\n/context\n/resume {sid_a}\n/context\na3\n/quit\n");
    let output = run_official_repl(&mock, &data, &["--resume", &sid_a], &stdin);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    let err = stderr(&output);

    // The banner names the resumed session A.
    assert!(
        err.contains(&format!("session {sid_a} ·")),
        "banner must show session A: {err}"
    );
    let sid_b = parse_prefixed_line(&out, "new session ");
    assert_ne!(sid_b, sid_a, "`/new` must allocate a different session id");
    assert_eq!(parse_prefixed_line(&out, "resumed session "), sid_a);

    // Model answered B's turn and A's follow-up turn.
    assert!(out.contains("a2\n"), "stdout: {out}");
    assert!(out.contains("b-answer\n"), "stdout: {out}");
    assert!(out.contains("a4\n"), "stdout: {out}");

    // `/context` in B (after one turn) and in A (after two turns).
    assert!(
        out.contains("消息 2 条｜工具定义 4 个｜本轮请求 #1（"),
        "context for B missing: {out}"
    );
    assert!(
        out.contains("消息 4 条｜工具定义 4 个｜本轮请求 #2（"),
        "context for A missing: {out}"
    );

    // Both sessions exist on disk; the new session file was created by /new
    // even though its first turn came later.
    assert!(data.join("sessions").join(format!("{sid_a}.json")).exists());
    assert!(data.join("sessions").join(format!("{sid_b}.json")).exists());

    // Session A: u1, a1, u2, a2, a3, a4.
    let session_a = read_session(&data, &sid_a);
    let entries_a = session_a["entries"].as_array().expect("A entries");
    assert_eq!(entries_a.len(), 6, "A entries: {entries_a:?}");
    let contents_a: Vec<&str> = entries_a
        .iter()
        .map(|entry| entry["message"]["content"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(contents_a, ["u1", "a1", "u2", "a2", "a3", "a4"]);

    // Session B: b1, b-answer.
    let session_b = read_session(&data, &sid_b);
    let entries_b = session_b["entries"].as_array().expect("B entries");
    assert_eq!(entries_b.len(), 2, "B entries: {entries_b:?}");
    assert_eq!(entries_b[0]["message"]["content"], "b1");
    assert_eq!(entries_b[1]["message"]["content"], "b-answer");

    // Audit A has three requests; the third one carries A's full history and
    // was appended after switching back from B.
    let audit_a = read_audit(&data, &sid_a);
    let requests_a: Vec<&Value> = audit_a.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_a.len(), 3, "audit A: {audit_a:?}");
    let seqs_a: Vec<u64> = requests_a.iter().map(|line| line["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs_a, [1, 2, 3]);
    assert_eq!(
        requests_a[1]["messages"],
        json!([
            {"role": "user", "content": "u1"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": "u2"},
        ])
    );
    assert_eq!(requests_a[1]["messageSeqs"], json!([1, 2, 3]));
    assert_eq!(
        requests_a[2]["messages"],
        json!([
            {"role": "user", "content": "u1"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": "u2"},
            {"role": "assistant", "content": "a2"},
            {"role": "user", "content": "a3"},
        ])
    );
    assert_eq!(requests_a[2]["messageSeqs"], json!([1, 2, 3, 4, 5]));

    // Audit B has exactly one request, for b1 only.
    let audit_b = read_audit(&data, &sid_b);
    let requests_b: Vec<&Value> = audit_b.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests_b.len(), 1, "audit B: {audit_b:?}");
    assert_eq!(requests_b[0]["seq"], 1);
    assert_eq!(
        requests_b[0]["messages"],
        json!([{"role": "user", "content": "b1"}])
    );
    assert_eq!(requests_b[0]["messageSeqs"], json!([1]));
}

/// A schema-1 session file is migrated to schema 2 on resume: `context.originals`
/// are sorted by their old seq and renumbered from 1, `blocks`/`absorbed` are
/// dropped, timestamps and provider/model survive, and the model sees the
/// migrated history on the next turn.
#[test]
fn v1_session_is_migrated_on_resume() {
    let temp = TempDir::new("v1-migrate");
    let data = temp.data_dir();
    let v1 = json!({
        "schema": 1,
        "provider": "openai",
        "model": "mock",
        "created_at": 1000,
        "updated_at": 2000,
        "context": {
            "originals": [
                {"seq": 20, "message": {"role": "assistant", "content": "v1 answer"}},
                {"seq": 10, "message": {"role": "user", "content": "v1 question"}},
            ],
            "blocks": [{"id": "b1", "summary": "stale"}],
            "absorbed": {"b1": [10, 20]},
        },
    });
    write_session_file(&data, "old1", &v1);

    let mock = MockServer::start(vec![final_sse("v2 answer")]);
    let output = run_official(&mock, &data, &["--resume", "old1", "-p", "follow up"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "v2 answer\n");
    assert_eq!(session_id_from_output(&stderr(&output)), "old1");

    // The model sees the migrated (sorted) history plus the new user message.
    let request = mock.requests().remove(0).json();
    assert_eq!(
        request["messages"],
        json!([
            {"role": "user", "content": "v1 question"},
            {"role": "assistant", "content": "v1 answer"},
            {"role": "user", "content": "follow up"},
        ])
    );
    // The file on disk was rewritten as schema 2.
    let migrated = read_session(&data, "old1");
    assert_eq!(migrated["schema"], 2, "migrated: {migrated}");
    assert!(migrated.get("context").is_none(), "v1 context must be dropped");
    assert_eq!(migrated["id"], "old1");
    assert_eq!(migrated["provider"], "openai");
    assert_eq!(migrated["model"], "mock");
    assert_eq!(migrated["created_at"], 1000);
    assert!(migrated["updated_at"].as_u64().unwrap() >= 2000);
    let entries = migrated["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 4, "entries: {entries:?}");
    let seqs: Vec<u64> = entries.iter().map(|entry| entry["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    let contents: Vec<&str> = entries
        .iter()
        .map(|entry| entry["message"]["content"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(contents, ["v1 question", "v1 answer", "follow up", "v2 answer"]);

    let audit = read_audit(&data, "old1");
    let requests: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["seq"], 1);
    assert_eq!(requests[0]["messageSeqs"], json!([1, 2, 3]));
}

/// Migration also happens when a v1 file is loaded by an offline `--command`
/// run or by `--list-sessions` (which rewrites the file in place).
#[test]
fn v1_migration_also_happens_for_list_and_offline_command() {
    let temp = TempDir::new("v1-migrate-list");
    let data = temp.data_dir();

    // old2: out-of-order originals, no model, no id field.
    write_session_file(
        &data,
        "old2",
        &json!({
            "schema": 1,
            "provider": "openai",
            "created_at": 42,
            "updated_at": 77,
            "context": {
                "originals": [
                    {"seq": 5, "message": {"role": "assistant", "content": "old-a"}},
                    {"seq": 2, "message": {"role": "user", "content": "old-u"}},
                ],
            },
        }),
    );
    // old3: a simple v1 session without a model field that `--list-sessions`
    // should migrate + list (the default empty model is kept on pure list).
    write_session_file(
        &data,
        "old3",
        &json!({
            "schema": 1,
            "provider": "openai",
            "created_at": 7,
            "updated_at": 8,
            "context": {
                "originals": [
                    {"seq": 1, "message": {"role": "user", "content": "listed v1"}},
                ],
            },
        }),
    );

    // Offline `/context` on a v1 session migrates and works (no request yet, so
    // no tool definitions are known from audit).
    let context = context_text(&data, "old2");
    assert!(
        context.contains("消息 2 条｜工具定义 0 个"),
        "context: {context}"
    );
    assert!(context.contains(&format!("  {:<9} {} 条", "user", 1)), "context: {context}");
    assert!(
        context.contains(&format!("  {:<9} {} 条", "assistant", 1)),
        "context: {context}"
    );
    assert!(context.contains("事件：无"), "context: {context}");
    assert!(
        context.contains(&format!(
            "导出：/export json {}/audit/old2.report.json",
            data.display()
        )),
        "context: {context}"
    );

    let old2 = read_session(&data, "old2");
    assert_eq!(old2["schema"], 2, "old2: {old2}");
    assert_eq!(old2["provider"], "openai");
    // Migration defaults the model to "", but resuming resolves `--model mock`
    // and persists that effective model on the session.
    assert_eq!(old2["model"], "mock");
    assert_eq!(old2["created_at"], 42);
    assert_eq!(old2["updated_at"], 77);
    let entries = old2["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2, "old2 entries: {entries:?}");
    assert_eq!(entries[0]["seq"], 1);
    assert_eq!(entries[0]["message"]["content"], "old-u");
    assert_eq!(entries[1]["seq"], 2);
    assert_eq!(entries[1]["message"]["content"], "old-a");

    // `--list-sessions` migrates old3 on load and sorts by old updated_at.
    // old2 now carries the resolved model; old3 keeps its migrated empty model
    // (two separators collapse into the `openai` / `1 messages` gap).
    let listed = run_official_offline(&data, &["--list-sessions"]);
    assert!(listed.status.success(), "stderr: {}", stderr(&listed));
    assert_eq!(stderr(&listed), "");
    let expected = format!(
        "old2  openai  mock  2 messages  old-u\n\
         old3  openai    1 messages  listed v1\n"
    );
    assert_eq!(stdout(&listed), expected);
    let old3 = read_session(&data, "old3");
    assert_eq!(old3["schema"], 2, "old3: {old3}");
    assert_eq!(old3["model"], "");
    assert_eq!(old3["created_at"], 7);
    assert_eq!(old3["updated_at"], 8);
    let entries3 = old3["entries"].as_array().expect("entries");
    assert_eq!(entries3.len(), 1);
    assert_eq!(entries3[0]["seq"], 1);
    assert_eq!(entries3[0]["message"]["content"], "listed v1");
}

// ---------------------------------------------------------------------------
// session-free command mode
// ---------------------------------------------------------------------------

const HELP_COMMANDS: &str = "\
commands:
/help                  show this help
/new                   start a fresh session
/resume <id>           switch to a saved session
/sessions              list saved sessions
/status                show session, model, plugins and context usage
/plugins               list plugins and their state
/tools                 list tools currently available to the model
/context               show the context summary (session + audit)
/export [json] [path]  write the context report (default: data/audit/<id>.report.json; `-` = stdout)
/compress [range]      ask the model to compress a range with the ctx-compress tool
/quit                  save and exit
";

fn expected_help(with_plugin_commands: bool) -> String {
    let mut out = HELP_COMMANDS.to_string();
    if with_plugin_commands {
        out.push_str("plugin commands:\n  /compact  Summarize older messages and compact the context\n");
    }
    out.push_str("anything else is sent to the model as a user message.\n");
    out
}

/// `--command plugins|tools|help|sessions|status|quit` are session-free: they
/// never create a session or audit log and never contact the model (the base
/// URL is unreachable). Unknown commands exit 2; empty commands exit 1.
#[test]
fn command_mode_is_session_free() {
    let temp = TempDir::new("command-mode");
    let data = temp.data_dir();

    // `help` with the 7 default plugins lists plugin commands.
    let help = run_official_offline(&data, &["--command", "help"]);
    assert!(help.status.success(), "stderr: {}", stderr(&help));
    assert_eq!(stdout(&help), expected_help(true));
    assert_eq!(stderr(&help), "");
    assert_eq!(data_entries(&data), ["config.json"]);

    // A leading slash is accepted and yields the same help.
    let slash_help = run_official_offline(&data, &["--command", "/help"]);
    assert!(slash_help.status.success(), "stderr: {}", stderr(&slash_help));
    assert_eq!(stdout(&slash_help), expected_help(true));

    // `--no-plugins help` omits the plugin command section but keeps builtins.
    let no_plugins = run_offline(&data, &["--no-plugins", "--command", "help"]);
    assert!(no_plugins.status.success(), "stderr: {}", stderr(&no_plugins));
    assert_eq!(stdout(&no_plugins), expected_help(false));
    assert!(!stdout(&no_plugins).contains("/compact"), "stdout: {}", stdout(&no_plugins));

    // `tools` is session-free; tool name/description output is covered by
    // `tools_command_lists_available_tools` in `acceptance_core.rs`.
    let tools = run_official_offline(&data, &["--command", "tools"]);
    assert!(tools.status.success(), "stderr: {}", stderr(&tools));
    assert_eq!(stderr(&tools), "");
    assert!(!stdout(&tools).trim().is_empty(), "tools output: {:?}", stdout(&tools));
    assert_eq!(data_entries(&data), ["config.json"]);

    // `plugins` still loads plugins but creates no session/audit.
    let plugins = run_official_offline(&data, &["--command", "plugins"]);
    assert!(plugins.status.success(), "stderr: {}", stderr(&plugins));
    assert_eq!(stderr(&plugins), "");
    assert!(
        stdout(&plugins).starts_with("plugins: 7/13 enabled, 7 running\n"),
        "stdout: {}",
        stdout(&plugins)
    );
    assert_eq!(data_entries(&data), ["config.json"]);

    // `status` in command mode: no session, mode=command.
    let status = run_official_offline(&data, &["--command", "status"]);
    assert!(status.status.success(), "stderr: {}", stderr(&status));
    assert_eq!(stderr(&status), "");
    let status_out = stdout(&status);
    assert!(status_out.contains("session: (none)\n"), "status: {status_out}");
    assert!(status_out.contains("mode: command\n"), "status: {status_out}");
    assert!(status_out.contains("plugins: 7/13 enabled, 7 running\n"), "status: {status_out}");
    assert_eq!(data_entries(&data), ["config.json"]);

    // `sessions` works on a fresh data dir without creating anything.
    let sessions = run_official_offline(&data, &["--command", "sessions"]);
    assert!(sessions.status.success(), "stderr: {}", stderr(&sessions));
    assert_eq!(stderr(&sessions), "");
    assert_eq!(
        stdout(&sessions),
        format!("no sessions in {}/sessions\n", data.display())
    );
    assert_eq!(data_entries(&data), ["config.json"]);

    // `quit` is a no-op success.
    let quit = run_official_offline(&data, &["--command", "quit"]);
    assert!(quit.status.success(), "stderr: {}", stderr(&quit));
    assert_eq!(stdout(&quit), "");
    assert_eq!(stderr(&quit), "");
    assert_eq!(data_entries(&data), ["config.json"]);

    // Unknown command: exit 2 and a hint to use /help.
    let unknown = run_official_offline(&data, &["--command", "nosuch"]);
    assert_eq!(unknown.status.code(), Some(2), "stderr: {}", stderr(&unknown));
    assert_eq!(stdout(&unknown), "");
    assert_eq!(
        stderr(&unknown),
        "error: unknown command `nosuch` (try /help)\n"
    );
    assert_eq!(data_entries(&data), ["config.json"]);

    // Empty command: exit 1.
    let empty = run_official_offline(&data, &["--command", "   "]);
    assert_eq!(empty.status.code(), Some(1), "stderr: {}", stderr(&empty));
    assert_eq!(stdout(&empty), "");
    assert_eq!(stderr(&empty), "error: --command: empty command\n");
    assert_eq!(data_entries(&data), ["config.json"]);

    // Across every command above, no session or audit artefacts appeared.
    assert!(!data.join("sessions").exists(), "sessions dir must not exist");
    assert!(!data.join("audit").exists(), "audit dir must not exist");
}

/// Credentials embedded in the base URL (userinfo and query) must never reach
/// the audit log, the session file, the exported report or `/context` output.
#[test]
fn endpoint_secrets_are_redacted_in_audit_and_export() {
    let temp = TempDir::new("endpoint-redaction");
    let data = temp.data_dir();
    let data_arg = data.to_str().expect("utf-8 data dir");
    let mock = MockServer::start(vec![final_sse("redacted")]);
    let base = mock.base_url();
    let authority = base
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/v1"))
        .expect("mock base url has http://<host>:<port>/v1 shape");
    let raw_url = format!("http://user:topsecret@{authority}/v1?api_key=sk-topsecret");

    let output = run_clean(
        &[
            "--data-dir",
            data_arg,
            "--provider",
            "openai",
            "--base-url",
            &raw_url,
            "--model",
            "mock",
            "-p",
            "hi",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "request with userinfo/query base URL failed; stderr: {}",
        stderr(&output)
    );
    assert_eq!(stdout(&output), "redacted\n");
    assert_eq!(mock.requests().len(), 1);
    let sid = session_id_from_output(&stderr(&output));

    let expected_endpoint = format!("http://{authority}/v1");
    let report = export_stdout(&data, &sid);
    let endpoint = report["requests"][0]["endpoint"]
        .as_str()
        .unwrap_or("");
    assert_eq!(endpoint, expected_endpoint, "report endpoint must be redacted");

    let audit_path = data.join("audit").join(format!("{sid}.jsonl"));
    let session_path = data.join("sessions").join(format!("{sid}.json"));
    let audit_text = fs::read_to_string(&audit_path).expect("read audit log");
    let session_text = fs::read_to_string(&session_path).expect("read session file");
    let report_text = serde_json::to_string(&report).expect("serialize report");
    let context = context_text(&data, &sid);
    for (label, text) in [
        ("audit", audit_text),
        ("session", session_text),
        ("report", report_text),
        ("context", context),
    ] {
        assert!(
            !text.contains("topsecret") && !text.contains("sk-"),
            "{label} leaked credentials from the base URL:\n{text}"
        );
    }
}
