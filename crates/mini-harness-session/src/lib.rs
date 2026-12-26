//! Session files (schema 2) and migration from schema 1.
//!
//! A session is an append-only list of entries: `message` entries and
//! `compaction` entries. Rendering applies the last compaction: the summary
//! becomes a synthetic `user` message (seq `null`) followed by every message
//! entry with `seq >= keptFromSeq`.

use mini_harness_core::util::now_secs;
use mini_harness_provider::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Current session schema version.
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    Message {
        seq: u64,
        message: Message,
    },
    Compaction {
        seq: u64,
        summary: String,
        #[serde(rename = "keptFromSeq")]
        kept_from_seq: u64,
    },
}

impl SessionEntry {
    pub fn seq(&self) -> u64 {
        match self {
            SessionEntry::Message { seq, .. } => *seq,
            SessionEntry::Compaction { seq, .. } => *seq,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFile {
    pub schema: u32,
    pub id: String,
    pub provider: String,
    pub model: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub entries: Vec<SessionEntry>,
}

impl SessionFile {
    pub fn new(id: impl Into<String>, provider: impl Into<String>, model: impl Into<String>) -> Self {
        let now = now_secs();
        Self {
            schema: SCHEMA_VERSION,
            id: id.into(),
            provider: provider.into(),
            model: model.into(),
            created_at: now,
            updated_at: now,
            entries: Vec::new(),
        }
    }

    /// Next global sequence number (messages and compactions share the counter).
    pub fn next_seq(&self) -> u64 {
        self.entries
            .iter()
            .map(SessionEntry::seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    /// Append a message entry and return its sequence number.
    pub fn append_message(&mut self, message: Message) -> u64 {
        let seq = self.next_seq();
        self.entries.push(SessionEntry::Message { seq, message });
        self.updated_at = now_secs();
        seq
    }

    /// Index of the last compaction entry, if any.
    pub fn last_compaction_index(&self) -> Option<usize> {
        self.entries
            .iter()
            .rposition(|entry| matches!(entry, SessionEntry::Compaction { .. }))
    }

    /// Render the conversation as sent to the model, with per-message sequence
    /// numbers (`None` for the synthetic summary message).
    pub fn render_with_seqs(&self) -> (Vec<Message>, Vec<Option<u64>>) {
        let mut messages = Vec::new();
        let mut seqs = Vec::new();
        if let Some(index) = self.last_compaction_index() {
            if let SessionEntry::Compaction {
                summary,
                kept_from_seq,
                ..
            } = &self.entries[index]
            {
                messages.push(Message::user(format!(
                    "[Earlier conversation summary]\n{summary}"
                )));
                seqs.push(None);
                // Kept messages were appended before the compaction entry, so
                // scan every entry and keep exactly those with `seq >= keptFromSeq`.
                for entry in &self.entries {
                    if let SessionEntry::Message { seq, message } = entry {
                        if seq >= kept_from_seq {
                            messages.push(message.clone());
                            seqs.push(Some(*seq));
                        }
                    }
                }
            }
        } else {
            for entry in &self.entries {
                if let SessionEntry::Message { seq, message } = entry {
                    messages.push(message.clone());
                    seqs.push(Some(*seq));
                }
            }
        }
        (messages, seqs)
    }

    /// Messages that are currently active (the ones a render would include,
    /// without the synthetic summary message).
    pub fn active_message_entries(&self) -> Vec<(u64, &Message)> {
        let kept_from = self
            .last_compaction_index()
            .and_then(|i| match &self.entries[i] {
                SessionEntry::Compaction { kept_from_seq, .. } => Some(*kept_from_seq),
                _ => None,
            })
            .unwrap_or(0);
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Message { seq, message } => {
                    if *seq >= kept_from { Some((*seq, message)) } else { None }
                }
                _ => None,
            })
            .collect()
    }

    /// Apply a compaction: validate `kept_from_seq` points at a `user` message
    /// and append a `compaction` entry. Returns `(new_seq, removed_messages)`.
    pub fn append_compaction(&mut self, summary: &str, kept_from_seq: u64) -> Result<(u64, usize), String> {
        let target = self.entries.iter().find_map(|entry| match entry {
            SessionEntry::Message { seq, message } if *seq == kept_from_seq => Some(message),
            _ => None,
        });
        match target {
            Some(message) if message.role == "user" => {}
            Some(_) => {
                return Err(format!(
                    "keptFromSeq {kept_from_seq} is not a user message"
                ))
            }
            None => return Err(format!("no message with seq {kept_from_seq}")),
        }
        let removed = self
            .active_message_entries()
            .into_iter()
            .filter(|(seq, _)| *seq < kept_from_seq)
            .count();
        let seq = self.next_seq();
        self.entries.push(SessionEntry::Compaction {
            seq,
            summary: summary.to_string(),
            kept_from_seq,
        });
        self.updated_at = now_secs();
        Ok((seq, removed))
    }

    /// Serialize to a JSON value (used by report generation).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Validate a session id: non-empty, at most 128 chars, `[A-Za-z0-9_-]`.
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("session id must not be empty".to_string());
    }
    if id.len() > 128 {
        return Err("session id is too long".to_string());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("session id may only contain letters, digits, '-' and '_'".to_string());
    }
    Ok(())
}

pub fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

pub fn session_path(data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(sessions_dir(data_dir).join(format!("{id}.json")))
}

/// Generate a unique session id (hex timestamp + nonce) not yet present in
/// `data_dir/sessions`.
pub fn generate_id(data_dir: &Path) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let nanos = now.subsec_micros();
    let pid = std::process::id() as u64;
    let base = format!("{secs:x}-{nanos:04x}{:x}", (pid & 0xfff) ^ (nanos as u64 >> 8));
    let mut candidate = base.clone();
    let mut counter = 1u64;
    while sessions_dir(data_dir).join(format!("{candidate}.json")).exists() {
        candidate = format!("{base}-{counter}");
        counter = counter.saturating_add(1);
    }
    candidate
}

/// Atomically write the session file (temp file + fsync + rename, 0600 on Unix).
pub fn save_session(data_dir: &Path, session: &SessionFile) -> Result<(), String> {
    validate_id(&session.id)?;
    let dir = sessions_dir(data_dir);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create sessions dir {}: {error}", dir.display()))?;
    let path = dir.join(format!("{}.json", session.id));
    let tmp = dir.join(format!(".{}.{}.tmp", session.id, std::process::id()));
    let text = serde_json::to_string_pretty(session)
        .map_err(|error| format!("cannot serialize session: {error}"))?;
    {
        use std::io::Write;
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|error| format!("cannot write session {}: {error}", tmp.display()))?
        };
        #[cfg(not(unix))]
        let mut file = std::fs::File::create(&tmp)
            .map_err(|error| format!("cannot write session {}: {error}", tmp.display()))?;
        file.write_all(format!("{text}\n").as_bytes())
            .map_err(|error| format!("cannot write session {}: {error}", tmp.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync session {}: {error}", tmp.display()))?;
    }
    std::fs::rename(&tmp, &path)
        .map_err(|error| format!("cannot replace session {}: {error}", path.display()))?;
    Ok(())
}

/// Load a session; schema-1 files are migrated to schema 2 and written back.
pub fn load_session(data_dir: &Path, id: &str) -> Result<SessionFile, String> {
    let path = session_path(data_dir, id)?;
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read session {}: {error}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("invalid session file {}: {error}", path.display()))?;
    let schema = value.get("schema").and_then(Value::as_u64).unwrap_or(1);
    if schema > SCHEMA_VERSION as u64 {
        return Err(format!(
            "session {id} uses schema {schema} but this build understands up to {SCHEMA_VERSION}"
        ));
    }
    if schema == 1 {
        let migrated = migrate_v1(&value, id, &path)?;
        save_session(data_dir, &migrated)?;
        return Ok(migrated);
    }
    let session: SessionFile = serde_json::from_value(value)
        .map_err(|error| format!("invalid session file {}: {error}", path.display()))?;
    Ok(session)
}

