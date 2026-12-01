//! A build without TLS can't reach an https host. Every request must fail at
//! once with an error naming the missing Cargo feature, rather than being
//! retried as a network error.
#![cfg(not(any(feature = "tls", feature = "tls-no-provider", feature = "async-client")))]

use std::sync::{Arc, Mutex};

use posthog::{
    ClientOptionsBuilder, Error, EvaluateFlagsOptions, Event, PostHogError, TemplateEmail,
};

// Nothing listens on this port; only a request that reached the network
// could take long enough to notice.
const HTTPS_HOST: &str = "https://127.0.0.1:1";

/// Another crate in the build can turn on reqwest's TLS even when posthog's
/// TLS features are off, so check reqwest itself before expecting failures.
fn reqwest_has_tls() -> bool {
    let error = reqwest::blocking::Client::new()
        .get(HTTPS_HOST)
        .send()
        .unwrap_err();
    !format!("{:?}", error).contains("scheme is not http")
}

fn builder() -> ClientOptionsBuilder {
    let mut builder = ClientOptionsBuilder::default();
    builder
        .api_key("phc_test".to_string())
        .host(HTTPS_HOST)
        .max_capture_attempts(5u32)
        .retry_initial_backoff_ms(60_000u64);
    builder
}

fn assert_names_tls_feature(error: &Error) {
    match error {
        Error::Connection(message) => assert!(
            message.contains("`tls`"),
            "error should name the tls feature: {}",
            message
        ),
        other => panic!("expected a connection error, got {:?}", other),
    }
}

#[test]
fn capture_immediate_fails_without_retrying() {
    if reqwest_has_tls() {
        return;
    }
    let client = posthog::client(builder().build().unwrap());

    let error = client
        .capture_immediate(Event::new("event", "user"))
        .unwrap_err();

    assert_names_tls_feature(&error);
}

#[test]
fn background_capture_reports_through_on_error() {
    if reqwest_has_tls() {
        return;
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let client = posthog::client(
        builder()
            .on_error(move |failure: &PostHogError<'_>| {
                if let PostHogError::Capture(capture) = failure {
                    let message = capture.error().map(ToString::to_string);
                    sink.lock().unwrap().push(message);
                }
            })
            .build()
            .unwrap(),
    );

    client.capture(Event::new("event", "user"));
    client.flush();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "on_error should fire once: {:?}", seen);
    let message = seen[0].as_deref().unwrap_or_default();
    assert!(message.contains("`tls`"), "{}", message);
}

#[test]
fn remote_flags_fail_without_retrying() {
    if reqwest_has_tls() {
        return;
    }
    let client = posthog::client(
        builder()
            .feature_flags_request_max_retries(5u32)
            .build()
            .unwrap(),
    );

    let (_, error) =
        client.evaluate_flags_with_request_error("user", EvaluateFlagsOptions::default());

    assert_names_tls_feature(&error.expect("the /flags request should fail"));
}

#[test]
fn email_send_fails_without_retrying() {
    if reqwest_has_tls() {
        return;
    }
    let client = posthog::client(
        builder()
            .app_host(HTTPS_HOST)
            .secret_key("phs_test")
            .email_request_max_retries(5u32)
            .build()
            .unwrap(),
    );

    let error = client
        .emails()
        .send(TemplateEmail::new(
            "user@example.com",
            "0190f6d2-7c1e-7b3a-9f5e-1c2d3e4f5a6b",
        ))
        .unwrap_err();

    assert_eq!(error.code(), "missing_tls");
    assert!(error.message().contains("`tls`"), "{}", error.message());
}
