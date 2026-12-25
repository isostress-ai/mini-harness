//! Acceptance tests for plugin loading and enable/disable
//! rules, the four built-in tools, the permission plugin and the retry plugin.
//!
//! Everything here drives the real `mini-harness` binary against the official
//! plugin directory (`<repo>/plugins`) and a local mock OpenAI server.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};

fn abs(workspace: &std::path::Path, name: &str) -> String {
    workspace.join(name).to_string_lossy().to_string()
}

// ---------------------------------------------------------------------------
// plugin loading + defaults
// ---------------------------------------------------------------------------

/// Default plugin set: 7 enabled / 6 disabled of the 13 official plugins, with
/// the expected state, order and `commands=`/`events=`/`tools=` suffixes.
/// `--command plugins` is session-free: no `sessions/` or `audit/` directory.
#[test]
fn default_plugin_set_is_seven_of_thirteen() {
    let temp = TempDir::new("default-plugins");
    let data = temp.data_dir();

    let output = run_official_offline(&data, &["--command", "plugins"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");

    let expected = "\
plugins: 7/13 enabled, 7 running
  ctx-summary  running  context summary  0.1.0-alpha.1  commands=compact events=context
  ctx-truncate  running  context truncation  0.1.0-alpha.1  events=tool_result
  permission  disabled  permission  0.1.0-alpha.1
  retry  running  retry  0.1.0-alpha.1  events=provider_error
  tool-bash  running  bash  0.1.0-alpha.1  tools=1
  tool-edit  running  edit  0.1.0-alpha.1  tools=1
  tool-find  disabled  find  0.1.0-alpha.1
  tool-grep  disabled  grep  0.1.0-alpha.1
  tool-ls  disabled  ls  0.1.0-alpha.1
  tool-read  running  read  0.1.0-alpha.1  tools=1
  tool-write  running  write  0.1.0-alpha.1  tools=1
  usage  disabled  usage  0.1.0-alpha.1
  ctx-compress  disabled  context compression  0.1.0-alpha.1
";
    assert_eq!(stdout(&output), expected);

    // Session-free: no sessions/audit files were created.
    assert!(!data.join("sessions").exists(), "sessions dir must not exist");
    assert!(!data.join("audit").exists(), "audit dir must not exist");
}

#[test]
fn enable_disable_flags_and_no_plugins() {
    let temp = TempDir::new("flags");
    let data = temp.data_dir();

    // `--no-plugins`: nothing loaded, no tools, no commands.
    let output = run_official_offline(&data, &["--no-plugins", "--command", "plugins"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "plugins: 0/0 enabled, 0 running\n");

    let output = run_official_offline(&data, &["--no-plugins", "--command", "tools"]);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "no tools (plugins disabled or none loaded)\n");

    let output = run_official_offline(&data, &["--no-plugins", "--command", "status"]);
    assert!(output.status.success());
    let out = stdout(&output);
    assert!(out.contains("plugins: 0/0 enabled, 0 running\n"), "{out}");
    assert!(out.contains("tools: (none)\n"), "{out}");

    // `--disable tool-bash`: 6/13 enabled, only 6 running, bash is disabled.
    let output = run_official_offline(&data, &["--disable", "tool-bash", "--command", "plugins"]);
    assert!(output.status.success());
    let out = stdout(&output);
    assert!(out.starts_with("plugins: 6/13 enabled, 6 running\n"), "{out}");
    assert!(out.contains("  tool-bash  disabled  bash  0.1.0-alpha.1\n"), "{out}");
    assert!(out.contains("  tool-read  running  read  0.1.0-alpha.1  tools=1\n"), "{out}");

    // `--enable` turns on default-off plugins without touching the default set.
    let output = run_official_offline(
        &data,
        &[
            "--enable",
            "ctx-compress",
            "--enable",
            "tool-ls",
            "--enable",
            "usage",
            "--command",
            "plugins",
        ],
    );
    assert!(output.status.success());
    let out = stdout(&output);
    assert!(out.starts_with("plugins: 10/13 enabled, 10 running\n"), "{out}");
    assert!(
        out.contains("  ctx-compress  running  context compression  0.1.0-alpha.1  tools=5 events=context\n"),
        "{out}"
    );
    assert!(out.contains("  tool-ls  running  ls  0.1.0-alpha.1  tools=1\n"), "{out}");
    assert!(
        out.contains("  usage  running  usage  0.1.0-alpha.1  commands=usage events=turn_end\n"),
        "{out}"
    );

    // `--disable` wins over `--enable`; enabling permission and disabling retry
    // keeps the enabled total at 7.
    let output = run_official_offline(
        &data,
        &[
            "--enable",
            "permission",
            "--disable",
            "retry",
            "--enable",
            "ctx-compress",
            "--disable",
            "ctx-compress",
            "--command",
            "plugins",
        ],
    );
    assert!(output.status.success());
    let out = stdout(&output);
    assert!(out.starts_with("plugins: 7/13 enabled, 7 running\n"), "{out}");
    assert!(
        out.contains("  permission  running  permission  0.1.0-alpha.1  events=tool_call\n"),
        "{out}"
    );
    assert!(out.contains("  retry  disabled  retry  0.1.0-alpha.1\n"), "{out}");
}

/// `--no-plugins` prints a plain completion with no tools, a single request,
/// and no plugin processes in the request.
#[test]
fn no_plugins_plain_chat_without_tools() {
    let temp = TempDir::new("no-plugins-chat");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![final_sse("plain answer")]);

    let output = run_official(&mock, &data, &["--no-plugins", "-p", "hi"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "plain answer\n");
    let err = stderr(&output);
    assert!(err.contains("session: "), "stderr: {err}");

    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    assert_eq!(body["messages"], json!([{"role": "user", "content": "hi"}]));
    assert_eq!(body["stream"], true);
    assert!(
        body.get("tools").map_or(true, |tools| tools.as_array().map_or(true, |a| a.is_empty())),
        "tools must be absent/empty with --no-plugins: {:?}",
        body.get("tools")
    );
    assert!(
        !body["messages"][0].to_string().contains("plugin"),
        "no plugin content in plain chat"
    );

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    assert_eq!(audit.len(), 2, "audit: {audit:?}");
    assert_eq!(audit[0]["type"], "request");
    assert_eq!(audit[0]["purpose"], "agent");
    assert_eq!(audit[0]["tools"], json!([]));
    assert_eq!(audit[1]["type"], "response");
    assert_eq!(audit[1]["stopReason"], "stop");
}

/// `--disable tool-edit --disable tool-write` leaves exactly `bash` and `read`
/// advertised to the model (plus the always-on context/retry plugins).
#[test]
fn disabled_tools_are_not_advertised_and_bash_still_works() {
    let temp = TempDir::new("bash-only");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_bash", "bash", r#"{"command":"printf hi"}"#)]),
        final_sse("done"),
    ]);

    let output = run_official(
        &mock,
        &data,
        &["--disable", "tool-edit", "--disable", "tool-write", "-p", "run bash"],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "done\n");
    let err = stderr(&output);
    assert!(err.contains("[tool] bash"), "stderr: {err}");

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(advertised_tools(&requests[0]), vec!["bash", "read"]);
    assert_eq!(advertised_tools(&requests[1]), vec!["bash", "read"]);

    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["content"], "hi");
    assert_eq!(tools[0]["tool_call_id"], "call_bash");

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    assert_eq!(audit[0]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(audit[0]["tools"][0]["function"]["name"], "bash");
    assert_eq!(audit[0]["tools"][1]["function"]["name"], "read");
}

