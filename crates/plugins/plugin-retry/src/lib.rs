//! `plugin-retry` — retry policy for transient provider errors.
//!
//! Subscribes to `provider_error` and answers with `{action:"retry", delayMs}`
//! or `{action:"fail"}` according to the configured attempt budget and backoff
//! parameters.

use mini_harness_plugin_sdk::{run as sdk_run, Ctx, EventOutcome, Host, Init, InitReply, Plugin};
use serde_json::{json, Value};

const DEFAULT_MAX_ATTEMPTS: u64 = 5;
const DEFAULT_BASE_DELAY_MS: u64 = 1000;
const DEFAULT_MAX_DELAY_MS: u64 = 30_000;

/// Retry policy settings (`maxAttempts`, `baseDelayMs`, `maxDelayMs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySettings {
    pub max_attempts: u64,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
        }
    }
}

impl RetrySettings {
    /// Read the settings from `initialize`; missing or invalid entries fall
    /// back to the documented defaults.
    pub fn from_init(init: &Init) -> Self {
        Self {
            max_attempts: init.setting_u64("maxAttempts", DEFAULT_MAX_ATTEMPTS),
            base_delay_ms: init.setting_u64("baseDelayMs", DEFAULT_BASE_DELAY_MS),
            max_delay_ms: init.setting_u64("maxDelayMs", DEFAULT_MAX_DELAY_MS),
        }
    }
}

/// The retry decision for one `provider_error` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Retry { delay_ms: u64 },
    Fail,
}

/// Exponential backoff `min(base * 2^(attempt-1), max)`, overflow-safe.
///
/// The factor saturates at `u64::MAX` for large `attempt` values, and the
/// multiplication saturates before the final clamp so no input can panic.
fn backoff_delay(base_delay_ms: u64, attempt: u64, max_delay_ms: u64) -> u64 {
    let exponent = attempt.saturating_sub(1);
    let factor = if exponent >= u64::BITS as u64 {
        u64::MAX
    } else {
        1u64 << exponent
    };
    base_delay_ms.saturating_mul(factor).min(max_delay_ms)
}

/// Pure retry policy for a `provider_error` event.
///
/// * `attempt >= maxAttempts` → fail (`attempt` is 1-based).
/// * `kind == "invalid"` → fail.
/// * `kind == "http"` → retry only for `429` or `5xx`; any other status
///   (including other 4xx and a missing status) fails.
/// * `kind == "network"` or `"stream"` → retry; unknown kinds fail.
/// * Delay: for `429` with `retryAfterMs`, clamp it to `[0, maxDelayMs]`;
///   otherwise `min(baseDelayMs * 2^(attempt-1), maxDelayMs)`.
pub fn decide(event: &Value, settings: &RetrySettings) -> Decision {
    let attempt = event.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    if attempt >= settings.max_attempts {
        return Decision::Fail;
    }

    let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
    let status = event.get("status").and_then(Value::as_u64);
    let retry_after_ms = event.get("retryAfterMs").and_then(Value::as_u64);

    let retryable = match kind {
        "invalid" => false,
        "http" => status.map(|s| s == 429 || s >= 500).unwrap_or(false),
        "network" | "stream" => true,
        _ => false,
    };
    if !retryable {
        return Decision::Fail;
    }

    let delay_ms = match (kind, status, retry_after_ms) {
        ("http", Some(429), Some(after)) => after.min(settings.max_delay_ms),
        _ => backoff_delay(settings.base_delay_ms, attempt, settings.max_delay_ms),
    };
    Decision::Retry { delay_ms }
}

#[derive(Default)]
struct RetryPlugin {
    settings: RetrySettings,
}

impl Plugin for RetryPlugin {
    fn initialize(&mut self, init: &Init) -> InitReply {
        self.settings = RetrySettings::from_init(init);
        InitReply::new().event("provider_error")
    }

    fn event(&mut self, name: &str, event: &Value, _ctx: &Ctx, _host: &Host) -> EventOutcome {
        if name != "provider_error" {
            return EventOutcome::none();
        }
        match decide(event, &self.settings) {
            Decision::Retry { delay_ms } => {
                EventOutcome::result(json!({"action": "retry", "delayMs": delay_ms}))
            }
            Decision::Fail => EventOutcome::result(json!({"action": "fail"})),
        }
    }
}

