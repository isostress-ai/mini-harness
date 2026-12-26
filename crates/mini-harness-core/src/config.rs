//! `data/config.json` handling.
//!
//! The file is created with defaults on first run. Invalid JSON or an invalid
//! shape is a startup error (it must never be silently ignored).

use crate::estimate::DEFAULT_CONTEXT_WINDOW;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "contextWindow")]
    pub context_window: u64,
    pub plugins: PluginsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            context_window: DEFAULT_CONTEXT_WINDOW,
            plugins: PluginsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PluginsConfig {
    pub enable: Vec<String>,
    pub disable: Vec<String>,
    /// Per-plugin settings objects, shallow-merged over manifest settings.
    pub settings: BTreeMap<String, Value>,
}

/// Path of the config file for a data directory.
pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.json")
}

/// Load `config.json`, creating it with defaults when missing.
pub fn load_or_create(data_dir: &Path) -> Result<Config, String> {
    let path = config_path(data_dir);
    if path.exists() {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read config {}: {error}", path.display()))?;
        let config: Config = serde_json::from_str(&text)
            .map_err(|error| format!("invalid config {}: {error}", path.display()))?;
        return Ok(config);
    }
    let config = Config::default();
    std::fs::create_dir_all(data_dir)
        .map_err(|error| format!("cannot create data dir {}: {error}", data_dir.display()))?;
    let text = serde_json::to_string_pretty(&config)
        .map_err(|error| format!("cannot serialize default config: {error}"))?;
    std::fs::write(&path, format!("{text}\n"))
        .map_err(|error| format!("cannot write config {}: {error}", path.display()))?;
    Ok(config)
}

/// Effective context window: CLI flag wins over config, then default.
pub fn effective_context_window(cli: Option<u64>, config: &Config) -> u64 {
    match cli {
        Some(window) if window > 0 => window,
        _ if config.context_window > 0 => config.context_window,
        _ => DEFAULT_CONTEXT_WINDOW,
    }
}

/// Shallow-merge `override_settings` (an object) over `base` (an object).
pub fn merge_settings(base: &Value, override_settings: &Value) -> Value {
    let mut out = match base {
        Value::Object(map) => Value::Object(map.clone()),
        _ => json!({}),
    };
    if let (Some(target), Some(source)) = (out.as_object_mut(), override_settings.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "mini-harness-config-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_default_config_on_first_run() {
        let dir = temp_dir("create");
        let config = load_or_create(&dir).unwrap();
        assert_eq!(config.context_window, 128_000);
        assert!(config.plugins.enable.is_empty());
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["contextWindow"], 128000);
        assert_eq!(value["plugins"]["enable"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_config_json() {
        let dir = temp_dir("invalid");
        std::fs::write(dir.join("config.json"), "{not json").unwrap();
        let err = load_or_create(&dir).unwrap_err();
        assert!(err.contains("invalid config"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_window_precedence() {
        let mut config = Config::default();
        assert_eq!(effective_context_window(None, &config), 128_000);
        assert_eq!(effective_context_window(Some(64000), &config), 64000);
        config.context_window = 32000;
        assert_eq!(effective_context_window(None, &config), 32000);
        assert_eq!(effective_context_window(Some(64000), &config), 64000);
    }

    #[test]
    fn settings_shallow_merge() {
        let merged = merge_settings(
            &json!({"thresholdPercent": 80, "keepRecentMessages": 6}),
            &json!({"thresholdPercent": 50}),
        );
        assert_eq!(merged["thresholdPercent"], 50);
        assert_eq!(merged["keepRecentMessages"], 6);
    }
}
