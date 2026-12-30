//! `super_properties` and `super_options` through the public client: which layer
//! wins, on each entry path and on full and minimized `$feature_flag_called` events.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use httpmock::prelude::*;
use posthog::{ClientOptions, ClientOptionsBuilder, EvaluateFlagsOptions, Event};
use serde_json::{json, Value};

/// Calls a client method, which is a future only on the async client.
#[cfg(feature = "async-client")]
macro_rules! wait {
    ($call:expr) => {
        $call.await
    };
}
#[cfg(not(feature = "async-client"))]
macro_rules! wait {
    ($call:expr) => {
        $call
    };
}

/// Runs a test body on a runtime when the client is async.
macro_rules! run {
    ($body:block) => {{
        #[cfg(feature = "async-client")]
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async $body);
        #[cfg(not(feature = "async-client"))]
        $body
    }};
}

const IDENTITY_EVENTS: [&str; 6] = [
    "$identify",
    "$create_alias",
    "$merge_dangerously",
    "$groupidentify",
    "$set",
    "$set_once",
];

/// The last event `before_send` saw under each event name.
type Seen = Arc<Mutex<HashMap<String, Event>>>;

fn map<const N: usize>(entries: [(&str, Value); N]) -> HashMap<String, Value> {
    HashMap::from(entries.map(|(key, value)| (key.to_string(), value)))
}

/// Builds `builder` with a hook that records each event and drops it, so nothing
/// is sent.
fn recording(builder: &mut ClientOptionsBuilder) -> (ClientOptions, Seen) {
    recording_at("http://127.0.0.1:9".to_string(), builder)
}

fn recording_at(host: String, builder: &mut ClientOptionsBuilder) -> (ClientOptions, Seen) {
    let seen = Seen::default();
    let recorded = Arc::clone(&seen);
    let options = builder
        .api_key("phc_test".to_string())
        .host(host)
        .before_send(move |event: Event| {
            recorded
                .lock()
                .unwrap()
                .insert(event.event_name().to_string(), event);
            None
        })
        .build()
        .unwrap();
    (options, seen)
}

/// Options whose super properties set the two values the SDK also defaults.
fn sdk_default_overrides(host: String) -> (ClientOptions, Seen) {
    recording_at(
        host,
        ClientOptionsBuilder::default()
            .disable_geoip(true)
            .super_properties(map([
                ("environment", json!("production")),
                ("region", json!("us")),
                ("$is_server", json!(false)),
                ("$geoip_disable", json!(false)),
            ]))
            .super_options(map([("cookieless_mode", json!(true))])),
    )
}

#[test]
fn super_values_win_over_sdk_defaults_on_flag_called_events() {
    for (minimal, disable_geoip) in [
        (false, None),
        (true, None),
        // A per-call value counts as the event's own, so it wins over the super property.
        (false, Some(true)),
        (true, Some(true)),
    ] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/flags/");
            then.status(200).json_body(json!({
                "flags": {
                    "plain": {
                        "key": "plain",
                        "enabled": true,
                        "variant": null,
                        "metadata": { "id": 1, "version": 2, "payload": null, "has_experiment": false }
                    }
                },
                "minimalFlagCalledEvents": minimal,
            }));
        });
        let (options, seen) = sdk_default_overrides(server.base_url());

        run!({
            let client = wait!(posthog::client(options));
            client.capture(Event::new("ordinary", "user-1"));
            let mut flag_options = EvaluateFlagsOptions::default();
            flag_options.disable_geoip = disable_geoip;
            let flags = wait!(client.evaluate_flags("user-1", flag_options)).unwrap();
            assert!(flags.is_enabled("plain"));
            wait!(client.flush());
        });

        let seen = seen.lock().unwrap();
        for (name, geoip_disable) in [
            ("ordinary", false),
            ("$feature_flag_called", disable_geoip.unwrap_or(false)),
        ] {
            let event = &seen[name];
            let props = event.properties();
            assert_eq!(props["$is_server"], false, "{name}, minimal {minimal}");
            assert_eq!(
                props["$geoip_disable"], geoip_disable,
                "{name}, minimal {minimal}"
            );
            assert_eq!(event.options()["cookieless_mode"], true, "{name}");
        }
        assert_eq!(seen["ordinary"].properties()["environment"], "production");
        // The minimal allowlist strips a super property it doesn't name.
        assert_eq!(
            seen["$feature_flag_called"].properties().get("environment"),
            (!minimal).then(|| json!("production")).as_ref(),
            "minimal {minimal}"
        );
    }
}

