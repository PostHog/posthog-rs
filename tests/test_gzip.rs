//! Wire-level checks that the SDK negotiates and decodes gzip itself.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use httpmock::prelude::*;
use posthog::{FlagCache, FlagPoller, LocalEvaluationConfig};
use serde_json::{json, Value};

const CAPTURE_PATH: &str = "/i/v1/analytics/events";
const REMOTE_CONFIG_PATH: &str = "/api/projects/@current/feature_flags/test-flag/remote_config";
const DEFINITIONS_PATH: &str = "/flags/definitions/";

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn gzip_json(value: &Value) -> Vec<u8> {
    gzip(value.to_string().as_bytes())
}

fn record_one_request() -> (String, mpsc::Receiver<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            headers.push(line.trim_end().to_ascii_lowercase());
        }
        let _ = tx.send(headers);
        let _ = reader
            .into_inner()
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    });
    (url, rx)
}

fn has_accept_encoding(headers: &[String]) -> bool {
    headers
        .iter()
        .any(|line| line.starts_with("accept-encoding:"))
}

#[test]
fn a_plain_blocking_reqwest_client_sends_no_accept_encoding() {
    let (url, requests) = record_one_request();
    reqwest::blocking::get(&url).unwrap();
    let headers = requests.recv().unwrap();
    assert!(!has_accept_encoding(&headers), "{:?}", headers);
}

#[tokio::test]
async fn a_plain_async_reqwest_client_sends_no_accept_encoding() {
    let (url, requests) = record_one_request();
    reqwest::get(&url).await.unwrap();
    let headers = requests.recv().unwrap();
    assert!(!has_accept_encoding(&headers), "{:?}", headers);
}

fn definitions() -> Value {
    json!({
        "flags": [{
            "key": "gzipped-flag",
            "active": true,
            "filters": {
                "groups": [{"properties": [], "rollout_percentage": 100.0, "variant": null}],
                "multivariate": null,
                "payloads": {}
            }
        }],
        "group_type_mapping": {},
        "cohorts": {}
    })
}

/// Definitions as gzip with an `ETag`, then a `304` that keeps the
/// `Content-Encoding` header and has no body. Returns the `304` mock.
fn gzipped_definitions_then_304(server: &MockServer) -> httpmock::Mock<'_> {
    let not_modified = server.mock(|when, then| {
        when.method(GET)
            .path(DEFINITIONS_PATH)
            .header("accept-encoding", "gzip")
            .header("if-none-match", "\"gz1\"");
        then.status(304).header("content-encoding", "gzip");
    });
    server.mock(|when, then| {
        when.method(GET)
            .path(DEFINITIONS_PATH)
            .header("accept-encoding", "gzip")
            .header_missing("if-none-match");
        then.status(200)
            .header("content-encoding", "gzip")
            .header("etag", "\"gz1\"")
            .body(gzip_json(&definitions()));
    });
    not_modified
}

fn local_evaluation_config(server: &MockServer) -> LocalEvaluationConfig {
    LocalEvaluationConfig {
        secret_key: "test_personal_key".to_string(),
        project_api_key: "test_project_key".to_string(),
        api_host: server.base_url(),
        poll_interval: Duration::from_millis(50),
        request_timeout: Duration::from_secs(5),
    }
}

