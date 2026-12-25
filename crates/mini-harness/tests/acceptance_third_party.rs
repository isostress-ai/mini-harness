//! Acceptance tests for third-party plugins: custom tool / event / command / host
//! calls, environment whitelist, and crash/handshake degradation.
//!
//! Uses a real (non-Rust) plugin fixture (`tests/fixtures/fake-plugin`) that
//! talks the NDJSON JSON-RPC protocol directly.

mod common;

use common::*;
use serde_json::{json, Value};

fn audit_events(audit: &[Value], kind: &str) -> Vec<Value> {
    audit
        .iter()
        .filter(|line| {
            line.get("type").and_then(Value::as_str) == Some("event")
                && line.get("kind").and_then(Value::as_str) == Some(kind)
        })
        .cloned()
        .collect()
}

#[test]
fn fake_plugin_tool_event_command_and_host_calls() {
    let temp = TempDir::new("fake-e2e");
    let data = temp.data_dir();
    let (plugins_dir, _manifest) = install_fake_plugin(&temp);

    // Config settings are merged over the manifest settings, per plugin id.
    write_config(
        &data,
        &json!({
            "plugins": {
                "settings": {
                    "fake-plugin": {"count": 3, "extra": true}
                }
            }
        }),
    );

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_1", "fake_echo", r#"{"text":"hello"}"#)]),
        final_sse("final: done"),
    ]);

    let output = run_harness_env(
        &mock,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "-p", "please echo"],
        &[
            ("FAKE_ECHO", "visible-value"),
            ("DEEPSEEK_API_KEY", "secret-xxx"),
            ("FAKE_SECRET", "leak-secret"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(stdout(&output).trim(), "final: done");
    let err = stderr(&output);
    // ui.notify is routed to stderr in print mode; the tool printer shows the
    // patched content.
    assert!(err.contains("fake tool ran: hello"), "stderr: {err}");
    assert!(err.contains("echo: hello|hooked"), "stderr: {err}");
    assert!(err.contains("[ok] fake_echo"), "stderr: {err}");

    let sid = session_id_from_output(&err);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one tool round + one final answer");
    // Only the fake plugin's tools are advertised.
    assert_eq!(advertised_tools(&requests[0]), vec!["fake_echo", "fake_env"]);
    // The tool_result event hook from the fake plugin patched the content.
    let tool_msgs = tool_messages(&requests[1]);
    assert_eq!(tool_msgs.len(), 1);
    assert_eq!(
        tool_msgs[0].get("content").and_then(Value::as_str),
        Some("echo: hello|hooked")
    );

    // ---- initialize handshake params, settings merge, env whitelist ----
    let init_text = read_text(&data.join("fake-init.json"));
    let init: Value = serde_json::from_str(&init_text).expect("fake-init.json is JSON");
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["coreVersion"], "0.1.0-alpha.1");
    assert_eq!(init["mode"], "print");
    assert_eq!(init["hasUI"], false);
    assert_eq!(init["sessionId"], sid);
    assert_eq!(
        init["settings"],
        json!({"greeting": "hi", "count": 3, "extra": true}),
        "manifest settings merged with config settings"
    );
    assert_eq!(
        init["cwd"],
        std::env::current_dir()
            .expect("current dir")
            .canonicalize()
            .unwrap_or_else(|_| std::env::current_dir().unwrap())
            .display()
            .to_string()
    );

    // ---- graceful shutdown: session_shutdown was dispatched ----
    assert_eq!(
        read_text(&data.join("fake-shutdown.txt")),
        "bye from fake-plugin"
    );

    // ---- audit log: plugin-originated events + session lifecycle hooks ----
    let audit = read_audit(&data, &sid);
    let kinds: Vec<&str> = audit
        .iter()
        .filter(|line| line.get("type").and_then(Value::as_str) == Some("event"))
        .filter_map(|line| line.get("kind").and_then(Value::as_str))
        .collect();
    for expected in ["fake_session_start", "fake_tool", "fake_hook", "fake_turn_end"] {
        assert!(
            kinds.contains(&expected),
            "missing audit event `{expected}`; events: {kinds:?}"
        );
    }
    let fake_tool = audit_events(&audit, "fake_tool");
    assert_eq!(fake_tool.len(), 1);
    assert_eq!(fake_tool[0]["detail"]["tool"], "fake_echo");
    assert_eq!(fake_tool[0]["detail"]["text"], "hello");

    // ---- third-party command: `--command "fakecmd ping"` ----
    // `--command` is session-free unless `--resume` is given: no session and
    // no audit file are created.
    let temp2 = TempDir::new("fake-cmd");
    let data2 = temp2.data_dir();
    let (plugins2, _) = install_fake_plugin(&temp2);
    let out = run_offline(
        &data2,
        &["--plugin-dir", plugins2.to_str().unwrap(), "--command", "fakecmd ping"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("fakecmd: pong ping"),
        "stdout: {}",
        stdout(&out)
    );
    assert!(
        !data2.join("sessions").exists(),
        "session-free --command must not create a session"
    );
    assert!(
        !data2.join("audit").exists(),
        "session-free --command must not create an audit log"
    );

    // ---- `--command` with `--resume`: plugin command runs inside the session ----
    let sid = session_id_from_output(&err);
    let mock_host = MockServer::start(vec![nonstream_json("host says hi")]);
    let out = run_harness(
        &mock_host,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--resume", &sid, "--command", "fakecmd host"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("fake llm: host says hi"),
        "stdout: {}",
        stdout(&out)
    );
    let requests = mock_host.requests();
    assert_eq!(requests.len(), 1, "host llm.complete issues a non-stream request");
    let body = requests[0].json();
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"][0]["content"], "say hi to the host");
    assert_eq!(body["max_tokens"], 16);
    assert!(body.get("tools").is_none(), "host llm.complete sends no tools");
    // The host call is appended to the resumed session's audit log under the
    // plugin's purpose, and the command runs with mode=command + the session id.
    let audit2 = read_audit(&data, &sid);
    let host_requests: Vec<&Value> = audit2
        .iter()
        .filter(|line| line.get("type").and_then(Value::as_str) == Some("request"))
        .filter(|line| line.get("purpose").and_then(Value::as_str) == Some("fake"))
        .collect();
    assert_eq!(host_requests.len(), 1, "audit: {audit2:#?}");
    assert_eq!(host_requests[0]["params"]["stream"], false);
    assert_eq!(host_requests[0]["params"]["maxTokens"], 16);
    assert_eq!(host_requests[0]["messageSeqs"], json!([null]));
    let fake_host = audit_events(&audit2, "fake_host");
    assert_eq!(fake_host.len(), 1);
    assert_eq!(fake_host[0]["detail"]["text"], "host says hi");
    let init2: Value =
        serde_json::from_str(&read_text(&data.join("fake-init.json"))).expect("fake-init.json");
    assert_eq!(init2["mode"], "command");
    assert_eq!(init2["hasUI"], false);
    assert_eq!(init2["sessionId"], sid);

    // ---- resumed plugin command calling host ctx.getContext ----
    let out = run_offline(
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--resume", &sid, "--command", "fakecmd ctx"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    // The print run left 4 messages: user, assistant tool call, tool, assistant answer.
    assert!(
        text.contains("fake ctx: 4 messages"),
        "unexpected ctx command output: {text}"
    );

    // ---- non-resumed plugin command does not write audit events ----
    let mock_plain = MockServer::start(vec![nonstream_json("no audit")]);
    let temp3 = TempDir::new("fake-noaudit");
    let data3 = temp3.data_dir();
    let (plugins3, _) = install_fake_plugin(&temp3);
    let out = run_harness(
        &mock_plain,
        &data3,
        &["--plugin-dir", plugins3.to_str().unwrap(), "--command", "fakecmd host"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("fake llm: no audit"),
        "stdout: {}",
        stdout(&out)
    );
    assert!(
        !data3.join("audit").exists(),
        "session-free plugin command must not create an audit log"
    );
}

#[test]
fn fake_plugin_environment_is_whitelisted() {
    let temp = TempDir::new("fake-env");
    let data = temp.data_dir();
    let (plugins_dir, _) = install_fake_plugin(&temp);

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_env", "fake_env", "{}")]),
        final_sse("env checked"),
    ]);
    // Every provider key and secret-like name is declared in the fixture
    // manifest's `env` list, yet none of them may reach the plugin process.
    let envs = [
        ("FAKE_ECHO", "visible-value"),
        ("DEEPSEEK_API_KEY", "secret-deepseek"),
        ("OPENAI_API_KEY", "secret-openai"),
        ("MINI_API_KEY", "secret-mini"),
        ("ANTHROPIC_API_KEY", "secret-anthropic"),
        ("FAKE_SECRET", "leak-secret"),
        ("CUSTOM_VAR", "custom-value"),
    ];
    let output = run_harness_env(
        &mock,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "-p", "check env"],
        &envs,
    );
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "env checked");

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let content = tool_messages(&requests[1])[0]
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    for key in [
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "MINI_API_KEY",
        "ANTHROPIC_API_KEY",
        "FAKE_SECRET",
    ] {
        assert!(
            content.contains(&format!("{key}=absent")),
            "env leaked {key}: {content}"
        );
    }
    assert!(
        content.contains("FAKE_ECHO=visible-value"),
        "manifest-whitelisted env missing FAKE_ECHO: {content}"
    );
    assert!(
        content.contains("CUSTOM_VAR=custom-value"),
        "manifest-whitelisted env missing CUSTOM_VAR: {content}"
    );
    assert!(
        content.contains("PATH=present"),
        "PATH should always be visible: {content}"
    );

    // The same whitelist applies to a command that prints the environment.
    let dead = MockServer::start(vec![]);
    let out = run_harness_env(
        &dead,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--command", "fakecmd env"],
        &envs,
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    for key in [
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "MINI_API_KEY",
        "ANTHROPIC_API_KEY",
        "FAKE_SECRET",
    ] {
        assert!(
            text.contains(&format!("{key}=absent")),
            "command env leaked {key}: {text}"
        );
    }
    assert!(text.contains("FAKE_ECHO=visible-value"), "stdout: {text}");
    assert!(text.contains("CUSTOM_VAR=custom-value"), "stdout: {text}");
}

