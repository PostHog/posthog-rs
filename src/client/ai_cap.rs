//! The per-event size cap of the AI lane: the value capture reports, the
//! caller's `capture_ai_max_event_bytes`, and the removal of an AI event's
//! content so that the event fits.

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

/// Removes the content properties from an AI event and records why. Returns
/// false, leaving the event as it is, when it has none.
pub(crate) fn remove_content(event: &mut CaptureEvent, limit: Option<u64>) -> bool {
    let has_content = event.properties.as_object().is_some_and(|properties| {
        CONTENT_PROPERTIES
            .iter()
            .any(|key| properties.contains_key(*key))
    });
    if !has_content {
        return false;
    }
    let bytes_before = json_len(&event.properties);
    let Some(properties) = event.properties.as_object_mut() else {
        return false;
    };
    for key in CONTENT_PROPERTIES {
        properties.remove(key);
    }
    properties.insert(
        "$ai_content_removal_reason".to_string(),
        Value::from("event_too_large"),
    );
    properties.insert(
        "$ai_event_bytes_before_removal".to_string(),
        Value::from(bytes_before),
    );
    match limit {
        Some(limit) => warn!(
            "posthog-rs: removed the content of event {:?}: its properties were {bytes_before} bytes, over the {limit} byte limit",
            event.event
        ),
        None => warn!(
            "posthog-rs: removed the content of event {:?} after it was refused for its size: its properties were {bytes_before} bytes",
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

        assert!(remove_content(&mut event, Some(10)));
        let mut expected = kept.as_object().unwrap().clone();
        expected.insert(
            "$ai_content_removal_reason".into(),
            json!("event_too_large"),
        );
        expected.insert("$ai_event_bytes_before_removal".into(), json!(before));
        assert_eq!(event.properties, Value::Object(expected));

        assert!(
            !remove_content(&mut event, Some(10)),
            "nothing left to remove"
        );
    }
}
