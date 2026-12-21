//! The per-event size cap of the AI lane: the value capture reports, the
//! caller's `capture_ai_max_event_bytes`, and the removal of an AI event's
//! content so that the event fits.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use reqwest::header::HeaderMap;
use serde_json::Value;
use tracing::warn;

use super::capture::json_len;
use crate::capture_event::CaptureEvent;

/// The limit until capture reports one, and the option's default.
pub(crate) const DEFAULT_AI_MAX_EVENT_BYTES: u64 = 12_000_000;

/// Largest cap the SDK accepts, from the option or from capture.
pub(crate) const MAX_AI_MAX_EVENT_BYTES: u64 = 48_000_000;

/// Smallest cap the SDK learns. A smaller one is taken as a mistake: it would
/// strip every AI event, and only a response could raise it again.
pub(crate) const MIN_LEARNED_AI_CAP: u64 = 1_000_000;

const MAX_EVENT_BYTES_HEADER: &str = "posthog-max-event-bytes";

const CONTENT_PROPERTIES: [&str; 6] = [
    "$ai_input",
    "$ai_output",
    "$ai_output_choices",
    "$ai_input_state",
    "$ai_output_state",
    "$ai_tools",
];

const REMOVAL_REASON: &str = "$ai_content_removal_reason";
const BYTES_BEFORE_REMOVAL: &str = "$ai_event_bytes_before_removal";

/// The cap capture last reported for this client's project, shared by the
/// inline calls and the AI worker.
#[derive(Debug, Default)]
pub(crate) struct LearnedAiCap {
    /// Zero until capture reports a cap.
    cap: AtomicU64,
    warned: AtomicBool,
}

impl LearnedAiCap {
    /// The largest `properties` size, in bytes, the client sends with content.
    pub(crate) fn limit(&self, option: Option<u64>) -> u64 {
        match (option, self.cap.load(Ordering::Relaxed)) {
            (Some(option), 0) => option,
            (None, 0) => DEFAULT_AI_MAX_EVENT_BYTES,
            (Some(option), cap) => option.min(cap),
            (None, cap) => cap,
        }
    }

    /// Takes a cap reported by capture. Values outside the learnable range are ignored.
    pub(crate) fn learn(&self, cap: u64, option: Option<u64>) {
        if !is_learnable(cap) {
            return;
        }
        self.cap.store(cap, Ordering::Relaxed);
        if let Some(option) = option.filter(|option| cap < *option) {
            if !self.warned.swap(true, Ordering::Relaxed) {
                warn!(
                    "posthog-rs: capture_ai_max_event_bytes is {option} bytes but this project's cap is {cap}; larger AI events lose their content"
                );
            }
        }
    }
}

/// Whether capture may report `cap` as the project's cap.
pub(crate) fn is_learnable(cap: u64) -> bool {
    (MIN_LEARNED_AI_CAP..=MAX_AI_MAX_EVENT_BYTES).contains(&cap)
}

