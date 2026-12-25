//! `plugin-usage` — per-session token usage counters.
//!
//! Subscribes to `turn_end`, accumulates `inputTokens` / `outputTokens` /
//! `turns`, persists the totals to `<dataDir>/plugins/usage/<sessionId>.json`
//! after every turn, and exposes the `usage` command.

use mini_harness_plugin_sdk::{
    run as sdk_run, CommandCall, CommandDef, Ctx, EventOutcome, Host, Init, InitReply, Plugin,
};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Cumulative token usage for one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub turns: u64,
}

/// Path of the persisted usage file:
/// `<data_dir>/plugins/usage/<session_id>.json`, or `None` when the session id
/// is empty (in-memory only, never written to disk).
pub fn usage_path(data_dir: &str, session_id: &str) -> Option<PathBuf> {
    if session_id.trim().is_empty() {
        return None;
    }
    Some(
        Path::new(data_dir)
            .join("plugins")
            .join("usage")
            .join(format!("{session_id}.json")),
    )
}

/// Extract `(inputTokens, outputTokens)` from a `turn_end` event; missing or
/// invalid fields count as zero.
pub fn event_tokens(event: &Value) -> (u64, u64) {
    let usage = event.get("usage");
    let input = usage
        .and_then(|u| u.get("inputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .and_then(|u| u.get("outputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (input, output)
}

/// Pure accumulation step: add one `turn_end` event to the running totals.
/// Every `turn_end` counts as one turn, even if its `usage` is absent.
pub fn apply_turn_end(totals: UsageTotals, event: &Value) -> UsageTotals {
    let (input, output) = event_tokens(event);
    UsageTotals {
        input_tokens: totals.input_tokens.saturating_add(input),
        output_tokens: totals.output_tokens.saturating_add(output),
        turns: totals.turns.saturating_add(1),
    }
}

fn totals_to_json(totals: &UsageTotals) -> Value {
    json!({
        "inputTokens": totals.input_tokens,
        "outputTokens": totals.output_tokens,
        "turns": totals.turns,
    })
}

/// Parse persisted totals. Missing numeric fields default to zero; a malformed
/// document (invalid JSON or not a JSON object) returns `None`.
pub fn parse_totals(text: &str) -> Option<UsageTotals> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let field = |key: &str| object.get(key).and_then(Value::as_u64).unwrap_or(0);
    Some(UsageTotals {
        input_tokens: field("inputTokens"),
        output_tokens: field("outputTokens"),
        turns: field("turns"),
    })
}

/// Read persisted totals; `None` when the file is missing or unparseable.
pub fn read_totals(path: &Path) -> Option<UsageTotals> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_totals(&text))
}

/// Write `bytes` to a temporary file next to `path`, sync it to disk, then
/// atomically rename it over `path` so a crash cannot leave a half-written
/// usage file behind.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid usage path: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("invalid usage path: {}", path.display()))?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp_path = parent.join(temp_name);
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        {
            let mut file = options.open(&temp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

/// Create parent directories and write the totals atomically as pretty JSON.
pub fn write_totals(path: &Path, totals: &UsageTotals) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(&totals_to_json(totals))
        .map_err(|error| format!("cannot encode usage: {error}"))?;
    text.push('\n');
    write_atomic(path, text.as_bytes())
}

/// The user-facing `usage` line.
pub fn format_report(totals: &UsageTotals) -> String {
    format!(
        "用量：输入 {} tokens，输出 {} tokens，共 {} 轮",
        totals.input_tokens, totals.output_tokens, totals.turns
    )
}

/// The exact message `usage` prints: persisted totals when the file exists and
/// parses, otherwise the in-memory totals.
pub fn report_message(path: &Path, memory: &UsageTotals) -> String {
    format_report(&read_totals(path).unwrap_or(*memory))
}

/// `usage` command logic: prefer the persisted totals on disk, fall back to
/// the in-memory state, and notify the user.
pub fn report(host: &Host, path: &Path, memory: &UsageTotals) -> Result<(), String> {
    let message = report_message(path, memory);
    host.ui_notify(&message, None);
    Ok(())
}

#[derive(Default)]
struct UsagePlugin {
    data_dir: String,
    session_id: String,
    totals: UsageTotals,
}

impl UsagePlugin {
    /// Where this session's totals live; `None` means in-memory only.
    fn state_path(&self) -> Option<PathBuf> {
        usage_path(&self.data_dir, &self.session_id)
    }
}

impl Plugin for UsagePlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.data_dir = init.data_dir.clone();
        self.session_id = init.session_id.clone();
        // Resume continuity: when a file already exists for this session id,
        // further turns accumulate on top of it instead of starting from zero.
        self.totals = self
            .state_path()
            .as_deref()
            .and_then(read_totals)
            .unwrap_or_default();
        InitReply::new()
            .command(CommandDef::new(
                "usage",
                "Show token usage for this session",
            ))
            .event("turn_end")
    }

    fn command(&mut self, cmd: CommandCall, host: &Host) -> Result<(), String> {
        if cmd.name != "usage" {
            return Err(format!("unknown command: {}", cmd.name));
        }
        match self.state_path() {
            Some(path) => report(host, &path, &self.totals),
            None => {
                host.ui_notify(&format_report(&self.totals), None);
                Ok(())
            }
        }
    }

    fn event(&mut self, name: &str, event: &Value, _ctx: &Ctx, _host: &Host) -> EventOutcome {
        if name != "turn_end" {
            return EventOutcome::none();
        }
        self.totals = apply_turn_end(self.totals, event);
        if let Some(path) = self.state_path() {
            if let Err(error) = write_totals(&path, &self.totals) {
                // Persistence failures must not break the turn; log on stderr
                // (the kernel prefixes plugin stderr lines with `[usage]`).
                eprintln!("plugin usage: failed to persist usage: {error}");
            }
        }
        EventOutcome::none()
    }
}

