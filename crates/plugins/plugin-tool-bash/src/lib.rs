//! `plugin-tool-bash` — the `bash` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `BashTool`:
//! same parameter schema, default 120s timeout, `timeout`-command fallback,
//! combined stdout/stderr formatting, exit-code marker and output truncation.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::process::Command;

const MAX_TOOL_OUTPUT: usize = 30_000;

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

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "bash" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(run_bash(&call.params))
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

/// The `bash` tool logic: run `bash -lc` under `timeout`, combine
/// stdout/stderr, append a non-zero exit marker and truncate huge output.
fn run_bash(args: &Value) -> Result<String, String> {
    let command = str_arg(args, "command")?;
    let timeout = opt_u64(args, "timeout").unwrap_or(120).max(1);

    // `timeout` keeps a hung command from wedging the loop. If it is not
    // installed, run bash directly.
    let output = match Command::new("timeout")
        .arg(format!("{timeout}s"))
        .arg("bash")
        .arg("-lc")
        .arg(command)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Command::new("bash")
            .arg("-lc")
            .arg(command)
            .output()
            .map_err(|error| format!("failed to run bash: {error}"))?,
        Err(error) => return Err(format!("failed to run bash: {error}")),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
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
    if let Some(code) = output.status.code() {
        if code != 0 {
            combined.push_str(&format!("\n[exit code: {code}]"));
        }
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
            core_version: "0.2.0-alpha.1".into(),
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
        let output = run_bash(&json!({"command": "printf hi"})).unwrap();
        assert_eq!(output, "hi");

        let output = run_bash(&json!({"command": "echo hello"})).unwrap();
        assert_eq!(output, "hello\n");
    }

    #[test]
    fn combines_stdout_and_stderr() {
        let output = run_bash(&json!({"command": "printf out; printf err >&2"})).unwrap();
        assert_eq!(output, "out\nerr");
    }

    #[test]
    fn empty_output_is_reported() {
        let output = run_bash(&json!({"command": "true"})).unwrap();
        assert_eq!(output, "(no output)");
    }

    #[test]
    fn non_zero_exit_appends_marker() {
        let output = run_bash(&json!({"command": "exit 7"})).unwrap();
        assert_eq!(output, "(no output)\n[exit code: 7]");

        let output = run_bash(&json!({"command": "printf oops; exit 3"})).unwrap();
        assert_eq!(output, "oops\n[exit code: 3]");
    }

    #[test]
    fn timeout_kills_a_hung_command() {
        let output = run_bash(&json!({"command": "sleep 5", "timeout": 1})).unwrap();
        assert!(
            output.ends_with("[exit code: 124]"),
            "expected timeout exit code, got: {output:?}"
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
        let output = run_bash(&json!({"command": "head -c 40000 /dev/zero | tr '\\0' x"})).unwrap();
        assert!(output.ends_with("\n... (output truncated)"));
        assert_eq!(output.chars().count(), MAX_TOOL_OUTPUT + "\n... (output truncated)".chars().count());
    }

    #[test]
    fn missing_command_is_an_error() {
        let err = run_bash(&json!({})).unwrap_err();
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
