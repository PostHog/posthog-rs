use super::*;
use crate::client::transport::{Admission, TransportHandle};
use crate::client::ClientOptionsBuilder;
use httpmock::{Method::POST, MockServer};
use serde_json::json;
use std::sync::mpsc;
use std::thread;

const WAIT: Duration = Duration::from_secs(5);

fn wire(name: &str) -> crate::capture_event::CaptureEvent {
    crate::capture_event::CaptureEvent::from_event(&crate::Event::new(name, "user"))
}

fn options(host: String) -> ClientOptions {
    ClientOptionsBuilder::default()
        .api_key("phc_test".to_string())
        .host(host)
        .flush_at(100usize)
        .flush_interval_ms(60_000u64)
        .feature_flags_request_max_retries(0u32)
        .feature_flags_request_timeout_seconds(1u64)
        .shutdown_timeout_ms(1000u64)
        .build()
        .unwrap()
}

fn response(payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "flags":{"checkout":{"key":"checkout","enabled":true,"variant":"blue",
            "metadata":{"id":12,"version":3,"payload":payload,"has_experiment":false}}},
        "requestId":"request-a","evaluatedAt":123,"minimalFlagCalledEvents":true,
        "errorsWhileComputingFlags":true
    }))
    .unwrap()
}

#[test]
fn v2_payloads_decode_once_with_reporting_metadata() {
    for (raw, expected) in [
        ("null", Value::Null),
        ("false", json!(false)),
        ("0", json!(0)),
        ("\"123\"", json!("123")),
        ("\"true\"", json!("true")),
        ("\"\"", json!("")),
        ("[1,null]", json!([1, null])),
        ("{\"a\":null}", json!({"a":null})),
    ] {
        let loaded = decode(&response(json!(raw))).unwrap();
        let record = &loaded.records["checkout"];
        assert_eq!(record.payload, Some(expected));
        assert_eq!(record.variant.as_deref(), Some("blue"));
        assert_eq!(
            (record.id, record.version, record.has_experiment),
            (Some(12), Some(3), Some(false))
        );
        assert!(record.minimal_flag_called_events);
        assert!(loaded.partial);
        assert!(!loaded.invalid_payloads);
        assert_eq!(loaded.request_id.as_deref(), Some("request-a"));
        assert_eq!(loaded.evaluated_at, Some(123));
    }
}

#[test]
fn malformed_wire_payload_is_absent_in_both_response_formats() {
    for raw in ["", "invalid sensitive data", "{broken"] {
        for bytes in [
            response(json!(raw)),
            serde_json::to_vec(&json!({"featureFlags":{"checkout":true},
                "featureFlagPayloads":{"checkout":raw}}))
            .unwrap(),
        ] {
            let loaded = decode(&bytes).unwrap();
            assert!(loaded.invalid_payloads);
            assert_eq!(loaded.records["checkout"].payload, None);
            assert!(loaded.records["checkout"].enabled);
        }
    }
}

