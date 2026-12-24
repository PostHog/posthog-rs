//! `super_properties` through the public client: which layer wins, on ordinary
//! events and on full and minimized `$feature_flag_called` events.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use httpmock::prelude::*;
use posthog::{ClientOptions, ClientOptionsBuilder, EvaluateFlagsOptions, Event};
use serde_json::{json, Value};

type Seen = Arc<Mutex<HashMap<String, HashMap<String, Value>>>>;

/// Options whose super properties set the two values the SDK also defaults, and
/// a hook that records each event's properties by event name and drops it.
fn recording_options(host: String) -> (ClientOptions, Seen) {
    let seen = Seen::default();
    let recorded = Arc::clone(&seen);
    let options = ClientOptionsBuilder::default()
        .api_key("phc_test".to_string())
        .host(host)
        .disable_geoip(true)
        .super_properties(HashMap::from([
            ("environment".to_string(), json!("production")),
            ("region".to_string(), json!("us")),
            ("$is_server".to_string(), json!(false)),
            ("$geoip_disable".to_string(), json!(false)),
        ]))
        .before_send(move |event: Event| {
            recorded
                .lock()
                .unwrap()
                .insert(event.event_name().to_string(), event.properties().clone());
            None
        })
        .build()
        .unwrap();
    (options, seen)
}

/// Captures an ordinary event, reads one flag, and returns what the hook saw.
fn capture_and_read_flag(minimal: bool) -> HashMap<String, HashMap<String, Value>> {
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
    let (options, seen) = recording_options(server.base_url());

    #[cfg(feature = "async-client")]
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = posthog::client(options).await;
        client.capture(Event::new("ordinary", "user-1"));
        let flags = client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .await
            .unwrap();
        assert!(flags.is_enabled("plain"));
        client.flush().await;
    });
    #[cfg(not(feature = "async-client"))]
    {
        let client = posthog::client(options);
        client.capture(Event::new("ordinary", "user-1"));
        let flags = client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .unwrap();
        assert!(flags.is_enabled("plain"));
        client.flush();
    }

    let seen = seen.lock().unwrap().clone();
    seen
}

#[test]
fn super_properties_win_over_sdk_defaults_on_flag_called_events() {
    for minimal in [false, true] {
        let seen = capture_and_read_flag(minimal);

        for name in ["ordinary", "$feature_flag_called"] {
            let props = &seen[name];
            assert_eq!(props["$is_server"], false, "{name}, minimal {minimal}");
            assert_eq!(props["$geoip_disable"], false, "{name}, minimal {minimal}");
        }
        assert_eq!(seen["ordinary"]["environment"], "production");
        // The minimal allowlist strips a super property it doesn't name.
        assert_eq!(
            seen["$feature_flag_called"].get("environment"),
            (!minimal).then(|| json!("production")).as_ref(),
            "minimal {minimal}"
        );
    }
}

#[cfg(feature = "async-client")]
#[tokio::test]
async fn super_properties_lose_to_the_event_and_the_request_context() {
    let (options, seen) = recording_options("http://127.0.0.1:9".to_string());
    let client = posthog::client(options).await;
    let context = posthog::RequestContext::new()
        .property("region", "eu")
        .unwrap()
        .property("$is_server", true)
        .unwrap();

    context
        .scope(async {
            client.capture(Event::new("from_context", "user-1"));
            let mut event = Event::new("from_event", "user-1");
            event.insert_prop("region", "ap").unwrap();
            client.capture(event);
        })
        .await;
    client.flush().await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen["from_context"]["environment"], "production");
    assert_eq!(seen["from_context"]["region"], "eu");
    assert_eq!(seen["from_context"]["$is_server"], true);
    assert_eq!(seen["from_event"]["region"], "ap");
}
