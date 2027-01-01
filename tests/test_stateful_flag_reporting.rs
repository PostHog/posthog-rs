#![cfg(feature = "stateful")]

use httpmock::{Method::POST, MockServer};

mod stateful_support;
use posthog::stateful::{Client, Config, DeliveryOutcome, Persistence, PersonProfiles};
use posthog::{Event, FlagValue};
use serde_json::{json, Value};
use stateful_support::accept_all;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc, Mutex, Weak,
};
use std::time::Duration;

fn config(server: &MockServer) -> Config {
    let mut c = Config::new("phc_test");
    c.host = server.base_url();
    c.persistence = Persistence::Memory;
    c.preload_feature_flags = false;
    c.bootstrap_anonymous_id = Some("device".into());
    c.bootstrap_feature_flags = Some(HashMap::from([
        ("a".into(), FlagValue::Boolean(true)),
        ("b".into(), FlagValue::String("blue".into())),
    ]));
    c.bootstrap_feature_flag_payloads = Some(HashMap::from([
        ("a".into(), Value::Null),
        ("b".into(), json!({"nested":null})),
    ]));
    c.capture_compression = None;
    c.flush_at = 1000;
    c.flush_interval = Duration::from_secs(3600);
    c.shutdown_timeout = Duration::from_secs(1);
    c
}

fn complete(client: &Client, action: impl FnOnce()) {
    let (tx, rx) = mpsc::channel();
    let subscription = client.on_feature_flags(move |_| {
        let _ = tx.send(());
    });
    while rx.try_recv().is_ok() {}
    action();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("flags completion");
    subscription.unsubscribe();
}

fn reload(client: &Client) {
    complete(client, || client.reload_feature_flags());
}

fn accept(server: &MockServer) {
    server.mock(|when, then| {
        when.path("/i/v1/analytics/events");
        then.respond_with(accept_all);
    });
}

fn observe(c: &mut Config) -> Arc<Mutex<Vec<Event>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    c.before_send(move |event| {
        seen.lock().unwrap().push(event.clone());
        Some(event)
    });
    events
}

