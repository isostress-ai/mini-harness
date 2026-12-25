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

/// Return the lowercased host of a URL-ish string, or `None` when it has none.
fn host_of(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = match trimmed.find("://") {
        Some(index) => &trimmed[index + 3..],
        None => trimmed,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    let host = if let Some(inner) = host_port.strip_prefix('[') {
        let end = inner.find(']')?;
        let after = &inner[end + 1..];
        if !(after.is_empty() || after.starts_with(':')) {
            return None;
        }
        &inner[..end]
    } else if host_port == "::1" {
        "::1"
    } else {
        if host_port.matches(':').count() > 1 {
            return None;
        }
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

/// True when `url` points at a local address (so an API key may be omitted).
///
/// Only an exact local host counts: userinfo, query strings and fragments
/// never turn a remote URL into a local one.
pub fn is_local_url(url: &str) -> bool {
    matches!(
        host_of(url).as_deref(),
        Some("localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
    )
}

/// Strip credentials, query and fragment from an endpoint URL.
///
/// Keeps the scheme, host (with port) and path. Inputs without `://` are
/// treated as authority plus path and are cleaned the same way.
pub fn sanitize_endpoint(url: &str) -> String {
    let trimmed = url.trim();
    let (prefix, rest) = match trimmed.find("://") {
        Some(index) => (&trimmed[..index + 3], &trimmed[index + 3..]),
        None => ("", trimmed),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let host_port = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    format!("{prefix}{host_port}{}", &tail[..path_end])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_local_url_accepts_exact_local_hosts() {
        for url in [
            "http://localhost:8080/v1",
            "HTTP://LOCALHOST:80/v1",
            "http://::1/v1",
            "::1",
            "http://127.0.0.1:1234/v1",
            "http://0.0.0.0:1/v1",
            "http://[::1]:8000/v1",
            "http://[::1]/v1",
            "http://user:pass@localhost/v1",
            "http://user:pass@127.0.0.1:1234/v1",
            "localhost",
            "localhost:8080",
            "  http://localhost/v1  ",
        ] {
            assert!(is_local_url(url), "expected local URL: {url}");
        }
    }

    #[test]
    fn is_local_url_rejects_host_substring_spoofing() {
        for url in [
            "http://localhost.evil.invalid/v1",
            "http://evil.localhost/v1",
            "http://127.0.0.1.evil/v1",
            "http://192.0.2.1:18766/v1?x=localhost",
            "http://x@localhost.evil/v1",
            "http://localhost:8080@evil.example/v1",
            "http://[::1].evil/v1",
            "http://localhost:80:90/v1",
            "https://api.example.com/v1",
            "https://example.com/localhost",
            "localhost.evil",
            "",
        ] {
            assert!(!is_local_url(url), "expected non-local URL: {url}");
        }
    }

    #[test]
    fn sanitize_endpoint_strips_userinfo_query_and_fragment() {
        assert_eq!(
            sanitize_endpoint("https://user:secret@api.example.com:8443/v1/chat?key=abc#frag"),
            "https://api.example.com:8443/v1/chat"
        );
        assert_eq!(
            sanitize_endpoint("https://api.example.com/v1/chat"),
            "https://api.example.com/v1/chat"
        );
        assert_eq!(
            sanitize_endpoint("https://api.example.com/v1/"),
            "https://api.example.com/v1/"
        );
        assert_eq!(
            sanitize_endpoint("http://user:pass@localhost/v1?x=1"),
            "http://localhost/v1"
        );
        assert_eq!(
            sanitize_endpoint("https://example.com?key=abc"),
            "https://example.com"
        );
        assert_eq!(sanitize_endpoint("https://example.com/a#frag"), "https://example.com/a");
        assert_eq!(
            sanitize_endpoint("user:pass@example.com/v1?x=1#f"),
            "example.com/v1"
        );
        assert_eq!(sanitize_endpoint(""), "");
    }
}
