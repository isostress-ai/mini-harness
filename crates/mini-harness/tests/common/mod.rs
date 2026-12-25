//! Shared harness for mini-harness integration tests.
//!
//! * A tiny mock OpenAI-compatible HTTP server that records every request and
//!   plays back queued responses.
//! * Helpers for spawning the real `mini-harness` binary, building per-test
//!   data directories, installing the fake third-party plugin, and reading
//!   sessions / audit logs.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

/// Absolute path of the real `mini-harness` binary under test.
pub const BIN: &str = env!("CARGO_BIN_EXE_mini-harness");

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Repository root (`<repo>/crates/mini-harness/../..`).
pub fn repo_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    fs::canonicalize(manifest_dir.join("../..")).unwrap_or_else(|_| manifest_dir.join("../.."))
}

/// Directory holding the 13 official plugin manifests (`<repo>/plugins`).
///
/// The manifests' `command` is `mini-harness-ext`, which the kernel resolves
/// to `<exe_dir>/mini-harness-ext` (next to `target/debug/mini-harness`).
/// `cargo test -p mini-harness` does not build that sibling binary by itself,
/// so fail early with an actionable message if `cargo build --workspace` has
/// not been run in this target directory yet.
pub fn official_plugins_dir() -> PathBuf {
    ensure_ext_binary();
    repo_root().join("plugins")
}

fn ensure_ext_binary() {
    let exe = PathBuf::from(BIN);
    let ext = exe
        .parent()
        .map(|dir| dir.join("mini-harness-ext"))
        .unwrap_or_else(|| PathBuf::from("mini-harness-ext"));
    assert!(
        ext.is_file(),
        "official plugin entrypoint `{}` is missing; run `cargo build --workspace` first, then re-run `cargo test -p mini-harness`",
        ext.display()
    );
}

/// Directory holding checked-in test fixtures.
pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Self-cleaning temporary directory unique to this test process + call.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "mini-harness-it-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A data directory inside this temp dir. `config.json` is only created
    /// when `write_config` is called; the kernel creates the directory itself.
    pub fn data_dir(&self) -> PathBuf {
        self.path.join("data")
    }

    /// A scratch workspace inside this temp dir.
    pub fn workspace(&self) -> PathBuf {
        let dir = self.path.join("workspace");
        fs::create_dir_all(&dir).expect("create workspace dir");
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Write `<data_dir>/config.json` (creating the data dir).
pub fn write_config(data_dir: &Path, config: &Value) {
    fs::create_dir_all(data_dir).expect("create data dir");
    fs::write(
        data_dir.join("config.json"),
        serde_json::to_string_pretty(config).expect("serialize config"),
    )
    .expect("write config.json");
}

/// Read `<data_dir>/audit/<session>.jsonl` as parsed JSON lines.
pub fn read_audit(data_dir: &Path, session_id: &str) -> Vec<Value> {
    let path = data_dir.join("audit").join(format!("{session_id}.jsonl"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("bad audit line {line}: {e}")))
        .collect()
}

/// Read `<data_dir>/sessions/<id>.json`.
pub fn read_session(data_dir: &Path, session_id: &str) -> Value {
    let path = data_dir.join("sessions").join(format!("{session_id}.json"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad session json: {e}"))
}

/// Extract the session id from kernel output (`session: <id>` in print mode or
/// `... · session <id> · ...` in the REPL banner).
pub fn session_id_from_output(text: &str) -> String {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("session: ") {
            let id = rest.trim();
            if !id.is_empty() {
                return id.to_string();
            }
        }
        if let Some(pos) = line.find("session ") {
            let rest = &line[pos + "session ".len()..];
            let id: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
            if !id.is_empty() {
                return id;
            }
        }
    }
    panic!("no session id found in output:\n{text}");
}

// ---------------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl MockResponse {
    /// JSON response with `Content-Type: application/json`.
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    /// 200 JSON response.
    pub fn ok_json(body: impl Into<String>) -> Self {
        Self::json(200, body)
    }

    /// `text/event-stream` response (pass a full body, e.g. from `sse_body`).
    pub fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    /// 200 plain-text response.
    pub fn text(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/plain".to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    /// A transport-level failure: the mock records the request and then closes
    /// the connection without writing a response.
    pub fn connection_drop() -> Self {
        Self {
            status: 0,
            content_type: String::new(),
            body: String::new(),
            headers: Vec::new(),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("request body is not JSON ({e}): {}", self.body))
    }
}

/// Local mock OpenAI-compatible server: one request per connection, FIFO
/// queued responses, fallback error when the queue is empty.
pub struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    pub fn start(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("local addr").port();
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));

        let requests_clone = Arc::clone(&requests);
        let stop_clone = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let response = queue
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pop_front()
                            .unwrap_or_else(|| {
                                MockResponse::json(
                                    500,
                                    r#"{"error":{"message":"mock server has no queued response"}}"#,
                                )
                            });
                        let request = handle_connection(stream, &response);
                        if let Some(request) = request {
                            requests_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(request);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, response: &MockResponse) -> Option<RecordedRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(n) => {
                raw.extend_from_slice(&buffer[..n]);
                if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_string();
            let value = value.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((key, value));
        }
    }
    let mut body_bytes = raw[header_end..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => body_bytes.extend_from_slice(&buffer[..n]),
            Err(_) => break,
        }
    }
    body_bytes.truncate(content_length);
    let body = String::from_utf8_lossy(&body_bytes).to_string();

    let request = RecordedRequest {
        path,
        headers,
        body,
    };
    if response.status == 0 {
        // Transport failure: record the request, then drop the socket silently.
        return Some(request);
    }

    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head_out = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.as_bytes().len()
    );
    for (name, value) in &response.headers {
        head_out.push_str(&format!("{name}: {value}\r\n"));
    }
    head_out.push_str("\r\n");
    let _ = stream.write_all(head_out.as_bytes());
    let _ = stream.write_all(response.body.as_bytes());
    let _ = stream.flush();

    Some(request)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// SSE / JSON response builders (OpenAI chat-completions shape)