/// Binary entry point used by `mini-harness-ext retry`.
pub fn run() -> ! {
    sdk_run::<RetryPlugin>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_with(settings: Value) -> Init {
        Init {
            protocol_version: 1,
            core_version: "0.1.0-alpha.1".into(),
            cwd: "work".into(),
            data_dir: "work/data".into(),
            session_id: "s1".into(),
            mode: "repl".into(),
            has_ui: true,
            settings,
        }
    }

    fn provider_error(
        attempt: u64,
        kind: &str,
        status: Option<u16>,
        retry_after_ms: Option<u64>,
    ) -> Value {
        let mut value = json!({
            "type": "provider_error",
            "attempt": attempt,
            "kind": kind,
            "message": "boom",
        });
        if let Some(status) = status {
            value["status"] = json!(status);
        }
        if let Some(after) = retry_after_ms {
            value["retryAfterMs"] = json!(after);
        }
        value
    }

    fn retry(delay_ms: u64) -> Decision {
        Decision::Retry { delay_ms }
    }

    fn plugin_with(settings: Value) -> RetryPlugin {
        let mut plugin = RetryPlugin::default();
        plugin.initialize(&init_with(settings));
        plugin
    }

    fn ctx() -> Ctx {
        Ctx {
            cwd: "work".into(),
            session_id: "s1".into(),
            data_dir: "work/data".into(),
            mode: "repl".into(),
        }
    }

    #[test]
    fn attempt_limit_fails_at_max_attempts() {
        let settings = RetrySettings::default();
        // attempt is 1-based; maxAttempts = 5 means attempts 1..=4 may retry.
        assert_eq!(
            decide(&provider_error(4, "network", None, None), &settings),
            retry(8000)
        );
        assert_eq!(
            decide(&provider_error(5, "network", None, None), &settings),
            Decision::Fail
        );
        assert_eq!(
            decide(&provider_error(6, "http", Some(500), None), &settings),
            Decision::Fail
        );

        let single = RetrySettings {
            max_attempts: 1,
            ..RetrySettings::default()
        };
        assert_eq!(
            decide(&provider_error(1, "network", None, None), &single),
            Decision::Fail
        );
    }

    #[test]
    fn invalid_kind_always_fails() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "invalid", None, None), &settings),
            Decision::Fail
        );
        assert_eq!(
            decide(&provider_error(1, "invalid", Some(500), Some(100)), &settings),
            Decision::Fail
        );
    }

    #[test]
    fn http_429_uses_retry_after_clamped_to_max_delay() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "http", Some(429), Some(1500)), &settings),
            retry(1500)
        );
        assert_eq!(
            decide(&provider_error(1, "http", Some(429), Some(99_999)), &settings),
            retry(30_000)
        );
        assert_eq!(
            decide(&provider_error(2, "http", Some(429), Some(0)), &settings),
            retry(0)
        );

        let short_cap = RetrySettings {
            max_delay_ms: 1000,
            ..RetrySettings::default()
        };
        assert_eq!(
            decide(&provider_error(1, "http", Some(429), Some(2500)), &short_cap),
            retry(1000)
        );
    }

    #[test]
    fn http_429_without_retry_after_uses_exponential_backoff() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "http", Some(429), None), &settings),
            retry(1000)
        );
        assert_eq!(
            decide(&provider_error(2, "http", Some(429), None), &settings),
            retry(2000)
        );
        assert_eq!(
            decide(&provider_error(3, "http", Some(429), None), &settings),
            retry(4000)
        );
    }

    #[test]
    fn http_5xx_retries_with_exponential_backoff() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "http", Some(500), None), &settings),
            retry(1000)
        );
        assert_eq!(
            decide(&provider_error(2, "http", Some(503), None), &settings),
            retry(2000)
        );
        // retryAfterMs only applies to 429; 503 falls back to backoff.
        assert_eq!(
            decide(&provider_error(1, "http", Some(503), Some(5000)), &settings),
            retry(1000)
        );
        assert_eq!(
            decide(&provider_error(1, "http", Some(599), None), &settings),
            retry(1000)
        );
    }

    #[test]
    fn http_other_statuses_fail() {
        let settings = RetrySettings::default();
        for status in [200u16, 301, 400, 401, 403, 404, 408, 422, 499] {
            assert_eq!(
                decide(&provider_error(1, "http", Some(status), None), &settings),
                Decision::Fail,
                "status {status} must not be retried"
            );
        }
        // `status` is optional in the payload; an http error without one fails.
        assert_eq!(
            decide(&provider_error(1, "http", None, None), &settings),
            Decision::Fail
        );
        assert_eq!(
            decide(&provider_error(1, "http", None, Some(1000)), &settings),
            Decision::Fail
        );
    }

    #[test]
    fn network_and_stream_always_retry_below_limit() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "network", None, None), &settings),
            retry(1000)
        );
        assert_eq!(
            decide(&provider_error(2, "network", None, None), &settings),
            retry(2000)
        );
        assert_eq!(
            decide(&provider_error(3, "stream", None, None), &settings),
            retry(4000)
        );
        // retryAfterMs is ignored for non-http kinds.
        assert_eq!(
            decide(&provider_error(1, "stream", None, Some(9000)), &settings),
            retry(1000)
        );
    }

    #[test]
    fn unknown_or_missing_kind_fails() {
        let settings = RetrySettings::default();
        assert_eq!(
            decide(&provider_error(1, "weird", None, None), &settings),
            Decision::Fail
        );
        assert_eq!(
            decide(&json!({"type": "provider_error", "attempt": 1}), &settings),
            Decision::Fail
        );
    }

    #[test]
    fn exponential_backoff_truncates_at_max_delay() {
        let settings = RetrySettings {
            max_attempts: 10,
            base_delay_ms: 1000,
            max_delay_ms: 30_000,
        };
        let expected = [1000u64, 2000, 4000, 8000, 16_000, 30_000, 30_000];
        for (index, want) in expected.iter().enumerate() {
            let attempt = index as u64 + 1;
            assert_eq!(
                decide(&provider_error(attempt, "network", None, None), &settings),
                retry(*want),
                "attempt {attempt}"
            );
        }
    }

    #[test]
    fn custom_base_delay_and_clamp_below_base() {
        let settings = RetrySettings {
            max_attempts: 5,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
        };
        assert_eq!(
            decide(&provider_error(4, "network", None, None), &settings),
            retry(4000)
        );

        // maxDelayMs below baseDelayMs still clamps the very first delay.
        let tiny = RetrySettings {
            max_attempts: 5,
            base_delay_ms: 5000,
            max_delay_ms: 1000,
        };
        assert_eq!(
            decide(&provider_error(1, "network", None, None), &tiny),
            retry(1000)
        );
    }

    #[test]
    fn backoff_is_overflow_safe() {
        assert_eq!(backoff_delay(1000, 1, 30_000), 1000);
        assert_eq!(backoff_delay(1000, 100, 30_000), 30_000);
        assert_eq!(backoff_delay(1000, u64::MAX, 30_000), 30_000);
        assert_eq!(backoff_delay(1000, u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(backoff_delay(0, 3, 30_000), 0);
        assert_eq!(backoff_delay(1000, 1, 0), 0);
        // Largest shift still representable: 2^63; past that it saturates.
        assert_eq!(backoff_delay(1, 64, u64::MAX), 1u64 << 63);
        assert_eq!(backoff_delay(1, 65, u64::MAX), u64::MAX);
        assert_eq!(backoff_delay(3, 64, u64::MAX), u64::MAX);

        let settings = RetrySettings {
            max_attempts: u64::MAX,
            base_delay_ms: 1000,
            max_delay_ms: u64::MAX,
        };
        assert_eq!(
            decide(&provider_error(u64::MAX - 1, "network", None, None), &settings),
            retry(u64::MAX)
        );
    }

    #[test]
    fn settings_read_from_init_with_defaults() {
        assert_eq!(
            RetrySettings::from_init(&init_with(json!({}))),
            RetrySettings::default()
        );
        assert_eq!(
            RetrySettings::from_init(&init_with(json!({
                "maxAttempts": 3,
                "baseDelayMs": 250,
                "maxDelayMs": 4000
            }))),
            RetrySettings {
                max_attempts: 3,
                base_delay_ms: 250,
                max_delay_ms: 4000,
            }
        );
        // Invalid types fall back per key.
        assert_eq!(
            RetrySettings::from_init(&init_with(json!({
                "maxAttempts": "lots",
                "baseDelayMs": -5,
                "maxDelayMs": null
            }))),
            RetrySettings::default()
        );
    }

    #[test]
    fn initialize_declares_provider_error_event() {
        let mut plugin = RetryPlugin::default();
        let reply = plugin.initialize(&init_with(json!({"maxAttempts": 2})));
        assert_eq!(reply.events, vec!["provider_error"]);
        assert!(reply.tools.is_empty());
        assert!(reply.commands.is_empty());
        assert_eq!(plugin.settings.max_attempts, 2);
    }

    #[test]
    fn event_handler_returns_retry_and_fail_results() {
        let mut plugin = plugin_with(json!({}));
        let host = Host::dummy();
        let ctx = ctx();

        let out = plugin.event(
            "provider_error",
            &provider_error(1, "network", None, None),
            &ctx,
            &host,
        );
        assert_eq!(out.patch, None);
        assert_eq!(out.result, Some(json!({"action": "retry", "delayMs": 1000})));

        let out = plugin.event(
            "provider_error",
            &provider_error(1, "http", Some(429), Some(1234)),
            &ctx,
            &host,
        );
        assert_eq!(out.result, Some(json!({"action": "retry", "delayMs": 1234})));

        let out = plugin.event(
            "provider_error",
            &provider_error(5, "network", None, None),
            &ctx,
            &host,
        );
        assert_eq!(out.patch, None);
        assert_eq!(out.result, Some(json!({"action": "fail"})));

        let out = plugin.event(
            "provider_error",
            &provider_error(1, "invalid", None, None),
            &ctx,
            &host,
        );
        assert_eq!(out.result, Some(json!({"action": "fail"})));
    }

    #[test]
    fn event_handler_ignores_other_event_names() {
        let mut plugin = plugin_with(json!({}));
        let host = Host::dummy();
        let out = plugin.event(
            "turn_end",
            &json!({"type": "turn_end", "usage": {"inputTokens": 1, "outputTokens": 2}}),
            &ctx(),
            &host,
        );
        assert_eq!(out.result, None);
        assert_eq!(out.patch, None);
    }
}