// ---------------------------------------------------------------------------
// tool round trip
// ---------------------------------------------------------------------------

/// One turn that exercises all four built-in tools in order: `read` (with
/// offset/limit), `write`, `edit`, `bash`; then a final answer. Verifies the
/// tool results exactly as the model sees them, the files on disk, the request
/// contents and the audit/session files.
#[test]
fn tool_round_trip_read_write_edit_bash() {
    let temp = TempDir::new("tool-roundtrip");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let notes = abs(&ws, "notes.txt");
    let created = abs(&ws, "created.txt");
    std::fs::write(&ws.join("notes.txt"), "alpha\nbeta\ngamma\ndelta\nepsilon\n").unwrap();
    assert!(!ws.join("created.txt").exists());

    let read_args = json!({"path": notes, "offset": 2, "limit": 2}).to_string();
    let write_args = json!({"path": created, "content": "hello world"}).to_string();
    let edit_args = json!({"path": notes, "oldText": "gamma", "newText": "GAMMA"}).to_string();
    let bash_args = json!({"command": "printf 'bash-ok'"}).to_string();

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_read", "read", &read_args)]),
        tool_calls_sse(&[("call_write", "write", &write_args)]),
        tool_calls_sse(&[("call_edit", "edit", &edit_args)]),
        tool_calls_sse(&[("call_bash", "bash", &bash_args)]),
        final_sse("all tools done"),
    ]);

    let output = run_official(&mock, &data, &["-p", "use all tools"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "all tools done\n");
    let err = stderr(&output);

    // ... files on disk.
    assert_eq!(read_text(std::path::Path::new(&notes)), "alpha\nbeta\nGAMMA\ndelta\nepsilon\n");
    assert_eq!(read_text(std::path::Path::new(&created)), "hello world");

    // ... five model requests, each advertising all four tools in sorted order.
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    for request in &requests {
        assert_eq!(
            advertised_tools(request),
            vec!["bash", "edit", "read", "write"]
        );
    }

    // ... tool results visible to the model in the last request.
    let tools = tool_messages(&requests[4]);
    let contents: Vec<&str> = tools
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            "     2\tbeta\n     3\tgamma\n... (2 more lines)\n",
            format!("wrote 11 bytes to {created}").as_str(),
            format!("edited {notes} (1 replacement)").as_str(),
            "bash-ok",
        ],
        "tool results as seen by the model"
    );
    assert_eq!(tools[0]["tool_call_id"], "call_read");
    assert_eq!(tools[1]["tool_call_id"], "call_write");
    assert_eq!(tools[2]["tool_call_id"], "call_edit");
    assert_eq!(tools[3]["tool_call_id"], "call_bash");

    // ... stderr progress log.
    assert!(err.contains("[tool] read"), "stderr: {err}");
    assert!(err.contains("[tool] write"), "stderr: {err}");
    assert!(err.contains("[tool] edit"), "stderr: {err}");
    assert!(err.contains("[tool] bash"), "stderr: {err}");
    assert!(!err.contains("[error]"), "no tool errors expected: {err}");

    // ... session contains user + 4 assistant tool-call messages + 4 tool messages + final.
    let sid = session_id_from_output(&err);
    let session = read_session(&data, &sid);
    assert_eq!(session["schema"], 2);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 10, "entries: {entries:?}");
    let seqs: Vec<u64> = entries.iter().map(|entry| entry["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    assert_eq!(entries[0]["message"]["role"], "user");
    assert_eq!(entries[1]["message"]["role"], "assistant");
    assert_eq!(entries[2]["message"]["role"], "tool");
    assert_eq!(entries[2]["message"]["content"], contents[0]);
    assert_eq!(entries[9]["message"]["role"], "assistant");
    assert_eq!(entries[9]["message"]["content"], "all tools done");

    // ... audit: 5 requests, 5 responses, no events; stop reasons per request.
    let audit = read_audit(&data, &sid);
    let requests_audit: Vec<&Value> = audit.iter().filter(|line| line["type"] == "request").collect();
    let responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(requests_audit.len(), 5);
    assert_eq!(responses.len(), 5);
    assert!(audit.iter().all(|line| line["type"] != "event"), "unexpected event lines: {audit:?}");
    for (index, response) in responses.iter().enumerate() {
        assert_eq!(response["requestSeq"], index as u64 + 1);
        assert_eq!(response["stopReason"], if index < 4 { "tool_calls" } else { "stop" });
        assert_eq!(response["usage"]["inputTokens"], 10);
        assert_eq!(response["usage"]["outputTokens"], 5);
    }
    let tool_names: Vec<&str> = requests_audit[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names, vec!["bash", "edit", "read", "write"]);
    assert_eq!(requests_audit[0]["messageSeqs"], json!([1]));
    assert_eq!(requests_audit[4]["messageSeqs"], json!([1, 2, 3, 4, 5, 6, 7, 8, 9]));
}

/// `edit` supports `replace_all`, the `old_string`/`new_string` aliases and
/// reports a clear error when the match is ambiguous or missing.
#[test]
fn edit_replace_all_aliases_and_errors() {
    let temp = TempDir::new("edit-variants");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let path = abs(&ws, "multi.txt");
    std::fs::write(&ws.join("multi.txt"), "x x x\n").unwrap();

    let ambiguous = json!({"path": path, "oldText": "x", "newText": "y"}).to_string();
    let aliased = json!({"path": path, "old_string": "x", "new_string": "y", "replace_all": true}).to_string();
    let missing = json!({"path": path, "oldText": "zzz", "newText": "y"}).to_string();

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "edit", &ambiguous)]),
        tool_calls_sse(&[("c2", "edit", &aliased)]),
        tool_calls_sse(&[("c3", "edit", &missing)]),
        final_sse("edit checks done"),
    ]);

    let output = run_official(&mock, &data, &["-p", "edit tests"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "edit checks done\n");
    let err = stderr(&output);
    assert!(err.contains("[error] edit:"), "stderr: {err}");

    // ... final file: three replacements happened exactly once.
    assert_eq!(read_text(std::path::Path::new(&path)), "y y y\n");

    let requests = mock.requests();
    let tools = tool_messages(&requests[3]);
    let contents: Vec<&str> = tools
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        vec![
            format!("oldText occurs 3 times in {path}; add context or set replace_all=true").as_str(),
            format!("edited {path} (3 replacements)").as_str(),
            format!("oldText not found in {path}").as_str(),
        ]
    );
}