fn migrate_v1(value: &Value, id: &str, path: &Path) -> Result<SessionFile, String> {
    let provider = value
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai")
        .to_string();
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let created_at = value.get("created_at").and_then(Value::as_u64).unwrap_or(0);
    let updated_at = value
        .get("updated_at")
        .and_then(Value::as_u64)
        .unwrap_or(created_at);
    let mut originals: Vec<(u64, Message)> = Vec::new();
    if let Some(items) = value
        .get("context")
        .and_then(|c| c.get("originals"))
        .and_then(Value::as_array)
    {
        for item in items {
            let seq = item.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let message_value = item.get("message").cloned().unwrap_or_else(|| item.clone());
            let message: Message = serde_json::from_value(message_value).map_err(|error| {
                format!(
                    "cannot migrate v1 session {}: invalid message: {error}",
                    path.display()
                )
            })?;
            originals.push((seq, message));
        }
    }
    originals.sort_by_key(|(seq, _)| *seq);
    let mut entries = Vec::new();
    for (index, (_, message)) in originals.into_iter().enumerate() {
        entries.push(SessionEntry::Message {
            seq: index as u64 + 1,
            message,
        });
    }
    let session = SessionFile {
        schema: SCHEMA_VERSION,
        id: id.to_string(),
        provider,
        model,
        created_at,
        updated_at,
        entries,
    };
    Ok(session)
}

/// Summary of a saved session for `--list-sessions` and `/sessions`.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub updated_at: u64,
    pub messages: usize,
    pub first_user: String,
}

