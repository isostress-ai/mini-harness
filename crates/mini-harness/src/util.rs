//! Small shared helpers for the kernel.

use std::io::Write;

/// Return the value of an environment variable if it is set and non-empty
/// after trimming whitespace.
pub fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// True when `url` points at a local address (so an API key may be omitted).
pub fn is_local_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("localhost")
        || lower.contains("127.0.0.1")
        || lower.contains("0.0.0.0")
        || lower.contains("[::1]")
}

/// Print one line to stdout and flush (used for user-facing notifications).
pub fn print_line(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

/// Current UTC time as ISO8601 (seconds precision).
pub fn now_iso() -> String {
    mini_harness_report::now_iso()
}

/// Current Unix time in seconds.
pub fn now_secs() -> u64 {
    mini_harness_report::now_secs()
}