/// Error paths for the tool bridge: unknown tool, invalid JSON arguments,
/// missing file on read, and empty write path are reported back to the model
/// with `isError` semantics and as `[error]` lines on stderr.
#[test]
fn tool_error_paths_are_reported_to_the_model() {
    let temp = TempDir::new("tool-errors");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let missing = abs(&ws, "does-not-exist.txt");

    let unknown = r#"{"x":1}"#.to_string();
    let bad_json = "{not json".to_string();
    let read_missing = json!({"path": missing}).to_string();
    let write_empty_path = json!({"path": "", "content": "x"}).to_string();

    // Unknown tool: model calls a tool that no plugin provides.
    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "nope", &unknown)]),
        final_sse("after unknown"),
    ]);
    let output = run_official(&mock, &data, &["-p", "unknown"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "after unknown\n");
    let err = stderr(&output);
    assert!(err.contains("[error] nope: unknown tool `nope`"), "stderr: {err}");
    let requests = mock.requests();
    assert_eq!(
        tool_messages(&requests[1])[0]["content"],
        "unknown tool `nope`"
    );
    // The unknown tool call was not sent to any plugin; the session records it.
    let sid = session_id_from_output(&err);
    let session = read_session(&data, &sid);
    assert_eq!(session["entries"][2]["message"]["role"], "tool");
    assert_eq!(session["entries"][2]["message"]["content"], "unknown tool `nope`");

    // Invalid JSON arguments never reach a plugin.
    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "read", &bad_json)]),
        final_sse("after bad json"),
    ]);
    let output = run_official(&mock, &data, &["-p", "bad json"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("[error] read: invalid arguments for tool `read`:"), "stderr: {err}");
    let requests = mock.requests();
    let content = tool_messages(&requests[1])[0]["content"].as_str().unwrap().to_string();
    assert!(
        content.starts_with("invalid arguments for tool `read`: "),
        "unexpected tool content: {content}"
    );

    // Missing file + missing required argument, in one turn with two calls.
    let missing_arg = r#"{"path":"x"}"#.to_string();
    let mock = MockServer::start(vec![
        tool_calls_sse(&[
            ("c1", "write", &write_empty_path),
            ("c2", "read", &read_missing),
            ("c3", "write", &missing_arg),
        ]),
        final_sse("after errors"),
    ]);
    let output = run_official(&mock, &data, &["-p", "errors"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "after errors\n");
    let err = stderr(&output);
    assert!(err.contains("[error] write:"), "stderr: {err}");
    assert!(err.contains("[error] read:"), "stderr: {err}");
    let requests = mock.requests();
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["content"], "argument `path` must not be empty");
    assert!(
        tools[1]["content"].as_str().unwrap().starts_with(&format!("cannot read {missing}: ")),
        "read error: {}",
        tools[1]["content"]
    );
    assert_eq!(tools[2]["content"], "missing string argument `content`");
}

