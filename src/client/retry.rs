//! Runtime-agnostic retry primitives shared by client request paths.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use reqwest::header::HeaderMap;

use super::ClientOptions;
use crate::error::Error;

/// Outcome of one capture attempt, computed without any I/O so the async and
/// blocking clients can share the decision logic and keep only the
/// transport-specific loop.
#[derive(Debug)]
pub(crate) enum Step {
    Done,
    Backoff(Duration),
    /// Send the pending events again at once: capture refused them for their
    /// size and the SDK removed their content.
    Resend,
    Fail(Error),
}

#[derive(Debug)]
pub(crate) enum FeatureFlagsResponseStep {
    Done,
    Backoff(Duration),
}

#[derive(Debug)]
pub(crate) enum FeatureFlagsTransportStep {
    Backoff(Duration),
    Fail(Error),
}

/// Statuses worth retrying. Everything else is terminal so the caller surfaces
/// it without burning the attempt budget.
pub(crate) fn is_retryable_status(status: u16) -> bool {
    matches!(status, 404 | 408 | 429 | 500 | 502 | 503 | 504)
}

/// Classify transport errors from remote feature-flag requests.
pub(crate) fn is_retryable_feature_flags_error(err: &reqwest::Error) -> bool {
    if crate::error::is_missing_tls(err) {
        return false;
    }
    if err.is_timeout() {
        return true;
    }

    let mut source = std::error::Error::source(err);
    while let Some(error) = source {
        if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
            return matches!(
                io_error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
            );
        }
        source = std::error::Error::source(error);
    }

    !err.to_string()
        .to_lowercase()
        .contains("connection refused")
}

/// Parse `Retry-After` as either delay-seconds or an HTTP-date.
///
/// Non-positive delays and dates in the past are ignored, matching the HTTP
/// semantics that `Retry-After` is a minimum delay before the next attempt.
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_at(headers, SystemTime::now())
}

fn parse_retry_after_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    if value.is_empty() {
        return None;
    }

    if let Ok(secs) = value.parse::<u64>() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }

    parse_http_date(value)
        .and_then(|t| t.duration_since(now).ok())
        .filter(|d| !d.is_zero())
}

fn parse_http_date(value: &str) -> Option<SystemTime> {
    if let Ok(dt) = DateTime::parse_from_rfc2822(value) {
        return datetime_to_system_time(dt.with_timezone(&Utc));
    }

    // HTTP-date also permits the obsolete RFC 850 and ANSI C asctime forms.
    // Parse them as GMT/UTC without adding another dependency.
    for format in ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(value, format) {
            return datetime_to_system_time(Utc.from_utc_datetime(&dt));
        }
    }

    None
}

fn datetime_to_system_time(dt: DateTime<Utc>) -> Option<SystemTime> {
    let secs = dt.timestamp();
    if secs < 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs as u64, dt.timestamp_subsec_nanos()))
}

/// Largest fraction a capture retry wait moves either way, so clients that
/// fail together do not all retry at the same moment.
const CAPTURE_RETRY_JITTER: f64 = 0.25;

/// Capture retry wait: the backoff for `attempt` scaled by a random factor in
/// `[0.75, 1.25)` and clamped to `retry_max_backoff_ms`. `Retry-After` stays
/// the minimum wait, so jitter never shortens a server-requested delay.
pub(crate) fn capture_backoff_duration(
    opts: &ClientOptions,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    jittered_backoff(opts, attempt, retry_after, random_jitter_factor())
}

fn jittered_backoff(
    opts: &ClientOptions,
    attempt: u32,
    retry_after: Option<Duration>,
    factor: f64,
) -> Duration {
    let max_backoff = Duration::from_millis(opts.retry_max_backoff_ms);
    let jittered = backoff_duration(opts, attempt, None)
        .mul_f64(factor)
        .min(max_backoff);
    retry_after
        .map(|d| d.min(max_backoff))
        .map_or(jittered, |d| jittered.max(d))
}

/// A uniform factor in `[1 - CAPTURE_RETRY_JITTER, 1 + CAPTURE_RETRY_JITTER)`.
fn random_jitter_factor() -> f64 {
    1.0 - CAPTURE_RETRY_JITTER + 2.0 * CAPTURE_RETRY_JITTER * random_unit()
}

