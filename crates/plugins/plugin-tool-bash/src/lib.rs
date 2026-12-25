//! `plugin-tool-bash` — the `bash` tool, exposed as a plugin.
//!
//! Runs `bash -lc <command>` in its own process group and drains stdout and
//! stderr concurrently while the main thread polls the child. Timeouts and
//! cancellation are enforced in Rust: the whole process group is killed and
//! reaped on either event. Background children that outlive the command and
//! keep its pipes open are terminated before the call returns, within a
//! bounded grace period; if a descendant escapes the process group, the call
//! still returns and its unread output is reported as empty. Output combines
//! stdout and stderr, marks non-zero exits (`[exit code: N]`), timeouts
//! (`[exit code: 124]`) and signal termination (`[terminated by signal]`), and
//! truncates large results.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const MAX_TOOL_OUTPUT: usize = 30_000;
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Grace period for the reader threads to observe EOF after the command exits.
const PIPE_GRACE_MS: u64 = 500;

struct BashPlugin;

impl Default for BashPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for BashPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "bash",
            "Run a bash command and return its combined output.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command line." },
                    "timeout": { "type": "integer", "description": "Timeout in seconds (default 120)." }
                },
                "required": ["command"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, host: &Host) -> ToolOutcome {
        if call.name != "bash" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(run_bash_with(&call.params, &|| host.is_cancelled()))
    }
}

/// Put the child in its own process group so the whole tree can be signalled.
#[cfg(unix)]
mod process_group {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    extern "C" {
        fn setsid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub fn isolate(command: &mut Command) {
        let pre_exec = || {
            // SAFETY: `setsid` is async-signal-safe and only touches the child.
            if unsafe { setsid() } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: the closure only calls an async-signal-safe function.
        unsafe {
            command.pre_exec(pre_exec);
        }
    }

    pub fn kill_group(child: &mut Child) {
        let pid = child.id() as i32;
        // SAFETY: a negative pid targets the process group created by `setsid`
        // in `isolate`; the child is its leader, so its pid is the group id.
        let _ = unsafe { kill(-pid, 9) };
    }
}

#[cfg(not(unix))]
mod process_group {
    use std::process::{Child, Command};

    pub fn isolate(_command: &mut Command) {}

    pub fn kill_group(child: &mut Child) {
        let _ = child.kill();
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn truncate_output(mut text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT {
        return text;
    }
    let mut out: String = text.drain(..).take(MAX_TOOL_OUTPUT).collect();
    out.push_str("\n... (output truncated)");
    out
}

fn spawn_bash(command: &str) -> Result<Child, String> {
    let mut command_builder = Command::new("bash");
    command_builder
        .arg("-lc")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process_group::isolate(&mut command_builder);
    command_builder
        .spawn()
        .map_err(|error| format!("failed to run bash: {error}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputStream {
    Stdout,
    Stderr,
}

fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    stream: OutputStream,
    sender: Sender<(OutputStream, Vec<u8>)>,
) {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        let _ = sender.send((stream, buf));
    });
}

#[derive(Default)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    received: usize,
}

/// Wait up to `grace` for the reader threads to report EOF.
fn wait_for_readers(
    receiver: &Receiver<(OutputStream, Vec<u8>)>,
    expected: usize,
    captured: &mut CapturedOutput,
    grace: Duration,
) -> bool {
    let deadline = Instant::now() + grace;
    while captured.received < expected {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        match receiver.recv_timeout(deadline - now) {
            Ok((stream, buf)) => {
                match stream {
                    OutputStream::Stdout => captured.stdout = buf,
                    OutputStream::Stderr => captured.stderr = buf,
                }
                captured.received += 1;
            }
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
    true
}

/// Collect the drained output. Readers normally finish as soon as the command
/// exits. If a background child still holds the pipes, the process group is
/// killed and a second grace period is allowed for EOF; a descendant that
/// escaped the group is left detached and any missing output is treated as
/// empty.
fn collect_output(
    receiver: &Receiver<(OutputStream, Vec<u8>)>,
    expected: usize,
    child: &mut Child,
) -> CapturedOutput {
    let mut captured = CapturedOutput::default();
    if wait_for_readers(
        receiver,
        expected,
        &mut captured,
        Duration::from_millis(PIPE_GRACE_MS),
    ) {
        return captured;
    }
    process_group::kill_group(child);
    if wait_for_readers(
        receiver,
        expected,
        &mut captured,
        Duration::from_millis(PIPE_GRACE_MS),
    ) {
        return captured;
    }
    // Escaped descendant: do not join its reader thread; drop what was not
    // delivered before the deadline.
    captured
}

/// Run `bash -lc` with a real timeout and cooperative cancellation.
///
/// The child gets its own process group; on timeout or cancellation the group
/// is killed with SIGKILL and reaped, so background children (`sleep 30 & wait`)
/// do not outlive the call. Cancellation takes precedence over timeout and
/// returns `Err("cancelled")`. When the command itself exits, background
/// children that still hold the output pipes are killed before the call
/// returns; a process that escaped the group cannot block the call past the
/// bounded pipe grace period.
fn run_bash_with(args: &Value, cancel: &dyn Fn() -> bool) -> Result<String, String> {
    let command = str_arg(args, "command")?;
    let timeout = opt_u64(args, "timeout")
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .max(1);

    if cancel() {
        return Err("cancelled".to_string());
    }

    let mut child = spawn_bash(command)?;
    let (sender, receiver) = mpsc::channel();
    let mut expected_readers = 0usize;
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, OutputStream::Stdout, sender.clone());
        expected_readers += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, OutputStream::Stderr, sender.clone());
        expected_readers += 1;
    }
    drop(sender);
    let timeout_duration = Duration::from_secs(timeout);
    let started = Instant::now();