// ---------------------------------------------------------------------------
// permission plugin
// ---------------------------------------------------------------------------

/// In print mode (no UI) the permission plugin auto-denies tools in its `ask`
/// list: the tool never runs, the denial reason goes back to the model as an
/// error tool result, and stderr logs `[error]`.
#[test]
fn permission_print_mode_auto_denies() {
    let temp = TempDir::new("permission-print");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let marker = abs(&ws, "marker");
    let cmd = format!("touch '{marker}'");

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "bash", &json!({"command": cmd}).to_string())]),
        final_sse("print turn done"),
    ]);

    let output = run_official(&mock, &data, &["--enable", "permission", "-p", "touch it"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "print turn done\n");
    let err = stderr(&output);
    assert!(
        err.contains("[error] bash: denied by permission plugin (user declined)"),
        "stderr: {err}"
    );
    assert!(!ws.join("marker").exists(), "denied bash command must not run");

    let requests = mock.requests();
    let tools = tool_messages(&requests[1]);
    assert_eq!(
        tools[0]["content"],
        "denied by permission plugin (user declined)"
    );

    let sid = session_id_from_output(&err);
    let session = read_session(&data, &sid);
    assert_eq!(
        session["entries"][2]["message"]["content"],
        "denied by permission plugin (user declined)"
    );
    // The plugin is listed as running and subscribed to tool_call.
    let plugins = run_official_offline(&data, &["--enable", "permission", "--command", "plugins"]);
    assert!(stdout(&plugins).contains("  permission  running  permission  0.1.0-alpha.1  events=tool_call\n"));
}

/// The `ask` setting controls which tools prompt: with `ask:["write"]` in
/// print mode, `bash` is not gated and runs normally.
#[test]
fn permission_ask_setting_controls_which_tools_are_gated() {
    let temp = TempDir::new("permission-ask");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let marker = abs(&ws, "allowed-marker");
    let cmd = format!("touch '{marker}'");
    write_config(
        &data,
        &json!({"plugins": {"settings": {"permission": {"ask": ["write"], "allow": []}}}}),
    );

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "bash", &json!({"command": cmd}).to_string())]),
        final_sse("bash allowed"),
    ]);

    let output = run_official(&mock, &data, &["--enable", "permission", "-p", "go"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "bash allowed\n");
    assert!(ws.join("allowed-marker").exists(), "ungated bash must run in print mode");
    let requests = mock.requests();
    assert_eq!(tool_messages(&requests[1])[0]["content"], "(no output)");
    let err = stderr(&output);
    assert!(!err.contains("[error]"), "stderr: {err}");
}

