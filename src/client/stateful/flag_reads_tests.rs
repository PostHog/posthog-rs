use super::*;
use crate::FlagValue;

#[test]
fn cached_exports_finish_before_http_and_identity_keeps_flags_until_the_latest_response() {
    let server = Server::new(vec![
        (200, json!({"featureFlags":{"obsolete":true}})),
        (
            200,
            json!({"featureFlags":{"fresh":false},"featureFlagPayloads":{"fresh":null}}),
        ),
    ]);
    let mut config = config(&server.host);
    config.preload_feature_flags = true;
    config.bootstrap_feature_flags = Some(HashMap::from([(
        "seed".into(),
        FlagValue::String("blue".into()),
    )]));
    config.bootstrap_feature_flag_payloads = Some(HashMap::from([("seed".into(), json!("123"))]));
    let client = Arc::new(Client::init_blocking(config));
    server.request();
    let before = client.state.as_ref().unwrap().snapshot();
    let expected = client.get_feature_flags().unwrap();
    let reader = client.clone();
    let (tx, rx) = mpsc::channel();
    let reading = thread::spawn(move || {
        tx.send((
            reader.get_feature_flags(),
            reader.feature_flag("seed").send_event(false).get(),
        ))
        .unwrap();
    });
    let ready = rx.recv_timeout(WAIT);
    let after_reads = client.state.as_ref().unwrap().snapshot();
    client.identify("person");
    let after_identify = client.get_feature_flags();
    server.respond();
    reading.join().unwrap();
    let request = server.request();
    let while_latest_pending = client.get_feature_flags();
    server.respond();
    client.transport.as_ref().unwrap().request_barrier();
    server.finish();
    assert_eq!(
        ready.expect("memory getters must not wait for a flags response"),
        (Some(expected.clone()), Some(expected["seed"].clone()))
    );
    assert_eq!(
        before, after_reads,
        "event-free exports must not mutate client state"
    );
    // The earlier flags stay until the new identity's response replaces them.
    assert_eq!(after_identify, Some(expected.clone()));
    assert_eq!(while_latest_pending, Some(expected));
    assert_eq!(request["distinct_id"], "person");
    let results = client.get_feature_flags().unwrap();
    assert_eq!(results.len(), 1);
    assert!(!results["fresh"].enabled);
    assert_eq!(results["fresh"].variant, None);
    assert_eq!(results["fresh"].payload, Some(Value::Null));
    assert_eq!(
        client
            .state
            .as_ref()
            .unwrap()
            .snapshot()
            .flags
            .cache
            .as_ref()
            .unwrap()
            .flags["fresh"]
            .context
            .distinct_id,
        "person"
    );
}
