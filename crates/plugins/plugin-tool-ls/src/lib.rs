//! `plugin-tool-ls` — the `ls` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `LsTool`:
//! same parameter schema, sorted directory listing (directories end in `/`,
//! files show their size), 500-entry cap and error messages.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct LsPlugin;

impl Default for LsPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for LsPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "ls",
            "List a directory.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory (default .)." }
                }
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "ls" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(list_dir(&call.params))
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// The `ls` tool logic: sorted entries, directories marked with `/`, files
/// with their size, at most 500 entries.
fn list_dir(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(opt_str(args, "path").unwrap_or("."));
    let entries = fs::read_dir(&path)
        .map_err(|error| format!("cannot list {}: {error}", path.display()))?;
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());

    let mut out = String::new();
    for entry in entries.iter().take(500) {
        let name = entry.file_name().to_string_lossy().to_string();
        let metadata = entry.metadata().ok();
        let is_dir = metadata.as_ref().map(|meta| meta.is_dir()).unwrap_or(false);
        if is_dir {
            out.push_str(&format!("{name}/\n"));
        } else {
            let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
            out.push_str(&format!("{name} ({size} bytes)\n"));
        }
    }
    if entries.len() > 500 {
        out.push_str(&format!("... ({} more entries)\n", entries.len() - 500));
    }
    if out.is_empty() {
        out.push_str("(empty directory)");
    }
    Ok(out)
}

/// Binary entry point used by `mini-harness-ext tool-ls`.
pub fn run() -> ! {
    sdk_run::<LsPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-tool-ls-test-{}-{}",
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
    fn initialize_declares_only_the_ls_tool() {
        let mut plugin = LsPlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "ls");
        assert_eq!(tool.description, "List a directory.");
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory (default .)." }
                }
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn lists_sorted_entries_with_dirs_and_sizes() {
        let dir = temp_dir("list");
        fs::write(dir.join("b.txt"), "hello").unwrap();
        fs::write(dir.join("a.txt"), "").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();

        let out = list_dir(&json!({"path": dir.to_string_lossy()})).unwrap();
        assert_eq!(
            out,
            "a.txt (0 bytes)\nb.txt (5 bytes)\nsub/\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn defaults_to_current_directory() {
        let dir = temp_dir("default");
        let path = dir.join("only.txt");
        fs::write(&path, "x").unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let out = list_dir(&json!({}));
        std::env::set_current_dir(previous).unwrap();
        assert_eq!(out.unwrap(), "only.txt (1 bytes)\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_directory_is_reported() {
        let dir = temp_dir("empty");
        let out = list_dir(&json!({"path": dir.to_string_lossy()})).unwrap();
        assert_eq!(out, "(empty directory)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_directory_is_an_error() {
        let err = list_dir(&json!({"path": "definitely-not-here"})).unwrap_err();
        assert!(err.starts_with("cannot list "), "unexpected error: {err}");
    }

    #[test]
    fn caps_listing_at_500_entries() {
        let dir = temp_dir("cap");
        for i in 0..501 {
            fs::write(dir.join(format!("f{i:04}.txt")), "").unwrap();
        }
        let out = list_dir(&json!({"path": dir.to_string_lossy()})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 501);
        assert_eq!(lines[0], "f0000.txt (0 bytes)");
        assert_eq!(lines[499], "f0499.txt (0 bytes)");
        assert_eq!(lines[500], "... (1 more entries)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plugin_tool_dispatches_ls_and_rejects_other_names() {
        let dir = temp_dir("dispatch");
        fs::write(dir.join("a.txt"), "hi").unwrap();
        let mut plugin = LsPlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(
            call("ls", json!({"path": dir.to_string_lossy()})),
            &host,
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, "a.txt (2 bytes)\n");

        let bad = plugin.tool(call("find", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: find");
        fs::remove_dir_all(&dir).unwrap();
    }
}