/// In REPL mode the permission plugin prints the prompt `允许执行 <tool>？`,
/// its JSON summary, and reads a line from stdin: `n` denies, `y` allows.
#[test]
fn permission_repl_confirm_deny_and_allow() {
    let temp = TempDir::new("permission-repl");
    let data = temp.data_dir();
    let ws = temp.workspace();
    let marker = abs(&ws, "repl-marker");
    let cmd = format!("touch '{marker}'");

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("c1", "bash", &json!({"command": cmd}).to_string())]),
        final_sse("first turn"),
        tool_calls_sse(&[("c2", "bash", &json!({"command": cmd}).to_string())]),
        final_sse("second turn"),
        final_sse("unused"),
    ]);

    // Turn 1 -> "n" at the prompt; turn 2 -> "y" at the prompt; then quit.
    let output = run_official_repl(
        &mock,
        &data,
        &["--enable", "permission"],
        "go\nn\ntry again\ny\n/quit\n",
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("允许执行 bash？"), "stdout: {out}");
    assert!(out.contains(&format!(r#"{{"command":"{}"}}"#, cmd)), "stdout: {out}");
    assert!(out.contains("first turn"), "stdout: {out}");
    assert!(out.contains("second turn"), "stdout: {out}");
    assert!(ws.join("repl-marker").exists(), "the confirmed bash command must run");

    // The first bash call was denied, the second ran: check the model-visible
    // tool messages and the policy-relevant audit trace.
    let requests = mock.requests();
    assert_eq!(requests.len(), 4, "two turns × (tool call + final)");
    let first_tools = tool_messages(&requests[1]);
    assert_eq!(first_tools[0]["content"], "denied by permission plugin (user declined)");
    let second_tools = tool_messages(&requests[3]);
    assert_eq!(second_tools.len(), 2);
    assert_eq!(second_tools[0]["content"], "denied by permission plugin (user declined)");
    assert_eq!(second_tools[1]["content"], "(no output)");

    // The prompt appeared exactly twice.
    assert_eq!(out.matches("允许执行 bash？").count(), 2, "stdout: {out}");
}

// ---------------------------------------------------------------------------
// retry plugin
// ---------------------------------------------------------------------------

/// A `429` (with `Retry-After`), a `500`, and a dropped connection are all
/// retried by the retry plugin; the fourth attempt succeeds. Audit lines record
/// every attempt, every error response, and the retry events with the expected
/// kinds/statuses/delays.
#[test]
fn retry_handles_429_500_and_network_error_then_succeeds() {
    let temp = TempDir::new("retry-success");
    let data = temp.data_dir();
    write_config(
        &data,
        &json!({"plugins": {"settings": {"retry": {"baseDelayMs": 5, "maxDelayMs": 20}}}}),
    );

    let mock = MockServer::start(vec![
        rate_limit_json(0, "rate limited"),
        error_json(500, "server exploded"),
        MockResponse::connection_drop(),
        final_sse("recovered after retries"),
    ]);

    let output = run_official(&mock, &data, &["-p", "retry please"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "recovered after retries\n");
    let err = stderr(&output);

    // 4 HTTP attempts: the first response is a 429, the second a 500, the third
    // a transport failure, the fourth is the final answer.
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        assert_eq!(request.json()["messages"], json!([{"role": "user", "content": "retry please"}]));
    }

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    let responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(responses.len(), 4, "audit: {audit:?}");
    assert_eq!(responses[0]["stopReason"], "error");
    assert_eq!(responses[0]["error"]["kind"], "http");
    assert_eq!(responses[0]["error"]["status"], 429);
    assert_eq!(responses[1]["error"]["kind"], "http");
    assert_eq!(responses[1]["error"]["status"], 500);
    assert_eq!(responses[2]["error"]["kind"], "network");
    assert!(responses[2]["error"].get("status").is_none() || responses[2]["error"]["status"].is_null());
    assert_eq!(responses[3]["stopReason"], "stop");
    assert_eq!(responses[3]["usage"]["inputTokens"], 10);
    assert_eq!(responses[3]["usage"]["outputTokens"], 5);

    let retries: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "retry")
        .collect();
    assert_eq!(retries.len(), 3, "audit: {audit:?}");
    // 429 with Retry-After: 0 -> delay 0.
    assert_eq!(retries[0]["detail"]["attempt"], 1);
    assert_eq!(retries[0]["detail"]["kind"], "http");
    assert_eq!(retries[0]["detail"]["status"], 429);
    assert_eq!(retries[0]["detail"]["delayMs"], 0);
    // 500 on attempt 2 -> backoff min(5 * 2^(2-1), 20) = 10.
    assert_eq!(retries[1]["detail"]["attempt"], 2);
    assert_eq!(retries[1]["detail"]["kind"], "http");
    assert_eq!(retries[1]["detail"]["status"], 500);
    assert_eq!(retries[1]["detail"]["delayMs"], 10);
    // Network error on attempt 3 -> backoff min(5 * 2^(3-1), 20) = 20.
    assert_eq!(retries[2]["detail"]["attempt"], 3);
    assert_eq!(retries[2]["detail"]["kind"], "network");
    assert!(retries[2]["detail"]["status"].is_null());
    assert_eq!(retries[2]["detail"]["delayMs"], 20);

    // Final session: exactly one user message + one assistant answer.
    let session = read_session(&data, &sid);
    let entries = session["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "entries: {entries:?}");
    assert_eq!(entries[1]["message"]["content"], "recovered after retries");

    // /context shows the retry events compactly.
    let output = run_official_offline(&data, &["--resume", &sid, "--command", "context"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let context = stdout(&output);
    assert!(context.contains("retry 第 1 次 http status=429 延迟 0ms"), "context: {context}");
    assert!(context.contains("retry 第 2 次 http status=500 延迟 10ms"), "context: {context}");
    assert!(context.contains("retry 第 3 次 network 延迟 20ms"), "context: {context}");
}

/// `--disable retry` disables the retry policy entirely: a 429 fails the turn
/// after a single request, `error:` is printed and the process exits with 1.
#[test]
fn retry_disabled_fails_fast_without_retry_events() {
    let temp = TempDir::new("retry-disabled");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        rate_limit_json(0, "rate limited"),
        final_sse("should never be requested"),
    ]);

    let output = run_official(&mock, &data, &["--disable", "retry", "-p", "hi"]);
    assert!(!output.status.success(), "expected failure");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(err.contains("error: "), "stderr: {err}");
    assert!(err.contains("429"), "stderr: {err}");
    assert_eq!(mock.request_count(), 1, "no retries without the retry plugin");

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    assert_eq!(audit.len(), 2, "audit: {audit:?}");
    assert_eq!(audit[0]["type"], "request");
    assert_eq!(audit[1]["type"], "response");
    assert_eq!(audit[1]["stopReason"], "error");
    assert_eq!(audit[1]["error"]["status"], 429);
    assert!(
        audit.iter().all(|line| !(line["type"] == "event" && line["kind"] == "retry")),
        "no retry events expected: {audit:?}"
    );
}

/// `maxAttempts` is respected: with `maxAttempts: 2`, two 503s exhaust the
/// budget and the third queued response is never requested.
#[test]
fn retry_respects_max_attempts() {
    let temp = TempDir::new("retry-exhaust");
    let data = temp.data_dir();
    write_config(
        &data,
        &json!({
            "plugins": {"settings": {"retry": {"maxAttempts": 2, "baseDelayMs": 1, "maxDelayMs": 2}}}
        }),
    );
    let mock = MockServer::start(vec![
        error_json(503, "down 1"),
        error_json(503, "down 2"),
        final_sse("never requested"),
    ]);

    let output = run_official(&mock, &data, &["-p", "hi"]);
    assert!(!output.status.success(), "expected failure");
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("error: "), "stderr: {err}");
    assert!(err.contains("503"), "stderr: {err}");
    assert_eq!(mock.request_count(), 2, "maxAttempts=2 means two requests total");

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    let retries: Vec<&Value> = audit
        .iter()
        .filter(|line| line["type"] == "event" && line["kind"] == "retry")
        .collect();
    assert_eq!(retries.len(), 1, "only attempt 1 may be retried: {audit:?}");
    assert_eq!(retries[0]["detail"]["attempt"], 1);
    assert_eq!(retries[0]["detail"]["status"], 503);
    let responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["error"]["status"], 503);
    assert_eq!(responses[1]["error"]["status"], 503);
}

