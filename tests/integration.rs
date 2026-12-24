mod common;

use common::{sse_body, temp_data_dir, MockResponse, MockServer};
use mini_harness::{
    generate_id, list_sessions, load_session, Agent, AnthropicProvider, ChatRequest, Event,
    FunctionCall, Message, OpenAiProvider, Provider, StreamEvent, ToolCall, ToolSpec,
};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

fn tool_call_chunks(id: &str, name: &str, args: &str) -> (String, String) {
    let bytes = args.as_bytes();
    let split = bytes.len() / 2;
    let (first, second) = args.split_at(split);
    let first_chunk = format!(
        r#"{{"choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"id":"{id}","type":"function","function":{{"name":"{name}","arguments":{}}}}}]}}}}]}}"#,
        json!(first)
    );
    let second_chunk = format!(
        r#"{{"choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"function":{{"arguments":{}}}}}]}}}}]}}"#,
        json!(second)
    );
    (first_chunk, second_chunk)
}

#[test]
fn openai_stream_tool_loop_and_session_files() {
    let workspace = temp_data_dir("stream-workspace");
    let target = workspace.join("note.txt");
    std::fs::write(&target, "hello from a file\nsecond line\n").unwrap();

    let (chunk_a, chunk_b) = tool_call_chunks(
        "call_1",
        "read",
        &json!({"path": target.display().to_string()}).to_string(),
    );
    let first = MockResponse::sse(sse_body(&[
        r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
        &chunk_a,
        &chunk_b,
    ]));
    let second = MockResponse::sse(sse_body(&[
        r#"{"choices":[{"index":0,"delta":{"content":"The file "}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":"says hello."}}]}"#,
    ]));
    let server = MockServer::start(vec![first, second]);

    let data_dir = temp_data_dir("stream-data");
    let provider = OpenAiProvider::new(&server.base_url, Some("test-key".into()));
    let mut agent = Agent::new(Box::new(provider), "openai", "mock-model");
    let id = generate_id(&data_dir);
    agent.start_new_session(data_dir.clone(), id.clone());
    agent.save().unwrap();

    let mut events = Vec::new();
    let mut emit = |event: Event| events.push(event);
    agent.run("read the note", &mut emit).unwrap();

    let mut saw_call = false;
    let mut saw_result = false;
    let mut answer = String::new();
    for event in &events {
        match event {
            Event::Text(text) => answer.push_str(text),
            Event::ToolCall { name, .. } if name == "read" => saw_call = true,
            Event::ToolResult { name, ok, .. } if name == "read" && *ok => saw_result = true,
            _ => {}
        }
    }
    assert!(saw_call, "expected a read tool call event");
    assert!(saw_result, "expected a successful read tool result event");
    assert_eq!(answer, "The file says hello.");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(requests[0].header("authorization"), Some("Bearer test-key"));

    let first_json = requests[0].json();
    assert_eq!(first_json["stream"], true);
    assert_eq!(first_json["tool_choice"], "auto");
    let tool_names: Vec<String> = first_json["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
        .collect();
    for expected in [
        "read",
        "bash",
        "edit",
        "write",
        "grep",
        "find",
        "ls",
        "compress",
        "decompress",
        "absorb",
        "context_status",
        "search_context",
    ] {
        assert!(
            tool_names.iter().any(|name| name == expected),
            "missing tool {expected} in {tool_names:?}"
        );
    }
    let first_messages = first_json["messages"].as_array().unwrap();
    assert_eq!(first_messages.len(), 1);
    assert_eq!(first_messages[0]["role"], "user");
    assert_eq!(first_messages[0]["content"], "read the note");

    let second_json = requests[1].json();
    let second_messages = second_json["messages"].as_array().unwrap();
    let roles: Vec<&str> = second_messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool"]);
    let assistant = &second_messages[1];
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "read"
    );
    let arguments = assistant["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert!(arguments.contains("note.txt"), "arguments: {arguments}");
    let tool_message = &second_messages[2];
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert!(tool_message["content"]
        .as_str()
        .unwrap()
        .contains("hello from a file"));

    for request in &requests {
        let body = request.json();
        assert!(body.get("system").is_none());
        assert!(body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["role"] != "system"));
    }

    // Session file: four originals, no system role, no key, mode 0600.
    let path = data_dir.join("sessions").join(format!("{id}.json"));
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("test-key"), "session must not store the API key");
    let session = load_session(&data_dir, &id).unwrap();
    assert_eq!(session.originals_len(), 4);
    assert!(session
        .context
        .originals
        .iter()
        .all(|stored| stored.message.role != "system"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "session file mode should be 0600");
    }
    let _ = stdfs_cleanup(&data_dir);
    let _ = stdfs_cleanup(&workspace);
}

