//! Portable session storage: one JSON file per conversation under
//! `<data-dir>/sessions/`. No API key is ever written.

use crate::context::{now_secs, Context};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFile {
    pub schema: u32,
    pub id: String,
    pub provider: String,
    pub model: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub context: Context,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub updated_at: u64,
    pub messages: usize,
    pub first_user: Option<String>,
}

pub fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

pub fn session_path(data_dir: &Path, id: &str) -> PathBuf {
    sessions_dir(data_dir).join(format!("{id}.json"))
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("invalid session id `{id}`"));
    }
    Ok(())
}

/// Timestamp plus sub-second/process entropy, checked against the directory
/// so two sessions created in the same millisecond still differ.
pub fn generate_id(data_dir: &Path) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let nanos = now.subsec_micros();
    let pid = std::process::id() as u64;
    let base = format!("{secs:x}-{nanos:04x}{:x}", (pid & 0xfff) ^ (nanos as u64 >> 8));
    let mut candidate = base.clone();
    let mut counter = 1;
    while session_path(data_dir, &candidate).exists() {
        candidate = format!("{base}-{counter}");
        counter += 1;
    }
    candidate
}

/// Write the session atomically: temp file in the same directory, fsync, rename.
pub fn save_session(data_dir: &Path, session: &SessionFile) -> Result<(), String> {
    validate_id(&session.id)?;
    let dir = sessions_dir(data_dir);
    fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let path = session_path(data_dir, &session.id);
    let temp = dir.join(format!(".{}.tmp-{}", session.id, std::process::id()));
    let text = serde_json::to_string_pretty(session)
        .map_err(|error| format!("cannot serialize session: {error}"))?;
    let write = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", temp.display()));
    }
    if let Err(error) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot replace {}: {error}", path.display()));
    }
    Ok(())
}

pub fn load_session(data_dir: &Path, id: &str) -> Result<SessionFile, String> {
    validate_id(id)?;
    let path = session_path(data_dir, id);
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let session: SessionFile = serde_json::from_str(&text)
        .map_err(|error| format!("invalid session file {}: {error}", path.display()))?;
    if session.schema > SCHEMA_VERSION {
        return Err(format!(
            "session {} uses schema {} but this build understands up to {}",
            session.id, session.schema, SCHEMA_VERSION
        ));
    }
    Ok(session)
}

pub fn list_sessions(data_dir: &Path) -> Result<Vec<SessionSummary>, String> {
    let dir = sessions_dir(data_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    let mut summaries = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(session) = serde_json::from_str::<SessionFile>(&text) else {
            continue;
        };
        let first_user = session
            .context
            .originals
            .iter()
            .find(|stored| stored.message.role == "user")
            .and_then(|stored| stored.message.content.clone())
            .map(|text| text.replace('\n', " "));
        summaries.push(SessionSummary {
            id: session.id,
            provider: session.provider,
            model: session.model,
            updated_at: session.updated_at,
            messages: session.context.originals.len(),
            first_user,
        });
    }
    summaries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(summaries)
}

pub fn save_new_session(
    data_dir: &Path,
    id: &str,
    provider: &str,
    model: &str,
    context: Context,
) -> Result<SessionFile, String> {
    let now = now_secs();
    let session = SessionFile {
        schema: SCHEMA_VERSION,
        id: id.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        created_at: now,
        updated_at: now,
        context,
    };
    save_session(data_dir, &session)?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Message;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "mini-harness-test-{tag}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn round_trip_preserves_context() {
        let dir = temp_dir("roundtrip");
        let mut context = Context::new();
        context.push(Message::user("hello"));
        let id = generate_id(&dir);
        let session = save_new_session(&dir, &id, "openai", "m", context.clone()).unwrap();
        assert_eq!(session.schema, SCHEMA_VERSION);
        let loaded = load_session(&dir, &id).unwrap();
        assert_eq!(loaded.model, "m");
        assert_eq!(loaded.context.originals.len(), 1);
        assert!(session_path(&dir, &id).exists());
        // No temporary files left behind.
        let leftovers = fs::read_dir(sessions_dir(&dir))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(leftovers, 0);
        let listed = list_sessions(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal_ids() {
        let dir = temp_dir("traversal");
        assert!(load_session(&dir, "../etc/passwd").is_err());
        assert!(load_session(&dir, "a/b").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