/// A non-retryable status (400) fails without consulting the retry policy and
/// without a retry event.
#[test]
fn retry_does_not_retry_non_retryable_http_errors() {
    let temp = TempDir::new("retry-400");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        error_json(400, "bad request"),
        final_sse("never requested"),
    ]);

    let output = run_official(&mock, &data, &["-p", "hi"]);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("400"), "stderr: {err}");
    assert_eq!(mock.request_count(), 1, "400 must not be retried");

    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    assert!(
        audit.iter().all(|line| !(line["type"] == "event" && line["kind"] == "retry")),
        "no retry events expected: {audit:?}"
    );
    let responses: Vec<&Value> = audit.iter().filter(|line| line["type"] == "response").collect();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["error"]["status"], 400);
}

// ---------------------------------------------------------------------------
// usage plugin
// ---------------------------------------------------------------------------

/// `usage` plugin: `turn_end` accumulates tokens/turns, persists state under
/// `<data>/plugins/usage/<sessionId>.json`, and `/usage` reports via
/// `ui.notify("用量：输入 <n> tokens，输出 <m> tokens，共 <t> 轮")`. Resuming the
/// session loads the persisted counters.
#[test]
fn usage_plugin_accumulates_persists_and_reports() {
    let mock = MockServer::start(vec![final_sse("hi there"), final_sse("second reply")]);
    let temp = TempDir::new("usage");
    let data = temp.data_dir();

    let first = run_official_repl(&mock, &data, &["--enable", "usage"], "hello\n/usage\n/quit\n");
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    let out = stdout(&first);
    let err = stderr(&first);
    assert!(out.contains("hi there"), "stdout: {out}");
    let usage_line = out
        .lines()
        .find(|line| line.contains("用量："))
        .unwrap_or_else(|| panic!("no usage line in stdout:\n{out}\nstderr:\n{err}"));
    assert_eq!(
        usage_line.trim(),
        "用量：输入 10 tokens，输出 5 tokens，共 1 轮"
    );
    let sid = session_id_from_output(&err);

    let state_path = data
        .join("plugins")
        .join("usage")
        .join(format!("{sid}.json"));
    assert!(
        state_path.is_file(),
        "usage state missing at {}",
        state_path.display()
    );
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(&state_path).expect("read usage state"),
    )
    .expect("usage state json");
    assert_eq!(state["inputTokens"], 10, "state: {state}");
    assert_eq!(state["outputTokens"], 5, "state: {state}");
    assert_eq!(state["turns"], 1, "state: {state}");

    // Resuming loads the persisted counters; a second turn adds to them.
    let second = run_official_repl(
        &mock,
        &data,
        &["--enable", "usage", "--resume", &sid],
        "again\n/usage\n/quit\n",
    );
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    let out2 = stdout(&second);
    let usage_line2 = out2
        .lines()
        .find(|line| line.contains("用量："))
        .unwrap_or_else(|| panic!("no usage line in second stdout:\n{out2}"));
    assert_eq!(
        usage_line2.trim(),
        "用量：输入 20 tokens，输出 10 tokens，共 2 轮"
    );
    let state2: Value = serde_json::from_str(
        &std::fs::read_to_string(&state_path).expect("read usage state after resume"),
    )
    .expect("usage state json");
    assert_eq!(state2, json!({"inputTokens": 20, "outputTokens": 10, "turns": 2}));
}

