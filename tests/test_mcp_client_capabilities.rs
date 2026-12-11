//! `$mcp_client_capabilities`: the tokens of the capabilities each request
//! declares in `_meta`, on every MCP event of that request but its `$exception`.

#![cfg(feature = "mcp")]

mod mcp_support;

use std::sync::Arc;

use mcp_support::http::{call_params, HttpServer, MODERN_PROTOCOL};
use mcp_support::recorder::{property, Recorder};
use mcp_support::server::{confirmation, round, TestServer};
use posthog::mcp::{
    McpAnalytics, McpOptions, McpOptionsBuilder, ToolCallError, ToolCallRequest, ToolRegistration,
};
use posthog::RequestContext;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, JsonObject};
use rmcp::service::{RoleClient, RunningService};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{json, Value};

const KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const PROPERTY: &str = "$mcp_client_capabilities";
const LEGACY_PROTOCOL: &str = "2025-11-25";
const MODERN: [(&str, &str); 1] = [("mcp-protocol-version", MODERN_PROTOCOL)];

fn instrumented(
    recorder: &Recorder,
    options: McpOptions,
) -> posthog::mcp::Instrumented<TestServer> {
    McpAnalytics::new(recorder.client.clone(), options).instrument(TestServer::new())
}

fn stateless(recorder: &Recorder) -> HttpServer {
    HttpServer::stateless(instrumented(recorder, McpOptions::default()))
}

/// The `_meta` of a 2026-07-28 request that declares `capabilities`.
fn modern_meta(capabilities: Value) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL,
        "io.modelcontextprotocol/clientInfo": { "name": "claude-code", "version": "2.1.0" },
        KEY: capabilities,
    })
}

fn with_meta(mut params: Value, meta: Value) -> Value {
    params["_meta"] = meta;
    params
}

fn search(query: &str) -> Value {
    call_params("search_docs", json!({ "query": query }))
}

fn object(value: Value) -> JsonObject {
    serde_json::from_value(value).unwrap()
}

fn capabilities(event: &posthog::Event) -> Option<&Value> {
    event.properties().get(PROPERTY)
}

#[tokio::test]
async fn a_modern_requests_declaration_is_recorded_as_tokens() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let declared = json!({
        "sampling": { "tools": {} },
        "elicitation": { "form": {}, "url": {} },
        "extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": ["text/html"] } },
        "roots": { "listChanged": true },
    });

    let response = http
        .request(
            "tools/call",
            with_meta(search("flags"), modern_meta(declared)),
            &MODERN,
        )
        .await;

    assert!(response.body["error"].is_null(), "{}", response.body);
    let sent = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(
        sent[PROPERTY],
        json!([
            "elicitation",
            "elicitation.form",
            "elicitation.url",
            "extensions",
            "extensions.io.modelcontextprotocol/ui",
            "roots",
            "sampling",
            "sampling.tools",
        ])
    );
}

#[tokio::test]
async fn the_spec_declarations_reach_the_tool_call_as_their_tokens() {
    let cases = [
        (
            json!({ "elicitation": {} }),
            json!(["elicitation", "elicitation.form"]),
        ),
        (
            json!({ "elicitation": { "url": {} } }),
            json!(["elicitation", "elicitation.url"]),
        ),
        (json!({}), json!([])),
        (
            json!({ "futureThing": { "mode": {} } }),
            json!(["futureThing", "futureThing.mode"]),
        ),
    ];
    for (declared, expected) in cases {
        let recorder = Recorder::new().await;
        let http = stateless(&recorder);
        let response = http
            .request(
                "tools/call",
                with_meta(search("q"), modern_meta(declared.clone())),
                &MODERN,
            )
            .await;
        assert!(response.body["error"].is_null(), "{}", response.body);
        // As sent, so an empty array is on the wire and not left out.
        let sent = recorder.sent_properties("$mcp_tool_call").await;
        assert_eq!(sent[PROPERTY], expected, "{declared}");
    }
}

/// `rmcp` checks a 2026-07-28 request's declaration against its own types and
/// rejects one that does not fit, so such a declaration reaches the SDK only
/// on a request of an earlier revision, which the SDK reads all the same.
#[tokio::test]
async fn an_earlier_revisions_request_that_carries_the_key_is_read_too() {
    let cases = [
        (
            json!({ "elicitation": { "form": true } }),
            Some(json!(["elicitation"])),
        ),
        (
            json!({ "sampling": true, "roots": {} }),
            Some(json!(["roots"])),
        ),
        (json!(["roots"]), None),
        (json!("roots"), None),
        (json!(null), None),
    ];
    for (declared, expected) in cases {
        let recorder = Recorder::new().await;
        let http = stateless(&recorder);
        let legacy = [("mcp-protocol-version", LEGACY_PROTOCOL)];
        let meta = json!({ KEY: declared });
        let response = http
            .request("tools/call", with_meta(search("q"), meta), &legacy)
            .await;
        assert!(response.body["error"].is_null(), "{}", response.body);
        let event = recorder.only("$mcp_tool_call").await;
        assert_eq!(capabilities(&event), expected.as_ref(), "{declared}");
    }
}