#[test]
fn reports_are_not_restored_from_the_persistent_flag_cache() {
    let server = MockServer::start();
    accept(&server);
    let directory = std::env::temp_dir().join(format!("posthog-reports-{}", uuid::Uuid::now_v7()));
    for restored in [false, true] {
        let mut c = config(&server);
        c.persistence = Persistence::Directory(directory.clone());
        if restored {
            c.bootstrap_feature_flags = None;
            c.bootstrap_feature_flag_payloads = None;
        }
        let events = observe(&mut c);
        let client = Client::init_blocking(c);
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(
            client.shutdown_blocking(None).state,
            posthog::stateful::PersistenceOutcome::Persisted
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(feature = "async-client")]
#[test]
fn runtime_free_async_client_reports_synchronously_from_cached_getters() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let events = observe(&mut c);
    futures::executor::block_on(async {
        let client = Client::init(c).await;
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(events.lock().unwrap().len(), 1);
        client.shutdown(None).await;
    });
}

#[test]
fn defaults_overrides_and_consent_share_accepted_dedup() {
    for default in [false, true] {
        let server = MockServer::start();
        accept(&server);
        let mut c = config(&server);
        assert!(c.send_feature_flag_event);
        c.send_feature_flag_event = default;
        c.person_profiles = PersonProfiles::Never;
        let events = observe(&mut c);
        let client = Client::init_blocking(c);
        assert_eq!(
            client
                .feature_flag("a")
                .send_event(false)
                .get()
                .map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(client.feature_flag("missing").send_event(false).get(), None);
        assert!(events.lock().unwrap().is_empty());
        let result = client.feature_flag("a").get().unwrap();
        assert!(result.enabled);
        assert_eq!(result.variant, None);
        assert_eq!(result.payload, Some(Value::Null));
        assert_eq!(events.lock().unwrap().len(), usize::from(default));
        assert_eq!(
            client
                .feature_flag("a")
                .send_event(true)
                .get()
                .map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(
            client
                .feature_flag("a")
                .send_event(true)
                .get()
                .map(|flag| flag.enabled),
            Some(true)
        );
        assert_eq!(events.lock().unwrap().len(), 1);
        client.opt_out();
        assert_eq!(
            client
                .feature_flag("b")
                .send_event(true)
                .get()
                .and_then(|flag| flag.variant),
            Some("blue".into())
        );
        assert_eq!(events.lock().unwrap().len(), 1);
        client.opt_in();
        assert_eq!(
            client
                .feature_flag("b")
                .send_event(true)
                .get()
                .and_then(|flag| flag.variant),
            Some("blue".into())
        );
        assert_eq!(events.lock().unwrap().len(), 2);
        assert!(!client.is_session_active());
        client.shutdown_blocking(None);
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            None
        );
        assert_eq!(client.feature_flag("a").get(), None);
    }
}

#[test]
fn minimization_is_pinned_and_final_after_hooks_with_wire_options_preserved() {
    for gate in [false, true] {
        for experiment in [None, Some(false), Some(true)] {
            let server = MockServer::start();
            let minimal = gate && experiment == Some(false);
            let mut metadata = json!({"id":12,"version":3,"payload":"{\"nested\":null}"});
            if let Some(experiment) = experiment {
                metadata["has_experiment"] = json!(experiment);
            }
            let flags = server.mock(|when, then| {
            when.path("/flags/");
            then.status(200).json_body(json!({"flags":{"flag":{"key":"flag","enabled":false,"variant":"ignored", "metadata":metadata}},
                "requestId":"request-a","evaluatedAt":123,"minimalFlagCalledEvents":gate}));
        });
            let id = uuid::Uuid::now_v7();
            let wire = server.mock(|when, then| {
                let when = when
                    .method(POST)
                    .path("/i/v1/analytics/events")
                    .body_includes("\"event\":\"$feature_flag_called\"")
                    .body_includes("\"$feature_flag_response\":false")
                    .body_includes("\"$feature_flag_request_id\":\"request-a\"")
                    .body_includes("\"$feature_flag_id\":12")
                    .body_includes("\"process_person_profile\":false")
                    .body_includes("\"session_id\":");
                let when = when.body_excludes("$feature_flag_payload");
                if minimal {
                    when.body_excludes("private-super")
                        .body_excludes("hook-private");
                } else {
                    when.body_includes("private-super")
                        .body_includes("hook-private");
                }
                then.status(200)
                    .json_body(json!({"results":{(id.to_string()):{"result":"ok"}}}));
            });
            let mut c = config(&server);
            c.bootstrap_feature_flags = None;
            let hooks = Arc::new(AtomicUsize::new(0));
            let seen = hooks.clone();
            c.before_send(move |mut event| {
                assert_eq!(event.properties()["private-super"], true);
                seen.fetch_add(1, Ordering::SeqCst);
                event.insert_prop("hook-private", json!(true)).unwrap();
                event.set_uuid(id);
                Some(event)
            });
            let client = Client::init_blocking(c);
            client.register(HashMap::from([("private-super".into(), json!(true))]));
            client.start_session();
            assert!(client.is_session_active());
            let session = client.get_session_id();
            reload(&client);
            let result = client.feature_flag("flag").get().unwrap();
            assert!(!result.enabled);
            assert_eq!(result.variant, None);
            assert_eq!(result.payload, Some(json!({"nested":null})));
            assert_eq!(
                client.feature_flag("flag").get().map(|flag| flag.enabled),
                Some(false)
            );
            assert_eq!(
                client.feature_flag("flag").get().map(|flag| flag.enabled),
                Some(false)
            );
            assert!(client.is_session_active());
            assert_eq!(client.get_session_id(), session);
            client.flush_blocking();
            flags.assert_calls(1);
            wire.assert_calls(1);
            assert_eq!(hooks.load(Ordering::SeqCst), 1);
        }
    }
}

#[test]
fn minimized_first_session_event_preserves_exact_registered_attribution() {
    const ATTRIBUTION: &[&str] = &[
        "$referring_domain",
        "utm_source",
        "utm_medium",
        "utm_campaign",
        "utm_content",
        "utm_term",
        "gad_source",
        "mc_cid",
        "gclid",
        "gclsrc",
        "dclid",
        "gbraid",
        "wbraid",
        "fbclid",
        "msclkid",
        "twclid",
        "li_fat_id",
        "igshid",
        "ttclid",
        "rdt_cid",
        "epik",
        "qclid",
        "sccid",
        "oppref",
        "bfcid",
        "irclid",
        "_kx",
    ];
    let server = MockServer::start();
    server.mock(|when, then| {
        when.path("/flags/");
        then.status(200)
            .json_body(json!({"minimalFlagCalledEvents":true,
            "flags":{"a":{"key":"a","enabled":true,"metadata":{"id":1,"version":1,"has_experiment":false}}}}));
    });
    let (tx, rx) = mpsc::channel();
    let wire = server.mock(|when, then| {
        when.path("/i/v1/analytics/events");
        then.respond_with(move |request| {
            tx.send(serde_json::from_slice::<Value>(&request.body().to_vec()).unwrap())
                .unwrap();
            http::Response::builder()
                .status(200)
                .body(r#"{"results":{}}"#.to_owned())
                .unwrap()
                .into()
        });
    });
    let mut c = config(&server);
    c.bootstrap_feature_flags = None;
    c.before_send(|event| {
        assert_eq!(
            event.properties()["$referrer"],
            "https://example.com/private"
        );
        assert_eq!(event.properties()["utm_source"], "registered-utm_source");
        Some(event)
    });
    let client = Client::init_blocking(c);
    let mut attribution: HashMap<_, _> = ATTRIBUTION
        .iter()
        .map(|key| ((*key).to_owned(), json!(format!("registered-{key}"))))
        .collect();
    attribution.insert("$referrer".into(), json!("https://example.com/private"));
    attribution.insert("utm_private".into(), json!("private"));
    attribution.insert("private-super".into(), json!("private"));
    client.register(attribution);
    client.start_session();
    let session = client.get_session_id().unwrap();
    reload(&client);
    assert!(client.feature_flag("a").get().unwrap().enabled);
    client.flush_blocking();
    let body = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let batch = body["batch"].as_array().unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0]["event"], "$feature_flag_called");
    assert_eq!(batch[0]["session_id"], session.to_string());
    let props = batch[0]["properties"].as_object().unwrap();
    for key in ATTRIBUTION {
        assert_eq!(props[*key], format!("registered-{key}"));
    }
    for key in ["$referrer", "utm_private", "private-super"] {
        assert!(!props.contains_key(key));
    }
    wire.assert_calls(1);
    client.shutdown_blocking(None);
}

#[test]
fn dropped_and_panicking_hooks_release_reservations() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    c.before_send(move |event| match seen.fetch_add(1, Ordering::SeqCst) {
        0 => panic!("test hook failure"),
        1 => None,
        _ => Some(event),
    });
    let client = Client::init_blocking(c);
    for _ in 0..4 {
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            Some(true)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn concurrent_duplicate_reads_do_not_wait_for_user_hooks() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let hooks = Arc::new(AtomicUsize::new(0));
    let seen = hooks.clone();
    c.before_send(move |event| {
        seen.fetch_add(1, Ordering::SeqCst);
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Some(event)
    });
    let client = Arc::new(Client::init_blocking(c));
    let first = client.clone();
    let first = std::thread::spawn(move || first.feature_flag("a").get().map(|flag| flag.enabled));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = client.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let second = std::thread::spawn(move || {
        done_tx
            .send(second.feature_flag("a").get().map(|flag| flag.enabled))
            .unwrap()
    });
    let duplicate = done_rx.recv_timeout(Duration::from_secs(1));
    release_tx.send(()).unwrap();
    assert_eq!(first.join().unwrap(), Some(true));
    second.join().unwrap();
    assert_eq!(duplicate.unwrap(), Some(true));
    let _ = client.feature_flag("a").get();
    assert_eq!(hooks.load(Ordering::SeqCst), 1);
}

#[test]
fn reentrant_reads_and_opt_out_keep_return_and_outer_capture_coherent() {
    let server = MockServer::start();
    let wire = server.mock(|when, then| {
        when.path("/i/v1/analytics/events")
            .body_includes("\"distinct_id\":\"device\"")
            .body_includes("\"$feature_flag\":\"a\"")
            .body_excludes("$feature_flag_payload")
            .body_excludes("$feature_flag_bootstrapped_payload");
        then.status(200).json_body(json!({"results":{}}));
    });
    let mut c = config(&server);
    let weak = Arc::new(Mutex::new(Weak::<Client>::new()));
    let inside = weak.clone();
    let hooks = Arc::new(AtomicUsize::new(0));
    let seen = hooks.clone();
    c.before_send(move |event| {
        let client = inside.lock().unwrap().upgrade().unwrap();
        seen.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            Some(true)
        );
        assert!(client.feature_flag("b").get().is_some());
        client.opt_out();
        Some(event)
    });
    let client = Arc::new(Client::init_blocking(c));
    *weak.lock().unwrap() = Arc::downgrade(&client);
    assert_eq!(
        client.feature_flag("a").get().map(|flag| flag.enabled),
        Some(true)
    );
    assert!(client.is_opt_out());
    client.flush_blocking();
    wire.assert_calls(1);
    client.opt_in();
    let _ = client.feature_flag("a").get();
    assert_eq!(hooks.load(Ordering::SeqCst), 1);
    let _ = client.feature_flag("b").get();
    assert_eq!(hooks.load(Ordering::SeqCst), 2);
}

