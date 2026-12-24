//! `plugin-tool-edit` — the `edit` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `EditTool`:
//! same parameter schema, exact-match uniqueness rules, output text and error
//! messages. As before, `old_string`/`new_string` are accepted as aliases for
//! `oldText`/`newText`.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct EditPlugin;

impl Default for EditPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for EditPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "edit",
            "Replace an exact text occurrence in a file.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "oldText": { "type": "string", "description": "Exact text to find." },
                    "newText": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every match instead of requiring a unique one." }
                },
                "required": ["path", "oldText", "newText"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "edit" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(edit_file(&call.params))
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

fn opt_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The `edit` tool logic: exact replacement requiring a unique match unless
/// `replace_all` is set.
fn edit_file(args: &Value) -> Result<String, String> {
    let path = path_arg(args, "path")?;
    let old = str_arg(args, "oldText")
        .or_else(|_| str_arg(args, "old_string"))
        .map_err(|_| "missing string argument `oldText`".to_string())?;
    let new = str_arg(args, "newText")
        .or_else(|_| str_arg(args, "new_string"))
        .map_err(|_| "missing string argument `newText`".to_string())?;
    let replace_all = opt_bool(args, "replace_all");

    if old.is_empty() {
        return Err("oldText must not be empty".into());
    }
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let count = text.matches(old).count();
    if count == 0 {
        return Err(format!("oldText not found in {}", path.display()));
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "oldText occurs {count} times in {}; add context or set replace_all=true",
            path.display()
        ));
    }

    let (updated, replaced) = if replace_all {
        (text.replace(old, new), count)
    } else {
        (text.replacen(old, new, 1), 1)
    };
    fs::write(&path, updated).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(format!(
        "edited {} ({replaced} replacement{})",
        path.display(),
        if replaced == 1 { "" } else { "s" }
    ))
}

/// Binary entry point used by `mini-harness-ext tool-edit`.
pub fn run() -> ! {
    sdk_run::<EditPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-tool-edit-test-{}-{}",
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
    fn initialize_declares_only_the_edit_tool() {
        let mut plugin = EditPlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "edit");
        assert_eq!(tool.description, "Replace an exact text occurrence in a file.");
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path." },
                    "oldText": { "type": "string", "description": "Exact text to find." },
                    "newText": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every match instead of requiring a unique one." }
                },
                "required": ["path", "oldText", "newText"]
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn replaces_a_unique_occurrence() {
        let dir = temp_dir("unique");
        let path = dir.join("a.txt");
        fs::write(&path, "hello world\n").unwrap();
        let out = edit_file(&json!({
            "path": path.to_string_lossy(),
            "oldText": "world",
            "newText": "there"
        }))
        .unwrap();
        assert_eq!(out, format!("edited {} (1 replacement)", path.display()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello there\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn requires_unique_match_unless_replace_all() {
        let dir = temp_dir("replace-all");
        let path = dir.join("a.txt");
        fs::write(&path, "x x").unwrap();

        let err = edit_file(&json!({
            "path": path.to_string_lossy(),
            "oldText": "x",
            "newText": "y"
        }))
        .unwrap_err();
        assert_eq!(
            err,
            format!(
                "oldText occurs 2 times in {}; add context or set replace_all=true",
                path.display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "x x");

        let out = edit_file(&json!({
            "path": path.to_string_lossy(),
            "oldText": "x",
            "newText": "y",
            "replace_all": true
        }))
        .unwrap();
        assert_eq!(out, format!("edited {} (2 replacements)", path.display()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "y y");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn accepts_old_string_and_new_string_aliases() {
        let dir = temp_dir("aliases");
        let path = dir.join("a.txt");
        fs::write(&path, "alpha beta").unwrap();
        let out = edit_file(&json!({
            "path": path.to_string_lossy(),
            "old_string": "beta",
            "new_string": "gamma"
        }))
        .unwrap();
        assert_eq!(out, format!("edited {} (1 replacement)", path.display()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha gamma");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn not_found_and_empty_old_text_are_errors() {
        let dir = temp_dir("not-found");
        let path = dir.join("a.txt");
        fs::write(&path, "abc").unwrap();

        let err = edit_file(&json!({
            "path": path.to_string_lossy(),
            "oldText": "zzz",
            "newText": "y"
        }))
        .unwrap_err();
        assert_eq!(err, format!("oldText not found in {}", path.display()));

        let err = edit_file(&json!({
            "path": path.to_string_lossy(),
            "oldText": "",
            "newText": "y"
        }))
        .unwrap_err();
        assert_eq!(err, "oldText must not be empty");

        assert_eq!(fs::read_to_string(&path).unwrap(), "abc");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_arguments_and_unreadable_file_are_errors() {
        let err = edit_file(&json!({"oldText": "a", "newText": "b"})).unwrap_err();
        assert_eq!(err, "missing string argument `path`");

        let err = edit_file(&json!({"path": "x", "newText": "b"})).unwrap_err();
        assert_eq!(err, "missing string argument `oldText`");

        let err = edit_file(&json!({"path": "x", "oldText": "a"})).unwrap_err();
        assert_eq!(err, "missing string argument `newText`");

        let err = edit_file(&json!({
            "path": "definitely-not-here.txt",
            "oldText": "a",
            "newText": "b"
        }))
        .unwrap_err();
        assert!(err.starts_with("cannot read "), "unexpected error: {err}");
    }

    #[test]
    fn plugin_tool_dispatches_edit_and_rejects_other_names() {
        let dir = temp_dir("dispatch");
        let path = dir.join("a.txt");
        fs::write(&path, "one two").unwrap();
        let mut plugin = EditPlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(
            call(
                "edit",
                json!({
                    "path": path.to_string_lossy(),
                    "old_string": "two",
                    "new_string": "three"
                }),
            ),
            &host,
        );
        assert!(!ok.is_error);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one three");

        let bad = plugin.tool(call("write", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: write");
        fs::remove_dir_all(&dir).unwrap();
    }
}