    let mut timed_out = false;
    let mut cancelled = false;
    let status: ExitStatus = loop {
        if cancel() {
            cancelled = true;
            process_group::kill_group(&mut child);
            break child
                .wait()
                .map_err(|error| format!("failed to wait for bash: {error}"))?;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                process_group::kill_group(&mut child);
                let _ = child.wait();
                return Err(format!("failed to wait for bash: {error}"));
            }
        }
        if started.elapsed() >= timeout_duration {
            timed_out = true;
            process_group::kill_group(&mut child);
            break child
                .wait()
                .map_err(|error| format!("failed to wait for bash: {error}"))?;
        }
        std::thread::sleep(POLL_INTERVAL);
    };

    // The child is reaped. Collect the drained output, terminating any
    // background children that still hold its pipes within a bounded grace
    // period.
    let captured = collect_output(&receiver, expected_readers, &mut child);

    if cancelled {
        return Err("cancelled".to_string());
    }

    let stdout = String::from_utf8_lossy(&captured.stdout);
    let stderr = String::from_utf8_lossy(&captured.stderr);
    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    if combined.trim().is_empty() {
        combined.push_str("(no output)");
    }
    if timed_out {
        combined.push_str("\n[exit code: 124]");
    } else if let Some(code) = status.code() {
        if code != 0 {
            combined.push_str(&format!("\n[exit code: {code}]"));
        }
    } else {
        combined.push_str("\n[terminated by signal]");
    }
    Ok(truncate_output(combined))
}