#[test]
fn legacy_wire_payloads_decode_once_without_synthetic_metadata() {
    for (value, expected) in [
        (json!("null"), Value::Null),
        (json!("false"), json!(false)),
        (json!("0"), json!(0)),
        (json!("\"123\""), json!("123")),
        (json!("\"true\""), json!("true")),
        (json!("\"\""), json!("")),
        (json!("[1,null]"), json!([1, null])),
        (json!("{\"a\":null}"), json!({"a":null})),
        (Value::Null, Value::Null),
        (json!(false), json!(false)),
        (json!(0), json!(0)),
        (json!([1, null]), json!([1, null])),
        (json!({"a":null}), json!({"a":null})),
    ] {
        let loaded = decode(
            &serde_json::to_vec(&json!({
                "featureFlags":{"checkout":false},
                "featureFlagPayloads":{"checkout":value}
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(loaded.records["checkout"].payload, Some(expected));
        assert_eq!(loaded.records["checkout"].id, None);
        assert_eq!(loaded.records["checkout"].version, None);
        assert!(!loaded.records["checkout"].enabled);
        assert!(!loaded.invalid_payloads);
    }
}

#[test]
fn failed_v2_evaluations_are_not_successful_false_records() {
    for partial in [Some(true), Some(false), None] {
        let mut response = json!({"flags":{
            "failed":{"key":"failed","enabled":false,"failed":true},
            "disabled":{"key":"disabled","enabled":false,"failed":false},
            "enabled":{"key":"enabled","enabled":true}
        }});
        if let Some(partial) = partial {
            response["errorsWhileComputingFlags"] = json!(partial);
        }
        let loaded = decode(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert!(
            !loaded.records.contains_key("failed"),
            "failed evaluation must not produce a record"
        );
        assert!(!loaded.records["disabled"].enabled);
        assert!(loaded.records["enabled"].enabled);
        assert_eq!(loaded.partial, partial.unwrap_or(false));
    }
}

#[test]
fn legacy_envelope_preserves_partial_request_and_reporting_metadata() {
    let loaded = decode(
        &serde_json::to_vec(&json!({
            "featureFlags":{"checkout":false},
            "featureFlagPayloads":{"checkout":"123"},
            "errorsWhileComputingFlags":true,"requestId":"legacy-request",
            "evaluatedAt":456,"minimalFlagCalledEvents":true
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        loaded.partial,
        "legacy envelope must retain partial-result semantics"
    );
    assert_eq!(loaded.request_id.as_deref(), Some("legacy-request"));
    assert_eq!(loaded.evaluated_at, Some(456));
    assert!(loaded.records["checkout"].minimal_flag_called_events);
    assert_eq!(loaded.records["checkout"].payload, Some(json!(123)));
    assert!(!loaded.records["checkout"].enabled);
    assert_eq!(loaded.records["checkout"].id, None);
    let historical =
        decode(br#"{"featureFlags":{},"errorsWhileComputingFlags":false,"errors":["failed"]}"#)
            .unwrap();
    assert!(historical.partial);
    assert!(historical.request_id.is_none());
}

#[test]
#[allow(deprecated)]
fn decoder_validates_envelope_before_filtering() {
    for base in [json!({"flags":{}}), json!({"featureFlags":{}})] {
        for (key, bad) in [
            ("errorsWhileComputingFlags", json!("true")),
            ("minimalFlagCalledEvents", Value::Null),
            ("requestId", json!(7)),
            ("evaluatedAt", json!(1.5)),
        ] {
            let mut response = base.clone();
            response[key] = bad;
            assert!(matches!(
                decode(&serde_json::to_vec(&response).unwrap()),
                Err(LoadError::InvalidResponse)
            ));
        }
    }
    let failed_only = decode(br#"{"flags":{"failed":{"failed":true}}}"#).unwrap();
    assert!(!failed_only.partial);
    assert!(failed_only.records.is_empty());
}

#[test]
fn an_unreadable_record_is_disabled_alone_and_reports_an_invalid_response() {
    for unreadable in [
        json!({"key":"broken","enabled":true,"failed":"true"}),
        json!({"key":"broken","value":[]}),
        json!({"key":"broken","value":true,"metadata":{"id":"12"}}),
    ] {
        let response = json!({"flags":{
            "broken":unreadable,
            "healthy":{"key":"healthy","value":"blue"}
        }});
        let loaded = decode(&serde_json::to_vec(&response).unwrap()).unwrap();
        assert!(!loaded.records["broken"].enabled);
        assert_eq!(loaded.records["healthy"].variant.as_deref(), Some("blue"));
        assert!(loaded.failed.is_empty());
        assert!(loaded.invalid_payloads, "the application hears about it");
    }
}

#[test]
fn typed_records_decode_to_the_same_values_as_older_ones() {
    let metadata = |payload: Value| json!({"id":12,"version":3,"payload":payload});
    for (typed, older) in [
        (
            json!({"value":true,"metadata":metadata(json!("\"text\""))}),
            json!({"enabled":true,"metadata":metadata(json!("\"text\""))}),
        ),
        (
            json!({"value":null,"metadata":metadata(Value::Null)}),
            json!({"enabled":false,"metadata":metadata(Value::Null)}),
        ),
        (
            json!({"value":{"a":"1"},"metadata":metadata(Value::Null)}),
            json!({"enabled":true,"metadata":metadata(json!("{\"a\":\"1\"}"))}),
        ),
        (
            json!({"value":1.5,"metadata":metadata(Value::Null)}),
            json!({"enabled":true,"metadata":metadata(json!("1.5"))}),
        ),
    ] {
        let load = |record: Value| {
            let response = json!({"flags":{"flag":record}});
            decode(&serde_json::to_vec(&response).unwrap()).unwrap()
        };
        let (mut typed, mut older) = (load(typed), load(older));
        assert!(!typed.untyped());
        assert!(older.untyped());
        assert!(!typed.invalid_payloads);
        let mut typed = typed.records.remove("flag").unwrap();
        let mut older = older.records.remove("flag").unwrap();
        assert!(typed.record.take().is_some_and(|record| record.typed));
        assert!(older.record.take().is_some_and(|record| !record.typed));
        assert_eq!(typed, older);
    }
}

#[test]
fn decoder_accepts_large_flag_sets() {
    let flags: HashMap<_, _> = (0..20_000)
        .map(|i| {
            (
                format!("key{i}"),
                json!({"key": format!("key{i}"), "enabled": true}),
            )
        })
        .collect();
    let loaded = decode(&serde_json::to_vec(&json!({"flags": flags})).unwrap()).unwrap();
    assert_eq!(loaded.records.len(), 20_000);
}

#[test]
#[allow(deprecated)]
fn decoder_failure_classification() {
    for bytes in [b"{}".as_slice(), b"not json", b"{\"flags\":false}"] {
        assert!(matches!(decode(bytes), Err(LoadError::InvalidResponse)));
    }
    assert!(matches!(
        decode(br#"{"flags":{},"quotaLimited":true}"#),
        Err(LoadError::QuotaLimited)
    ));
    assert!(matches!(
        decode(br#"{"quotaLimited":["feature_flags"]}"#),
        Err(LoadError::QuotaLimited)
    ));
    assert!(matches!(
        decode(br#"{"flags":{},"quotaLimited":[1]}"#),
        Err(LoadError::InvalidResponse)
    ));
    assert!(decode(br#"{"flags":{},"quotaLimited":["recordings"]}"#)
        .unwrap()
        .records
        .is_empty());
    assert!(decode(br#"{"flags":{},"quotaLimited":[]}"#)
        .unwrap()
        .records
        .is_empty());
    assert!(decode(br#"{"flags":{}}"#).unwrap().records.is_empty());
}

#[test]
fn pending_slot_uses_one_token_and_retains_only_latest_task() {
    let slot = Arc::new(Slot::default());
    let closed = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel();
    for id in 0..1000 {
        assert!(slot.enqueue(
            Task::new(&json!({"distinct_id":id.to_string()}), |_| {}),
            &tx,
            &closed
        ));
    }
    assert_eq!(rx.try_iter().count(), 1);
    let pending = slot.0.lock().unwrap();
    assert_eq!(
        pending.task.as_ref().unwrap().distinct_id.as_deref(),
        Some("999")
    );
    drop(pending);
    slot.close();
    assert!(!slot.enqueue(Task::new(&json!({}), |_| {}), &tx, &closed));
    // Closure marks the slot; the request worker owns pending destruction.
    assert!(slot.0.lock().unwrap().task.is_some());
    slot.discard();
    assert!(slot.0.lock().unwrap().task.is_none());
}

#[test]
fn failed_wake_send_releases_pending_task() {
    let slot = Arc::new(Slot::default());
    let closed = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel();
    drop(rx);
    assert!(!slot.enqueue(Task::new(&json!({}), |_| {}), &tx, &closed));
    let pending = slot.0.lock().unwrap();
    assert!(pending.closed);
    assert!(!pending.queued);
    assert!(pending.task.is_none());
}

#[test]
fn request_worker_coalesces_while_busy_and_keeps_event_admission_independent() {
    let server = MockServer::start();
    let flags = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .query_param("v", "4")
            .json_body(json!({"distinct_id":"first"}));
        then.status(200)
            .json_body(json!({"featureFlags":{"ready":true}}));
    });
    let last = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .json_body(json!({"distinct_id":"last-person"}));
        then.status(200).json_body(json!({"flags":{}}));
    });
    let events = server.mock(|when, then| {
        when.method(POST).path(Endpoint::Capture.path());
        then.status(200);
    });
    let handle =
        TransportHandle::spawn_stateful(options(server.base_url()), None, 1024 * 1024).unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    assert!(
        handle.schedule_flags(Task::new(&json!({"distinct_id":"first"}), move |result| {
            assert!(result.is_ok());
            entered_tx
                .send((
                    thread::current().id(),
                    thread::current().name().unwrap().to_owned(),
                ))
                .unwrap();
            release_rx.recv_timeout(WAIT).unwrap();
        }))
    );
    let (callback_thread, callback_name) = entered_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(callback_name, "posthog-requests");
    assert_ne!(Some(callback_thread), handle.worker_id);
    let (done_tx, done_rx) = mpsc::channel();
    for n in 0..1000 {
        let done_tx = done_tx.clone();
        let id = if n == 999 {
            "last-person".to_string()
        } else {
            format!("discarded-{n}")
        };
        assert!(
            handle.schedule_flags(Task::new(&json!({"distinct_id":id}), move |result| {
                done_tx.send((n, result.is_ok())).unwrap();
            }))
        );
    }
    assert_eq!(
        handle.enqueue_prepared(wire("while-flags-busy")),
        Admission::Accepted
    );
    assert_eq!(handle.pending(), 1);
    release_tx.send(()).unwrap();
    assert_eq!(done_rx.recv_timeout(WAIT).unwrap(), (999, true));
    handle.flush_blocking();
    handle.shutdown_blocking();
    flags.assert_calls(1);
    last.assert_calls(1);
    events.assert_calls(1);
    assert!(done_rx.try_recv().is_err());
}

#[test]
fn close_discards_pending_but_allows_active_completion_and_reentrant_shutdown() {
    let server = MockServer::start();
    let flags = server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200).json_body(json!({"flags":{}}));
    });
    let handle =
        Arc::new(TransportHandle::spawn_stateful(options(server.base_url()), None, 4096).unwrap());
    let weak = Arc::downgrade(&handle);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    assert!(handle.schedule_flags(Task::new(&json!({}), move |_| {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(WAIT).unwrap();
        weak.upgrade().unwrap().shutdown_blocking();
        done_tx.send(()).unwrap();
    })));
    entered_rx.recv_timeout(WAIT).unwrap();
    let (pending_tx, pending_rx) = mpsc::channel();
    assert!(handle.schedule_flags(Task::new(&json!({}), move |_| {
        let _ = pending_tx.send(());
    })));
    handle.begin_close();
    assert!(!handle.schedule_flags(Task::new(&json!({}), |_| {})));
    release_tx.send(()).unwrap();
    done_rx.recv_timeout(WAIT).unwrap();
    // begin_close is the split lifecycle primitive; explicitly send its control.
    let (tx, rx) = mpsc::channel();
    handle.send_control(Control::Shutdown(super::super::Completion::Blocking(tx)));
    rx.recv_timeout(WAIT).unwrap();
    handle.join();
    assert!(pending_rx.try_recv().is_err());
    flags.assert_calls(1);
}

#[test]
fn callback_panic_does_not_stop_worker_and_server_lane_has_no_flag_slot() {
    let server = MockServer::start();
    let flags = server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200).json_body(json!({"flags":{}}));
    });
    let handle = TransportHandle::spawn_stateful(options(server.base_url()), None, 4096).unwrap();
    assert!(handle.schedule_flags(Task::new(&json!({}), |_| panic!(
        "controlled completion panic"
    ))));
    handle.request_barrier();
    let (tx, rx) = mpsc::channel();
    assert!(handle.schedule_flags(Task::new(&json!({}), move |result| {
        tx.send(result.is_ok()).unwrap();
    })));
    assert!(rx.recv_timeout(WAIT).unwrap());
    handle.shutdown_blocking();
    flags.assert_calls(2);
    let server_lane = TransportHandle::spawn(options(server.base_url()));
    assert!(!server_lane.schedule_flags(Task::new(&json!({}), |_| {})));
    server_lane.shutdown_blocking();
}

#[test]
#[allow(deprecated)]
fn request_wire_is_exact_and_diagnostics_omit_response_bodies() {
    let server = MockServer::start();
    let payload = json!({"api_key":"phc_test","distinct_id":"person", "$anon_distinct_id":"device", "$device_id":"device",
        "groups":{"company":"a"},"person_properties":{"plan":"pro"},"group_properties":{"company":{"tier":2}},"geoip_disable":true});
    let flags = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .query_param("v", "4")
            .header("content-type", "application/json")
            .json_body(payload.clone());
        then.status(503).body("private server response");
    });
    let (errors_tx, errors_rx) = mpsc::channel();
    let mut settings = options(server.base_url());
    settings
        .on_error
        .push(crate::client::OnErrorHook::new(move |error| {
            errors_tx.send(format!("{error:?}")).unwrap();
        }));
    let handle = TransportHandle::spawn_stateful(settings, None, 4096).unwrap();
    let (tx, rx) = mpsc::channel();
    assert!(handle.schedule_flags(Task::new(&payload, move |result| {
        tx.send(result.err()).unwrap();
    })));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Some(LoadError::Http(503)));
    let diagnostic = errors_rx.recv_timeout(WAIT).unwrap();
    assert!(!diagnostic.contains("private server response"));
    handle.shutdown_blocking();
    flags.assert_calls(1);
}

#[test]
#[allow(deprecated)]
fn flags_retry_policy_reuses_existing_status_rules_and_same_request_body() {
    for (status, attempts) in [(502, 2), (504, 2), (503, 1)] {
        let server = MockServer::start();
        let payload = json!({"distinct_id":"same-person", "groups":{"company":"a"}});
        let flags = server.mock(|when, then| {
            when.method(POST)
                .path("/flags/")
                .query_param("v", "4")
                .json_body(payload.clone());
            then.status(status);
        });
        let mut settings = options(server.base_url());
        settings.feature_flags_request_max_retries = 1;
        let handle = TransportHandle::spawn_stateful(settings, None, 4096).unwrap();
        let (tx, rx) = mpsc::channel();
        assert!(handle.schedule_flags(Task::new(&payload, move |result| {
            tx.send(result.err()).unwrap();
        })));
        assert_eq!(
            rx.recv_timeout(WAIT).unwrap(),
            Some(LoadError::Http(status))
        );
        handle.shutdown_blocking();
        flags.assert_calls(attempts);
    }
}

#[test]
fn flags_ask_for_gzip_and_decode_a_gzip_response() {
    let server = MockServer::start();
    let body = crate::compression::gzip(&response(json!(null))).unwrap();
    let flags = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .header("accept-encoding", "gzip");
        then.status(200)
            .header("content-encoding", "gzip")
            .body(body);
    });
    let handle = TransportHandle::spawn_stateful(options(server.base_url()), None, 4096).unwrap();
    let (tx, rx) = mpsc::channel();
    assert!(handle.schedule_flags(Task::new(
        &json!({"distinct_id": "person"}),
        move |result| {
            tx.send(result.map(|loaded| loaded.records.contains_key("checkout")))
                .unwrap();
        }
    )));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Ok(true));
    handle.shutdown_blocking();
    flags.assert_calls(1);
}