// ---------------------------------------------------------------------------
// /tools and /status tool list
// ---------------------------------------------------------------------------

/// `--command tools` lists the four default tools with names/descriptions, and
/// `/status` reports their names.
#[test]
fn tools_command_lists_available_tools() {
    let temp = TempDir::new("tools-list");
    let data = temp.data_dir();

    let output = run_official_offline(&data, &["--command", "tools"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("bash"), "missing bash in `--command tools`:\n{out}");
    assert!(out.contains("edit"), "missing edit in `--command tools`:\n{out}");
    assert!(out.contains("read"), "missing read in `--command tools`:\n{out}");
    assert!(out.contains("write"), "missing write in `--command tools`:\n{out}");
    assert!(!out.contains('?'), "unknown tool placeholder in:\n{out}");
}

// ---------------------------------------------------------------------------
// keyless base URL detection
// ---------------------------------------------------------------------------

/// With no API key set, a base URL that merely embeds `localhost` in its host
/// or query is not treated as local and fails before any request. An exact
/// loopback base URL remains usable without a key.
#[test]
fn keyless_base_url_requires_an_exact_local_host() {
    let temp = TempDir::new("local-url");
    let data = temp.data_dir();
    let data_arg = data.to_str().expect("utf-8 data dir");

    for base_url in [
        "http://192.0.2.1:18766/v1?x=localhost",
        "http://localhost.evil.invalid/v1",
        "http://127.0.0.1.evil.invalid/v1",
        "http://evil.localhost/v1",
        "http://x@localhost.evil.invalid/v1",
    ] {
        let output = run_clean(
            &[
                "--data-dir",
                data_arg,
                "--provider",
                "openai",
                "--base-url",
                base_url,
                "--model",
                "mock",
                "-p",
                "hi",
            ],
            &[],
        );
        assert_eq!(output.status.code(), Some(1), "base url: {base_url}");
        assert_eq!(stdout(&output), "", "base url: {base_url}");
        assert!(
            stderr(&output).starts_with("error: no API key found: "),
            "base url: {base_url}, stderr: {}",
            stderr(&output)
        );
    }

    let mock = MockServer::start(vec![final_sse("local ok")]);
    let local_url = mock.base_url();
    let output = run_clean(
        &[
            "--data-dir",
            data_arg,
            "--provider",
            "openai",
            "--base-url",
            &local_url,
            "--model",
            "mock",
            "-p",
            "hi",
        ],
        &[],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "local ok\n");
    assert_eq!(mock.requests().len(), 1);
}

// ---------------------------------------------------------------------------
// bash timeout, signal and cancellation
// ---------------------------------------------------------------------------

/// A command that exceeds its timeout is killed as a process group and the
/// tool result ends with `[exit code: 124]`; the turn completes promptly.
#[test]
fn bash_timeout_kills_hung_sleep_and_reports_124() {
    let temp = TempDir::new("bash-timeout");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_sleep", "bash", r#"{"command":"sleep 5","timeout":1}"#)]),
        final_sse("done"),
    ]);

    let started = Instant::now();
    let output = run_official(&mock, &data, &["-p", "run sleep"]);
    let elapsed = started.elapsed();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "done\n");
    assert!(
        elapsed < Duration::from_secs(4),
        "timeout should fire quickly, took {elapsed:?}"
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    let content = tools[0]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("[exit code: 124]"),
        "tool output: {content:?}"
    );
}