#[test]
fn blocking_local_evaluation_decodes_gzip_definitions_and_keeps_them_on_304() {
    let server = MockServer::start();
    let not_modified = gzipped_definitions_then_304(&server);
    let cache = FlagCache::new();
    let mut poller = FlagPoller::new(local_evaluation_config(&server), cache.clone());
    poller.start();
    assert!(cache.get_flag("gzipped-flag").is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    while not_modified.calls() < 2 {
        assert!(
            Instant::now() < deadline,
            "the poller sent no If-None-Match"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    poller.stop();
    assert!(cache.get_flag("gzipped-flag").is_some());
}

fn flags_response() -> Value {
    json!({
        "flags": {
            "alpha": {
                "key": "alpha",
                "enabled": true,
                "variant": null,
                "reason": {"code": "condition_match", "description": "Matched", "condition_index": 0},
                "metadata": {"id": 1, "version": 1, "description": null, "payload": null}
            }
        },
        "requestId": "gzip-request"
    })
}

fn gzipped<'a>(
    server: &'a MockServer,
    method: Method,
    path: &str,
    body: &Value,
) -> httpmock::Mock<'a> {
    let body = gzip_json(body);
    server.mock(|when, then| {
        when.method(method)
            .path(path)
            .header("accept-encoding", "gzip");
        then.status(200)
            .header("content-type", "application/json")
            .header("content-encoding", "gzip")
            .body(body);
    })
}

fn options(server: &MockServer) -> posthog::ClientOptions {
    posthog::ClientOptionsBuilder::default()
        .api_key("phc_test".to_string())
        .host(server.base_url())
        .secret_key("phx_test_secret")
        .max_capture_attempts(1u32)
        .build()
        .unwrap()
}

#[cfg(feature = "async-client")]
mod nonblocking {
    use super::*;
    use posthog::{AsyncFlagPoller, EvaluateFlagsOptions, Event};

    #[tokio::test]
    async fn capture_asks_for_gzip_and_reads_gzip_results() {
        let server = MockServer::start();
        let uuid = uuid::Uuid::now_v7();
        let capture = gzipped(
            &server,
            POST,
            CAPTURE_PATH,
            &json!({"results": {uuid.to_string(): {"result": "ok"}}}),
        );
        let client = posthog::client(options(&server)).await;
        let mut event = Event::new("gzip", "user-1");
        event.set_uuid(uuid);
        let summary = client.capture_immediate(event).await.unwrap();
        capture.assert_calls(1);
        assert!(summary.all_persisted());
    }

    #[tokio::test]
    async fn flags_ask_for_gzip_and_read_gzip_evaluations() {
        let server = MockServer::start();
        let flags = gzipped(&server, POST, "/flags/", &flags_response());
        server.mock(|when, then| {
            when.method(POST).path(CAPTURE_PATH);
            then.status(200).json_body(json!({"results": {}}));
        });
        let client = posthog::client(options(&server)).await;
        let snapshot = client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .await
            .unwrap();
        flags.assert_calls(1);
        assert!(snapshot.is_enabled("alpha"));
    }

    #[tokio::test]
    async fn remote_config_asks_for_gzip_and_reads_a_gzip_payload() {
        let server = MockServer::start();
        let remote = gzipped(&server, GET, REMOTE_CONFIG_PATH, &json!({"foo": ["bar"]}));
        let client = posthog::client(options(&server)).await;
        let payload = client.get_remote_config_payload("test-flag").await.unwrap();
        remote.assert_calls(1);
        assert_eq!(payload, Some(json!({"foo": ["bar"]})));
    }

    #[tokio::test]
    async fn local_evaluation_decodes_gzip_definitions_and_keeps_them_on_304() {
        let server = MockServer::start();
        let not_modified = gzipped_definitions_then_304(&server);
        let cache = FlagCache::new();
        let mut poller = AsyncFlagPoller::new(local_evaluation_config(&server), cache.clone());
        poller.start().await;
        assert!(cache.get_flag("gzipped-flag").is_some());
        tokio::time::timeout(Duration::from_secs(5), async {
            while not_modified.calls_async().await < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the poller sent no If-None-Match");
        poller.stop().await;
        assert!(cache.get_flag("gzipped-flag").is_some());
    }
}

#[cfg(not(feature = "async-client"))]
mod blocking {
    use super::*;
    use posthog::{EvaluateFlagsOptions, Event};

    #[test]
    fn capture_asks_for_gzip_and_reads_gzip_results() {
        let server = MockServer::start();
        let uuid = uuid::Uuid::now_v7();
        let capture = gzipped(
            &server,
            POST,
            CAPTURE_PATH,
            &json!({"results": {uuid.to_string(): {"result": "ok"}}}),
        );
        let client = posthog::client(options(&server));
        let mut event = Event::new("gzip", "user-1");
        event.set_uuid(uuid);
        let summary = client.capture_immediate(event).unwrap();
        capture.assert_calls(1);
        assert!(summary.all_persisted());
    }

    #[test]
    fn flags_ask_for_gzip_and_read_gzip_evaluations() {
        let server = MockServer::start();
        let flags = gzipped(&server, POST, "/flags/", &flags_response());
        server.mock(|when, then| {
            when.method(POST).path(CAPTURE_PATH);
            then.status(200).json_body(json!({"results": {}}));
        });
        let client = posthog::client(options(&server));
        let snapshot = client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .unwrap();
        flags.assert_calls(1);
        assert!(snapshot.is_enabled("alpha"));
    }

    #[test]
    fn remote_config_asks_for_gzip_and_reads_a_gzip_payload() {
        let server = MockServer::start();
        let remote = gzipped(&server, GET, REMOTE_CONFIG_PATH, &json!({"foo": ["bar"]}));
        let client = posthog::client(options(&server));
        let payload = client.get_remote_config_payload("test-flag").unwrap();
        remote.assert_calls(1);
        assert_eq!(payload, Some(json!({"foo": ["bar"]})));
    }
}