#[test]
fn flag_called_event_sends_caller_supplied_payload_properties_unchanged() {
    let server = MockServer::start();
    let wire = server.mock(|when, then| {
        when.path("/i/v1/analytics/events")
            .body_includes("\"$feature_flag\":\"b\"")
            .body_includes("\"$feature_flag_payload\":null")
            .body_includes("\"$feature_flag_bootstrapped_payload\":{\"nested\":null}");
        then.status(200).json_body(json!({"results":{}}));
    });
    let mut c = config(&server);
    c.before_send(|mut event| {
        event
            .insert_prop("$feature_flag_payload", Value::Null)
            .unwrap();
        event
            .insert_prop("$feature_flag_bootstrapped_payload", json!({"nested":null}))
            .unwrap();
        Some(event)
    });
    let client = Client::init_blocking(c);
    assert_eq!(
        client.feature_flag("b").get().and_then(|flag| flag.payload),
        Some(json!({"nested":null}))
    );
    client.flush_blocking();
    wire.assert_calls(1);
    client.shutdown_blocking(None);
}

#[test]
fn partial_reload_preserves_per_record_metadata_and_ends_bootstrap_globally() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    let before = client.feature_flag("a").get().unwrap();
    client.set_person_properties_for_flags(HashMap::from([("plan".into(), json!("pro"))]), false);
    let flags = server.mock(|when, then| {
        when.path("/flags/"); then.status(200).json_body(json!({"featureFlags":{"b":false},"requestId":"partial","errorsWhileComputingFlags":true}));
    });
    reload(&client);
    let retained = client.feature_flag("a").get().unwrap();
    let current = client.feature_flag("b").get().unwrap();
    assert_eq!(retained, before);
    assert!(!current.enabled);
    assert_eq!(current.payload, None);
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].properties()["$used_bootstrap_value"], true);
    assert_eq!(events[1].properties()["$used_bootstrap_value"], false);
    assert_eq!(
        events[1].properties()["$feature_flag_request_id"],
        "partial"
    );
    flags.assert_calls(1);
}

