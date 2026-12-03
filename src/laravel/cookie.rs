//! The optional posthog-js cookie fallback of the `tracing-headers` spec.

use std::convert::TryFrom;

use chrono::{DateTime, Utc};
use laravel::http::Request;
use serde_json::Value;

/// The default idle timeout of a posthog-js session.
pub(super) const DEFAULT_SESSION_IDLE_SECONDS: u64 = 30 * 60;
const MIN_SESSION_IDLE_SECONDS: u64 = 60;
const MAX_SESSION_IDLE_SECONDS: u64 = 10 * 60 * 60;
const MAX_SESSION_AGE_MS: i64 = 24 * 60 * 60 * 1000;

/// The identity and live session that posthog-js stored in its cookie.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CookieIdentity {
    pub distinct_id: String,
    pub identified: bool,
    pub session_id: Option<String>,
}

/// Reads the posthog-js cookie of the project with `token`, unless the
/// visitor opted out.
pub(super) fn read(
    request: &Request,
    token: &str,
    idle_seconds: u64,
    now: DateTime<Utc>,
) -> Option<CookieIdentity> {
    if request
        .cookie(&format!("__ph_opt_in_out_{token}"))
        .is_some_and(|consent| is_no_like(&consent))
    {
        return None;
    }
    parse(&request.cookie(&cookie_name(token))?, idle_seconds, now)
}

/// `ph_<token>_posthog`, with `+`, `/` and `=` in the token replaced as
/// posthog-js does.
pub(super) fn cookie_name(token: &str) -> String {
    let token = token
        .replace('+', "PL")
        .replace('/', "SL")
        .replace('=', "EQ");
    format!("ph_{token}_posthog")
}

fn is_no_like(value: &str) -> bool {
    matches!(value.trim(), "false" | "0" | "no")
}

pub(super) fn parse(value: &str, idle_seconds: u64, now: DateTime<Utc>) -> Option<CookieIdentity> {
    let decoded = percent_decode(value);
    let cookie: Value = serde_json::from_str(decoded.as_deref().unwrap_or(value)).ok()?;
    let distinct_id = match cookie.get("distinct_id")? {
        Value::String(id) => id.trim().to_string(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    if distinct_id.is_empty() {
        return None;
    }
    let identified = cookie.get("$user_state").and_then(Value::as_str) == Some("identified");
    Some(CookieIdentity {
        distinct_id,
        identified,
        session_id: live_session(cookie.get("$sesid"), idle_seconds, now),
    })
}

/// The session ID of `$sesid`, `[last activity, session id, start]` in
/// milliseconds, when its last activity is within the idle timeout and its
/// start is within 24 hours. The two-item form starts at its last activity.
fn live_session(sesid: Option<&Value>, idle_seconds: u64, now: DateTime<Utc>) -> Option<String> {
    let sesid = sesid?.as_array()?;
    let last_activity = sesid.first()?.as_i64()?;
    let session_id = sesid.get(1)?.as_str()?.trim();
    let started = sesid
        .get(2)
        .and_then(Value::as_i64)
        .unwrap_or(last_activity);
    if session_id.is_empty() {
        return None;
    }
    let idle_ms = i64::try_from(
        idle_seconds.clamp(MIN_SESSION_IDLE_SECONDS, MAX_SESSION_IDLE_SECONDS) * 1000,
    )
    .ok()?;
    let now = now.timestamp_millis();
    let live =
        (now - last_activity).abs() <= idle_ms && (now - started).abs() <= MAX_SESSION_AGE_MS;
    live.then(|| session_id.to_string())
}

/// Decodes the `%XX` escapes posthog-js writes, or `None` when there are none.
fn percent_decode(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).unwrap()
    }

    #[test]
    fn the_cookie_name_replaces_the_characters_posthog_js_replaces() {
        assert_eq!(cookie_name("phc_a+b/c="), "ph_phc_aPLbSLcEQ_posthog");
    }

    #[test]
    fn a_live_session_is_read_with_the_identity() {
        let now = 1_000_000_000_000;
        let cookie = format!(
            r#"{{"distinct_id":"user-123","$user_state":"identified","$sesid":[{},"session-123",{}]}}"#,
            now - 60_000,
            now - 3_600_000
        );
        assert_eq!(
            parse(&cookie, DEFAULT_SESSION_IDLE_SECONDS, at(now)),
            Some(CookieIdentity {
                distinct_id: "user-123".into(),
                identified: true,
                session_id: Some("session-123".into()),
            })
        );
    }

    #[test]
    fn an_idle_or_old_session_is_not_linked() {
        let now = 1_000_000_000_000;
        let idle = format!(
            r#"{{"distinct_id":"anon-1","$sesid":[{},"s",{}]}}"#,
            now - 31 * 60_000,
            now - 31 * 60_000
        );
        let old = format!(
            r#"{{"distinct_id":"anon-1","$sesid":[{},"s",{}]}}"#,
            now - 60_000,
            now - 25 * 3_600_000
        );
        for cookie in [idle, old] {
            let identity = parse(&cookie, DEFAULT_SESSION_IDLE_SECONDS, at(now)).unwrap();
            assert_eq!(identity.session_id, None);
            assert!(!identity.identified);
        }
    }

    #[test]
    fn the_two_item_session_form_starts_at_its_last_activity() {
        let now = 1_000_000_000_000;
        let cookie = format!(
            r#"{{"distinct_id":"anon-1","$sesid":[{},"s"]}}"#,
            now - 1000
        );
        let identity = parse(&cookie, DEFAULT_SESSION_IDLE_SECONDS, at(now)).unwrap();
        assert_eq!(identity.session_id.as_deref(), Some("s"));
    }

    #[test]
    fn the_idle_timeout_is_clamped() {
        let now = 1_000_000_000_000;
        let cookie = format!(r#"{{"distinct_id":"a","$sesid":[{},"s"]}}"#, now - 50_000);
        assert!(parse(&cookie, 1, at(now)).unwrap().session_id.is_some());
    }

    #[test]
    fn a_percent_encoded_cookie_is_decoded() {
        let cookie = "%7B%22distinct_id%22%3A%22anon-1%22%7D";
        assert_eq!(
            parse(cookie, DEFAULT_SESSION_IDLE_SECONDS, at(0))
                .unwrap()
                .distinct_id,
            "anon-1"
        );
    }

    #[test]
    fn a_malformed_cookie_is_ignored() {
        for cookie in [
            "",
            "not json",
            "{}",
            r#"{"distinct_id":""}"#,
            r#"{"distinct_id":[1]}"#,
        ] {
            assert_eq!(parse(cookie, DEFAULT_SESSION_IDLE_SECONDS, at(0)), None);
        }
    }

    #[test]
    fn no_like_consent_values_opt_out() {
        for value in ["0", "false", "no", " 0 "] {
            assert!(is_no_like(value));
        }
        for value in ["1", "true", "yes", ""] {
            assert!(!is_no_like(value));
        }
    }
}