#[test]
fn super_values_reach_every_entry_path() {
    let (options, seen) = recording(
        ClientOptionsBuilder::default()
            .super_properties(map([
                ("environment", json!("production")),
                ("$process_person_profile", json!(false)),
            ]))
            .super_options(map([("cookieless_mode", json!(true))])),
    );
    run!({
        let client = wait!(posthog::client(options));
        client.capture(Event::new("ordinary", "user-1"));
        client.capture_ai(Event::new("$ai_generation", "user-1"));
        wait!(client.capture_immediate(Event::new("immediate", "user-1"))).unwrap();
        client.alias("anon-1", "user-1");
        client.group_identify("company", "acme", json!({})).unwrap();
        for name in ["$identify", "$merge_dangerously", "$set", "$set_once"] {
            client.capture(Event::new(name, "user-1"));
        }
        #[cfg(feature = "error-tracking")]
        wait!(client.capture_exception(&std::io::Error::other("boom"))).unwrap();
        wait!(client.flush());
    });

    let seen = seen.lock().unwrap();
    let mut names = vec!["ordinary", "$ai_generation", "immediate"];
    #[cfg(feature = "error-tracking")]
    names.push("$exception");
    names.extend(IDENTITY_EVENTS);
    for name in names {
        let event = &seen[name];
        assert_eq!(event.properties()["environment"], "production", "{name}");
        assert_eq!(event.options()["cookieless_mode"], true, "{name}");
    }
    for name in IDENTITY_EVENTS {
        assert!(
            !seen[name]
                .properties()
                .contains_key("$process_person_profile"),
            "{} got the super property",
            name
        );
    }
    assert_eq!(
        seen["ordinary"].properties()["$process_person_profile"],
        false
    );
}

#[test]
fn super_person_processing_option_reaches_only_personless_identity_events() {
    let (options, seen) = recording(
        ClientOptionsBuilder::default()
            .super_options(map([("process_person_profile", json!(false))])),
    );

    run!({
        let client = wait!(posthog::client(options));
        client.capture(Event::new("ordinary", "user-1"));
        client.alias("anon-1", "user-1");
        client.group_identify("company", "acme", json!({})).unwrap();
        for name in ["$identify", "$merge_dangerously", "$set", "$set_once"] {
            client.capture(Event::new(name, "user-1"));
        }
        wait!(client.flush());
    });

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen["ordinary"].options()["process_person_profile"], false);
        for name in IDENTITY_EVENTS {
            assert_eq!(
                seen[name].options()["process_person_profile"],
                true,
                "{name}"
            );
        }
    }

    let (options, seen) = recording(
        ClientOptionsBuilder::default()
            .super_options(map([("process_person_profile", json!(true))])),
    );

    run!({
        let client = wait!(posthog::client(options));
        client.capture(Event::new_anon("anonymous"));
        client.capture(Event::new_anon("$set"));
        wait!(client.flush());
    });

    // The SDK generated both distinct IDs, so the configured option replaces the
    // personless default on the identity event too.
    let seen = seen.lock().unwrap();
    assert_eq!(seen["anonymous"].options()["process_person_profile"], true);
    assert_eq!(seen["$set"].options()["process_person_profile"], true);
}

#[test]
fn super_values_fill_only_what_the_event_leaves_unset() {
    let (options, seen) = recording(
        ClientOptionsBuilder::default()
            .super_properties(map([
                ("plan", json!("free")),
                ("$set", json!({"tier": "gold", "source": "default"})),
                ("$set_once", json!({"first": "default"})),
                ("$groups", json!({"company": "default", "project": "web"})),
                ("$group_set", json!({"tier": "gold", "name": "default"})),
            ]))
            .super_options(map([
                ("cookieless_mode", json!(true)),
                ("product_tour_id", json!("default")),
            ])),
    );

    run!({
        let client = wait!(posthog::client(options));
        let mut event = Event::new("filled", "user-1");
        event.insert_prop("plan", Value::Null).unwrap();
        event
            .insert_prop("$set", json!({"source": "call"}))
            .unwrap();
        event
            .insert_prop("$set_once", json!({"second": "call"}))
            .unwrap();
        event.add_group("company", "acme");
        event.insert_option("cookieless_mode", Value::Null).unwrap();
        event.insert_option("product_tour_id", "call").unwrap();
        client.capture(event);
        client
            .group_identify("company", "acme", json!({"name": "Acme"}))
            .unwrap();
        wait!(client.flush());
    });

    let seen = seen.lock().unwrap();
    let props = seen["filled"].properties();
    assert_eq!(props["plan"], Value::Null);
    assert_eq!(props["$set"], json!({"tier": "gold", "source": "call"}));
    assert_eq!(
        props["$set_once"],
        json!({"first": "default", "second": "call"})
    );
    assert_eq!(
        props["$groups"],
        json!({"company": "acme", "project": "web"})
    );
    assert_eq!(seen["filled"].options()["cookieless_mode"], true);
    assert_eq!(seen["filled"].options()["product_tour_id"], "call");
    assert_eq!(
        seen["$groupidentify"].properties()["$group_set"],
        json!({"tier": "gold", "name": "Acme"})
    );
}

