//! A tool panic the client's panic hook reports obeys `capture_error_messages`.
//!
//! Its own test binary: the panic hook is process-wide and installs once.
#![cfg(all(feature = "mcp", feature = "error-tracking"))]

mod mcp_support;

use std::sync::{Arc, Mutex};

use mcp_support::recorder::Recorder;
use mcp_support::server::TestServer;
use posthog::mcp::{McpAnalytics, McpOptionsBuilder};
use posthog::{ClientOptionsBuilder, ErrorTrackingOptionsBuilder};
use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt;
use serde_json::{json, Value};

/// The message `TestServer`'s `explode` tool panics with.
const PANIC_MESSAGE: &str = "index out of bounds";

fn is_exception(event: &Value) -> bool {
    event["event"] == "$exception"
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_panic_reported_by_the_hook_obeys_capture_error_messages() {
    let hook_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = hook_events.clone();
    let endpoint = httpmock::MockServer::start();
    endpoint.mock(|when, then| {
        when.any_request();
        then.status(200).json_body(json!({ "status": 1 }));
    });
    let options = ClientOptionsBuilder::default()
        .api_key("test_api_key".to_string())
        .host(endpoint.base_url())
        .before_send(move |event| {
            recorded.lock().unwrap().push(json!(event));
            Some(event)
        })
        .error_tracking(
            ErrorTrackingOptionsBuilder::default()
                .capture_panics(true)
                .build()
                .unwrap(),
        )
        .build()
        .unwrap();
    posthog::init_global(options).await.unwrap();

    let placeholder = "Tool explode returned an error";
    for (capture_error_messages, hook_value) in [(true, PANIC_MESSAGE), (false, placeholder)] {
        hook_events.lock().unwrap().clear();
        let recorder = Recorder::new().await;
        let options = McpOptionsBuilder::default()
            .capture_error_messages(capture_error_messages)
            .build()
            .unwrap();
        let instrumented =
            McpAnalytics::new(recorder.client.clone(), options).instrument(TestServer::new());
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        tokio::spawn(async move {
            let running = instrumented.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();
        let request = CallToolRequestParams::new("explode".to_string());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), client.call_tool(request))
            .await;

        let mut mcp_events = recorder.sent_events().await;
        for _ in 0..50 {
            let hook_sent = hook_events.lock().unwrap().iter().any(is_exception);
            let call_sent = mcp_events
                .iter()
                .any(|event| event["event"] == "$mcp_tool_call");
            if hook_sent && call_sent {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            mcp_events = recorder.sent_events().await;
        }
        let hook_events = hook_events.lock().unwrap().clone();
        let exception = hook_events
            .iter()
            .find(|event| is_exception(event))
            .unwrap_or_else(|| panic!("the hook sent no $exception: {:#?}", hook_events));
        let first = &exception["properties"]["$exception_list"][0];
        let label = format!("capture_error_messages {}", capture_error_messages);
        assert_eq!(first["type"], "Panic", "{}", label);
        assert_eq!(first["value"], hook_value, "{}", label);
        assert!(
            !first["stacktrace"]["frames"].as_array().unwrap().is_empty(),
            "{}",
            label
        );
        let leaked =
            |events: &[Value]| events.iter().any(|e| e.to_string().contains(PANIC_MESSAGE));
        assert_eq!(leaked(&mcp_events), capture_error_messages, "{}", label);
        assert_eq!(leaked(&hook_events), capture_error_messages, "{}", label);
    }
}