/// Binary entry point used by `mini-harness-ext tool-bash`.
pub fn run() -> ! {
    sdk_run::<BashPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};

    fn init() -> Init {
        Init {
            protocol_version: 1,
            core_version: "0.1.0-alpha.1".into(),
            cwd: "work".into(),
            data_dir: "work/data".into(),
            session_id: "s1".into(),
            mode: "print".into(),
            has_ui: false,
            settings: json!({}),
        }
    }

    fn call(name: &str, params: Value) -> ToolCall {
        ToolCall {
            tool_call_id: "c1".into(),
            name: name.into(),
            params,
            ctx: Ctx {
                cwd: "work".into(),
                session_id: "s1".into(),
                data_dir: "work/data".into(),
                mode: "print".into(),
            },
        }
    }

    fn run(args: Value) -> Result<String, String> {
        run_bash_with(&args, &|| false)
    }

    #[test]
    fn initialize_declares_only_the_bash_tool() {
        let mut plugin = BashPlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "bash");
        assert_eq!(
            tool.description,
            "Run a bash command and return its combined output."
        );
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command line." },
                    "timeout": { "type": "integer", "description": "Timeout in seconds (default 120)." }
                },
                "required": ["command"]
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn runs_a_command_and_returns_stdout() {
        let output = run(json!({"command": "printf hi"})).unwrap();
        assert_eq!(output, "hi");

        let output = run(json!({"command": "echo hello"})).unwrap();
        assert_eq!(output, "hello\n");
    }

    #[test]
    fn combines_stdout_and_stderr() {
        let output = run(json!({"command": "printf out; printf err >&2"})).unwrap();
        assert_eq!(output, "out\nerr");
    }

    #[test]
    fn empty_output_is_reported() {
        let output = run(json!({"command": "true"})).unwrap();
        assert_eq!(output, "(no output)");
    }

    #[test]
    fn non_zero_exit_appends_marker() {
        let output = run(json!({"command": "exit 7"})).unwrap();
        assert_eq!(output, "(no output)\n[exit code: 7]");

        let output = run(json!({"command": "printf oops; exit 3"})).unwrap();
        assert_eq!(output, "oops\n[exit code: 3]");
    }

    #[test]
    fn timeout_kills_a_hung_command() {
        let started = Instant::now();
        let output = run(json!({"command": "sleep 5", "timeout": 1})).unwrap();
        let elapsed = started.elapsed();
        assert!(
            output.ends_with("[exit code: 124]"),
            "expected timeout exit code, got: {output:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn timeout_kills_background_children() {
        let started = Instant::now();
        let output = run(json!({"command": "sleep 30 & wait", "timeout": 1})).unwrap();
        let elapsed = started.elapsed();
        assert!(
            output.ends_with("[exit code: 124]"),
            "expected timeout exit code, got: {output:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn background_child_holding_pipes_is_terminated() {
        let pid_file = std::env::temp_dir().join(format!(
            "plugin-tool-bash-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let command = format!(
            "sleep 30 & echo $! > '{}'; echo started",
            pid_file.display()
        );
        let started = Instant::now();
        let output = run(json!({"command": command, "timeout": 10})).unwrap();
        let elapsed = started.elapsed();
        assert!(
            output.contains("started"),
            "expected output written by the shell, got: {output:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "background child kept the call blocked: {elapsed:?}"
        );

        let pid = std::fs::read_to_string(&pid_file)
            .expect("pid file should have been written")
            .trim()
            .to_string();
        let _ = std::fs::remove_file(&pid_file);
        let proc_path = format!("/proc/{pid}");
        let mut gone = false;
        for _ in 0..40 {
            if !std::path::Path::new(&proc_path).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(gone, "background sleep process {pid} is still running");
    }

    #[test]
    fn escaped_background_process_does_not_block_return() {
        if Command::new("setsid").arg("--version").output().is_err() {
            return;
        }
        let started = Instant::now();
        let output = run(json!({"command": "setsid sleep 3 & echo started", "timeout": 10}))
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "escaped reader blocked the call: {elapsed:?}"
        );
        // If the reader is detached before delivering its buffered output, the
        // missing stream is reported as empty; a fast kill of the group may
        // instead deliver `started`. Both are acceptable as long as we return.
        assert!(
            output == "(no output)" || output.contains("started"),
            "unexpected output: {output:?}"
        );
    }

    #[test]
    fn cancel_stops_a_running_command() {
        let started = Instant::now();
        let cancel = || started.elapsed() >= Duration::from_millis(150);
        let err = run_bash_with(&json!({"command": "sleep 30", "timeout": 10}), &cancel)
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err, "cancelled");
        assert!(
            elapsed < Duration::from_secs(3),
            "cancel took too long: {elapsed:?}"
        );
    }

    #[test]
    fn signal_termination_appends_marker() {
        let output = run(json!({"command": "kill -TERM $$"})).unwrap();
        assert!(
            output.contains("[terminated by signal]"),
            "expected signal marker, got: {output:?}"
        );
    }

    #[test]
    fn huge_output_is_truncated_at_the_limit() {
        let big = "a".repeat(MAX_TOOL_OUTPUT + 10);
        let out = truncate_output(big);
        let expected_prefix = "a".repeat(MAX_TOOL_OUTPUT);
        assert_eq!(out, format!("{expected_prefix}\n... (output truncated)"));

        let exact = "b".repeat(MAX_TOOL_OUTPUT);
        assert_eq!(truncate_output(exact.clone()), exact);

        // End-to-end through the tool as well.
        let output = run(json!({"command": "head -c 40000 /dev/zero | tr '\\0' x"})).unwrap();
        assert!(output.ends_with("\n... (output truncated)"));
        assert_eq!(
            output.chars().count(),
            MAX_TOOL_OUTPUT + "\n... (output truncated)".chars().count()
        );
    }

    #[test]
    fn missing_command_is_an_error() {
        let err = run(json!({})).unwrap_err();
        assert_eq!(err, "missing string argument `command`");
    }

    #[test]
    fn plugin_tool_dispatches_bash_and_rejects_other_names() {
        let mut plugin = BashPlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(call("bash", json!({"command": "printf ok"})), &host);
        assert!(!ok.is_error);
        assert_eq!(ok.content, "ok");

        let bad = plugin.tool(call("ls", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: ls");
    }
}