// Small helper so the test does not need a dependency on `tempfile`.
fn stdfs_cleanup(path: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(path)
}

trait SessionLen {
    fn originals_len(&self) -> usize;
}

impl SessionLen for mini_harness::SessionFile {
    fn originals_len(&self) -> usize {
        self.context.originals.len()
    }
}

#[test]
fn anthropic_request_shape_and_tool_result_round_trip() {
    let server = MockServer::start(vec![MockResponse::json(
        r#"{"content":[{"type":"text","text":"done"}]}"#,
    )]);
    let provider = AnthropicProvider::new(&server.base_url, Some("test-key".into()));
    let messages = vec![
        Message::user("run the tool"),
        Message::assistant(
            Some("calling".into()),
            Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: json!({"path": "x.txt"}),
                },
            }]),
        ),
        Message::tool("call_1", "file contents"),
    ];
    let tools = vec![ToolSpec {
        kind: "function",
        function: mini_harness::provider::ToolFunction {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        },
    }];
    let cancel = AtomicBool::new(false);
    let mut deltas = Vec::new();
    let response = provider
        .chat(
            ChatRequest {
                model: "claude-test",
                messages: &messages,
                tools: &tools,
                stream: false,
                max_tokens: Some(123),
                cancel: &cancel,
            },
            &mut |event: StreamEvent| match event {
                StreamEvent::TextDelta(text) => deltas.push(text),
            },
        )
        .unwrap();
    assert_eq!(response.content.as_deref(), Some("done"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(request.header("x-api-key"), Some("test-key"));
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
    let body = request.json();
    assert!(body.get("system").is_none());
    assert_eq!(body["model"], "claude-test");
    assert_eq!(body["max_tokens"], 123);
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    let sent = body["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["role"], "user");
    assert_eq!(sent[0]["content"][0]["type"], "text");
    assert_eq!(sent[1]["role"], "assistant");
    assert!(sent[1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|block| block["type"] == "tool_use" && block["name"] == "read"));
    assert_eq!(sent[2]["role"], "user");
    let result = sent[2]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "tool_result")
        .unwrap();
    assert_eq!(result["tool_use_id"], "call_1");
    let serialized = body.to_string();
    assert!(!serialized.contains("\"system\""));
}

#[test]
fn provider_failure_is_reported_clearly() {
    let server = MockServer::start(vec![MockResponse::status(
        401,
        r#"{"error":{"message":"bad key"}}"#,
    )]);
    let provider = OpenAiProvider::new(&server.base_url, Some("wrong".into()));
    let mut agent = Agent::new(Box::new(provider), "openai", "mock-model");
    agent.stream = false;
    let error = agent
        .run("hello", &mut |_| {})
        .expect_err("a 401 must fail the turn");
    assert!(error.contains("401"), "error: {error}");
    assert!(error.contains("bad key"), "error: {error}");
}

#[test]
fn compression_tool_folds_earlier_messages_end_to_end() {
    let compress_args = json!({
        "content": "m00001–m00002 topic\nShort summary of the first two messages."
    })
    .to_string();
    let first = MockResponse::json(
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_c",
                        "type": "function",
                        "function": {"name": "compress", "arguments": compress_args}
                    }]
                }
            }]
        })
        .to_string(),
    );
    let second = MockResponse::json(
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "folded"}
            }]
        })
        .to_string(),
    );
    let server = MockServer::start(vec![first, second]);
    let data_dir = temp_data_dir("compression-data");
    let provider = OpenAiProvider::new(&server.base_url, None);
    let mut agent = Agent::new(Box::new(provider), "openai", "mock-model");
    agent.stream = false;
    agent.context.push(Message::user("first"));
    agent.context.push(Message::assistant(Some("ok".into()), None));

    let mut events = Vec::new();
    let mut emit = |event: Event| events.push(event);
    agent.run("fold the first two", &mut emit).unwrap();
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::Done { .. })));
    assert_eq!(agent.context.blocks.len(), 1);
    // Visible after the turn: the block, the prompt, the tool exchange and
    // the final assistant message.
    assert_eq!(agent.context.visible.len(), 5);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let second_body = requests[1].json();
    let messages = second_body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "user", "assistant", "tool"]);
    let compressed = messages[0]["content"].as_str().unwrap();
    assert!(compressed.starts_with("[compressed m00001–m00002 topic]"));
    assert!(compressed.contains("Short summary of the first two messages."));
    assert!(second_body.to_string().find("system").is_none());
    let _ = stdfs_cleanup(&data_dir);
}