fn sent_without_region(req: &HttpMockRequest) -> bool {
    let body: Value = serde_json::from_slice(req.body_ref()).unwrap_or_default();
    let event = &body["batch"][0];
    event["properties"]["environment"] == "production"
        && event["properties"].get("region").is_none()
        && event["properties"].get("$process_person_profile").is_none()
        && event["options"]["process_person_profile"] == false
        && event["options"]["cookieless_mode"] == true
}

#[test]
fn before_send_has_the_final_say_and_legacy_super_properties_are_hoisted() {
    let uuid = uuid::Uuid::from_u128(1);
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/i/v1/analytics/events")
            .is_true(sent_without_region);
        then.status(200)
            .json_body(json!({"results": {uuid.to_string(): {"result": "ok"}}}));
    });
    let options = ClientOptionsBuilder::default()
        .api_key("phc_test".to_string())
        .host(server.base_url())
        .max_capture_attempts(1u32)
        .super_properties(map([
            ("environment", json!("production")),
            ("region", json!("us")),
            ("$process_person_profile", json!(false)),
        ]))
        .super_options(map([("cookieless_mode", json!(true))]))
        .before_send(|mut event: Event| {
            assert_eq!(event.remove_prop("region"), Some(json!("us")));
            Some(event)
        })
        .build()
        .unwrap();

    run!({
        let client = wait!(posthog::client(options));
        let mut event = Event::new("sent", "user-1");
        event.set_uuid(uuid);
        let summary = wait!(client.capture_immediate(event)).unwrap();
        assert_eq!(summary.submitted(), 1);
        assert!(summary.all_persisted());
    });

    mock.assert();
}

#[cfg(feature = "error-tracking")]
#[test]
fn super_trace_ids_turn_off_the_trace_context_provider() {
    for super_properties in [
        map([("$trace_id", json!("super")), ("$span_id", json!("span"))]),
        // Never pairs one configured ID with the provider's other ID.
        map([("$trace_id", json!("super"))]),
        map([("$span_id", json!("span"))]),
    ] {
        let (options, seen) = recording(
            ClientOptionsBuilder::default()
                .error_tracking(
                    posthog::ErrorTrackingOptionsBuilder::default()
                        .trace_context_provider(|| {
                            Some(posthog::TraceContext::new("provider", "provider"))
                        })
                        .build()
                        .unwrap(),
                )
                .super_properties(super_properties.clone()),
        );

        run!({
            let client = wait!(posthog::client(options));
            let error = std::io::Error::other("boom");
            wait!(client.capture_exception(&error)).unwrap();
            wait!(client.flush());
            {
                let seen = seen.lock().unwrap();
                let props = seen["$exception"].properties();
                for key in ["$trace_id", "$span_id"] {
                    assert_eq!(props.get(key), super_properties.get(key), "{key}");
                }
            }

            // An explicit trace context on the call wins over both.
            let explicit =
                posthog::CaptureExceptionOptions::new().trace_context("explicit", "explicit");
            wait!(client.capture_exception_with(&error, explicit)).unwrap();
            wait!(client.flush());
        });

        let seen = seen.lock().unwrap();
        let props = seen["$exception"].properties();
        assert_eq!(props["$trace_id"], "explicit");
        assert_eq!(props["$span_id"], "explicit");
    }
}

#[cfg(feature = "async-client")]
#[tokio::test]
async fn super_values_lose_to_the_event_and_the_request_context() {
    let (options, seen) = sdk_default_overrides("http://127.0.0.1:9".to_string());
    let client = posthog::client(options).await;
    let context = posthog::RequestContext::new()
        .property("region", "eu")
        .unwrap()
        .property("$is_server", true)
        .unwrap()
        .option("cookieless_mode", false)
        .unwrap();

    context
        .scope(async {
            client.capture(Event::new("from_context", "user-1"));
            let mut event = Event::new("from_event", "user-1");
            event.insert_prop("region", "ap").unwrap();
            event.insert_option("cookieless_mode", "call").unwrap();
            client.capture(event);
        })
        .await;
    client.flush().await;

    let seen = seen.lock().unwrap();
    let from_context = &seen["from_context"];
    assert_eq!(from_context.properties()["environment"], "production");
    assert_eq!(from_context.properties()["region"], "eu");
    assert_eq!(from_context.properties()["$is_server"], true);
    assert_eq!(from_context.options()["cookieless_mode"], false);
    assert_eq!(seen["from_event"].properties()["region"], "ap");
    assert_eq!(seen["from_event"].options()["cookieless_mode"], "call");
}
