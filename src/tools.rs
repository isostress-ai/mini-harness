//! Built-in tools: the same set pi exposes (read, bash, edit, write, grep,
//! find, ls). Tools are plain in-process functions; there is no skill or
//! prompt layer around them.

use crate::provider::{ToolFunction, ToolSpec};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const MAX_TOOL_OUTPUT: usize = 30_000;

pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters(&self) -> Value;
    fn call(&self, args: &Value) -> Result<String, String>;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            kind: "function",
            function: ToolFunction {
                name: self.name().to_string(),
                description: self.description().to_string(),
                parameters: self.parameters(),
            },
        }
    }
}

/// All tools registered by name, in registration order.
pub struct ToolRegistry {
    order: Vec<&'static str>,
    tools: BTreeMap<&'static str, Box<dyn Tool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self { order: Vec::new(), tools: BTreeMap::new() }
    }

    pub fn register<T: Tool + 'static>(mut self, tool: T) -> Self {
        let name = tool.name();
        assert!(!self.tools.contains_key(name), "duplicate tool `{name}`");
        self.order.push(name);
        self.tools.insert(name, Box::new(tool));
        self
    }

    /// The pi tool set: read, bash, edit, write, grep, find, ls.
    pub fn pi_tools() -> Self {
        Self::new()
            .register(ReadTool)
            .register(BashTool)
            .register(EditTool)
            .register(WriteTool)
            .register(GrepTool)
            .register(FindTool)
            .register(LsTool)
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.order.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.order.iter().map(|name| self.tools[name].spec()).collect()
    }

    pub fn call(&self, name: &str, args: &Value) -> Result<String, String> {
        match self.tools.get(name) {
            Some(tool) => tool.call(args),
            None => Err(format!(
                "unknown tool `{name}`; available: {}",
                self.order.join(", ")
            )),
        }
    }

    /// Build a registry containing only the named pi tools.
    pub fn only(names: &[String]) -> Result<Self, String> {
        let mut all = Self::pi_tools();
        for name in names {
            if !all.tools.contains_key(name.as_str()) {
                return Err(format!(
                    "unknown tool `{name}`; available: {}",
                    all.order.join(", ")
                ));
            }
        }
        let mut selected = Self::new();
        for name in all.order.clone() {
            if names.iter().any(|wanted| wanted == name) {
                if let Some(tool) = all.tools.remove(name) {
                    selected.order.push(name);
                    selected.tools.insert(name, tool);
                }
            }
        }
        Ok(selected)
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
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

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn opt_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn truncate_output(mut text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT {
        return text;
    }
    let mut out: String = text.drain(..).take(MAX_TOOL_OUTPUT).collect();
    out.push_str("\n... (output truncated)");
    out
}

// ---------------------------------------------------------------- read

struct ReadTool;

impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &'static str {
        "Read a file and return its lines with line numbers."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path." },
                "offset": { "type": "integer", "description": "1-based first line (default 1)." },
                "limit": { "type": "integer", "description": "Maximum lines to return (default 2000)." }
            },
            "required": ["path"]
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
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
            out.push_str("(empty file)\n");
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- bash

struct BashTool;

impl Tool for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Run a bash command and return its combined output."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command line." },
                "timeout": { "type": "integer", "description": "Timeout in seconds (default 120)." }
            },
            "required": ["command"]
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
        let command = str_arg(args, "command")?;
        let timeout = opt_u64(args, "timeout").unwrap_or(120).max(1);

        // `timeout` keeps a hung command from wedging the loop. If it is not
        // installed, run bash directly.
        let output = match Command::new("timeout")
            .arg(format!("{timeout}s"))
            .arg("bash")
            .arg("-lc")
            .arg(&command)
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Command::new("bash")
                .arg("-lc")
                .arg(&command)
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
}

// ---------------------------------------------------------------- edit

struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &'static str {
        "edit"
    }

    fn description(&self) -> &'static str {
        "Replace an exact text occurrence in a file."
    }

    fn parameters(&self) -> Value {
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
    }

    fn call(&self, args: &Value) -> Result<String, String> {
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
        let count = text.matches(&old).count();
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
            (text.replace(&old, &new), count)
        } else {
            (text.replacen(&old, &new, 1), 1)
        };
        fs::write(&path, updated)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok(format!(
            "edited {} ({replaced} replacement{})",
            path.display(),
            if replaced == 1 { "" } else { "s" }
        ))
    }
}

// ---------------------------------------------------------------- write

struct WriteTool;

impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        "write"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a file, creating parent directories as needed."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path." },
                "content": { "type": "string", "description": "Complete file contents." }
            },
            "required": ["path", "content"]
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
        let path = path_arg(args, "path")?;
        let content = str_arg(args, "content")?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            }
        }
        fs::write(&path, &content)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok(format!("wrote {} bytes to {}", content.len(), path.display()))
    }
}

// ---------------------------------------------------------------- grep

struct GrepTool;

impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search files for an extended regular expression."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Extended regular expression." },
                "path": { "type": "string", "description": "File or directory to search (default .)." }
            },
            "required": ["pattern"]
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
        let pattern = str_arg(args, "pattern")?;
        let path = opt_str(args, "path").unwrap_or(".");
        let output = Command::new("grep")
            .arg("-rnE")
            .arg("--color=never")
            .arg("--")
            .arg(&pattern)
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
}

// ---------------------------------------------------------------- find

struct FindTool;

impl Tool for FindTool {
    fn name(&self) -> &'static str {
        "find"
    }

    fn description(&self) -> &'static str {
        "Find files under a path matching a glob (`*` and `?`, * may cross `/`)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob such as `*.rs` or `src/*.toml`." },
                "path": { "type": "string", "description": "Root directory (default .)." }
            },
            "required": ["pattern"]
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
        let pattern = str_arg(args, "pattern")?;
        let root = PathBuf::from(opt_str(args, "path").unwrap_or("."));
        if !root.exists() {
            return Err(format!("path does not exist: {}", root.display()));
        }

        let mut matches: Vec<String> = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir)
                .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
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
                if glob_match(&pattern, &relative) || glob_match(&pattern, &name) {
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

// ---------------------------------------------------------------- ls

struct LsTool;

impl Tool for LsTool {
    fn name(&self) -> &'static str {
        "ls"
    }

    fn description(&self) -> &'static str {
        "List a directory."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory (default .)." }
            }
        })
    }

    fn call(&self, args: &Value) -> Result<String, String> {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_cases() {
        assert!(glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/*.rs", "src/a/b.rs"));
        assert!(glob_match("?.txt", "a.txt"));
        assert!(!glob_match("?.txt", "ab.txt"));
        assert!(!glob_match("*.toml", "Cargo.lock"));
    }

    #[test]
    fn bash_runs_and_returns_output() {
        let output = BashTool
            .call(&json!({ "command": "printf hi" }))
            .unwrap();
        assert_eq!(output, "hi");
    }

    #[test]
    fn edit_requires_unique_match_unless_replace_all() {
        let dir = std::env::temp_dir().join(format!("mini-agent-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        fs::write(&path, "x x").unwrap();

        assert!(EditTool
            .call(&json!({ "path": path, "oldText": "x", "newText": "y" }))
            .is_err());
        EditTool
            .call(&json!({ "path": path, "oldText": "x", "newText": "y", "replace_all": true }))
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "y y");
        fs::remove_dir_all(&dir).unwrap();
    }
}
