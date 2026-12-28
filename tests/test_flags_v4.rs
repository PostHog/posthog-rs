//! End-to-end reads of the typed `/flags?v=4` records, against the same flags in
//! the record older servers send.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use httpmock::prelude::*;
use posthog::{
    ClientOptions, ClientOptionsBuilder, EvaluateFlagsOptions, Event, FeatureFlagEvaluations,
    FlagValue,
};
use serde_json::{json, Value};

type Captured = Arc<Mutex<Vec<(String, HashMap<String, Value>)>>>;

const KEYS: [&str; 6] = ["on", "off", "none", "variant", "number", "object"];

fn metadata(payload: Value) -> Value {
    json!({"id": 5, "version": 2, "has_experiment": false, "payload": payload})
}

fn response(flags: Value) -> Value {
    json!({"flags": flags, "requestId": "request", "errorsWhileComputingFlags": false})
}

fn typed_response() -> Value {
    let flag = |value: Value, payload: Value| {
        let mut metadata = metadata(payload);
        metadata["config_version"] = json!(2);
        metadata["rule_type"] = json!("targeted_release");
        metadata["rule_id"] = json!("rule");
        json!({
            "value": value,
            "reason": {"code": "targeting_match", "condition_index": 0, "description": "Matched"},
            "metadata": metadata
        })
    };
    response(json!({
        "on": flag(json!(true), json!("{\"a\":1}")),
        "off": flag(json!(false), Value::Null),
        "none": flag(Value::Null, Value::Null),
        "variant": flag(json!("blue"), json!("\"text\"")),
        "number": flag(json!(1.5), Value::Null),
        "object": flag(json!({"columns": 2}), Value::Null),
    }))
}

fn older_response() -> Value {
    let flag = |enabled: bool, variant: Value, payload: Value| {
        json!({
            "enabled": enabled, "variant": variant,
            "reason": {"code": "condition_match", "condition_index": 0, "description": "Matched"},
            "metadata": metadata(payload)
        })
    };
    response(json!({
        "on": flag(true, Value::Null, json!("{\"a\":1}")),
        "off": flag(false, Value::Null, Value::Null),
        "none": flag(false, Value::Null, Value::Null),
        "variant": flag(true, json!("blue"), json!("\"text\"")),
        "number": flag(true, Value::Null, json!("1.5")),
        "object": flag(true, Value::Null, json!("{\"columns\":2}")),
    }))
}

fn setup(body: Value) -> (MockServer, ClientOptions, Captured) {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/flags/").query_param("v", "4");
        then.status(200).json_body(body);
    });
    let captured = Captured::default();
    let sink = Arc::clone(&captured);
    let options = ClientOptionsBuilder::default()
        .api_key("test-key".to_string())
        .host(server.base_url())
        .before_send(move |event: Event| {
            let properties = event.properties().clone();
            sink.lock()
                .unwrap()
                .push((event.event_name().to_string(), properties));
            None
        })
        .build()
        .unwrap();
    (server, options, captured)
}

/// Evaluates every flag in `body` and passes the snapshot to `read`, then
/// returns the events it captured.
macro_rules! evaluate {
    ($body:expr, $read:expr) => {{
        let (_server, options, captured) = setup($body);
        #[cfg(feature = "async-client")]
        {
            let client = posthog::client(options).await;
            let flags = client
                .evaluate_flags("user", EvaluateFlagsOptions::default())
                .await
                .unwrap();
            $read(&flags);
            client.shutdown().await;
        }
        #[cfg(not(feature = "async-client"))]
        {
            let client = posthog::client(options);
            let flags = client
                .evaluate_flags("user", EvaluateFlagsOptions::default())
                .unwrap();
            $read(&flags);
            client.shutdown();
        }
        let events = captured.lock().unwrap().clone();
        events
    }};
}

fn attached(flags: &FeatureFlagEvaluations) -> HashMap<String, Value> {
    let mut event = Event::new("purchase", "user");
    event.with_flags(flags);
    event.properties().clone()
}

/// A test that awaits the async client, or runs on the blocking one.
macro_rules! client_test {
    ($(#[$doc:meta])* $name:ident $body:block) => {
        $(#[$doc])*
        #[cfg(feature = "async-client")]
        #[tokio::test]
        async fn $name() $body

        $(#[$doc])*
        #[cfg(not(feature = "async-client"))]
        #[test]
        fn $name() $body
    };
}

client_test!(typed_and_older_records_read_and_report_the_same {
    let mut results = Vec::new();
    for body in [typed_response(), older_response()] {
        let mut reads = Vec::new();
        let mut enrichment = HashMap::new();
        let events = evaluate!(body, |flags: &FeatureFlagEvaluations| {
            for key in KEYS {
                reads.push((
                    flags.is_enabled(key),
                    flags.get_flag(key),
                    flags.get_flag_payload(key),
                ));
            }
            enrichment = attached(flags);
        });
        results.push((reads, enrichment, events));
    }

    let (reads, enrichment, events) = &results[0];
    let text = FlagValue::String("blue".into());
    assert_eq!(
        *reads,
        [
            (true, Some(FlagValue::Boolean(true)), Some(json!({"a": 1}))),
            (false, Some(FlagValue::Boolean(false)), None),
            (false, Some(FlagValue::Boolean(false)), None),
            (true, Some(text), Some(json!("text"))),
            (true, Some(FlagValue::Boolean(true)), Some(json!(1.5))),
            (true, Some(FlagValue::Boolean(true)), Some(json!({"columns": 2}))),
        ]
    );
    assert_eq!(enrichment["$feature/variant"], json!("blue"));
    assert_eq!(events.len(), KEYS.len());
    assert!(events.iter().all(|(name, _)| name == "$feature_flag_called"));
    assert_eq!(results[0], results[1]);
});

client_test!(an_unreadable_record_reads_as_disabled_and_leaves_its_siblings {
    for broken in [
        json!({"value": true, "metadata": {"id": "5"}}),
        json!({"enabled": "yes", "metadata": metadata(json!("1"))}),
        json!([]),
    ] {
        let body = response(json!({"broken": broken, "healthy": {"value": "blue"}}));
        let events = evaluate!(body, |flags: &FeatureFlagEvaluations| {
            assert_eq!(flags.get_flag("broken"), Some(FlagValue::Boolean(false)));
            assert!(!flags.is_enabled("broken"));
            assert_eq!(flags.get_flag_payload("broken"), None);
            assert_eq!(flags.get_flag("healthy"), Some(FlagValue::String("blue".into())));
            let properties = attached(flags);
            assert_eq!(properties["$feature/broken"], json!(false));
            assert_eq!(properties["$feature/healthy"], json!("blue"));
        });
        let error = |key: &str| {
            let event = events.iter().find(|(_, p)| p["$feature_flag"] == key);
            event.unwrap().1.get("$feature_flag_error").cloned()
        };
        assert_eq!(error("broken"), Some(json!("unknown_error")));
        assert_eq!(error("healthy"), None);
    }
});

client_test!(an_absent_id_and_version_stay_out_of_the_event {
    let body = response(json!({"flag": {"value": true, "metadata": {"payload": null}}}));
    let events = evaluate!(body, |flags: &FeatureFlagEvaluations| {
        assert!(flags.is_enabled("flag"));
    });
    assert!(!events[0].1.contains_key("$feature_flag_id"));
    assert!(!events[0].1.contains_key("$feature_flag_version"));
});