/// Background children (`sleep 30 & wait`) are killed together with the shell
/// when the timeout fires, so the pipes close and the call returns promptly.
#[test]
fn bash_timeout_kills_background_children_in_process_group() {
    let temp = TempDir::new("bash-timeout-bg");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        tool_calls_sse(&[(
            "call_bg",
            "bash",
            r#"{"command":"sleep 30 & wait","timeout":1}"#,
        )]),
        final_sse("done"),
    ]);

    let started = Instant::now();
    let output = run_official(&mock, &data, &["-p", "run bg sleep"]);
    let elapsed = started.elapsed();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "done\n");
    assert!(
        elapsed < Duration::from_secs(4),
        "background children must not keep the call open, took {elapsed:?}"
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    let content = tools[0]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("[exit code: 124]"),
        "tool output: {content:?}"
    );
}

/// A command terminated by a signal reports `[terminated by signal]`.
#[test]
fn bash_signal_termination_is_reported() {
    let temp = TempDir::new("bash-signal");
    let data = temp.data_dir();
    let mock = MockServer::start(vec![
        tool_calls_sse(&[(
            "call_sig",
            "bash",
            r#"{"command":"kill -TERM $$","timeout":10}"#,
        )]),
        final_sse("done"),
    ]);

    let output = run_official(&mock, &data, &["-p", "signal self"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "done\n");

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    let content = tools[0]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("[terminated by signal]"),
        "tool output: {content:?}"
    );
}

/// Read the numeric pid from `path` once the command has written it.
fn wait_for_pid(path: &Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return Some(pid);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether `pid` is no longer running (a zombie waiting to be reaped counts
/// as terminated).
fn process_terminated(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with('Z'))
                .unwrap_or(false),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        !Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if process_terminated(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// SIGINT sent to the CLI while a bash tool call is running cancels the turn:
/// exit code 130, the cancellation messages are printed, the process exits
/// promptly, and the whole bash process group (shell + background `sleep`) is
/// terminated.
#[test]
fn cli_sigint_cancels_running_bash_turn_and_kills_children() {
    let temp = TempDir::new("sigint-cancel");
    let data = temp.data_dir();
    let shell_pid_file = temp.path().join("shell.pid");
    let sleep_pid_file = temp.path().join("sleep.pid");
    let command = format!(
        "echo $$ > '{}'; sleep 30 & echo $! > '{}'; wait",
        shell_pid_file.display(),
        sleep_pid_file.display()
    );
    let args = json!({"command": command, "timeout": 60}).to_string();
    let mock = MockServer::start(vec![tool_calls_sse(&[("call_sleep", "bash", &args)])]);

    let stdout_path = temp.path().join("stdout.txt");
    let stderr_path = temp.path().join("stderr.txt");
    let stdout_file = fs::File::create(&stdout_path).expect("create stdout file");
    let stderr_file = fs::File::create(&stderr_path).expect("create stderr file");

    let mut child = harness_command(&mock, &data);
    child
        .arg("--plugin-dir")
        .arg(official_plugins_dir())
        .arg("-p")
        .arg("run a blocking bash command")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    let mut process = child.spawn().expect("spawn mini-harness");

    // Wait until the bash tool is actually running: both the shell and its
    // background `sleep` child have reported their pids.
    let shell_pid = wait_for_pid(&shell_pid_file, Duration::from_secs(10)).unwrap_or_else(|| {
        let _ = process.kill();
        let _ = process.wait();
        panic!(
            "bash tool did not start (shell pid missing); stderr: {}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
    });
    let sleep_pid = wait_for_pid(&sleep_pid_file, Duration::from_secs(5)).unwrap_or_else(|| {
        let _ = process.kill();
        let _ = process.wait();
        panic!("bash background sleep pid missing");
    });
    assert_eq!(
        mock.request_count(),
        1,
        "the provider request should already be in flight"
    );

    let sent = Command::new("kill")
        .args(["-INT", &process.id().to_string()])
        .status()
        .expect("send SIGINT to mini-harness");
    assert!(sent.success(), "kill -INT failed: {sent}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match process.try_wait().expect("poll mini-harness") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = process.kill();
                let _ = process.wait();
                panic!(
                    "mini-harness did not exit within 10s after SIGINT; stderr: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout_text = fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
    assert_eq!(
        status.code(),
        Some(130),
        "expected exit code 130 after cancellation; stdout: {stdout_text:?}, stderr: {stderr_text:?}"
    );
    assert!(
        stderr_text.contains("(cancelling...)"),
        "missing cancellation acknowledgement; stderr: {stderr_text:?}"
    );
    assert!(
        stderr_text.contains("(turn cancelled)"),
        "missing turn-cancelled message; stderr: {stderr_text:?}"
    );
    assert!(
        !stdout_text.contains("done"),
        "a cancelled turn must not complete; stdout: {stdout_text:?}"
    );

    // The bash process group must be gone: shell and background child.
    assert!(
        wait_for_process_exit(shell_pid, Duration::from_secs(5)),
        "bash shell {shell_pid} still running after cancellation"
    );
    assert!(
        wait_for_process_exit(sleep_pid, Duration::from_secs(5)),
        "bash background child {sleep_pid} still running after cancellation"
    );
}

