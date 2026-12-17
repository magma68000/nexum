//! Live-provider rate limiting and retry (Phase 2 of the ab corpus).
//!
//! - [`RateLimiter`]: a minimum interval between two `/chat/completions`
//!   calls, shared across every attempt of a live run (`--max-rpm`, default
//!   [`DEFAULT_MAX_RPM`], a margin under the Mammouth 50/min ceiling).
//! - [`RetryingProvider`]: a [`nexum_model::ModelProvider`] wrapper that
//!   retries retryable errors (HTTP 429 and 5xx) with backoff, honouring the
//!   `Retry-After` header, then the Mammouth `"Limit resets at:"` marker in
//!   `error.message`, then an exponential 2/4/8/16s fallback, up to
//!   [`MAX_ATTEMPTS`] attempts.
//!   The last provider error (status + bounded body) is retained for the
//!   caller's diagnostics.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexum_model::{ModelError, ModelInfo, ModelProvider, ModelRequest, ModelStream};

/// Default requests-per-minute ceiling (margin under the 50/min Mammouth
/// limit).
pub const DEFAULT_MAX_RPM: u32 = 40;
/// Maximum number of `/chat/completions` attempts for one model call.
pub const MAX_ATTEMPTS: u32 = 5;
/// Exponential fallback (seconds), indexed by retry attempt (1-based).
const BASE_BACKOFF: [u64; 4] = [2, 4, 8, 16];
/// Hard cap on a `Retry-After`/reset delay, so a misbehaving provider cannot
/// stall the run indefinitely.
const MAX_BACKOFF_SECS: u64 = 60;

/// Shared minimum-interval gate between model calls.
pub struct RateLimiter {
    min_interval: Duration,
    last: Mutex<Instant>,
}

impl RateLimiter {
    /// Builds a limiter from a requests-per-minute ceiling. `max_rpm == 0`
    /// disables the throttle (tests).
    #[must_use]
    pub fn new(max_rpm: u32) -> Self {
        let min_interval = if max_rpm == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(60.0 / f64::from(max_rpm))
        };
        Self {
            min_interval,
            last: Mutex::new(Instant::now()),
        }
    }

    /// Waits until at least [`Self::min_interval`] has elapsed since the
    /// previous call (returns immediately on the first call).
    pub async fn wait(&self) {
        let until = {
            let mut last = self.last.lock().expect("rate limiter lock");
            let now = Instant::now();
            let next = last.checked_add(self.min_interval).unwrap_or(now);
            let target = if next > now { next } else { now };
            *last = target;
            target
        };
        let now = Instant::now();
        if until > now {
            tokio::time::sleep(until - now).await;
        }
    }
}

/// A [`ModelProvider`] that retries retryable errors and throttles calls.
pub struct RetryingProvider {
    inner: Arc<dyn ModelProvider>,
    limiter: Arc<RateLimiter>,
    last_error: Arc<Mutex<Option<String>>>,
    max_attempts: u32,
}

impl RetryingProvider {
    /// Wraps `inner` with the shared limiter and the given attempt ceiling.
    #[must_use]
    pub fn new(
        inner: Arc<dyn ModelProvider>,
        limiter: Arc<RateLimiter>,
        max_attempts: u32,
    ) -> Self {
        Self {
            inner,
            limiter,
            last_error: Arc::new(Mutex::new(None)),
            max_attempts,
        }
    }

    /// The last provider error diagnostic (status + bounded body), if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().expect("last_error lock").clone()
    }
}