/// The cap in a response's `PostHog-Max-Event-Bytes` header, when it holds a
/// plain decimal integer.
pub(crate) fn cap_from_headers(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(MAX_EVENT_BYTES_HEADER)?.to_str().ok()?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Why an AI event loses its content, for the warning that names it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Removal {
    /// Its `properties` are over the limit before it is sent.
    OverLimit,
    /// Capture refused it for its size, with the limit it reported, if any.
    Refused(Option<u64>),
}

/// Removes the content properties from an AI event whose `properties` are
/// `bytes_before` bytes, and records why, when that brings them within
/// `limit`. Returns false, leaving the event as it is, when it has no content
/// or is still over `limit` without it.
pub(crate) fn remove_content(
    event: &mut CaptureEvent,
    bytes_before: usize,
    limit: u64,
    removal: Removal,
) -> bool {
    let reason = Value::from("event_too_large");
    let before = Value::from(bytes_before);
    let Some(properties) = event.properties.as_object() else {
        return false;
    };
    if !CONTENT_PROPERTIES
        .iter()
        .any(|key| properties.contains_key(*key))
    {
        return false;
    }
    let stripped: HashMap<&str, &Value> = properties
        .iter()
        .filter(|(key, _)| !CONTENT_PROPERTIES.contains(&key.as_str()))
        .map(|(key, value)| (key.as_str(), value))
        .chain([(REMOVAL_REASON, &reason), (BYTES_BEFORE_REMOVAL, &before)])
        .collect();
    let bytes_after = json_len(&stripped);
    if bytes_after as u64 > limit {
        return false;
    }
    let Some(properties) = event.properties.as_object_mut() else {
        return false;
    };
    for key in CONTENT_PROPERTIES {
        properties.remove(key);
    }
    properties.insert(REMOVAL_REASON.to_string(), reason);
    properties.insert(BYTES_BEFORE_REMOVAL.to_string(), before);
    match removal {
        Removal::OverLimit => warn!(
            "posthog-rs: removed the content of event {:?}: its properties were {bytes_before} bytes, over the {limit} byte limit, and are {bytes_after} bytes without it",
            event.event
        ),
        Removal::Refused(Some(reported)) => warn!(
            "posthog-rs: removed the content of event {:?} after capture refused it for its size (limit {reported} bytes): its properties were {bytes_before} bytes and are {bytes_after} bytes without it",
            event.event
        ),
        Removal::Refused(None) => warn!(
            "posthog-rs: removed the content of event {:?} after capture refused it for its size: its properties were {bytes_before} bytes and are {bytes_after} bytes without it",
            event.event
        ),
    }
    true
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("PostHog-Max-Event-Bytes", value.parse().unwrap());
        headers
    }

    #[test]
    fn the_header_is_read_case_insensitively_as_a_decimal_integer() {
        assert_eq!(cap_from_headers(&headers("13000000")), Some(13_000_000));
        assert_eq!(cap_from_headers(&HeaderMap::new()), None);
        for malformed in ["", "12MB", "-1", "+5", " 5", "1e7", "1.5"] {
            assert_eq!(cap_from_headers(&headers(malformed)), None, "{malformed:?}");
        }
    }

    #[test]
    fn an_out_of_range_cap_is_ignored() {
        let cap = LearnedAiCap::default();
        cap.learn(13_000_000, None);
        for out_of_range in [0, 999_999, 48_000_001] {
            cap.learn(out_of_range, None);
        }
        assert_eq!(cap.limit(None), 13_000_000);
    }

    #[test]
    fn the_limit_follows_the_option_and_the_learned_cap() {
        let cap = LearnedAiCap::default();
        assert_eq!(cap.limit(None), 12_000_000);
        assert_eq!(cap.limit(Some(30_000_000)), 30_000_000);
        cap.learn(12_000_000, Some(30_000_000));
        assert_eq!(cap.limit(Some(30_000_000)), 12_000_000);
        assert_eq!(cap.limit(Some(2_000_000)), 2_000_000);
        cap.learn(48_000_000, None);
        assert_eq!(cap.limit(None), 48_000_000);
    }

    #[test]
    fn removal_drops_the_six_content_properties_and_records_why() {
        let mut event = CaptureEvent::from_event(&crate::Event::new("$ai_generation", "user-1"));
        let kept = json!({ "$ai_model": "gpt", "$ai_input_tokens": 3 });
        let mut properties = kept.as_object().unwrap().clone();
        for key in CONTENT_PROPERTIES {
            properties.insert(key.to_string(), json!("secret"));
        }
        event.properties = Value::Object(properties);
        let before = json_len(&event.properties);

        assert!(remove_content(
            &mut event,
            before,
            u64::MAX,
            Removal::OverLimit
        ));
        let mut expected = kept.as_object().unwrap().clone();
        expected.insert(
            "$ai_content_removal_reason".into(),
            json!("event_too_large"),
        );
        expected.insert("$ai_event_bytes_before_removal".into(), json!(before));
        assert_eq!(event.properties, Value::Object(expected));

        assert!(
            !remove_content(&mut event, before, u64::MAX, Removal::OverLimit),
            "nothing left to remove"
        );
    }

    #[test]
    fn removal_leaves_an_event_still_over_the_limit_without_content_as_it_is() {
        let mut event = CaptureEvent::from_event(&crate::Event::new("$ai_generation", "user-1"));
        event.properties = json!({
            "$ai_input": "secret",
            "$ai_content_removal_reason": "caller",
            "blob": "x".repeat(100),
        });
        let original = event.properties.clone();
        let before = json_len(&event.properties);
        let mut stripped = original.as_object().unwrap().clone();
        stripped.remove("$ai_input");
        stripped.insert(
            "$ai_content_removal_reason".into(),
            json!("event_too_large"),
        );
        stripped.insert("$ai_event_bytes_before_removal".into(), json!(before));
        let after = json_len(&stripped) as u64;

        assert!(!remove_content(
            &mut event,
            before,
            after - 1,
            Removal::OverLimit
        ));
        assert_eq!(event.properties, original);

        assert!(remove_content(
            &mut event,
            before,
            after,
            Removal::OverLimit
        ));
        assert_eq!(event.properties, Value::Object(stripped));
    }
}