// ---------------------------------------------------------------------------

/// Join chat-completion chunks into an SSE body terminated by `[DONE]`.
pub fn sse_body(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(chunk).expect("serialize chunk"));
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn usage_chunk(input: u64, output: u64) -> Value {
    serde_json::json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock",
        "choices": [],
        "usage": {
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output,
        }
    })
}

/// Streaming response that emits `text` and finishes with `stop`.
pub fn final_sse(text: &str) -> MockResponse {
    sse_text_response(text, 10, 5)
}

/// Streaming response with explicit token usage.
pub fn sse_text_response(text: &str, input_tokens: u64, output_tokens: u64) -> MockResponse {
    let chunks = vec![
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": text},
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        }),
        usage_chunk(input_tokens, output_tokens),
    ];
    MockResponse::sse(sse_body(&chunks))
}

/// Streaming response where the model calls one or more tools.
///
/// Each entry is `(call_id, tool_name, arguments_json)`.
pub fn tool_calls_sse(calls: &[(&str, &str, &str)]) -> MockResponse {
    tool_calls_sse_tokens(calls, 10, 5)
}

/// Like [`tool_calls_sse`] with explicit token usage.
pub fn tool_calls_sse_tokens(
    calls: &[(&str, &str, &str)],
    input_tokens: u64,
    output_tokens: u64,
) -> MockResponse {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            serde_json::json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments}
            })
        })
        .collect();
    let chunks = vec![
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": null, "tool_calls": tool_calls},
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        }),
        usage_chunk(input_tokens, output_tokens),
    ];
    MockResponse::sse(sse_body(&chunks))
}

/// Non-streaming JSON response (`llm.complete` / `--no-stream`).
pub fn nonstream_json(text: &str) -> MockResponse {
    nonstream_json_tokens(text, 7, 3)
}

/// Non-streaming JSON response with explicit token usage.
pub fn nonstream_json_tokens(text: &str, input_tokens: u64, output_tokens: u64) -> MockResponse {
    MockResponse::ok_json(
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens,
            }
        })
        .to_string(),
    )
}

/// Non-2xx error response in OpenAI's `{"error": {"message": ...}}` shape.
pub fn error_json(status: u16, message: &str) -> MockResponse {
    MockResponse::json(
        status,
        serde_json::json!({"error": {"message": message, "type": "mock_error"}}).to_string(),
    )
}

/// 429 response with a `Retry-After` header (seconds) and an OpenAI-style body.
pub fn rate_limit_json(retry_after_secs: u64, message: &str) -> MockResponse {
    error_json(429, message).header("Retry-After", &retry_after_secs.to_string())
}

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

/// Base command with deterministic env: clears key/plugin env vars, sets the
/// data dir, provider openai, mock base URL and model mock.
pub fn harness_command(mock: &MockServer, data_dir: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--provider")
        .arg("openai")
        .arg("--base-url")
        .arg(mock.base_url())
        .arg("--model")
        .arg("mock")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("MINI_API_KEY")
        .env_remove("MINI_HARNESS_PLUGIN_DIR")
        .env_remove("FAKE_MODE")
        .env_remove("FAKE_ECHO")
        .env_remove("FAKE_SECRET");
    command
}