#[test]
fn fake_plugin_crash_mid_turn_degrades_to_tool_error() {
    let temp = TempDir::new("fake-crash");
    let data = temp.data_dir();
    let (plugins_dir, _) = install_fake_plugin(&temp);

    let mock = MockServer::start(vec![
        tool_calls_sse(&[("call_crash", "fake_echo", r#"{"text":"boom"}"#)]),
        final_sse("recovered after crash"),
    ]);
    // REPL so we can inspect `/plugins` after the crash within one process.
    let output = run_repl_env(
        &mock,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap()],
        "go\n/plugins\n/quit\n",
        &[("FAKE_MODE", "crash-tool")],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "kernel must not crash: stderr={}",
        stderr(&output)
    );
    let out = stdout(&output);
    let err = stderr(&output);
    assert!(out.contains("recovered after crash"), "stdout: {out}");
    // The tool failure is reported to the model as an error tool message.
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let tool_content = tool_messages(&requests[1])[0]
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    assert!(
        tool_content.starts_with("tool `fake_echo` failed:"),
        "unexpected tool error content: {tool_content}"
    );
    assert!(err.contains("[error] fake_echo"), "stderr: {err}");
    // `/plugins` reports the dead plugin as exited.
    assert!(
        out.contains("fake-plugin  exited  Fake Third Party  9.9.9"),
        "plugins listing did not show `exited`:\n{out}"
    );
    let sid = session_id_from_output(&err);
    let audit = read_audit(&data, &sid);
    assert!(
        audit_events(&audit, "fake_hook").is_empty(),
        "crashed plugin cannot have run its tool_result hook"
    );
}

#[test]
fn fake_plugin_handshake_failures_are_reported_not_fatal() {
    // ---- crash before answering initialize ----
    let temp = TempDir::new("fake-fail-init");
    let data = temp.data_dir();
    let (plugins_dir, _) = install_fake_plugin(&temp);

    let dead = MockServer::start(vec![]);
    let out = run_harness_env(
        &dead,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--command", "plugins"],
        &[("FAKE_MODE", "fail-init")],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let out_text = stdout(&out);
    let err = stderr(&out);
    assert!(
        out_text.contains("plugins: 1/1 enabled, 0 running"),
        "stdout: {out_text}"
    );
    let line = out_text
        .lines()
        .find(|line| line.contains("fake-plugin"))
        .unwrap_or_else(|| panic!("no fake-plugin line in:\n{out_text}"));
    assert!(line.contains("failed"), "line: {line}");
    assert!(line.contains("error:"), "line: {line}");
    assert!(
        err.contains("error: plugin fake-plugin: initialize failed:"),
        "stderr: {err}"
    );

    // ---- invalid initialize reply (protocolVersion 2) ----
    let dead = MockServer::start(vec![]);
    let data2 = temp.path().join("data2");
    let out = run_harness_env(
        &dead,
        &data2,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--command", "plugins"],
        &[("FAKE_MODE", "bad-init")],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let out_text = stdout(&out);
    let err = stderr(&out);
    assert!(
        out_text.contains("plugins: 1/1 enabled, 0 running"),
        "stdout: {out_text}"
    );
    let line = out_text
        .lines()
        .find(|line| line.contains("fake-plugin"))
        .unwrap_or_else(|| panic!("no fake-plugin line in:\n{out_text}"));
    assert!(line.contains("failed"), "line: {line}");
    assert!(
        line.contains("unsupported protocol version 2"),
        "line: {line}"
    );
    assert!(
        err.contains("error: plugin fake-plugin: unsupported protocol version 2 (expected 1)"),
        "stderr: {err}"
    );
}

#[test]
fn fake_plugin_initialize_timeout_degrades_to_failed() {
    // Initialize handshake timeout is 10s (plugin_host::INIT_TIMEOUT_MS). A
    // plugin that never answers must be marked failed, the run must finish
    // (not hang), and the timed-out child must be reaped.
    let temp = TempDir::new("fake-hang-init");
    let data = temp.data_dir();
    let (plugins_dir, _) = install_fake_plugin(&temp);
    let dead = MockServer::start(vec![]);
    let started = std::time::Instant::now();
    let out = run_harness_env(
        &dead,
        &data,
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--command", "plugins"],
        &[("FAKE_MODE", "hang-init")],
    );
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(
        elapsed >= std::time::Duration::from_secs(9),
        "should wait for the 10s initialize timeout, took {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(25),
        "must give up after the 10s timeout, took {elapsed:?}"
    );
    let out_text = stdout(&out);
    let err = stderr(&out);
    assert!(
        out_text.contains("plugins: 1/1 enabled, 0 running"),
        "stdout: {out_text}"
    );
    let line = out_text
        .lines()
        .find(|line| line.contains("fake-plugin"))
        .unwrap_or_else(|| panic!("no fake-plugin line in:\n{out_text}"));
    assert!(line.contains("failed"), "line: {line}");
    assert!(
        err.contains("initialize failed")
            && err.contains("request `initialize` timed out after 10000ms"),
        "stderr: {err}"
    );
    // The child was killed/reaped, not left sleeping in the background.
    let out2 = run_harness_env(
        &dead,
        &temp.path().join("data2"),
        &["--plugin-dir", plugins_dir.to_str().unwrap(), "--command", "plugins"],
        &[("FAKE_MODE", "normal")],
    );
    assert!(
        stdout(&out2).contains("plugins: 1/1 enabled, 1 running"),
        "subsequent run must start the plugin normally: {}",
        stdout(&out2)
    );
}

#[test]
fn explicit_plugin_manifest_path_is_loaded() {
    let temp = TempDir::new("fake-explicit");
    let data = temp.data_dir();
    let (_plugins_dir, manifest) = install_fake_plugin(&temp);
    // `--plugin` accepts a plugin.json path directly; the default plugin dir
    // does not exist under target/debug, so only the fake plugin is loaded.
    let out = run_offline(
        &data,
        &["--plugin", manifest.to_str().unwrap(), "--command", "plugins"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("plugins: 1/1 enabled, 1 running"), "stdout: {text}");
    assert!(
        text.contains("fake-plugin  running  Fake Third Party  9.9.9"),
        "stdout: {text}"
    );
    assert!(
        text.contains("commands=fakecmd"),
        "stdout: {text}"
    );
    assert!(
        text.contains("events=session_start,tool_result,turn_end,session_shutdown"),
        "stdout: {text}"
    );
}