/// List saved sessions, newest first.
pub fn list_sessions(data_dir: &Path) -> Result<Vec<SessionSummary>, String> {
    let dir = sessions_dir(data_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "cannot read sessions dir {}: {error}",
                dir.display()
            ))
        }
    };
    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let id = name.trim_end_matches(".json").to_string();
        if validate_id(&id).is_err() {
            continue;
        }
        match load_session(data_dir, &id) {
            Ok(session) => {
                let (messages, _) = session.render_with_seqs();
                let first_user = messages
                    .iter()
                    .find(|message| message.role == "user")
                    .and_then(|message| message.content.clone())
                    .unwrap_or_default();
                sessions.push(SessionSummary {
                    id: session.id,
                    provider: session.provider,
                    model: session.model,
                    updated_at: session.updated_at,
                    messages: messages.len(),
                    first_user,
                });
            }
            Err(error) => eprintln!("warning: skipping {}: {error}", path.display()),
        }
    }
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "mini-harness-session-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn render_uses_last_compaction() {
        let mut session = SessionFile::new("s1", "openai", "m");
        let s1 = session.append_message(Message::user("u1"));
        let s2 = session.append_message(Message::assistant(Some("a1".to_string()), None));
        let s3 = session.append_message(Message::user("u2"));
        session.append_compaction("sum1", s3).unwrap();
        // Kept messages (seq 3..) were appended before the compaction entry and
        // must still render after the synthetic summary.
        let (messages, seqs) = session.render_with_seqs();
        assert_eq!(messages.len(), 2);
        assert!(messages[0].content.as_deref().unwrap().starts_with("[Earlier conversation summary]\nsum1"));
        assert_eq!(seqs, vec![None, Some(s3)]);
        let s4 = session.append_message(Message::assistant(Some("a2".to_string()), None));
        // Compaction on an assistant message is rejected.
        assert!(session.append_compaction("sum2", s4).is_err());
        let s5 = session.append_message(Message::user("u3"));
        let (_, removed) = session.append_compaction("sum2", s5).unwrap();
        // Active messages before the new cut: seq 3 and seq 4.
        assert_eq!(removed, 2);
        let (messages, seqs) = session.render_with_seqs();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert!(messages[0].content.as_deref().unwrap().starts_with("[Earlier conversation summary]\nsum2"));
        assert_eq!(seqs, vec![None, Some(s5)]);

        let mut session2 = SessionFile::new("s2", "openai", "m");
        let u = session2.append_message(Message::user("u"));
        let a = session2.append_message(Message::assistant(Some("a".to_string()), None));
        let (messages, seqs) = session2.render_with_seqs();
        assert_eq!(messages.len(), 2);
        assert_eq!(seqs, vec![Some(u), Some(a)]);
        assert!(s1 <= s2 && s3 == 3 && s4 == 5 && s5 == 6);
    }

    #[test]
    fn save_load_round_trip_and_validation() {
        let dir = temp_dir("roundtrip");
        let mut session = SessionFile::new("abc-1", "openai", "m");
        session.append_message(Message::user("hello"));
        session.append_message(Message::assistant(Some("world".to_string()), None));
        save_session(&dir, &session).unwrap();
        let loaded = load_session(&dir, "abc-1").unwrap();
        assert_eq!(loaded.schema, 2);
        assert_eq!(loaded.entries.len(), 2);
        assert!(validate_id("../x").is_err());
        assert!(validate_id("a b").is_err());
        assert!(validate_id("abc-1").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_v1_originals_to_messages() {
        let dir = temp_dir("v1");
        std::fs::create_dir_all(sessions_dir(&dir)).unwrap();
        let v1 = json!({
            "schema": 1,
            "id": "old",
            "provider": "anthropic",
            "model": "claude",
            "created_at": 100,
            "updated_at": 200,
            "context": {
                "originals": [
                    {"seq": 2, "message": {"role": "assistant", "content": "b"}},
                    {"seq": 1, "message": {"role": "user", "content": "a"}}
                ],
                "blocks": [],
                "absorbed": []
            }
        });
        std::fs::write(sessions_dir(&dir).join("old.json"), v1.to_string()).unwrap();
        let loaded = load_session(&dir, "old").unwrap();
        assert_eq!(loaded.schema, 2);
        assert_eq!(loaded.provider, "anthropic");
        assert_eq!(loaded.entries.len(), 2);
        let (messages, seqs) = loaded.render_with_seqs();
        assert_eq!(seqs, vec![Some(1), Some(2)]);
        assert_eq!(messages[0].content.as_deref(), Some("a"));
        assert_eq!(messages[1].content.as_deref(), Some("b"));
        // migrated file is written back as schema 2
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(sessions_dir(&dir).join("old.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk["schema"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_sessions_newest_first() {
        let dir = temp_dir("list");
        let mut older = SessionFile::new("older", "openai", "m");
        older.append_message(Message::user("first question"));
        older.updated_at = 10;
        save_session(&dir, &older).unwrap();
        let mut newer = SessionFile::new("newer", "openai", "m");
        newer.append_message(Message::user("second question"));
        newer.append_message(Message::assistant(Some("answer".to_string()), None));
        newer.updated_at = 20;
        save_session(&dir, &newer).unwrap();
        let list = list_sessions(&dir).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "newer");
        assert_eq!(list[0].messages, 2);
        assert_eq!(list[1].first_user, "first question");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_newer_schema() {
        let dir = temp_dir("newer");
        std::fs::create_dir_all(sessions_dir(&dir)).unwrap();
        std::fs::write(
            sessions_dir(&dir).join("future.json"),
            json!({"schema": 9, "id": "future"}).to_string(),
        )
        .unwrap();
        let err = load_session(&dir, "future").unwrap_err();
        assert!(err.contains("schema 9"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