/// Binary entry point used by `mini-harness-ext usage`.
pub fn run() -> ! {
    sdk_run::<UsagePlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mh-usage-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.to_string_lossy().ends_with(".tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn init_for(data_dir: &Path, session_id: &str) -> Init {
        Init {
            protocol_version: 1,
            core_version: "0.1.0-alpha.1".into(),
            cwd: "work".into(),
            data_dir: data_dir.to_string_lossy().into_owned(),
            session_id: session_id.into(),
            mode: "repl".into(),
            has_ui: true,
            settings: json!({}),
        }
    }

    fn ctx() -> Ctx {
        Ctx {
            cwd: "work".into(),
            session_id: "s1".into(),
            data_dir: "work/data".into(),
            mode: "repl".into(),
        }
    }

    fn turn_end(input: u64, output: u64) -> Value {
        json!({
            "type": "turn_end",
            "message": {"role": "assistant", "content": "hi"},
            "usage": {"inputTokens": input, "outputTokens": output},
            "stopReason": "stop",
        })
    }

    fn plugin_for(data_dir: &Path, session_id: &str) -> UsagePlugin {
        let mut plugin = UsagePlugin::default();
        plugin.initialize(&init_for(data_dir, session_id));
        plugin
    }

    #[test]
    fn parse_totals_handles_valid_and_malformed_documents() {
        assert_eq!(
            parse_totals(r#"{"inputTokens": 12, "outputTokens": 34, "turns": 2}"#),
            Some(UsageTotals {
                input_tokens: 12,
                output_tokens: 34,
                turns: 2,
            })
        );
        // Missing fields default to zero.
        assert_eq!(
            parse_totals(r#"{"inputTokens": 5}"#),
            Some(UsageTotals {
                input_tokens: 5,
                output_tokens: 0,
                turns: 0,
            })
        );
        assert_eq!(parse_totals("{}"), Some(UsageTotals::default()));
        // Non-numeric / negative values count as zero.
        assert_eq!(
            parse_totals(r#"{"inputTokens": -1, "outputTokens": "x", "turns": null}"#),
            Some(UsageTotals::default())
        );
        // Malformed JSON or non-object documents are not usable.
        assert_eq!(parse_totals("not json"), None);
        assert_eq!(parse_totals("[1, 2, 3]"), None);
        assert_eq!(parse_totals(""), None);
    }

    #[test]
    fn format_report_matches_contract_text() {
        assert_eq!(
            format_report(&UsageTotals {
                input_tokens: 120,
                output_tokens: 45,
                turns: 2,
            }),
            "用量：输入 120 tokens，输出 45 tokens，共 2 轮"
        );
        assert_eq!(
            format_report(&UsageTotals::default()),
            "用量：输入 0 tokens，输出 0 tokens，共 0 轮"
        );
    }

    #[test]
    fn apply_turn_end_accumulates_and_counts_every_turn() {
        let mut totals = UsageTotals::default();
        totals = apply_turn_end(totals, &turn_end(100, 20));
        totals = apply_turn_end(totals, &turn_end(50, 10));
        assert_eq!(
            totals,
            UsageTotals {
                input_tokens: 150,
                output_tokens: 30,
                turns: 2,
            }
        );

        // A turn_end without a usage object still counts as one turn.
        let event = json!({"type": "turn_end", "stopReason": "error"});
        assert_eq!(apply_turn_end(totals, &event).turns, 3);
        assert_eq!(apply_turn_end(totals, &event).input_tokens, 150);
        // Accumulation saturates rather than wrapping.
        let huge = UsageTotals {
            input_tokens: u64::MAX,
            output_tokens: 0,
            turns: 0,
        };
        assert_eq!(apply_turn_end(huge, &turn_end(1, 1)).input_tokens, u64::MAX);
    }

    #[test]
    fn usage_path_handles_session_ids() {
        assert_eq!(
            usage_path("data", "s1"),
            Some(PathBuf::from("data/plugins/usage/s1.json"))
        );
        assert_eq!(usage_path("data", ""), None);
        assert_eq!(usage_path("data", "   "), None);
    }

    #[test]
    fn turn_end_persists_and_round_trips() {
        let dir = temp_dir("roundtrip");
        let mut plugin = plugin_for(&dir, "s1");
        let host = Host::dummy();

        // Before any turn, nothing has been written.
        let path = usage_path(&dir.to_string_lossy(), "s1").unwrap();
        assert_eq!(path, dir.join("plugins").join("usage").join("s1.json"));
        assert!(!path.exists());

        plugin.event("turn_end", &turn_end(100, 20), &ctx(), &host);
        // Each turn_end writes the file.
        assert_eq!(
            read_totals(&path),
            Some(UsageTotals {
                input_tokens: 100,
                output_tokens: 20,
                turns: 1,
            })
        );
        plugin.event("turn_end", &turn_end(50, 10), &ctx(), &host);
        assert_eq!(
            read_totals(&path),
            Some(UsageTotals {
                input_tokens: 150,
                output_tokens: 30,
                turns: 2,
            })
        );

        // Persisted JSON uses the documented camelCase keys.
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw,
            json!({"inputTokens": 150, "outputTokens": 30, "turns": 2})
        );

        // The `usage` command reports the persisted totals.
        assert_eq!(
            report_message(&path, &UsageTotals::default()),
            "用量：输入 150 tokens，输出 30 tokens，共 2 轮"
        );
        assert_eq!(plugin.command(CommandCall { name: "usage".into(), args: String::new() }, &host), Ok(()));
        assert_eq!(report(&host, &path, &UsageTotals::default()), Ok(()));

        // Unknown commands are errors.
        assert!(plugin
            .command(CommandCall { name: "nope".into(), args: String::new() }, &host)
            .unwrap_err()
            .contains("unknown command"));
    }

    #[test]
    fn resume_continues_from_persisted_totals() {
        let dir = temp_dir("resume");
        let path = usage_path(&dir.to_string_lossy(), "s1").unwrap();
        write_totals(
            &path,
            &UsageTotals {
                input_tokens: 10,
                output_tokens: 20,
                turns: 3,
            },
        )
        .unwrap();

        // A fresh process for the same session starts from the persisted file.
        let mut plugin = plugin_for(&dir, "s1");
        assert_eq!(
            plugin.totals,
            UsageTotals {
                input_tokens: 10,
                output_tokens: 20,
                turns: 3,
            }
        );
        plugin.event("turn_end", &turn_end(5, 5), &ctx(), &Host::dummy());
        assert_eq!(
            read_totals(&path),
            Some(UsageTotals {
                input_tokens: 15,
                output_tokens: 25,
                turns: 4,
            })
        );
        assert_eq!(
            report_message(&path, &UsageTotals::default()),
            "用量：输入 15 tokens，输出 25 tokens，共 4 轮"
        );
    }

    #[test]
    fn empty_session_id_stays_in_memory_only() {
        let dir = temp_dir("memory-only");
        let mut plugin = plugin_for(&dir, "");
        let host = Host::dummy();

        plugin.event("turn_end", &turn_end(7, 9), &ctx(), &host);
        // No file and no `plugins/usage` directory are created.
        assert!(!dir.join("plugins").exists());
        assert_eq!(
            plugin.totals,
            UsageTotals {
                input_tokens: 7,
                output_tokens: 9,
                turns: 1,
            }
        );
        assert_eq!(
            plugin.command(CommandCall { name: "usage".into(), args: String::new() }, &host),
            Ok(())
        );
        // The in-memory state is what would be reported.
        assert_eq!(
            format_report(&plugin.totals),
            "用量：输入 7 tokens，输出 9 tokens，共 1 轮"
        );
    }

    #[test]
    fn report_prefers_disk_when_present_and_falls_back_to_memory() {
        let dir = temp_dir("report-source");
        let path = dir.join("plugins").join("usage").join("s1.json");
        let memory = UsageTotals {
            input_tokens: 1,
            output_tokens: 2,
            turns: 3,
        };

        // No file yet → in-memory totals.
        assert_eq!(
            report_message(&path, &memory),
            "用量：输入 1 tokens，输出 2 tokens，共 3 轮"
        );

        // File present → disk totals win over memory.
        write_totals(
            &path,
            &UsageTotals {
                input_tokens: 40,
                output_tokens: 50,
                turns: 6,
            },
        )
        .unwrap();
        assert_eq!(
            report_message(&path, &memory),
            "用量：输入 40 tokens，输出 50 tokens，共 6 轮"
        );

        // Corrupt file → fall back to memory instead of failing.
        fs::write(&path, "garbage").unwrap();
        assert_eq!(
            report_message(&path, &memory),
            "用量：输入 1 tokens，输出 2 tokens，共 3 轮"
        );
    }

    #[test]
    fn write_totals_creates_parent_directories() {
        let dir = temp_dir("mkdir");
        let path = dir.join("nested").join("plugins").join("usage").join("s2.json");
        write_totals(
            &path,
            &UsageTotals {
                input_tokens: 3,
                output_tokens: 4,
                turns: 1,
            },
        )
        .unwrap();
        assert_eq!(
            read_totals(&path),
            Some(UsageTotals {
                input_tokens: 3,
                output_tokens: 4,
                turns: 1,
            })
        );
    }

    #[test]
    fn write_totals_is_atomic_and_leaves_no_temporary_file() {
        let dir = temp_dir("atomic");
        let path = usage_path(&dir.to_string_lossy(), "s1").unwrap();
        let totals = UsageTotals {
            input_tokens: 7,
            output_tokens: 8,
            turns: 1,
        };
        write_totals(&path, &totals).unwrap();
        let entries: Vec<PathBuf> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert_eq!(entries, vec![path.clone()]);
        assert_eq!(read_totals(&path), Some(totals));

        // Replacing the file keeps the directory free of temporary files.
        let totals = UsageTotals {
            input_tokens: 9,
            output_tokens: 10,
            turns: 2,
        };
        write_totals(&path, &totals).unwrap();
        assert!(temp_files(path.parent().unwrap()).is_empty());
        assert_eq!(read_totals(&path), Some(totals));
    }

    #[test]
    fn initialize_declares_usage_command_and_turn_end_event() {
        let dir = temp_dir("initialize");
        let mut plugin = UsagePlugin::default();
        let reply = plugin.initialize(&init_for(&dir, "s1"));
        assert_eq!(reply.events, vec!["turn_end"]);
        assert_eq!(reply.commands.len(), 1);
        assert_eq!(reply.commands[0].name, "usage");
        assert_eq!(
            reply.commands[0].description,
            "Show token usage for this session"
        );
        assert!(reply.tools.is_empty());
    }

    #[test]
    fn event_ignores_other_names() {
        let dir = temp_dir("ignore");
        let mut plugin = plugin_for(&dir, "s1");
        let host = Host::dummy();
        let out = plugin.event("session_start", &json!({"type": "session_start"}), &ctx(), &host);
        assert_eq!(out.result, None);
        assert_eq!(out.patch, None);
        assert_eq!(plugin.totals, UsageTotals::default());
        assert!(!dir.join("plugins").exists());
    }
}
