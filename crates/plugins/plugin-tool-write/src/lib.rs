//! `plugin-tool-write` — the `write` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `WriteTool`:
//! same parameter schema, output text and error messages.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct WritePlugin;

impl Default for WritePlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for WritePlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "write",
            "Create or overwrite a file, creating parent directories as needed.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "content": { "type": "string", "description": "Complete file contents." }
                },
                "required": ["path", "content"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "write" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(write_file(&call.params))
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

/// The `write` tool logic: create parent directories, write, report bytes.
fn write_file(args: &Value) -> Result<String, String> {
    let path = path_arg(args, "path")?;
    let content = str_arg(args, "content")?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
    }
    fs::write(&path, content).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(format!("wrote {} bytes to {}", content.len(), path.display()))
}

/// Binary entry point used by `mini-harness-ext tool-write`.
pub fn run() -> ! {
    sdk_run::<WritePlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-tool-write-test-{}-{}",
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
    fn initialize_declares_only_the_write_tool() {
        let mut plugin = WritePlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "write");
        assert_eq!(
            tool.description,
            "Create or overwrite a file, creating parent directories as needed."
        );
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "content": { "type": "string", "description": "Complete file contents." }
                },
                "required": ["path", "content"]
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn writes_content_and_reports_bytes() {
        let dir = temp_dir("writes");
        let path = dir.join("a.txt");
        let out = write_file(&json!({"path": path.to_string_lossy(), "content": "hello"})).unwrap();
        assert_eq!(out, format!("wrote 5 bytes to {}", path.display()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn creates_parent_directories_as_needed() {
        let dir = temp_dir("parents");
        let path = dir.join("nested/deep/file.txt");
        let out = write_file(&json!({"path": path.to_string_lossy(), "content": "abc"})).unwrap();
        assert_eq!(out, format!("wrote 3 bytes to {}", path.display()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "abc");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overwrites_existing_file() {
        let dir = temp_dir("overwrite");
        let path = dir.join("a.txt");
        fs::write(&path, "old contents").unwrap();
        write_file(&json!({"path": path.to_string_lossy(), "content": "new"})).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_and_empty_arguments_are_errors() {
        let err = write_file(&json!({"content": "x"})).unwrap_err();
        assert_eq!(err, "missing string argument `path`");

        let err = write_file(&json!({"path": "   ", "content": "x"})).unwrap_err();
        assert_eq!(err, "argument `path` must not be empty");

        let err = write_file(&json!({"path": "x"})).unwrap_err();
        assert_eq!(err, "missing string argument `content`");
    }

    #[test]
    fn unwritable_path_is_an_error() {
        // A directory can be created, but writing a file inside a non-directory
        // path component fails.
        let dir = temp_dir("unwritable");
        let blocker = dir.join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let target = blocker.join("file.txt");
        let err = write_file(&json!({"path": target.to_string_lossy(), "content": "x"})).unwrap_err();
        assert!(err.starts_with("cannot create "), "unexpected error: {err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plugin_tool_dispatches_write_and_rejects_other_names() {
        let dir = temp_dir("dispatch");
        let path = dir.join("a.txt");
        let mut plugin = WritePlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(
            call("write", json!({"path": path.to_string_lossy(), "content": "hi"})),
            &host,
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, format!("wrote 2 bytes to {}", path.display()));

        let bad = plugin.tool(call("read", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: read");
        fs::remove_dir_all(&dir).unwrap();
    }
}
