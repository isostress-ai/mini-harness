//! `plugin-tool-grep` — the `grep` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `GrepTool`:
//! same parameter schema, `grep -rnE --color=never`, error handling, output
//! formatting and 30000-char truncation.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::process::Command;

const MAX_TOOL_OUTPUT: usize = 30_000;

struct GrepPlugin;

impl Default for GrepPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for GrepPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "grep",
            "Search files for an extended regular expression.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Extended regular expression." },
                    "path": { "type": "string", "description": "File or directory to search (default .)." }
                },
                "required": ["pattern"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "grep" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(grep_files(&call.params))
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn truncate_output(mut text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT {
        return text;
    }
    let mut out: String = text.drain(..).take(MAX_TOOL_OUTPUT).collect();
    out.push_str("\n... (output truncated)");
    out
}

/// The `grep` tool logic: shell out to `grep -rnE`, surface grep errors
/// (exit codes 2/3), report `(no matches)` and truncate huge output.
fn grep_files(args: &Value) -> Result<String, String> {
    let pattern = str_arg(args, "pattern")?;
    let path = opt_str(args, "path").unwrap_or(".");
    let output = Command::new("grep")
        .arg("-rnE")
        .arg("--color=never")
        .arg("--")
        .arg(pattern)
        .arg(path)
        .output()
        .map_err(|error| format!("failed to run grep: {error}"))?;

    let code = output.status.code().unwrap_or(-1);
    if code == 3 || code == 2 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            return Err(format!("grep failed: {stderr}"));
        }
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Ok("(no matches)".into());
    }
    Ok(truncate_output(stdout.into_owned()))
}

/// Binary entry point used by `mini-harness-ext tool-grep`.
pub fn run() -> ! {
    sdk_run::<GrepPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-tool-grep-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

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

    #[test]
    fn initialize_declares_only_the_grep_tool() {
        let mut plugin = GrepPlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "grep");
        assert_eq!(tool.description, "Search files for an extended regular expression.");
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Extended regular expression." },
                    "path": { "type": "string", "description": "File or directory to search (default .)." }
                },
                "required": ["pattern"]
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn finds_matching_lines_with_file_and_line_numbers() {
        let dir = temp_dir("match");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), "alpha\nneedle here\n").unwrap();
        fs::write(dir.join("sub/b.txt"), "no match\n").unwrap();
        fs::write(dir.join("sub/c.txt"), "another needle\n").unwrap();

        let out = grep_files(&json!({
            "pattern": "needle",
            "path": dir.to_string_lossy()
        }))
        .unwrap();
        assert!(out.contains(&format!("{}:2:needle here", dir.join("a.txt").display())));
        assert!(out.contains(&format!("{}:1:another needle", dir.join("sub/c.txt").display())));
        assert!(!out.contains("no match"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extended_regex_is_supported() {
        let dir = temp_dir("regex");
        fs::write(dir.join("a.txt"), "foo1\nbar\nfoo22\n").unwrap();
        let out = grep_files(&json!({
            "pattern": "^foo[0-9]+$",
            "path": dir.to_string_lossy()
        }))
        .unwrap();
        assert!(out.contains(":1:foo1"));
        assert!(out.contains(":3:foo22"));
        assert!(!out.contains("bar"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_matches_is_reported() {
        let dir = temp_dir("no-match");
        fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        let out = grep_files(&json!({
            "pattern": "zzz",
            "path": dir.to_string_lossy()
        }))
        .unwrap();
        assert_eq!(out, "(no matches)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalid_regex_is_an_error() {
        let dir = temp_dir("bad-regex");
        fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        let err = grep_files(&json!({
            "pattern": "[",
            "path": dir.to_string_lossy()
        }))
        .unwrap_err();
        assert!(err.starts_with("grep failed: "), "unexpected error: {err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_pattern_is_an_error() {
        let err = grep_files(&json!({"path": "work"})).unwrap_err();
        assert_eq!(err, "missing string argument `pattern`");
    }

    #[test]
    fn huge_output_is_truncated_at_the_limit() {
        let dir = temp_dir("truncate");
        fs::write(dir.join("big.txt"), "x".repeat(40_000) + "\n").unwrap();
        let out = grep_files(&json!({
            "pattern": "x",
            "path": dir.to_string_lossy()
        }))
        .unwrap();
        assert!(out.ends_with("\n... (output truncated)"));
        assert_eq!(
            out.chars().count(),
            MAX_TOOL_OUTPUT + "\n... (output truncated)".chars().count()
        );

        let exact = "y".repeat(MAX_TOOL_OUTPUT);
        assert_eq!(truncate_output(exact.clone()), exact);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plugin_tool_dispatches_grep_and_rejects_other_names() {
        let dir = temp_dir("dispatch");
        fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let mut plugin = GrepPlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(
            call("grep", json!({"pattern": "hello", "path": dir.to_string_lossy()})),
            &host,
        );
        assert!(!ok.is_error);
        assert!(ok.content.contains("hello"));

        let bad = plugin.tool(call("find", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: find");
        fs::remove_dir_all(&dir).unwrap();
    }
}
