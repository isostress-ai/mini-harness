//! `plugin-tool-read` — the `read` tool, exposed as a mini-harness v0.2 plugin.
//!
//! This crate is the reference example for tool plugins: it shows the SDK
//! handshake (declaring a tool in `initialize`), parameter validation, the
//! stable output format, and unit tests for the tool logic.

use mini_harness_plugin_sdk::{
    run as sdk_run, CommandCall, Ctx, EventOutcome, Host, Init, InitReply, Plugin, ToolCall,
    ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct ReadPlugin;

impl Default for ReadPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for ReadPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "read",
            "Read a file and return its lines with line numbers. An offset past the last line returns a notice with the file's line count.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "offset": { "type": "integer", "description": "1-based first line (default 1)." },
                    "limit": { "type": "integer", "description": "Maximum lines to return (default 2000)." }
                },
                "required": ["path"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "read" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(read_file(&call.params))
    }

    fn command(&mut self, cmd: CommandCall, _host: &Host) -> Result<(), String> {
        Err(format!("unknown command: {}", cmd.name))
    }

    fn event(&mut self, _name: &str, _event: &Value, _ctx: &Ctx, _host: &Host) -> EventOutcome {
        EventOutcome::none()
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn path_arg(args: &Value, key: &str) -> Result<PathBuf, String> {
    let value = str_arg(args, key)?;
    if value.trim().is_empty() {
        return Err(format!("argument `{key}` must not be empty"));
    }
    Ok(PathBuf::from(value))
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// The `read` tool logic: numbered lines plus an optional "... more lines" hint.
fn read_file(args: &Value) -> Result<String, String> {
    let path = path_arg(args, "path")?;
    let bytes = fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let offset = opt_u64(args, "offset").unwrap_or(1).max(1) as usize;
    let limit = opt_u64(args, "limit").unwrap_or(2000).max(1) as usize;
    let start = (offset - 1).min(lines.len());
    let end = start.saturating_add(limit).min(lines.len());

    let mut out = String::new();
    for (index, line) in lines[start..end].iter().enumerate() {
        out.push_str(&format!("{:>6}\t{}\n", start + index + 1, line));
    }
    if end < lines.len() {
        out.push_str(&format!("... ({} more lines)\n", lines.len() - end));
    }
    if out.is_empty() {
        if lines.is_empty() {
            out.push_str("(empty file)\n");
        } else {
            out.push_str(&format!(
                "(offset {offset} is past the last line; file has {} lines)\n",
                lines.len()
            ));
        }
    }
    Ok(out)
}

/// Binary entry point used by `mini-harness-ext tool-read`.
pub fn run() -> ! {
    sdk_run::<ReadPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-read-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("file.txt")
    }

    #[test]
    fn reads_numbered_lines() {
        let path = temp_path("numbered");
        fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let out = read_file(&json!({"path": path})).unwrap();
        assert_eq!(out, "     1\talpha\n     2\tbeta\n     3\tgamma\n");
    }

    #[test]
    fn offset_and_limit_slice_lines() {
        let path = temp_path("slice");
        fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        let out = read_file(&json!({"path": path, "offset": 2, "limit": 2})).unwrap();
        assert_eq!(out, "     2\tb\n     3\tc\n... (2 more lines)\n");
    }

    #[test]
    fn empty_file_is_reported() {
        let path = temp_path("empty");
        fs::write(&path, "").unwrap();
        let out = read_file(&json!({"path": path})).unwrap();
        assert_eq!(out, "(empty file)\n");
    }

    #[test]
    fn offset_past_the_last_line_reports_line_count() {
        let path = temp_path("past-eof");
        fs::write(&path, "one\ntwo\n").unwrap();
        let out = read_file(&json!({"path": path, "offset": 3})).unwrap();
        assert_eq!(out, "(offset 3 is past the last line; file has 2 lines)\n");
        let out = read_file(&json!({"path": path, "offset": 9})).unwrap();
        assert_eq!(out, "(offset 9 is past the last line; file has 2 lines)\n");
        // The last line itself is still returned normally.
        let out = read_file(&json!({"path": path, "offset": 2})).unwrap();
        assert_eq!(out, "     2\ttwo\n");
        // A multi-line offset past the end of an empty file still says "(empty file)".
        let empty = temp_path("past-eof-empty");
        fs::write(&empty, "").unwrap();
        let out = read_file(&json!({"path": empty, "offset": 5})).unwrap();
        assert_eq!(out, "(empty file)\n");
    }

    #[test]
    fn missing_path_argument_is_an_error() {
        let err = read_file(&json!({})).unwrap_err();
        assert!(err.contains("missing string argument `path`"));
    }

    #[test]
    fn missing_file_is_an_error() {
        let err = read_file(&json!({"path": "definitely-not-here"})).unwrap_err();
        assert!(err.contains("cannot read"));
    }

    #[test]
    fn unknown_tool_name_returns_error_outcome() {
        let mut plugin = ReadPlugin::default();
        let host = Host::dummy();
        let out = plugin.tool(
            ToolCall {
                tool_call_id: "c1".into(),
                name: "write".into(),
                params: json!({}),
                ctx: Ctx {
                    cwd: "work".into(),
                    session_id: "s".into(),
                    data_dir: "work".into(),
                    mode: "print".into(),
                },
            },
            &host,
        );
        assert!(out.is_error);
        assert!(out.content.contains("unknown tool"));
    }
}
