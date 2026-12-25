//! `plugin-tool-find` — the `find` tool, exposed as a mini-harness v0.2 plugin.
//!
//! Moved from the built-in `FindTool`:
//! same parameter schema, recursive traversal (skipping `.git`), glob matching
//! (`*` may cross `/`, `?` matches one char), 1000-result cap, sorted/deduped
//! relative paths and error messages.

use mini_harness_plugin_sdk::{
    run as sdk_run, Host, Init, InitReply, Plugin, ToolCall, ToolDef, ToolOutcome,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct FindPlugin;

impl Default for FindPlugin {
    fn default() -> Self {
        Self
    }
}

impl Plugin for FindPlugin {
    fn initialize(&mut self, _init: &Init) -> InitReply {
        InitReply::new().tool(ToolDef::new(
            "find",
            "Find files and directories under a path matching a glob (`*` and `?`, * may cross `/`).",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob such as `*.rs` or `src/*.toml`." },
                    "path": { "type": "string", "description": "Root directory (default .)." }
                },
                "required": ["pattern"]
            }),
        ))
    }

    fn tool(&mut self, call: ToolCall, _host: &Host) -> ToolOutcome {
        if call.name != "find" {
            return ToolOutcome::err(format!("unknown tool: {}", call.name));
        }
        ToolOutcome::from_result(find_files(&call.params))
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

/// The `find` tool logic: walk the tree keeping relative matches, sorted and
/// deduped, capped at 1000 results.
fn find_files(args: &Value) -> Result<String, String> {
    let pattern = str_arg(args, "pattern")?;
    let root = PathBuf::from(opt_str(args, "path").unwrap_or("."));
    if !root.exists() {
        return Err(format!("path does not exist: {}", root.display()));
    }

    let mut matches: Vec<String> = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let relative = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            if glob_match(pattern, &relative) || glob_match(pattern, &name) {
                matches.push(relative);
                if matches.len() >= 1000 {
                    break;
                }
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if is_dir && name != ".git" {
                stack.push(path);
            }
        }
        if matches.len() >= 1000 {
            break;
        }
    }
    matches.sort();
    matches.dedup();
    let mut out = matches.join("\n");
    if matches.len() >= 1000 {
        out.push_str("\n... (truncated at 1000 results)");
    }
    if out.trim().is_empty() {
        out = "(no matches)".into();
    }
    Ok(out)
}

/// Simple glob: `*` matches any run of characters (including `/`), `?` one.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);

    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Binary entry point used by `mini-harness-ext tool-find`.
pub fn run() -> ! {
    sdk_run::<FindPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mini_harness_plugin_sdk::{Ctx, Init};
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-tool-find-test-{}-{}",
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
    fn initialize_declares_only_the_find_tool() {
        let mut plugin = FindPlugin::default();
        let reply = plugin.initialize(&init());
        assert_eq!(reply.tools.len(), 1);
        let tool = &reply.tools[0];
        assert_eq!(tool.name, "find");
        assert_eq!(
            tool.description,
            "Find files and directories under a path matching a glob (`*` and `?`, * may cross `/`)."
        );
        assert_eq!(
            tool.parameters,
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob such as `*.rs` or `src/*.toml`." },
                    "path": { "type": "string", "description": "Root directory (default .)." }
                },
                "required": ["pattern"]
            })
        );
        assert!(reply.commands.is_empty());
        assert!(reply.events.is_empty());
    }

    #[test]
    fn glob_cases() {
        assert!(glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/*.rs", "src/a/b.rs"));
        assert!(glob_match("?.txt", "a.txt"));
        assert!(!glob_match("?.txt", "ab.txt"));
        assert!(!glob_match("*.toml", "Cargo.lock"));
    }

    #[test]
    fn finds_matching_paths_recursively_and_skips_git() {
        let dir = temp_dir("walk");
        fs::write(dir.join("a.rs"), "a").unwrap();
        fs::write(dir.join("c.txt"), "c").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/b.rs"), "b").unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/hidden.rs"), "h").unwrap();

        let out = find_files(&json!({"pattern": "*.rs", "path": dir.to_string_lossy()})).unwrap();
        assert_eq!(out, "a.rs\nsub/b.rs");

        // The pattern may also match the basename alone.
        let out = find_files(&json!({"pattern": "b.rs", "path": dir.to_string_lossy()})).unwrap();
        assert_eq!(out, "sub/b.rs");

        // `*` crosses `/`: a pattern with a directory prefix matches nested paths.
        let out =
            find_files(&json!({"pattern": "sub/*.rs", "path": dir.to_string_lossy()})).unwrap();
        assert_eq!(out, "sub/b.rs");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_matches_is_reported() {
        let dir = temp_dir("no-match");
        fs::write(dir.join("a.rs"), "a").unwrap();
        let out = find_files(&json!({"pattern": "*.toml", "path": dir.to_string_lossy()})).unwrap();
        assert_eq!(out, "(no matches)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_root_and_missing_pattern_are_errors() {
        let err = find_files(&json!({"pattern": "*", "path": "definitely-not-here"})).unwrap_err();
        assert_eq!(err, "path does not exist: definitely-not-here");

        let err = find_files(&json!({"path": "work"})).unwrap_err();
        assert_eq!(err, "missing string argument `pattern`");
    }

    #[test]
    fn caps_results_at_1000() {
        let dir = temp_dir("cap");
        for i in 0..1005 {
            fs::write(dir.join(format!("f{i:04}.txt")), "").unwrap();
        }
        let out = find_files(&json!({"pattern": "*.txt", "path": dir.to_string_lossy()})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1001);
        assert_eq!(lines[1000], "... (truncated at 1000 results)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plugin_tool_dispatches_find_and_rejects_other_names() {
        let dir = temp_dir("dispatch");
        fs::write(dir.join("x.rs"), "x").unwrap();
        let mut plugin = FindPlugin::default();
        let host = Host::dummy();

        let ok = plugin.tool(
            call("find", json!({"pattern": "*.rs", "path": dir.to_string_lossy()})),
            &host,
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, "x.rs");

        let bad = plugin.tool(call("ls", json!({})), &host);
        assert!(bad.is_error);
        assert_eq!(bad.content, "unknown tool: ls");
        fs::remove_dir_all(&dir).unwrap();
    }
}