/// Run the binary to completion with the given extra args and env overrides.
pub fn run_harness_env(
    mock: &MockServer,
    data_dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Output {
    let mut command = harness_command(mock, data_dir);
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.stdin(Stdio::null());
    command.output().expect("run mini-harness")
}

/// Run the binary to completion with the given extra args.
pub fn run_harness(mock: &MockServer, data_dir: &Path, args: &[&str]) -> Output {
    run_harness_env(mock, data_dir, args, &[])
}

/// Run the binary against the official plugin directory.
pub fn run_official(mock: &MockServer, data_dir: &Path, args: &[&str]) -> Output {
    let plugins = official_plugins_dir();
    let mut full: Vec<String> = vec!["--plugin-dir".to_string(), plugins.display().to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    run_harness(mock, data_dir, &refs)
}

/// Run the binary with piped stdin (REPL / permission prompts). `stdin_data`
/// is written in full and then stdin is closed.
pub fn run_repl(
    mock: &MockServer,
    data_dir: &Path,
    args: &[&str],
    stdin_data: &str,
) -> Output {
    run_repl_env(mock, data_dir, args, stdin_data, &[])
}

/// Like [`run_repl`], with extra environment variable overrides.
pub fn run_repl_env(
    mock: &MockServer,
    data_dir: &Path,
    args: &[&str],
    stdin_data: &str,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = harness_command(mock, data_dir);
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn mini-harness repl");
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        let _ = stdin.write_all(stdin_data.as_bytes());
        let _ = stdin.flush();
    }
    child.wait_with_output().expect("wait mini-harness repl")
}

/// Run the binary with official plugins and piped stdin.
pub fn run_official_repl(
    mock: &MockServer,
    data_dir: &Path,
    args: &[&str],
    stdin_data: &str,
) -> Output {
    let plugins = official_plugins_dir();
    let mut full: Vec<String> = vec!["--plugin-dir".to_string(), plugins.display().to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    run_repl(mock, data_dir, &refs, stdin_data)
}

/// Run the binary for session-free commands that must not touch the model
/// (no mock server needed).
pub fn run_offline(data_dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(BIN);
    command
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--provider")
        .arg("openai")
        .arg("--base-url")
        .arg("http://127.0.0.1:9/v1")
        .arg("--model")
        .arg("mock")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("MINI_API_KEY")
        .env_remove("MINI_HARNESS_PLUGIN_DIR")
        .env_remove("FAKE_MODE")
        .env_remove("FAKE_ECHO")
        .env_remove("FAKE_SECRET")
        .args(args)
        .stdin(Stdio::null());
    command.output().expect("run mini-harness offline")
}

/// Run an offline command against the official plugin directory.
pub fn run_official_offline(data_dir: &Path, args: &[&str]) -> Output {
    let plugins = official_plugins_dir();
    let mut full: Vec<String> = vec!["--plugin-dir".to_string(), plugins.display().to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    run_offline(data_dir, &refs)
}

/// Run the binary with a clean key/plugin environment and caller-provided CLI
/// args. The caller supplies the full argument list, including `--data-dir`
/// and `--base-url`.
pub fn run_clean(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    command
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("MINI_API_KEY")
        .env_remove("MINI_HARNESS_PLUGIN_DIR")
        .env_remove("FAKE_MODE")
        .env_remove("FAKE_ECHO")
        .env_remove("FAKE_SECRET");
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.stdin(Stdio::null());
    command.output().expect("run mini-harness clean")
}

/// stdout as UTF-8 (lossy).
pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// stderr as UTF-8 (lossy).
pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// All parsed JSON tool messages from a recorded chat request body.
pub fn tool_messages(request: &RecordedRequest) -> Vec<Value> {
    request
        .json()
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .collect()
}

/// Tool names advertised in a recorded chat request body.
pub fn advertised_tools(request: &RecordedRequest) -> Vec<String> {
    request
        .json()
        .get("tools")
        .and_then(Value::as_array)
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
        .unwrap_or_default()
}

/// Make a path executable (for fake plugin scripts copied into temp dirs).
pub fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("stat script").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod script");
}

/// Install the fake third-party plugin fixture into `temp/plugins/fake-plugin`
/// and return `(plugins_dir, manifest_path)`.
pub fn install_fake_plugin(temp: &TempDir) -> (PathBuf, PathBuf) {
    let plugins_dir = temp.path().join("fake-plugins");
    let target = plugins_dir.join("fake-plugin");
    fs::create_dir_all(&target).expect("create fake plugin dir");
    let source = fixtures_dir().join("fake-plugin");
    for name in ["plugin.json", "fake_plugin.py"] {
        fs::copy(source.join(name), target.join(name))
            .unwrap_or_else(|e| panic!("copy {name}: {e}"));
    }
    make_executable(&target.join("fake_plugin.py"));
    let manifest = target.join("plugin.json");
    (plugins_dir, manifest)
}

/// Build a JSONL string from values.
pub fn jsonl(values: &[Value]) -> String {
    let mut out = String::new();
    for value in values {
        out.push_str(&serde_json::to_string(value).expect("serialize line"));
        out.push('\n');
    }
    out
}

/// Read a file's text with a descriptive panic on failure.
pub fn read_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Read a `BufReader` line (helper for streaming tests).
pub fn read_line(reader: &mut BufReader<impl Read>) -> String {
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    line
}