#[test]
fn dedup_survives_reload_group_and_targeting_updates_until_identity_changes() {
    let server = MockServer::start();
    accept(&server);
    let mut response = server.mock(|when, then| {
        when.path("/flags/");
        then.status(200)
            .json_body(json!({"featureFlags":{"a":true}}));
    });
    let mut c = config(&server);
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    let reports = || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_name() == "$feature_flag_called")
            .count()
    };
    let read = || client.feature_flag("a").get().unwrap();
    read();
    reload(&client);
    read();
    assert_eq!(reports(), 1);
    client.identify("device"); // Same-ID promotion does not reset reports.
    complete(&client, || client.group(("company", "acme")));
    read();
    client.set_person_properties_for_flags(HashMap::from([("plan".into(), json!("pro"))]), false);
    client.set_group_properties_for_flags(
        "company",
        HashMap::from([("tier".into(), json!(2))]),
        false,
    );
    reload(&client);
    read();
    assert_eq!(reports(), 1);
    response.delete();
    for (status, body) in [
        (400, json!({})),
        (
            200,
            json!({"featureFlags":{},"errorsWhileComputingFlags":true}),
        ),
        (
            200,
            json!({"flags":{"a":{"key":"a","enabled":true,"metadata":{"id":42,"version":2,"payload":"123"}}},"requestId":"metadata"}),
        ),
    ] {
        let mut response = server.mock(|when, then| {
            when.path("/flags/");
            then.status(status).json_body(body);
        });
        reload(&client);
        read();
        assert_eq!(reports(), 1);
        response.delete();
    }
    for (value, expected) in [(json!(false), 2), (json!("true"), 3), (json!(true), 3)] {
        let mut response = server.mock(|when, then| {
            when.path("/flags/");
            then.status(200)
                .json_body(json!({"featureFlags":{"a":value}}));
        });
        reload(&client);
        read();
        read();
        assert_eq!(reports(), expected);
        response.delete();
    }
    server.mock(|when, then| {
        when.path("/flags/");
        then.status(200)
            .json_body(json!({"featureFlags":{"a":true}}));
    });
    complete(&client, || client.reset());
    complete(&client, || client.identify("person"));
    read();
    assert_eq!(reports(), 4);
    complete(&client, || client.reset());
    read();
    assert_eq!(reports(), 5);
    client.shutdown_blocking(None);
}