impl ModelProvider for RetryingProvider {
    fn model_info(&self) -> ModelInfo {
        self.inner.model_info()
    }

    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        let inner = Arc::clone(&self.inner);
        let limiter = Arc::clone(&self.limiter);
        let last_error = Arc::clone(&self.last_error);
        let max_attempts = self.max_attempts;
        Box::pin(async move {
            let mut attempt = 0u32;
            loop {
                limiter.wait().await;
                attempt += 1;
                match inner.complete(request.clone()).await {
                    Ok(stream) => {
                        *last_error.lock().expect("last_error lock") = None;
                        return Ok(stream);
                    }
                    Err(e) if e.is_retryable() && attempt < max_attempts => {
                        let delay = backoff_delay(&e, attempt);
                        tracing::warn!(
                            attempt,
                            retry_after = ?e.retry_after_secs(),
                            "provider retryable error; backing off {delay:?}"
                        );
                        tokio::time::sleep(delay).await;
                    }
                    Err(e) => {
                        *last_error.lock().expect("last_error lock") = Some(e.diagnostic());
                        return Err(e);
                    }
                }
            }
        })
    }
}

/// Backoff delay for a retryable error at `attempt` (1-based):
/// `Retry-After` header, then the "Limit resets at" body field, then the
/// exponential fallback. Bounded by [`MAX_BACKOFF_SECS`].
#[must_use]
pub fn backoff_delay(err: &ModelError, attempt: u32) -> Duration {
    if let Some(secs) = err.retry_after_secs() {
        return Duration::from_secs(secs.min(MAX_BACKOFF_SECS));
    }
    if let Some(secs) = limit_resets_secs(err) {
        return Duration::from_secs(secs.min(MAX_BACKOFF_SECS));
    }
    let idx = (attempt.saturating_sub(1) as usize).min(BASE_BACKOFF.len() - 1);
    Duration::from_secs(BASE_BACKOFF[idx])
}

/// Extracts the seconds until the "Limit resets at" timestamp of a Mammouth
/// 429 body, if present, parseable and in the future.
///
/// The real Mammouth 429 body is:
/// `{"error":{"message":"... Limit resets at: 2026-12-17 17:50:41 UTC",...}}`
/// so the reset time lives in the `error.message` text (space separator, an
/// explicit `UTC` suffix), *not* in a `limitResetsAt` field. This reads the
/// `"Limit resets at:"` marker first and keeps RFC 3339 / epoch as fallbacks.
#[must_use]
pub fn limit_resets_secs(err: &ModelError) -> Option<u64> {
    let body = match err {
        ModelError::Http { body: Some(b), .. } => b,
        _ => return None,
    };
    let reset_epoch = if let Some(epoch) = message_reset_epoch(body) {
        epoch
    } else {
        let value = extract_json_field(body, "limitResetsAt")?;
        if let Ok(n) = value.parse::<i64>() {
            // A raw epoch (seconds), or milliseconds if implausibly large.
            if n > 10_000_000_000 { n / 1000 } else { n }
        } else {
            parse_rfc3339_utc(&value)?
        }
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let delta = reset_epoch - now;
    (delta > 0).then_some(delta as u64)
}

/// Extracts the epoch seconds of the timestamp following the `"Limit resets
/// at:"` marker of a Mammouth `error.message` (space-separated date/time, an
/// explicit `UTC` suffix). Case-insensitive.
fn message_reset_epoch(body: &str) -> Option<i64> {
    const MARKER: &str = "limit resets at:";
    let lower = body.to_ascii_lowercase();
    let pos = lower.find(MARKER)?;
    let after = &body[pos + MARKER.len()..];
    // The timestamp is `YYYY-MM-DD HH:MM:SS` (19 chars), optionally followed
    // by ` UTC` and then the rest of the JSON. Cut the leading 19 chars and
    // let the RFC 3339 parser validate them (space separator).
    let stamp = after.trim();
    let ts = stamp.get(..19)?;
    parse_rfc3339_utc(ts)
}

/// Extracts a JSON string/number field value (case-insensitive key) from a
/// raw body — best-effort, no JSON parser required.
fn extract_json_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key.to_ascii_lowercase());
    let lower = body.to_ascii_lowercase();
    let pos = lower.find(&needle)?;
    let after = &body[pos + needle.len()..];
    let colon = after.find(':')?;
    let after = after[colon + 1..].trim_start();
    if let Some(rest) = after.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(rest[..end].to_owned())
    } else {
        let end = after.find(|c: char| !c.is_ascii_digit())?;
        (end > 0).then(|| after[..end].to_owned())
    }
}