fn run_binary(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mini-harness"))
        .args(arguments)
        .env_remove("MINI_API_KEY")
        .env_remove("MINI_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .output()
        .expect("run mini-harness binary")
}

#[test]
fn cli_one_shot_resume_and_list_sessions() {
    let server = MockServer::start(vec![
        MockResponse::json(
            json!({"choices":[{"message":{"role":"assistant","content":"first answer"}}]})
                .to_string(),
        ),
        MockResponse::json(
            json!({"choices":[{"message":{"role":"assistant","content":"second answer"}}]})
                .to_string(),
        ),
    ]);
    let data_dir = temp_data_dir("cli-data");
    let data = data_dir.display().to_string();
    let base_url = server.base_url.clone();

    let output = run_binary(&[
        "--provider",
        "openai",
        "--base-url",
        &base_url,
        "--model",
        "mock-model",
        "--no-stream",
        "--data-dir",
        &data,
        "hello",
    ]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("first answer"), "stdout: {stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let id = stderr
        .lines()
        .find_map(|line| line.strip_prefix("session: "))
        .unwrap_or_else(|| panic!("no session id in stderr: {stderr}"))
        .trim()
        .to_string();

    let session_path = data_dir.join("sessions").join(format!("{id}.json"));
    assert!(session_path.exists(), "missing {}", session_path.display());
    let listed = list_sessions(&data_dir).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);

    let output = run_binary(&[
        "--provider",
        "openai",
        "--base-url",
        &base_url,
        "--model",
        "mock-model",
        "--no-stream",
        "--data-dir",
        &data,
        "--resume",
        &id,
        "again",
    ]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("second answer"), "stdout: {stdout}");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].json()["stream"], false);
    let second = requests[1].json();
    let messages = second["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "user"]);
    assert_eq!(messages[0]["content"], "hello");
    assert_eq!(messages[1]["content"], "first answer");
    assert_eq!(messages[2]["content"], "again");

    let output = run_binary(&["--list-sessions", "--data-dir", &data]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&id), "stdout: {stdout}");
    let _ = stdfs_cleanup(&data_dir);
}

#[test]
fn cli_repl_commands_status_new_compress_and_quit() {
    // The REPL input is piped: one /status, one /compress, one /quit.
    let server = MockServer::start(vec![MockResponse::json(
        json!({"choices":[{"message":{"role":"assistant","content":"compressed reply"}}]})
            .to_string(),
    )]);
    let data_dir = temp_data_dir("repl-data");
    let data = data_dir.display().to_string();
    let base_url = server.base_url.clone();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mini-harness"))
        .args([
            "--provider",
            "openai",
            "--base-url",
            &base_url,
            "--model",
            "mock-model",
            "--no-stream",
            "--data-dir",
            &data,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env_remove("MINI_API_KEY")
        .env_remove("MINI_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .spawn()
        .expect("spawn REPL");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"/status\n/compress m00001-m00002\n/quit\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("provider: openai"), "stdout: {stdout}");
    assert!(stdout.contains("model: mock-model"), "stdout: {stdout}");
    assert!(stdout.contains("compressed reply"), "stdout: {stdout}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    let messages = body["messages"].as_array().unwrap();
    // /compress is an ordinary user message asking the model to call compress.
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .contains("compress tool"));
    let _ = stdfs_cleanup(&data_dir);
}

#[test]
fn open_agent_errors_without_model_or_key_for_remote_base_url() {
    // Missing model: the CLI exits non-zero and explains the problem.
    let output = run_binary(&[
        "--provider",
        "openai",
        "--base-url",
        "http://127.0.0.1:1/v1",
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no model"), "stderr: {stderr}");
}