#[test]
fn reservations_finish_across_reload_for_both_accepted_and_dropped_captures() {
    for accepted in [false, true] {
        let server = MockServer::start();
        accept(&server);
        server.mock(|when, then| {
            when.path("/flags/");
            then.status(200)
                .json_body(json!({"featureFlags":{"a":true}}));
        });
        let mut c = config(&server);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        c.before_send(move |event| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                accepted.then_some(event)
            } else {
                Some(event)
            }
        });
        let client = Arc::new(Client::init_blocking(c));
        let reading = client.clone();
        let reader = std::thread::spawn(move || reading.feature_flag("a").get().unwrap());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        reload(&client);
        client
            .set_person_properties_for_flags(HashMap::from([("plan".into(), json!("pro"))]), false);
        release_tx.send(()).unwrap();
        assert!(reader.join().unwrap().enabled);
        let _ = client.feature_flag("a").get();
        let _ = client.feature_flag("a").get();
        assert_eq!(calls.load(Ordering::SeqCst), if accepted { 1 } else { 2 });
        client.shutdown_blocking(None);
    }
}

#[test]
fn reset_or_shutdown_from_hook_does_not_deadlock_or_replace_returned_result() {
    for close in [false, true] {
        let server = MockServer::start();
        accept(&server);
        server.mock(|when, then| {
            when.path("/flags/");
            then.status(200).json_body(json!({"featureFlags":{}}));
        });
        let mut c = config(&server);
        let weak = Arc::new(Mutex::new(Weak::<Client>::new()));
        let inside = weak.clone();
        c.before_send(move |event| {
            let client = inside.lock().unwrap().upgrade().unwrap();
            if close {
                assert_eq!(
                    client.shutdown_blocking(None).delivery,
                    DeliveryOutcome::Deferred
                );
            } else {
                client.reset();
            }
            Some(event)
        });
        let client = Arc::new(Client::init_blocking(c));
        *weak.lock().unwrap() = Arc::downgrade(&client);
        let result = client.feature_flag("a").get().unwrap();
        assert!(result.enabled);
        assert_eq!(
            client.feature_flag("a").get().map(|flag| flag.enabled),
            None
        );
    }
}