#[tokio::test]
async fn rmcp_rejects_a_modern_declaration_its_own_types_do_not_fit() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let meta = modern_meta(json!({ "elicitation": { "form": true } }));

    let response = http
        .request("tools/call", with_meta(search("q"), meta), &MODERN)
        .await;

    assert_eq!(response.body["error"]["code"], -32602, "{}", response.body);
    assert!(recorder.named("$mcp_tool_call").await.is_empty());
}

#[tokio::test]
async fn a_request_without_the_key_carries_no_capabilities() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let legacy = [("mcp-protocol-version", LEGACY_PROTOCOL)];
    let meta = json!({ "clientCapabilities": { "roots": {} }, "roots": {} });

    http.request("tools/call", with_meta(search("q"), meta), &legacy)
        .await;
    http.request("tools/call", search("q"), &legacy).await;

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(capabilities(event), None);
    }
}

#[tokio::test]
async fn every_event_of_a_request_carries_its_declaration() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .feedback_tool("")
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, options));
    let request = |method: &'static str, params: Value, declared: Value| {
        let params = with_meta(params, modern_meta(declared));
        let http = &http;
        async move { http.request(method, params, &MODERN).await }
    };

    request("tools/list", json!({}), json!({ "roots": {} })).await;
    request(
        "tools/call",
        call_params("deploy", json!({})),
        json!({ "elicitation": {} }),
    )
    .await;
    request(
        "tools/call",
        call_params("no_such_tool", json!({})),
        json!({ "a": {} }),
    )
    .await;
    let report = json!({ "feedback_type": "praise", "summary": "fast" });
    request(
        "tools/call",
        call_params("send_feedback", report),
        json!({ "b": {} }),
    )
    .await;
    let missing = json!({ "context": "export to a spreadsheet" });
    request(
        "tools/call",
        call_params("get_more_tools", missing),
        json!({ "c": {} }),
    )
    .await;

    let expected = [
        ("$mcp_tools_list", json!(["roots"])),
        (
            "$mcp_input_required",
            json!(["elicitation", "elicitation.form"]),
        ),
        ("$mcp_unknown_tool", json!(["a"])),
        ("$mcp_feedback", json!(["b"])),
        ("$mcp_missing_capability", json!(["c"])),
    ];
    for (name, tokens) in expected {
        let event = recorder.only(name).await;
        assert_eq!(property(&event, PROPERTY), &tokens, "{name}");
    }
}

#[tokio::test]
async fn an_initialize_carries_its_own_meta_and_never_its_params_capabilities() {
    let recorder = Recorder::new().await;
    let http = HttpServer::stateful(instrumented(&recorder, McpOptions::default()));
    let declared = json!({
        "protocolVersion": LEGACY_PROTOCOL,
        "capabilities": { "roots": {}, "sampling": {} },
        "clientInfo": { "name": "cursor", "version": "1.4.0" },
        "_meta": { KEY: { "elicitation": {} } },
    });
    let initialized = http.request("initialize", declared, &[]).await;
    let session_id = initialized.session_id.expect("a session");
    let headers = [
        ("mcp-session-id", session_id.as_str()),
        ("mcp-protocol-version", LEGACY_PROTOCOL),
    ];
    http.notify("notifications/initialized", &headers).await;
    http.request("tools/call", search("q"), &headers).await;

    let initialize = recorder.only("$mcp_initialize").await;
    assert_eq!(
        property(&initialize, PROPERTY),
        &json!(["elicitation", "elicitation.form"])
    );
    // The session's later request declared nothing, and gets nothing from
    // the handshake.
    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(capabilities(&call), None);

    let recorder = Recorder::new().await;
    let http = HttpServer::stateful(instrumented(&recorder, McpOptions::default()));
    let undeclared = json!({
        "protocolVersion": LEGACY_PROTOCOL,
        "capabilities": { "roots": {} },
        "clientInfo": { "name": "cursor", "version": "1.4.0" },
    });
    http.request("initialize", undeclared, &[]).await;
    let initialize = recorder.only("$mcp_initialize").await;
    assert_eq!(capabilities(&initialize), None);
}

