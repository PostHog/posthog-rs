use std::collections::HashMap;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;
use uuid::Uuid;

use crate::constants::{LEGACY_OPTION_PROPERTIES, SESSION_ID_PROP, WINDOW_ID_PROP};
use crate::event::{merge_groups_into, Event};

/// RFC 3339 UTC with 3, 6 or 9 fractional digits: the fewest that keep every
/// non-zero digit, so finer caller or clock precision is never truncated.
/// Every wire timestamp uses it: event `timestamp`, batch `created_at` and the
/// `posthog-request-timestamp` header.
pub(crate) fn wire_timestamp(ts: DateTime<Utc>) -> String {
    let nanos = ts.timestamp_subsec_nanos();
    let precision = if nanos % 1_000_000 == 0 {
        SecondsFormat::Millis
    } else if nanos % 1_000 == 0 {
        SecondsFormat::Micros
    } else {
        SecondsFormat::Nanos
    };
    ts.to_rfc3339_opts(precision, true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureEvent {
    pub event: String,
    pub uuid: Uuid,
    pub distinct_id: String,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    /// Always serialized, as `{}` when empty.
    pub(crate) options: serde_json::Map<String, Value>,
    pub properties: serde_json::Value,
    /// Copies of this uuid that capture dropped in an earlier attempt, added to
    /// its final result's `duplicates_dropped`. Never sent.
    #[serde(skip)]
    pub(crate) dropped_copies: u32,
    /// Set when capture refused an AI event for its size and the SDK removed its
    /// content: the event is owed one resend. Never sent.
    #[serde(skip)]
    pub(crate) content_removed: bool,
}

impl AsRef<CaptureEvent> for CaptureEvent {
    fn as_ref(&self) -> &CaptureEvent {
        self
    }
}

impl AsMut<CaptureEvent> for CaptureEvent {
    fn as_mut(&mut self) -> &mut CaptureEvent {
        self
    }
}

impl CaptureEvent {
    // Only the tests build a CaptureEvent without an injected clock; the worker uses
    // `from_event_at` so its timestamps are deterministic.
    #[cfg(test)]
    pub fn from_event(event: &Event) -> Self {
        Self::from_event_at(event, Utc::now())
    }

    /// Like [`CaptureEvent::from_event`] but with an injected `now`, so the transport
    /// worker can stamp a deterministic timestamp from its clock when the event
    /// carries none of its own.
    pub(crate) fn from_event_at(event: &Event, now: DateTime<Utc>) -> Self {
        let mut properties = event.properties().clone();
        // The pipeline merges groups before `before_send`; this covers groups a
        // hook adds and events built directly.
        merge_groups_into(&mut properties, event.groups());

        let timestamp = wire_timestamp(event.timestamp().map_or(now, |ts| ts.and_utc()));

        let options = merge_options(event, &mut properties);

        let session_id = lift_string_property(&mut properties, SESSION_ID_PROP);
        let window_id = lift_string_property(&mut properties, WINDOW_ID_PROP);

        Self {
            event: event.event_name().to_string(),
            // Every send path assigns the uuid first (`preprocess_capture_event`);
            // the fallback only covers a direct build.
            uuid: event.uuid().unwrap_or_else(Uuid::now_v7),
            distinct_id: event.distinct_id().to_string(),
            timestamp,
            session_id,
            window_id,
            options,
            properties: serde_json::to_value(properties)
                .unwrap_or(serde_json::Value::Object(Default::default())),
            dropped_copies: 0,
            content_removed: false,
        }
    }
}

/// Capture rejects the whole request when one of these fields is not a string,
/// so any other value is dropped. `null` counts as unset and drops silently.
/// The warning names the type, never the value.
fn lift_string_property(properties: &mut HashMap<String, Value>, key: &str) -> Option<String> {
    let value_type = match properties.remove(key)? {
        Value::String(s) => return Some(s),
        Value::Null => return None,
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    warn!("posthog-rs: dropping {key}: a {value_type} value is not a string");
    None
}

/// Caller options are sent as given for PostHog to validate; a legacy `$`
/// property only fills an unset (missing or `null`) option and is always
/// removed from `properties`.
fn merge_options(
    event: &Event,
    properties: &mut HashMap<String, Value>,
) -> serde_json::Map<String, Value> {
    let mut options: serde_json::Map<String, Value> = event
        .options()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    for &(prop_key, option_key) in LEGACY_OPTION_PROPERTIES {
        if let Some(legacy) = properties.remove(prop_key) {
            if options.get(option_key).map_or(true, Value::is_null) {
                options.insert(option_key.to_string(), legacy);
            }
        }
    }

    options
}

/// Owned variant used by tests; the capture pipeline uses [`BatchRequestRef`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct BatchRequest {
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_migration: Option<bool>,
    pub batch: Vec<CaptureEvent>,
}

/// Serialize-only borrowed twin of [`BatchRequest`]; avoids per-attempt clones.
#[derive(Debug, Serialize)]
pub(crate) struct BatchRequestRef<'a, T = CaptureEvent> {
    pub created_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historical_migration: Option<bool>,
    pub batch: &'a [T],
}

/// Only `Retry` is resent; all other variants are terminal.
/// `Unknown` (`#[serde(other)]`) is a forward-compat catch-all that deserializes
/// unrecognised statuses as terminal rather than failing the parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum EventStatus {
    Ok,
    Drop,
    Warning,
    Retry,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EventResult {
    pub result: EventStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// Number of later copies of this uuid in the same request that capture
    /// dropped. `result` and `details` describe the first copy, which capture
    /// kept; each dropped copy is lost with the reason `duplicate_event_uuid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicates_dropped: Option<u32>,
    /// On a `drop` for `ai_event_too_big`: the cap, in bytes, capture applied to
    /// the event's serialized `properties`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// On a `drop` for `ai_event_too_big`: the size, in bytes, of the event's
    /// serialized `properties`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The reason reported for a copy capture dropped because an earlier event in
/// the same request had its uuid.
pub(crate) const DUPLICATE_EVENT_UUID: &str = "duplicate_event_uuid";

/// Total copies capture dropped as duplicates across `results`.
pub(crate) fn duplicates_dropped(results: &HashMap<Uuid, EventResult>) -> usize {
    results
        .values()
        .filter_map(|r| r.duplicates_dropped)
        .map(|n| n as usize)
        .sum()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CaptureResponse {
    pub results: HashMap<Uuid, EventResult>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
#[non_exhaustive]
pub struct CaptureErrorResponse {
    pub error: String,
    #[serde(default)]
    pub error_description: Option<String>,
    #[serde(default)]
    pub error_uri: Option<String>,
}

#[cfg(all(test, feature = "stateful"))]
#[path = "capture_event_stateful_tests.rs"]
mod stateful_tests;

/// Wire-shape tests for the capture event builder.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;
    use serde_json::json;
    use uuid::Uuid;

    // -- from_event basics ---------------------------------------------------

    #[test]
    fn event_from_event_basic() {
        let event = Event::new("test_event", "user-1");
        let wire = CaptureEvent::from_event(&event);

        assert_eq!(wire.event, "test_event");
        assert_eq!(wire.distinct_id, "user-1");
        assert!(wire.session_id.is_none());
        assert!(wire.window_id.is_none());
        // No magic keys -> empty options map on the wire.
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();
        assert!(options.is_empty());
    }

    #[test]
    fn wire_timestamp_is_utc_and_keeps_sub_millisecond_precision() {
        for (input, expected) in [
            ("2023-01-01T10:00:00.123+03:00", "2023-01-01T07:00:00.123Z"),
            ("2023-01-01T07:00:00Z", "2023-01-01T07:00:00.000Z"),
            ("2023-01-01T07:00:00.000Z", "2023-01-01T07:00:00.000Z"),
            ("2023-01-01T07:00:00.120Z", "2023-01-01T07:00:00.120Z"),
            ("2023-01-01T07:00:00.123456Z", "2023-01-01T07:00:00.123456Z"),
            (
                "2023-01-01T07:00:00.123456789Z",
                "2023-01-01T07:00:00.123456789Z",
            ),
            ("2023-01-01T07:00:00.000001Z", "2023-01-01T07:00:00.000001Z"),
            ("2023-01-01T07:00:00.120000Z", "2023-01-01T07:00:00.120Z"),
        ] {
            let ts = DateTime::parse_from_rfc3339(input).unwrap();
            let mut event = Event::new("test_event", "user-1");
            event.set_timestamp(ts).unwrap();
            assert_eq!(
                CaptureEvent::from_event(&event).timestamp,
                expected,
                "caller {input}"
            );

            // A timestamp the SDK stamps from its clock keeps the same precision.
            let stamped =
                CaptureEvent::from_event_at(&Event::new("e", "u"), ts.with_timezone(&Utc));
            assert_eq!(stamped.timestamp, expected, "clock {input}");
        }
    }

    #[test]
    fn event_from_event_anon() {
        let event = Event::new_anon("anon_event");
        let wire = CaptureEvent::from_event(&event);

        assert_eq!(wire.event, "anon_event");
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();
        assert_eq!(
            options.get("process_person_profile"),
            Some(&serde_json::json!(false))
        );
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$process_person_profile"));
    }

    #[test]
    fn event_keeps_caller_set_lib_properties() {
        let mut event = Event::new("test_event", "user-1");
        event.insert_prop("$lib", "custom-lib").unwrap();
        event
            .insert_prop("$lib_version", serde_json::Value::Null)
            .unwrap();
        event.insert_prop("$lib_version__major", 9).unwrap();
        event.insert_prop("plain", "kept").unwrap();

        let wire = CaptureEvent::from_event(&event);
        let props = wire.properties.as_object().unwrap();
        assert_eq!(props.get("$lib"), Some(&json!("custom-lib")));
        assert_eq!(props.get("$lib_version"), Some(&serde_json::Value::Null));
        assert_eq!(props.get("$lib_version__major"), Some(&json!(9)));
        assert_eq!(props.get("plain"), Some(&json!("kept")));
    }

    // -- property -> options extraction --------------------------------------

    #[test]
    fn event_extracts_magic_keys_to_options() {
        let mut event = Event::new("test_event", "user-1");
        event.insert_prop("$cookieless_mode", true).unwrap();
        event.insert_prop("$process_person_profile", false).unwrap();
        event.insert_prop("$product_tour_id", "tour-42").unwrap();

        let wire = CaptureEvent::from_event(&event);
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();

        assert_eq!(
            options.get("cookieless_mode"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            options.get("process_person_profile"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            options.get("product_tour_id"),
            Some(&serde_json::json!("tour-42"))
        );
        // disable_skew_correction not set -> absent.
        assert!(!options.contains_key("disable_skew_correction"));
        // Extracted keys removed from properties.
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$cookieless_mode"));
        assert!(!props.contains_key("$process_person_profile"));
        assert!(!props.contains_key("$product_tour_id"));
    }

    #[test]
    fn event_extracts_ignore_sent_at_as_disable_skew_correction() {
        let mut event = Event::new("test", "user-1");
        event.insert_prop("$ignore_sent_at", true).unwrap();

        let wire = CaptureEvent::from_event(&event);
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();
        assert_eq!(
            options.get("disable_skew_correction"),
            Some(&serde_json::json!(true))
        );
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$ignore_sent_at"));
    }

    // -- options merge ---------------------------------------------------------

    /// The wire `options` and `properties` objects built for `event`.
    fn wire_parts(
        event: &Event,
    ) -> (
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    ) {
        let wire = CaptureEvent::from_event(event);
        let props = wire.properties.as_object().unwrap().clone();
        (wire.options, props)
    }

    #[test]
    fn legacy_properties_fill_only_unset_options() {
        // (caller option, legacy property, expected); values are mistyped on
        // purpose because the SDK must not check them.
        let cases: [(Option<Value>, Option<Value>, Option<Value>); 6] = [
            (Some(json!("caller")), None, Some(json!("caller"))),
            (None, Some(json!("legacy")), Some(json!("legacy"))),
            (
                Some(json!("caller")),
                Some(json!("legacy")),
                Some(json!("caller")),
            ),
            (
                Some(Value::Null),
                Some(json!("legacy")),
                Some(json!("legacy")),
            ),
            (Some(Value::Null), None, Some(Value::Null)),
            (None, None, None),
        ];
        for &(prop_key, option_key) in LEGACY_OPTION_PROPERTIES {
            for (option, legacy, expected) in &cases {
                let mut event = Event::new("test", "user-1");
                if let Some(value) = option {
                    event.insert_option(option_key, value).unwrap();
                }
                if let Some(value) = legacy {
                    event.insert_prop(prop_key, value).unwrap();
                }
                let (options, props) = wire_parts(&event);
                assert_eq!(
                    options.get(option_key),
                    expected.as_ref(),
                    "{option_key}: option={option:?} legacy={legacy:?}"
                );
                assert!(
                    !props.contains_key(prop_key),
                    "{} must never reach properties",
                    prop_key
                );
            }
        }
    }

    #[test]
    fn caller_options_are_sent_as_given() {
        let given = json!({
            "process_person_profile": "not-a-bool",
            "future_option": {"nested": [1, "two", null]},
            "ratio": 1.5,
            "unset": null,
        });
        let mut event = Event::new("test", "user-1");
        for (key, value) in given.as_object().unwrap() {
            event.insert_option(key, value).unwrap();
        }
        let (options, _) = wire_parts(&event);
        assert_eq!(Value::Object(options), given);
    }

    #[test]
    fn groups_leave_person_processing_to_the_caller() {
        let identified = || {
            let mut event = Event::new("test", "user-1");
            event.add_group("company", "acme");
            event
        };
        let mut option_opt_out = identified();
        option_opt_out
            .insert_option("process_person_profile", false)
            .unwrap();
        let mut property_opt_out = identified();
        property_opt_out
            .insert_prop("$process_person_profile", false)
            .unwrap();
        let mut anon = Event::new_anon("test");
        anon.add_group("company", "acme");

        let cases = [
            (identified(), None),
            (option_opt_out, Some(json!(false))),
            (property_opt_out, Some(json!(false))),
            (anon, Some(json!(false))),
        ];
        for (event, expected) in cases {
            let (options, props) = wire_parts(&event);
            assert_eq!(options.get("process_person_profile"), expected.as_ref());
            assert!(!props.contains_key("$process_person_profile"));
            assert_eq!(props["$groups"], json!({"company": "acme"}));
        }
    }

    // -- session/window extraction -------------------------------------------

    #[test]
    fn event_extracts_session_window_from_properties() {
        let mut event = Event::new("test", "user-1");
        event.insert_prop("$session_id", "sess-123").unwrap();
        event.insert_prop("$window_id", "win-456").unwrap();

        let wire = CaptureEvent::from_event(&event);

        assert_eq!(wire.session_id, Some("sess-123".to_string()));
        assert_eq!(wire.window_id, Some("win-456".to_string()));
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$session_id"));
        assert!(!props.contains_key("$window_id"));
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn event_session_window_lift_only_strings() {
        let cases = [
            (json!("sess-123"), Some("sess-123"), None),
            (json!(""), Some(""), None),
            (json!(null), None, None),
            (json!(42), None, Some("number")),
            (json!(true), None, Some("bool")),
            (json!(["secret-a"]), None, Some("array")),
            (json!({"k": "secret-o"}), None, Some("object")),
        ];
        for (value, expected, warned_type) in cases {
            let logs = CapturedLogs::default();
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish();

            let mut event = Event::new("test", "user-1");
            event.insert_prop("$session_id", value.clone()).unwrap();
            event.insert_prop("$window_id", value.clone()).unwrap();
            let wire =
                tracing::subscriber::with_default(subscriber, || CaptureEvent::from_event(&event));

            assert_eq!(wire.session_id.as_deref(), expected, "{value}");
            assert_eq!(wire.window_id.as_deref(), expected, "{value}");
            let props = wire.properties.as_object().unwrap();
            assert!(!props.contains_key("$session_id"));
            assert!(!props.contains_key("$window_id"));

            let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            match warned_type {
                Some(value_type) => {
                    for key in ["$session_id", "$window_id"] {
                        let line = format!("dropping {key}: a {value_type} value is not a string");
                        assert!(output.contains(&line), "{}", output);
                    }
                    assert!(!output.contains("secret"), "{}", output);
                }
                None => assert!(output.is_empty(), "{}", output),
            }
        }
    }

    // -- groups --------------------------------------------------------------

    #[test]
    fn event_groups_in_properties() {
        let mut event = Event::new("test", "user-1");
        event.add_group("company", "acme");

        let wire = CaptureEvent::from_event(&event);

        let props = wire.properties.as_object().unwrap();
        let groups = props.get("$groups").unwrap().as_object().unwrap();
        assert_eq!(groups.get("company").unwrap().as_str().unwrap(), "acme");
    }

    #[test]
    fn added_groups_win_key_by_key_over_a_groups_property() {
        let mut event = Event::new("test", "user-1");
        event
            .insert_prop(
                "$groups",
                serde_json::json!({"company": "from-property", "project": "p1"}),
            )
            .unwrap();
        event.add_group("company", "acme");

        let wire = CaptureEvent::from_event(&event);

        assert_eq!(
            wire.properties.get("$groups"),
            Some(&serde_json::json!({"company": "acme", "project": "p1"}))
        );
    }

    // -- event root fields ----------------------------------------------------

    #[test]
    fn serializes_distinct_id_at_root() {
        let json =
            serde_json::to_value(CaptureEvent::from_event(&Event::new("test", "user1"))).unwrap();

        // Canonical field at the event root; the legacy `$distinct_id` spelling
        // (only tolerated by capture via a serde alias) must not be emitted, and
        // it must not be duplicated into properties.
        assert_eq!(json["distinct_id"], "user1");
        assert!(json.get("$distinct_id").is_none());
        assert!(json["properties"].get("distinct_id").is_none());
    }

    #[test]
    fn includes_auto_generated_uuid() {
        let json =
            serde_json::to_value(CaptureEvent::from_event(&Event::new("test", "user1"))).unwrap();

        let uuid_str = json["uuid"].as_str().expect("uuid should be present");
        Uuid::parse_str(uuid_str).expect("uuid should be valid");
    }

    #[test]
    fn preserves_overridden_uuid() {
        let uuid = Uuid::now_v7();
        let mut event = Event::new("test", "user1");
        event.set_uuid(uuid);

        let wire = CaptureEvent::from_event(&event);
        assert_eq!(wire.uuid, uuid);
    }

    #[test]
    fn no_process_person_profile_when_unset() {
        let wire = CaptureEvent::from_event(&Event::new("test", "user1"));
        let json = serde_json::to_value(&wire).unwrap();

        // Absent everywhere: not defaulted into options, not left in properties.
        assert!(json["options"].get("process_person_profile").is_none());
        assert!(json["properties"].get("$process_person_profile").is_none());
    }

    // -- batch / response serialization (unchanged) --------------------------

    #[test]
    fn batch_request_serializes() {
        let event = Event::new("test", "user-1");
        let batch = BatchRequest {
            created_at: "2026-05-28T15:00:00Z".to_string(),
            historical_migration: None,
            batch: vec![CaptureEvent::from_event(&event)],
        };

        let json = serde_json::to_value(&batch).unwrap();
        assert_eq!(json["created_at"], "2026-05-28T15:00:00Z");
        assert!(json.get("historical_migration").is_none());
        assert_eq!(json["batch"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn batch_response_deserializes() {
        let json = r#"{
            "results": {
                "550e8400-e29b-41d4-a716-446655440000": {"result": "ok", "duplicates_dropped": 2},
                "550e8400-e29b-41d4-a716-446655440001": {"result": "retry", "details": "not_persisted"},
                "550e8400-e29b-41d4-a716-446655440002": {"result": "drop", "details": "llm_events_over_quota"}
            }
        }"#;

        let u0 = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let u1 = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();

        let resp: CaptureResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.results.len(), 3);
        assert_eq!(resp.results[&u0].result, EventStatus::Ok);
        assert_eq!(resp.results[&u0].duplicates_dropped, Some(2));
        assert_eq!(resp.results[&u1].result, EventStatus::Retry);
        assert_eq!(resp.results[&u1].details, Some("not_persisted".to_string()));
        assert_eq!(resp.results[&u1].duplicates_dropped, None);
    }

    #[test]
    fn warning_status_deserializes_as_warning() {
        let json = r#"{
            "results": {
                "550e8400-e29b-41d4-a716-446655440000": {"result": "warning", "details": "person_processing_disabled"}
            }
        }"#;

        let u = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let resp: CaptureResponse = serde_json::from_str(json).unwrap();
        let entry = &resp.results[&u];
        assert_eq!(entry.result, EventStatus::Warning);
        assert_eq!(
            entry.details,
            Some("person_processing_disabled".to_string())
        );
    }

    #[test]
    fn unknown_status_deserializes_as_unknown() {
        let json = r#"{
            "results": {
                "550e8400-e29b-41d4-a716-446655440000": {"result": "ok"},
                "550e8400-e29b-41d4-a716-446655440001": {"result": "some_future_status", "details": "new_detail"}
            }
        }"#;

        let u1 = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();
        let resp: CaptureResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.results.len(), 2);
        assert_eq!(resp.results[&u1].result, EventStatus::Unknown);
    }

    #[test]
    fn limited_status_deserializes_as_unknown() {
        let json = r#"{
            "results": {
                "550e8400-e29b-41d4-a716-446655440000": {"result": "limited"}
            }
        }"#;

        let u = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let resp: CaptureResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.results[&u].result, EventStatus::Unknown);
    }

    #[test]
    fn error_response_deserializes() {
        let json = r#"{
            "error": "billing_limit_exceeded",
            "error_description": "Billing quota exceeded.",
            "error_uri": "https://posthog.com/docs/billing/limits"
        }"#;

        let err: CaptureErrorResponse = serde_json::from_str(json).unwrap();
        assert_eq!(err.error, "billing_limit_exceeded");
        assert_eq!(
            err.error_description,
            Some("Billing quota exceeded.".to_string())
        );
    }

    // -- unknown properties are NOT lifted -----------------------------------

    #[test]
    fn unknown_properties_stay_in_properties() {
        let mut event = Event::new("test", "user-1");
        event.insert_prop("$cookieless_mode", true).unwrap();
        event.insert_prop("custom_metric", 42).unwrap();
        event.insert_prop("future_backend_flag", "hello").unwrap();

        let wire = CaptureEvent::from_event(&event);
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();

        // Known key extracted.
        assert_eq!(
            options.get("cookieless_mode"),
            Some(&serde_json::json!(true))
        );
        // Unknown keys NOT lifted — stay in properties.
        assert!(!options.contains_key("custom_metric"));
        assert!(!options.contains_key("future_backend_flag"));
        let props = wire.properties.as_object().unwrap();
        assert_eq!(props.get("custom_metric"), Some(&serde_json::json!(42)));
        assert_eq!(
            props.get("future_backend_flag"),
            Some(&serde_json::json!("hello"))
        );
    }

    // -- empty options map renders as {} on the wire -------------------------

    #[test]
    fn empty_options_serializes_as_empty_object() {
        let event = Event::new("test", "user-1");
        let wire = CaptureEvent::from_event(&event);
        let json_str = serde_json::to_string(&wire).unwrap();
        assert!(json_str.contains("\"options\":{}"));
    }

    // -- anon event: property extracted, not in properties -------------------

    #[test]
    fn anon_event_process_person_profile_in_options_not_properties() {
        let event = Event::new_anon("test");
        let wire = CaptureEvent::from_event(&event);
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();
        assert_eq!(
            options.get("process_person_profile"),
            Some(&serde_json::json!(false))
        );
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$process_person_profile"));
    }

    // -- anon default is an option: only an option overrides it ---------------

    #[test]
    fn anon_default_yields_to_an_option_but_not_a_legacy_property() {
        let mut by_option = Event::new_anon("test");
        by_option
            .insert_option("process_person_profile", true)
            .unwrap();
        let mut by_property = Event::new_anon("test");
        by_property
            .insert_prop("$process_person_profile", true)
            .unwrap();

        for (event, expected) in [(by_option, json!(true)), (by_property, json!(false))] {
            let (options, props) = wire_parts(&event);
            assert_eq!(options.get("process_person_profile"), Some(&expected));
            assert!(!props.contains_key("$process_person_profile"));
        }
    }

    #[test]
    fn identified_event_with_explicit_personless() {
        let mut event = Event::new("test", "user-1");
        event.insert_prop("$process_person_profile", false).unwrap();
        let wire = CaptureEvent::from_event(&event);
        let json = serde_json::to_value(&wire).unwrap();
        let options = json.get("options").unwrap().as_object().unwrap();
        assert_eq!(
            options.get("process_person_profile"),
            Some(&serde_json::json!(false))
        );
        let props = wire.properties.as_object().unwrap();
        assert!(!props.contains_key("$process_person_profile"));
    }
}