/// A uniform value in `[0, 1)`. std gives every `RandomState` new keys from a
/// random per-thread seed, so its SipHash output is random with no extra crate.
fn random_unit() -> f64 {
    let bits = RandomState::new().build_hasher().finish();
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// Backoff before `attempt`: exponential growth from
/// `retry_initial_backoff_ms`, clamped to `retry_max_backoff_ms`. When present,
/// `Retry-After` is treated as a server-provided minimum delay, so the client
/// waits for the longer of the configured backoff and `Retry-After` — but the
/// `Retry-After` is itself clamped to `retry_max_backoff_ms`, so a hostile/buggy
/// server header can't push a single wait past the ceiling the caller already
/// configured (default 30s). The configured backoff is never truncated.
pub(crate) fn backoff_duration(
    opts: &ClientOptions,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    let max_ms = opts.retry_max_backoff_ms;
    let configured_delay = exponential_backoff(opts.retry_initial_backoff_ms, max_ms, attempt);
    let max_backoff = Duration::from_millis(max_ms);
    let clamped_retry_after = retry_after.map(|d| d.min(max_backoff));
    clamped_retry_after.map_or(configured_delay, |d| configured_delay.max(d))
}

/// `base_ms` doubled for each attempt after the first, clamped to `max_ms`.
pub(super) fn exponential_backoff(base_ms: u64, max_ms: u64, attempt: u32) -> Duration {
    let backoff_ms = base_ms.saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)));
    Duration::from_millis(backoff_ms.min(max_ms))
}

/// Base of the `/flags` retry backoff. It is separate from the capture retry
/// options and matches the `/flags` backoff of posthog-python and posthog-go.
const FEATURE_FLAGS_BACKOFF_BASE_MS: u64 = 300;
/// Ceiling of the `/flags` retry backoff.
const FEATURE_FLAGS_BACKOFF_MAX_MS: u64 = 30_000;

fn feature_flags_backoff(attempt: u32) -> Duration {
    exponential_backoff(
        FEATURE_FLAGS_BACKOFF_BASE_MS,
        FEATURE_FLAGS_BACKOFF_MAX_MS,
        attempt,
    )
}

fn is_retryable_feature_flags_status(status: u16) -> bool {
    matches!(status, 502 | 504)
}

/// Sans-IO decision for a completed remote `/flags` response. Only 502 and 504
/// are retried here; other HTTP statuses remain terminal for the caller.
pub(crate) fn feature_flags_after_response(
    opts: &ClientOptions,
    attempt: u32,
    status: u16,
) -> FeatureFlagsResponseStep {
    if is_retryable_feature_flags_status(status)
        && attempt <= opts.feature_flags_request_max_retries
    {
        return FeatureFlagsResponseStep::Backoff(feature_flags_backoff(attempt));
    }
    FeatureFlagsResponseStep::Done
}