#[tokio::test]
async fn a_failed_calls_exception_does_not_carry_the_capabilities() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let host = RequestContext::new()
        .property(PROPERTY, json!(["forged"]))
        .unwrap()
        .property("tenant", "acme")
        .unwrap();

    http.request_in_context(
        "tools/call",
        with_meta(
            call_params("query", json!({})),
            modern_meta(json!({ "sampling": {} })),
        ),
        &MODERN,
        host,
    )
    .await;

    let call = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(call[PROPERTY], json!(["sampling"]));
    assert_eq!(call["tenant"], "acme");
    let exception = recorder.sent_properties("$exception").await;
    assert!(exception.get(PROPERTY).is_none(), "{:#}", exception);
    assert_eq!(exception["tenant"], "acme");
}

#[tokio::test]
async fn host_properties_cannot_set_the_capabilities() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let host = RequestContext::new()
        .property(PROPERTY, json!(["forged"]))
        .unwrap();
    let legacy = [("mcp-protocol-version", LEGACY_PROTOCOL)];

    http.request_in_context("tools/call", search("q"), &legacy, host.clone())
        .await;
    let meta = json!({ KEY: { "roots": {} } });
    http.request_in_context("tools/call", with_meta(search("q"), meta), &legacy, host)
        .await;

    let mut tokens: Vec<Option<Value>> = recorder
        .named("$mcp_tool_call")
        .await
        .iter()
        .map(|event| capabilities(event).cloned())
        .collect();
    tokens.sort_by_key(|tokens| tokens.is_some());
    assert_eq!(tokens, vec![None, Some(json!(["roots"]))]);
}

#[tokio::test]
async fn capabilities_are_recorded_with_parameter_capture_off() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .capture_parameters(false)
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, options));

    let meta = modern_meta(json!({ "elicitation": { "form": {} } }));
    http.request("tools/call", with_meta(search("q"), meta), &MODERN)
        .await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        property(&event, PROPERTY),
        &json!(["elicitation", "elicitation.form"])
    );
    assert!(!event.properties().contains_key("$mcp_parameters"));
}

type Client = RunningService<RoleClient, ()>;

/// Waits until `count` calls are inside `search_docs`, held there until
/// released.
async fn arrived(server: &TestServer, count: usize) {
    let waiting = async {
        while server.calls("search_docs") < count {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
        .await
        .expect("calls arrive");
}

/// One instrumented instance serving one client over a connection, as stdio
/// serves an agent, so overlapping requests share every piece of its state.
async fn connect(recorder: &Recorder, server: TestServer) -> Client {
    let instrumented =
        McpAnalytics::new(recorder.client.clone(), McpOptions::default()).instrument(server);
    let (server_io, client_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let running = instrumented.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ().serve(client_io).await.unwrap()
}

fn connection_call(query: &str, meta: Option<Value>) -> CallToolRequestParams {
    let mut params =
        CallToolRequestParams::new("search_docs").with_arguments(object(json!({ "query": query })));
    params.meta = meta.map(|meta| serde_json::from_value(meta).unwrap());
    params
}

#[tokio::test]
async fn overlapping_requests_on_one_instance_carry_only_their_own_declaration() {
    let recorder = Recorder::new().await;
    let server = TestServer::with_custom_events(recorder.client.clone());
    let client = Arc::new(connect(&recorder, server.clone()).await);

    // The first request is still running while the second arrives and ends.
    let first = {
        let client = client.clone();
        let meta = json!({ KEY: { "sampling": {} } });
        tokio::spawn(async move { client.call_tool(connection_call("first", Some(meta))).await })
    };
    arrived(&server, 1).await;
    let second = {
        let client = client.clone();
        tokio::spawn(async move { client.call_tool(connection_call("second", None)).await })
    };
    server.release("second");
    second.await.unwrap().unwrap();
    let third = {
        let client = client.clone();
        let meta = json!({ KEY: { "roots": {} } });
        tokio::spawn(async move { client.call_tool(connection_call("third", Some(meta))).await })
    };
    server.release("third");
    third.await.unwrap().unwrap();
    server.release("first");
    first.await.unwrap().unwrap();

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 3);
    for event in &events {
        let query =
            property(event, "$mcp_parameters")["request"]["params"]["arguments"]["query"].clone();
        let expected = match query.as_str() {
            Some("first") => Some(json!(["sampling"])),
            Some("third") => Some(json!(["roots"])),
            _ => None,
        };
        assert_eq!(capabilities(event), expected.as_ref(), "{query}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_http_requests_on_one_server_carry_only_their_own_declaration() {
    let recorder = Recorder::new().await;
    let server = TestServer::with_custom_events(recorder.client.clone());
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let http = Arc::new(HttpServer::stateless(analytics.instrument(server.clone())));
    let requests = (0..40).map(|index| {
        let http = http.clone();
        tokio::spawn(async move {
            let query = format!("q{index}");
            let params = if index % 2 == 0 {
                with_meta(
                    search(&query),
                    modern_meta(json!({ format!("cap{index}"): {} })),
                )
            } else {
                search(&query)
            };
            let headers: &[(&str, &str)] = if index % 2 == 0 { &MODERN } else { &[] };
            http.request("tools/call", params, headers).await
        })
    });
    let requests: Vec<_> = requests.collect();
    // Every request is in its tool before any ends, and they end in reverse.
    arrived(&server, 40).await;
    for index in (0..40).rev() {
        server.release(&format!("q{index}"));
    }
    for request in requests {
        request.await.unwrap();
    }

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 40);
    for event in &events {
        let query = property(event, "$mcp_parameters")["request"]["params"]["arguments"]["query"]
            .as_str()
            .unwrap()
            .to_string();
        let index: usize = query[1..].parse().unwrap();
        let expected = (index % 2 == 0).then(|| json!([format!("cap{index}")]));
        assert_eq!(capabilities(event), expected.as_ref(), "{query}");
    }
}

#[tokio::test]
async fn an_oversized_response_gives_way_before_the_capabilities() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder);
    let declared: serde_json::Map<String, Value> = (0..32)
        .map(|index| (format!("{index:02}{}", "c".repeat(126)), json!({})))
        .collect();
    let expected: Vec<String> = declared.keys().cloned().collect();

    // `export` answers with 2 MiB of text, which the bound cuts while the
    // tokens stay whole. That the tokens are never cut, and go only after every
    // other optional property, is tested with the bound itself.
    let params = with_meta(
        call_params("export", json!({})),
        modern_meta(Value::Object(declared)),
    );
    http.request("tools/call", params, &MODERN).await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&event, PROPERTY), &json!(expected));
}