#[test]
fn missing_flag_reads_report_a_null_response_once() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    assert_eq!(client.feature_flag("missing").get(), None);
    assert_eq!(client.feature_flag("missing").get(), None);
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].event_name(), "$feature_flag_called");
    assert_eq!(seen[0].properties()["$feature_flag"], "missing");
    assert_eq!(seen[0].properties()["$feature_flag_response"], Value::Null);
    drop(seen);
    client.shutdown_blocking(None);
}

#[test]
fn lookup_shortcuts_report_access_but_payload_reads_only_when_asked() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    let reported = || -> Vec<Value> {
        events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.properties()["$feature_flag"].clone())
            .collect()
    };
    assert_eq!(
        client.feature_flag("b").payload(),
        Some(json!({"nested":null}))
    );
    assert!(reported().is_empty());
    assert!(client.feature_flag("a").is_enabled());
    assert_eq!(
        client.feature_flag("b").value(),
        Some(FlagValue::String("blue".into()))
    );
    assert_eq!(reported(), vec![json!("a"), json!("b")]);
    let _ = client.feature_flag("missing").send_event(true).payload();
    assert_eq!(reported().last(), Some(&json!("missing")));
    client.shutdown_blocking(None);
}

#[test]
fn a_failed_flag_reports_evaluation_failed_and_a_healthy_sibling_does_not() {
    let server = MockServer::start();
    accept(&server);
    server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200).json_body(json!({"flags": {
            "checkout": {"key": "checkout", "enabled": false, "failed": true},
            "beta-ui": {"key": "beta-ui", "enabled": false}
        }}));
    });
    let mut c = config(&server);
    c.bootstrap_feature_flags = None;
    c.bootstrap_feature_flag_payloads = None;
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    reload(&client);
    assert_eq!(client.feature_flag("checkout").get(), None);
    assert!(client.feature_flag("beta-ui").get().is_some());
    let events = events.lock().unwrap();
    let error = |key: &str| {
        let event = events
            .iter()
            .find(|event| event.properties()["$feature_flag"] == key)
            .unwrap();
        event.properties().get("$feature_flag_error").cloned()
    };
    assert_eq!(error("checkout"), Some(json!("evaluation_failed")));
    assert_eq!(error("beta-ui"), None);
    let checkout = events
        .iter()
        .find(|event| event.properties()["$feature_flag"] == "checkout")
        .unwrap();
    assert_eq!(checkout.properties()["$feature_flag_response"], Value::Null);
}

// sdk-specs feature-flag-called-tracker "Failed flag diagnostics coexist with
// response-wide errors". As posthog-ios and posthog-android do, the latest
// response's errorsWhileComputingFlags applies to every read, including a
// failed key, a missing key and a record kept from an earlier response.
#[test]
fn response_wide_errors_are_reported_with_failed_missing_and_retained_flags() {
    let server = MockServer::start();
    accept(&server);
    let mut c = config(&server);
    c.bootstrap_feature_flags = None;
    c.bootstrap_feature_flag_payloads = None;
    let events = observe(&mut c);
    let client = Client::init_blocking(c);
    let mut full = server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200)
            .json_body(json!({"flags": {"kept": {"key": "kept", "enabled": true}}}));
    });
    reload(&client);
    full.delete();
    server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200).json_body(json!({
            "errorsWhileComputingFlags": true,
            "flags": {"checkout": {"key": "checkout", "enabled": false, "failed": true}}
        }));
    });
    reload(&client);
    assert_eq!(client.feature_flag("checkout").get(), None);
    assert_eq!(client.feature_flag("absent").get(), None);
    assert!(client.feature_flag("kept").is_enabled());
    let events = events.lock().unwrap();
    let error = |key: &str| {
        let event = events
            .iter()
            .find(|event| event.properties()["$feature_flag"] == key)
            .unwrap();
        event.properties().get("$feature_flag_error").cloned()
    };
    assert_eq!(
        error("checkout"),
        Some(json!("errors_while_computing_flags,evaluation_failed"))
    );
    assert_eq!(
        error("absent"),
        Some(json!("errors_while_computing_flags,flag_missing"))
    );
    assert_eq!(error("kept"), Some(json!("errors_while_computing_flags")));
}