/// Sans-IO decision for a remote `/flags` transport error. The feature-flags
/// option counts retries after the initial attempt, so `attempt == 1` is still
/// allowed when `feature_flags_request_max_retries == 1`.
pub(crate) fn feature_flags_after_transport_error(
    opts: &ClientOptions,
    attempt: u32,
    retryable: bool,
    err_msg: String,
) -> FeatureFlagsTransportStep {
    if !retryable || attempt > opts.feature_flags_request_max_retries {
        return FeatureFlagsTransportStep::Fail(Error::Connection(err_msg));
    }
    FeatureFlagsTransportStep::Backoff(feature_flags_backoff(attempt))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::thread;

    use reqwest::header::{HeaderMap, HeaderValue};

    use super::*;
    use crate::client::ClientOptionsBuilder;

    fn test_opts() -> ClientOptions {
        ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .max_capture_attempts(3u32)
            .retry_initial_backoff_ms(100u64)
            .retry_max_backoff_ms(5000u64)
            .build()
            .unwrap()
    }

    fn has_io_error_kind(err: &reqwest::Error, expected: std::io::ErrorKind) -> bool {
        let mut source = std::error::Error::source(err);
        while let Some(error) = source {
            if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
                return io_error.kind() == expected;
            }
            source = std::error::Error::source(error);
        }
        false
    }

    #[test]
    fn retryable_statuses() {
        for code in [404, 408, 429, 500, 502, 503, 504] {
            assert!(
                is_retryable_status(code),
                "expected {} to be retryable",
                code
            );
        }
    }

    #[test]
    fn non_retryable_statuses() {
        for code in [200, 201, 400, 401, 402, 403, 413, 415, 418] {
            assert!(
                !is_retryable_status(code),
                "expected {} to NOT be retryable",
                code
            );
        }
    }

    #[test]
    fn feature_flags_timeout_error_is_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (release, waiting) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Hold the connection until the client observes its timeout, rather
            // than racing a timed server disconnect against a loaded executor.
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(stream);
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(20))
            .build()
            .unwrap();

        let response = client.get(url).send();
        release.send(()).unwrap();
        server.join().unwrap();
        let err = response.unwrap_err();
        assert!(err.is_timeout());
        assert!(is_retryable_feature_flags_error(&err));
    }

    #[test]
    fn feature_flags_unexpected_eof_error_is_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n")
                .unwrap();
            let _ = stream.shutdown(Shutdown::Both);
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();

        let err = client.get(url).send().unwrap().bytes().unwrap_err();

        assert!(has_io_error_kind(&err, std::io::ErrorKind::UnexpectedEof));
        assert!(is_retryable_feature_flags_error(&err));
        server.join().unwrap();
    }

    #[test]
    fn feature_flags_connection_refused_error_is_not_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();

        let err = client.get(url).send().unwrap_err();

        assert!(!is_retryable_feature_flags_error(&err));
    }

    #[cfg(not(any(feature = "tls", feature = "tls-no-provider")))]
    #[test]
    fn feature_flags_missing_tls_error_is_not_retryable() {
        let err = crate::error::missing_tls_error();

        assert!(!is_retryable_feature_flags_error(&err));
    }

    #[test]
    fn feature_flags_unknown_error_is_retryable() {
        let err = reqwest::blocking::Client::new()
            .get("ftp://example.com")
            .send()
            .unwrap_err();

        assert!(is_retryable_feature_flags_error(&err));
    }

    #[test]
    fn parse_retry_after_cases() {
        let now = std::time::UNIX_EPOCH;

        // (header value, expected): delay-seconds and all HTTP-date forms parse;
        // missing, invalid, zero, and past/equal-date values are ignored.
        let cases: Vec<(Option<&str>, Option<Duration>)> = vec![
            (Some("5"), Some(Duration::from_secs(5))),
            (
                Some("Thu, 01 Jan 1970 00:00:30 GMT"),
                Some(Duration::from_secs(30)),
            ),
            (
                Some("Thursday, 01-Jan-70 00:00:30 GMT"),
                Some(Duration::from_secs(30)),
            ),
            (
                Some("Thu Jan  1 00:00:30 1970"),
                Some(Duration::from_secs(30)),
            ),
            (Some("0"), None),
            (None, None),
            (Some("not-a-number"), None),
            (Some("Thu, 01 Jan 1970 00:00:00 GMT"), None),
        ];
        for (header_val, expected) in cases {
            let mut headers = HeaderMap::new();
            if let Some(v) = header_val {
                headers.insert("retry-after", HeaderValue::from_str(v).unwrap());
            }
            assert_eq!(
                parse_retry_after_at(&headers, now),
                expected,
                "header={:?}",
                header_val
            );
        }
    }

    #[test]
    fn backoff_retry_after_minimum_semantics() {
        let opts = test_opts(); // initial=100ms, max=5000ms
                                // (retry_after, attempt, expected): Retry-After is a minimum, so the
                                // client waits for the longer of the configured backoff and Retry-After,
                                // but Retry-After is clamped to retry_max_backoff_ms (5000ms here).
        let cases: &[(Option<Duration>, u32, Duration)] = &[
            // Above the ceiling -> clamped to retry_max_backoff_ms.
            (
                Some(Duration::from_secs(42)),
                1,
                Duration::from_millis(5000),
            ),
            // Below configured_delay -> configured_delay wins.
            (
                Some(Duration::from_millis(1)),
                1,
                Duration::from_millis(100),
            ),
            // Equal to configured_delay -> same either way.
            (
                Some(Duration::from_millis(100)),
                1,
                Duration::from_millis(100),
            ),
            // Between configured_delay and max -> un-clamped Retry-After wins.
            (
                Some(Duration::from_millis(500)),
                1,
                Duration::from_millis(500),
            ),
        ];
        for &(retry_after, attempt, expected) in cases {
            assert_eq!(
                backoff_duration(&opts, attempt, retry_after),
                expected,
                "retry_after={retry_after:?} attempt={attempt}"
            );
        }
    }

    #[test]
    fn backoff_exponential_growth_with_default_options() {
        let opts = ClientOptionsBuilder::default()
            .api_key("k".to_string())
            .build()
            .unwrap();
        assert_eq!(opts.max_capture_attempts, 4);
        assert_eq!(backoff_duration(&opts, 1, None), Duration::from_millis(100));
        assert_eq!(backoff_duration(&opts, 2, None), Duration::from_millis(200));
        assert_eq!(backoff_duration(&opts, 3, None), Duration::from_millis(400));
    }

    #[test]
    fn backoff_clamped_to_max() {
        let opts = ClientOptionsBuilder::default()
            .api_key("k".to_string())
            .retry_initial_backoff_ms(100u64)
            .retry_max_backoff_ms(150u64)
            .build()
            .unwrap();
        assert_eq!(backoff_duration(&opts, 3, None), Duration::from_millis(150));
    }

    #[test]
    fn backoff_clamps_retry_after_to_max_backoff() {
        // A hostile `Retry-After` is clamped to the configured max backoff
        // (`retry_max_backoff_ms`, 5000ms in test_opts) rather than honored.
        let opts = test_opts();
        assert_eq!(
            backoff_duration(&opts, 1, Some(Duration::from_secs(u64::MAX))),
            Duration::from_millis(opts.retry_max_backoff_ms)
        );
        // A Retry-After above the ceiling is also clamped to it.
        assert_eq!(
            backoff_duration(&opts, 1, Some(Duration::from_secs(600))),
            Duration::from_millis(opts.retry_max_backoff_ms)
        );
    }

    #[test]
    fn capture_backoff_jitter_bounds_cap_and_retry_after() {
        let opts = test_opts();
        let ms = Duration::from_millis;
        let cases: &[(u32, Option<Duration>, f64, Duration)] = &[
            // The factor scales the configured wait both ways.
            (1, None, 0.75, ms(75)),
            (1, None, 1.25, ms(125)),
            (3, None, 0.75, ms(300)),
            (3, None, 1.25, ms(500)),
            // Jitter never pushes a wait past `retry_max_backoff_ms`.
            (20, None, 1.25, ms(5000)),
            (20, None, 0.75, ms(3750)),
            // `Retry-After` stays the minimum, whatever the factor.
            (1, Some(ms(500)), 0.75, ms(500)),
            (1, Some(ms(50)), 1.25, ms(125)),
            (1, Some(Duration::from_secs(600)), 0.75, ms(5000)),
        ];
        for &(attempt, retry_after, factor, expected) in cases {
            assert_eq!(
                jittered_backoff(&opts, attempt, retry_after, factor),
                expected,
                "attempt={attempt} retry_after={retry_after:?} factor={factor}"
            );
        }
    }

    #[test]
    fn capture_backoff_varies_within_a_quarter_of_the_base() {
        let opts = test_opts();
        let waits: Vec<Duration> = (0..200)
            .map(|_| capture_backoff_duration(&opts, 1, None))
            .collect();
        for wait in &waits {
            assert!(
                (Duration::from_millis(75)..=Duration::from_millis(125)).contains(wait),
                "{:?} outside 75-125ms",
                wait
            );
        }
        assert!(
            waits.iter().any(|w| *w != waits[0]),
            "capture retry waits are not jittered"
        );
    }

    #[test]
    fn random_jitter_factor_spans_the_whole_range() {
        let factors: Vec<f64> = (0..1000).map(|_| random_jitter_factor()).collect();
        assert!(factors.iter().all(|f| (0.75..1.25).contains(f)));
        assert!(factors.iter().any(|f| *f < 0.8));
        assert!(factors.iter().any(|f| *f > 1.2));
    }

    // -- Feature flag sans-I/O decisions -------------------------------------

    /// The schedule the call sites actually produce. Guards the `attempt + 1`
    /// off-by-one: the first retry must wait exactly `retry_initial_backoff_ms`
    /// (100ms here), not double it.

    #[test]
    fn feature_flags_backoff_doubles_from_300ms_up_to_30s() {
        for (attempt, expected_ms) in [(1, 300), (2, 600), (3, 1_200), (7, 19_200), (8, 30_000)] {
            assert_eq!(
                feature_flags_backoff(attempt),
                Duration::from_millis(expected_ms),
                "attempt={attempt}"
            );
        }
        assert_eq!(
            feature_flags_backoff(u32::MAX),
            Duration::from_millis(30_000)
        );
    }

    #[test]
    fn feature_flags_http_status_uses_retry_budget_for_502_and_504_only() {
        let opts = ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .feature_flags_request_max_retries(1u32)
            .retry_initial_backoff_ms(1u64)
            .retry_max_backoff_ms(5u64)
            .build()
            .unwrap();

        for status in [502, 504] {
            assert!(matches!(
                feature_flags_after_response(&opts, 1, status),
                FeatureFlagsResponseStep::Backoff(d) if d == Duration::from_millis(300)
            ));
            assert!(matches!(
                feature_flags_after_response(&opts, 2, status),
                FeatureFlagsResponseStep::Done
            ));
        }
        for status in [500, 503, 429] {
            assert!(matches!(
                feature_flags_after_response(&opts, 1, status),
                FeatureFlagsResponseStep::Done
            ));
        }
    }

    #[test]
    fn feature_flags_transport_error_uses_retry_budget() {
        let opts = ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .feature_flags_request_max_retries(1u32)
            .retry_initial_backoff_ms(1u64)
            .retry_max_backoff_ms(5u64)
            .build()
            .unwrap();

        assert!(matches!(
            feature_flags_after_transport_error(&opts, 1, true, "reset".into()),
            FeatureFlagsTransportStep::Backoff(d) if d == Duration::from_millis(300)
        ));
        assert!(matches!(
            feature_flags_after_transport_error(&opts, 2, true, "reset".into()),
            FeatureFlagsTransportStep::Fail(Error::Connection(_))
        ));
        assert!(matches!(
            feature_flags_after_transport_error(&opts, 1, false, "refused".into()),
            FeatureFlagsTransportStep::Fail(Error::Connection(_))
        ));
    }
}