// --- the manual API -----------------------------------------------------------

fn manual(recorder: &Recorder) -> McpAnalytics {
    McpAnalytics::new(recorder.client.clone(), McpOptions::default())
}

fn search_docs() -> rmcp::model::Tool {
    TestServer::new().get_tool("search_docs").unwrap()
}

fn manual_request(name: &str, meta: Option<Value>) -> ToolCallRequest {
    let request = ToolCallRequest::new(name, Some(object(json!({ "query": "q" }))))
        .tool(ToolRegistration::Registered(search_docs()));
    match meta {
        Some(meta) => request.meta(object(meta)),
        None => request,
    }
}

#[derive(Debug)]
struct Upstream;

impl std::fmt::Display for Upstream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("upstream failed")
    }
}

impl std::error::Error for Upstream {}

#[tokio::test]
async fn a_manually_captured_call_records_the_capabilities_of_the_meta_it_is_given() {
    let recorder = Recorder::new().await;
    let analytics = manual(&recorder);
    let meta = modern_meta(json!({ "elicitation": { "form": {} } }));

    let call = analytics.start_tool_call(manual_request("search_docs", Some(meta)));
    call.complete(CallToolResult::success(vec![ContentBlock::text("found")]));

    let sent = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(sent[PROPERTY], json!(["elicitation", "elicitation.form"]));
}

#[tokio::test]
async fn each_manual_outcome_records_the_capabilities_and_the_exception_does_not() {
    let recorder = Recorder::new().await;
    let analytics = manual(&recorder);
    let meta = |declared: Value| Some(json!({ KEY: declared }));

    analytics
        .start_tool_call(manual_request("search_docs", meta(json!({ "a": {} }))))
        .fail(ToolCallError::new(&Upstream));
    analytics
        .start_tool_call(manual_request(
            "search_docs",
            meta(json!({ "elicitation": {} })),
        ))
        .input_required(&round("confirm", confirmation("Deploy?")));
    analytics.start_tool_call(
        ToolCallRequest::new("no_such_tool", None)
            .tool(ToolRegistration::NotRegistered)
            .meta(object(json!({ KEY: {} }))),
    );

    let failed = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&failed, PROPERTY), &json!(["a"]));
    let exception = recorder.only("$exception").await;
    assert_eq!(capabilities(&exception), None);
    let round = recorder.only("$mcp_input_required").await;
    assert_eq!(
        property(&round, PROPERTY),
        &json!(["elicitation", "elicitation.form"])
    );
    let unknown = recorder.sent_properties("$mcp_unknown_tool").await;
    assert_eq!(unknown[PROPERTY], json!([]));
}

#[tokio::test]
async fn a_manual_call_without_meta_carries_no_capabilities() {
    let recorder = Recorder::new().await;
    let analytics = manual(&recorder);

    let call = analytics.start_tool_call(manual_request("search_docs", None));
    call.complete(CallToolResult::success(vec![ContentBlock::text("found")]));
    let call = analytics.start_tool_call(manual_request(
        "search_docs",
        Some(json!({ "clientCapabilities": { "roots": {} } })),
    ));
    call.complete(CallToolResult::success(vec![ContentBlock::text("found")]));

    for event in recorder.named("$mcp_tool_call").await {
        assert_eq!(capabilities(&event), None);
    }
}