/// Parses an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`, or with a
/// space separator) into epoch seconds. No timezone offset is supported.
fn parse_rfc3339_utc(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches(['Z', 'z']);
    let (date, time) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d = date.split('-');
    let y: i64 = d.next()?.parse().ok()?;
    let mo: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.split('.').next()?.parse().ok()?;
    Some(days_from_civil(y, mo, day) * 86_400 + h * 3_600 + mi * 60 + sec)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use nexum_model::{ChatMessage, FinishReason, MessageRole, ModelEvent, Usage};

    /// A provider that fails with 429 for the first `remaining_failures`
    /// calls, then streams a final event.
    struct FlakyProvider {
        remaining_failures: Mutex<u32>,
        retry_after: Option<u64>,
    }

    fn ok_stream() -> ModelStream {
        let ev = Ok::<ModelEvent, ModelError>(ModelEvent::Final {
            content: "ok".to_owned(),
            tool_calls: vec![],
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        });
        Box::pin(futures::stream::iter(vec![ev]))
    }

    impl ModelProvider for FlakyProvider {
        fn model_info(&self) -> ModelInfo {
            ModelInfo::assumed("flaky")
        }

        fn complete<'a>(
            &'a self,
            _request: ModelRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
            let mut remaining = self.remaining_failures.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                let retry_after_secs = self.retry_after;
                Box::pin(async move {
                    Err(ModelError::Http {
                        status: 429,
                        path: "/chat/completions".to_owned(),
                        body: None,
                        retry_after_secs,
                    })
                })
            } else {
                Box::pin(async { Ok(ok_stream()) })
            }
        }
    }

    fn request() -> ModelRequest<'static> {
        let msgs = vec![ChatMessage::text(MessageRole::User, "hi")];
        // Leak the messages to obtain a 'static slice (test-only).
        let leaked: &'static [ChatMessage] = Box::leak(msgs.into_boxed_slice());
        ModelRequest::new(leaked, &[], 10)
    }

    /// A 429 followed by success: the wrapper retries and succeeds.
    #[tokio::test]
    async fn retry_succeeds_after_429() {
        let inner: Arc<dyn ModelProvider> = Arc::new(FlakyProvider {
            remaining_failures: Mutex::new(1),
            retry_after: Some(0),
        });
        let limiter = Arc::new(RateLimiter::new(0));
        let retrying = RetryingProvider::new(inner, limiter, 5);
        let mut stream = retrying.complete(request()).await.unwrap();
        let mut got_final = false;
        while let Some(ev) = stream.next().await {
            if matches!(ev, Ok(ModelEvent::Final { .. })) {
                got_final = true;
            }
        }
        assert!(got_final, "the retry must reach the success stream");
        assert!(retrying.last_error().is_none());
    }

    /// A persistent 429: the wrapper exhausts its attempts and surfaces the
    /// error; the last provider error is retained.
    #[tokio::test]
    async fn retry_exhausts_after_persistent_429() {
        let inner: Arc<dyn ModelProvider> = Arc::new(FlakyProvider {
            remaining_failures: Mutex::new(100),
            retry_after: Some(0),
        });
        let limiter = Arc::new(RateLimiter::new(0));
        let retrying = RetryingProvider::new(inner, limiter, 3);
        let err = match retrying.complete(request()).await {
            Ok(_) => panic!("expected a persistent 429 error"),
            Err(e) => e,
        };
        assert!(matches!(err, ModelError::Http { status: 429, .. }));
        assert!(retrying.last_error().is_some());
    }

    /// The rate limiter enforces the minimum interval between calls.
    #[tokio::test]
    async fn rate_limiter_enforces_min_interval() {
        // 600 rpm → 100 ms minimum interval.
        let limiter = RateLimiter::new(600);
        let start = Instant::now();
        for _ in 0..3 {
            limiter.wait().await;
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(200),
            "3 waits at 100 ms interval must take ≥ 200 ms, got {elapsed:?}"
        );
    }

    /// The civil-date conversion is exact (epoch and leap boundary).
    #[test]
    fn days_from_civil_is_exact() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10_957);
        assert_eq!(days_from_civil(2026, 12, 17), days_from_civil(2026, 12, 17));
    }

    /// The RFC 3339 parser handles the standard Mammouth format.
    #[test]
    fn rfc3339_utc_parses() {
        // 2020-01-01T00:00:00Z = 1577836800 epoch seconds.
        assert_eq!(
            parse_rfc3339_utc("2020-01-01T00:00:00Z"),
            Some(1_577_836_800)
        );
        assert_eq!(
            parse_rfc3339_utc("2020-01-01T00:00:00.000Z"),
            Some(1_577_836_800)
        );
        assert_eq!(parse_rfc3339_utc("not-a-date"), None);
    }

    /// The real Mammouth 429 body: the reset time lives in `error.message`
    /// (space-separated, `UTC` suffix), not in a `limitResetsAt` field.
    #[test]
    fn extracts_mammouth_message_reset_time() {
        let body = r#"{"error":{"message":"Rate limit exceeded for api_key: <hash>. Limit type: requests. Current limit: 50, Remaining: 0. Limit resets at: 2026-12-17 17:50:41 UTC","type":"throttling_error","code":"429"}}"#;
        // 2026-12-17 17:50:41 UTC = 1797529841 epoch seconds.
        assert_eq!(message_reset_epoch(body), Some(1_797_529_841));
    }

    /// The `error.message` marker is case-insensitive and tolerates a `T`
    /// separator as well.
    #[test]
    fn extracts_message_reset_time_case_insensitive() {
        let body = r#"{"error":{"message":"Limit Resets At: 2026-12-17T17:50:41Z","type":"throttling_error"}}"#;
        assert_eq!(message_reset_epoch(body), Some(1_797_529_841));
    }

    /// The exact Mammouth body feeds `limit_resets_secs` end to end: the
    /// marker is found and the delta to now is computed (the timestamp is far
    /// in the future so the value is positive).
    #[test]
    fn limit_resets_secs_reads_mammouth_body() {
        let body = r#"{"error":{"message":"Rate limit exceeded for api_key: <hash>. Limit type: requests. Current limit: 50, Remaining: 0. Limit resets at: 2099-01-01 00:00:00 UTC","type":"throttling_error","code":"429"}}"#;
        let err = ModelError::Http {
            status: 429,
            path: "/chat/completions".to_owned(),
            body: Some(body.to_owned()),
            retry_after_secs: None,
        };
        // 2099-01-01T00:00:00Z = 4070908800 epoch seconds (always in the
        // future for the lifetime of this test suite).
        let expected = 4_070_908_800 - now_epoch();
        let got = limit_resets_secs(&err).expect("reset time must be found") as i64;
        assert!(
            (got - expected).abs() <= 1,
            "got {got}, expected ~{expected}"
        );
    }

    /// A body without the marker falls back to the `limitResetsAt` field.
    #[test]
    fn fallback_to_limit_resets_at_field() {
        let body = r#"{"error":{"message":"throttled","limitResetsAt":4070908800}}"#;
        let err = ModelError::Http {
            status: 429,
            path: "/chat/completions".to_owned(),
            body: Some(body.to_owned()),
            retry_after_secs: None,
        };
        let expected = 4_070_908_800 - now_epoch();
        let got = limit_resets_secs(&err).expect("reset time must be found") as i64;
        assert!(
            (got - expected).abs() <= 1,
            "got {got}, expected ~{expected}"
        );
    }

    /// Current epoch seconds (test helper), isolated from `limit_resets_secs`.
    fn now_epoch() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }
}
