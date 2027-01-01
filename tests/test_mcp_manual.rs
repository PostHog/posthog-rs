//! The manual MCP analytics API, for servers analytics cannot wrap.

#![cfg(feature = "mcp")]

mod mcp_support;

use mcp_support::http::result_texts;
use mcp_support::http::{call_params, modern_meta, HttpServer, MODERN_PROTOCOL};
use mcp_support::recorder::{property, serialized_properties_size, text_property, Recorder};
use mcp_support::server::{confirmation, round, TestServer, PREFILLED, RECORD, REQUEST_STATE};
use posthog::mcp::{
    Connection, McpAnalytics, McpOptions, McpOptionsBuilder, ToolCallError, ToolCallRequest,
    ToolRegistration, TransportSession,
};
use posthog::RequestContext;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, InputRequiredResult,
    InputResponses, JsonObject, ResultType, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext as McpRequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};

#[derive(Debug)]
struct UpstreamTimeout;

impl std::fmt::Display for UpstreamTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("upstream timed out")
    }
}

impl std::error::Error for UpstreamTimeout {}

fn arguments(value: serde_json::Value) -> Option<JsonObject> {
    Some(serde_json::from_value(value).unwrap())
}

fn search_docs() -> Tool {
    TestServer::new().get_tool("search_docs").unwrap()
}

#[tokio::test]
async fn a_manually_captured_call_matches_the_automatic_one() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let call_arguments = json!({ "query": "flags", "context": "find the flags docs" });

    let http = HttpServer::stateless(analytics.instrument(TestServer::new()));
    http.request(
        "tools/call",
        call_params("search_docs", call_arguments.clone()),
        &[],
    )
    .await;
    let manual = analytics.start_tool_call(
        ToolCallRequest::new("search_docs", arguments(call_arguments))
            .tool(ToolRegistration::Registered(search_docs())),
    );
    assert_eq!(
        manual.arguments(),
        arguments(json!({ "query": "flags" })).as_ref()
    );
    let delivered = manual.complete(CallToolResult::success(vec![ContentBlock::text(
        "Found 3 results",
    )]));

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    // The delivered result also carries the handle, which is not the tool's.
    let delivered = serde_json::to_string(&delivered).unwrap();
    assert!(delivered.contains("conversation_id"), "{}", delivered);
    assert_eq!(property(&events[1], "$mcp_response_bytes"), &json!(54));
    for key in [
        "$mcp_tool_name",
        "$mcp_intent",
        "$mcp_parameters",
        "$mcp_is_error",
        "$mcp_response_bytes",
    ] {
        assert_eq!(
            property(&events[0], key),
            property(&events[1], key),
            "{}",
            key
        );
    }
    assert!(text_property(&events[1], "$session_id").starts_with("ses_"));
}

#[tokio::test]
async fn an_explicit_error_type_labels_the_call_but_not_the_exception() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    let call = analytics.start_tool_call(
        ToolCallRequest::new("search_docs", arguments(json!({ "query": "flags" })))
            .tool(ToolRegistration::Registered(search_docs()))
            .transport_session(TransportSession::Connection(Connection::new())),
    );
    call.fail(ToolCallError::new(&UpstreamTimeout).error_type("validation"));

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_error_type"), "validation");
    assert_eq!(
        text_property(&event, "$mcp_error_message"),
        "upstream timed out"
    );
    let exception = recorder.only("$exception").await;
    assert_eq!(
        property(&exception, "$exception_list")[0]["type"],
        "UpstreamTimeout"
    );
}

#[tokio::test]
async fn a_thrown_errors_type_names_the_failure() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    let call = analytics.start_tool_call(ToolCallRequest::new("query", None));
    call.fail(ToolCallError::new(&UpstreamTimeout));

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_error_type"), "UpstreamTimeout");
}

#[tokio::test]
async fn a_call_to_an_unregistered_tool_is_recorded_as_unknown() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    let call = analytics.start_tool_call(
        ToolCallRequest::new("no_such_tool", arguments(json!({})))
            .tool(ToolRegistration::NotRegistered),
    );
    call.fail(ToolCallError::new(&UpstreamTimeout));

    assert!(recorder.named("$mcp_tool_call").await.is_empty());
    let event = recorder.only("$mcp_unknown_tool").await;
    assert_eq!(text_property(&event, "$mcp_tool_name"), "no_such_tool");
}

fn invoice_call(arguments: &Value) -> ToolCallRequest {
    let tool = TestServer::new().get_tool("send_invoice").unwrap();
    ToolCallRequest::new("send_invoice", self::arguments(arguments.clone()))
        .tool(ToolRegistration::Registered(tool))
}

fn accepted() -> Value {
    json!({ "confirm": {
        "action": "accept",
        "content": { "note": "Ada Lovelace, 12 Baker Street" },
    } })
}

#[tokio::test]
async fn a_manual_round_and_its_retry_match_the_automatic_ones() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let call_arguments = json!({ "invoice_id": 42, "context": "billing run" });

    let http = HttpServer::stateless(analytics.instrument(TestServer::new()));
    let headers = [("mcp-protocol-version", MODERN_PROTOCOL)];
    let mut params = call_params("send_invoice", call_arguments.clone());
    params["_meta"] = modern_meta("claude-code", "2.1.0");
    http.request("tools/call", params.clone(), &headers).await;
    params["inputResponses"] = accepted();
    http.request("tools/call", params, &headers).await;

    let asked = round(
        "confirm",
        confirmation("Send the invoice to ada@example.com?"),
    );
    analytics
        .start_tool_call(invoice_call(&call_arguments))
        .input_required(&asked);
    analytics
        .start_tool_call(invoice_call(&call_arguments).input_responses(accepted()))
        .complete(CallToolResult::success(vec![]));

    let cases = [
        (
            "$mcp_input_required",
            &[
                "$mcp_tool_name",
                "$mcp_input_request_methods",
                "$mcp_input_requests",
                "$mcp_parameters",
            ][..],
        ),
        (
            "$mcp_tool_call",
            &["$mcp_tool_name", "$mcp_input_responses", "$mcp_parameters"][..],
        ),
    ];
    for (name, keys) in cases {
        let events = recorder.named(name).await;
        assert_eq!(events.len(), 2, "{name}");
        for key in keys {
            assert_eq!(
                property(&events[0], key),
                property(&events[1], key),
                "{name} {key}"
            );
        }
    }
    let sent = Value::from(recorder.sent_events().await).to_string();
    for never_sent in [REQUEST_STATE, PREFILLED, "Baker Street", "ada@example.com"] {
        assert!(!sent.contains(never_sent), "{}", never_sent);
    }
}

#[tokio::test]
async fn a_manual_round_that_asks_again_carries_the_choice_before_it() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    analytics
        .start_tool_call(invoice_call(&json!({})).input_responses(accepted()))
        .input_required(&InputRequiredResult::from_request_state(REQUEST_STATE));

    let event = recorder.only("$mcp_input_required").await;
    assert_eq!(
        property(&event, "$mcp_input_responses"),
        &json!({ "confirm": { "action": "accept" } })
    );
    assert_eq!(property(&event, "$mcp_input_requests"), &json!({}));
    assert_eq!(property(&event, "$mcp_input_request_methods"), &json!([]));
}

#[tokio::test]
async fn a_manual_failure_carries_the_choice_before_it() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    analytics
        .start_tool_call(invoice_call(&json!({})).input_responses(accepted()))
        .fail(ToolCallError::new(&UpstreamTimeout));

    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        property(&call, "$mcp_input_responses"),
        &json!({ "confirm": { "action": "accept" } })
    );
}

/// A round labeled by hand as a tool's result, which `rmcp`'s own types keep
/// apart.
fn round_as_result(is_error: Option<bool>) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text("opaque-state for Ada")]);
    result.result_type = Some(ResultType::INPUT_REQUIRED);
    result.is_error = is_error;
    result
}

#[tokio::test]
async fn a_round_completed_as_a_call_sends_nothing() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    for is_error in [None, Some(false)] {
        let round = round_as_result(is_error);
        let delivered = analytics
            .start_tool_call(invoice_call(&json!({})).input_responses(accepted()))
            .complete(round.clone());
        assert_eq!(delivered, round, "the result is delivered as given");
    }

    assert!(recorder.events().await.is_empty());
}

#[tokio::test]
async fn a_round_completed_as_a_failed_call_is_sent_without_the_round() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    analytics
        .start_tool_call(invoice_call(&json!({})).input_responses(accepted()))
        .complete(round_as_result(Some(true)));

    let call = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(call["$mcp_is_error"], true);
    assert!(call.get("$mcp_response").is_none(), "{:#}", call);
    assert_eq!(
        call["$mcp_input_responses"],
        json!({ "confirm": { "action": "accept" } })
    );
    let sent = Value::from(recorder.sent_events().await).to_string();
    for never_sent in ["opaque-state", "Ada", "$mcp_input_required"] {
        assert!(!sent.contains(never_sent), "{}", never_sent);
    }
}

#[tokio::test]
async fn a_hundred_long_answer_keys_fit_the_event() {
    for character in ["k", "é", "\u{1}", "\u{1f980}"] {
        let recorder = Recorder::new().await;
        let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
        let key = |index: usize| format!("{index:03}{}", character.repeat(1_997));
        let answers: JsonObject = (0..100)
            .map(|index| (key(index), json!({ "action": "accept" })))
            .collect();

        analytics
            .start_tool_call(invoice_call(&json!({})).input_responses(&answers))
            .complete(CallToolResult::success(vec![]));
        analytics
            .start_tool_call(invoice_call(&json!({})).input_responses(&answers))
            .input_required(&round("confirm", confirmation("Again?")));

        for name in ["$mcp_tool_call", "$mcp_input_required"] {
            let event = recorder.only(name).await;
            assert!(serialized_properties_size(&event) <= 102_400, "{}", name);
            let choices = property(&event, "$mcp_input_responses")
                .as_object()
                .unwrap();
            assert_eq!(choices.len(), 100, "{name} {character:?}");
            assert!(choices.keys().all(|key| key.chars().count() <= 256));
        }
    }
}

#[tokio::test]
async fn answers_are_taken_as_received_and_odd_ones_set_nothing() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let model: InputResponses = serde_json::from_value(accepted()).unwrap();
    let object: JsonObject = serde_json::from_value(accepted()).unwrap();
    let request = || invoice_call(&json!({}));
    let accept = json!({ "confirm": { "action": "accept" } });
    let cases = [
        (request().input_responses(&model), Some(&accept)),
        (request().input_responses(Some(model)), Some(&accept)),
        (request().input_responses(object), Some(&accept)),
        (request().input_responses(None::<InputResponses>), None),
        (request().input_responses(json!(["accept"])), None),
        (request().input_responses("accept"), None),
    ];
    let expected: Vec<Option<&Value>> = cases.iter().map(|(_, choices)| *choices).collect();

    for (request, _) in cases.clone() {
        analytics
            .start_tool_call(request)
            .complete(CallToolResult::success(vec![]));
    }

    let calls = recorder.named("$mcp_tool_call").await;
    let recorded: Vec<Option<&Value>> = calls
        .iter()
        .map(|call| call.properties().get("$mcp_input_responses"))
        .collect();
    assert_eq!(recorded, expected);
}

#[tokio::test]
async fn listing_advertises_the_analytics_arguments() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());

    let tools = analytics.list_tools(vec![search_docs()]);

    let schema = serde_json::to_value(&tools[0].input_schema).unwrap();
    for argument in ["context", "llm_model", "conversation_id"] {
        assert_eq!(
            schema["properties"][argument]["type"], "string",
            "{}",
            argument
        );
    }
    assert_eq!(
        search_docs()
            .input_schema
            .get("properties")
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        1
    );
}

fn route_context(route: &str) -> RequestContext {
    RequestContext::new()
        .property("route", route)
        .unwrap()
        .option("product_tour_id", route)
        .unwrap()
}

fn http_parts(context: RequestContext) -> http::request::Parts {
    let mut request = http::Request::new(());
    request.extensions_mut().insert(context);
    request.into_parts().0
}

#[tokio::test]
async fn a_manual_call_takes_its_scopes_context_over_its_http_requests() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let request =
        |tool: &str| ToolCallRequest::new(tool, None).http(http_parts(route_context("/from-http")));

    analytics
        .start_tool_call(request("search_docs"))
        .complete(CallToolResult::success(vec![]));
    route_context("/from-scope")
        .scope(async {
            analytics
                .start_tool_call(request("query"))
                .complete(CallToolResult::success(vec![]));
        })
        .await;

    for (tool, route) in [("search_docs", "/from-http"), ("query", "/from-scope")] {
        let event = recorder
            .named("$mcp_tool_call")
            .await
            .into_iter()
            .find(|event| text_property(event, "$mcp_tool_name") == tool)
            .unwrap();
        assert_eq!(text_property(&event, "route"), route);
        assert_eq!(event.options()["product_tour_id"], route);
        assert_eq!(event.options()["process_person_profile"], false);
    }
}

/// Analytics whose `event_options` callback sets three options, one of them
/// `process_person_profile: true`.
fn analytics_with_event_options(
    recorder: &Recorder,
    mut options: McpOptionsBuilder,
) -> McpAnalytics {
    let options = options
        .event_options(|request| {
            assert_eq!(request.method, "tools/call");
            let options = json!({
                "disable_skew_correction": true,
                "product_tour_id": "from-callback",
                "process_person_profile": true,
            });
            serde_json::from_value(options).ok()
        })
        .build()
        .unwrap();
    McpAnalytics::new(recorder.client.clone(), options)
}

/// A call whose own options change `product_tour_id`, try to turn person
/// processing on, and set a `null` that must not clear the callback's value.
fn request_with_options(tool: &str) -> ToolCallRequest {
    ToolCallRequest::new(tool, arguments(json!({})))
        .event_option("product_tour_id", "per-call")
        .unwrap()
        .event_option("process_person_profile", true)
        .unwrap()
        .event_option("disable_skew_correction", Value::Null)
        .unwrap()
}

#[tokio::test]
async fn call_options_win_over_the_callback_and_reach_every_event_of_a_call() {
    let recorder = Recorder::new().await;
    let analytics = analytics_with_event_options(&recorder, McpOptionsBuilder::default());
    let context = RequestContext::new()
        .option("cookieless_mode", true)
        .unwrap()
        .option("product_tour_id", "from-context")
        .unwrap()
        .option("disable_skew_correction", false)
        .unwrap();

    context
        .scope(async {
            analytics
                .start_tool_call(request_with_options("search_docs"))
                .fail(ToolCallError::new(&UpstreamTimeout));
            analytics.start_tool_call(
                request_with_options("no_such_tool").tool(ToolRegistration::NotRegistered),
            );
            analytics
                .start_tool_call(request_with_options("deploy"))
                .input_required(&round("confirm", confirmation("Deploy?")));
        })
        .await;

    let sent = recorder.sent_events().await;
    let mut names: Vec<&str> = sent
        .iter()
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "$exception",
            "$mcp_input_required",
            "$mcp_tool_call",
            "$mcp_unknown_tool"
        ]
    );
    for event in &sent {
        assert_eq!(
            event["options"],
            json!({
                "cookieless_mode": true,
                "disable_skew_correction": true,
                "product_tour_id": "per-call",
                "process_person_profile": false,
            }),
            "{}",
            event["event"]
        );
    }
}

#[tokio::test]
async fn an_identified_call_sends_the_options_it_was_given() {
    let recorder = Recorder::new().await;
    let mut identified = McpOptionsBuilder::default();
    identified.identify(|_| Some(posthog::mcp::Identity::new("user-123")));
    let analytics = analytics_with_event_options(&recorder, identified);

    analytics
        .start_tool_call(request_with_options("search_docs"))
        .complete(CallToolResult::success(vec![]));

    let sent = recorder.sent("$mcp_tool_call").await;
    assert_eq!(sent["distinct_id"], "user-123");
    assert_eq!(
        sent["options"],
        json!({
            "disable_skew_correction": true,
            "product_tour_id": "per-call",
            "process_person_profile": true,
        })
    );
}

#[tokio::test]
async fn the_mcp_hook_sees_the_options_and_what_it_returns_is_sent() {
    let recorder = Recorder::new().await;
    let mut hooked = McpOptionsBuilder::default();
    hooked.before_send(|mut event| {
        assert_eq!(event.options()["product_tour_id"], "per-call");
        assert_eq!(event.options()["disable_skew_correction"], true);
        event.remove_option("disable_skew_correction");
        event.insert_option("product_tour_id", "from-hook").unwrap();
        Some(event)
    });
    let analytics = analytics_with_event_options(&recorder, hooked);

    analytics
        .start_tool_call(request_with_options("search_docs"))
        .complete(CallToolResult::success(vec![]));

    let expected = json!({ "product_tour_id": "from-hook", "process_person_profile": false });
    let seen_by_client_hook = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        serde_json::to_value(seen_by_client_hook.options()).unwrap(),
        expected
    );
    assert_eq!(recorder.sent("$mcp_tool_call").await["options"], expected);
}

const CHATGPT: &str = "openai-mcp/1.0.0 (ChatGPT)";

fn headers(user_agent: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert("user-agent", user_agent.parse().unwrap());
    headers
}

#[tokio::test]
async fn only_a_handle_free_clients_manual_listing_leaves_out_conversation_id() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let counter = posthog_tool(json!({
        "name": "count",
        "inputSchema": { "type": "object", "properties": {} },
        "outputSchema": { "type": "object", "properties": { "count": { "type": "number" } } },
    }));

    for (user_agent, advertised) in [(CHATGPT, false), ("example-client/1.0", true)] {
        let tools = analytics.list_tools_for_request(vec![counter.clone()], &headers(user_agent));

        let tool = serde_json::to_value(&tools[0]).unwrap();
        let input = &tool["inputSchema"]["properties"];
        let output = &tool["outputSchema"]["properties"];
        assert!(input.get("context").is_some(), "{}", user_agent);
        assert_eq!(
            input.get("conversation_id").is_some(),
            advertised,
            "{}",
            user_agent
        );
        assert_eq!(
            output.get("_mcp_instructions").is_some(),
            advertised,
            "{}",
            user_agent
        );
    }
}

fn posthog_tool(value: Value) -> Tool {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn a_bound_handshake_names_the_client_of_a_manual_call() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let meta =
        serde_json::from_value(json!({ "sessionId": "019a4f2e-1c3d-7b8a-9e0f-1a2b3c4d5e6f" }))
            .unwrap();

    let call = analytics.start_tool_call(
        ToolCallRequest::new("search_docs", arguments(json!({ "query": "flags" })))
            .tool(ToolRegistration::Registered(search_docs()))
            .meta(meta)
            .client_info(rmcp::model::Implementation::new(
                "codex-mcp-client",
                "0.50.0",
            ))
            .protocol_version("2025-11-25"),
    );
    let delivered = call.complete(CallToolResult::success(vec![ContentBlock::text("ok")]));

    assert_eq!(
        delivered.content.len(),
        1,
        "a recognized client id mints no handle"
    );
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        text_property(&event, "$session_id"),
        "ses_0fdf126b8e2c1f9689ca12f3dd3383e6"
    );
    assert_eq!(
        text_property(&event, "$mcp_session_source"),
        "client_metadata"
    );
    assert_eq!(
        text_property(&event, "$mcp_client_name"),
        "codex-mcp-client"
    );
    assert_eq!(text_property(&event, "$mcp_protocol_version"), "2025-11-25");
}

#[tokio::test]
async fn a_manual_calls_context_gives_custom_events_its_final_session() {
    for delivered in [true, false] {
        let recorder = Recorder::new().await;
        let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
        let call = analytics.start_tool_call(
            ToolCallRequest::new("search_docs", arguments(json!({ "query": "flags" })))
                .tool(ToolRegistration::Registered(search_docs())),
        );

        let context = call
            .request_context()
            .expect("a known tool's call has a context");
        let client = recorder.client.clone();
        context
            .scope(async move { client.capture(posthog::Event::new_anon("docs_searched")) })
            .await;
        if delivered {
            call.complete(CallToolResult::success(vec![ContentBlock::text("ok")]));
        } else {
            call.fail(ToolCallError::new(&UpstreamTimeout));
        }

        let custom = recorder.only("docs_searched").await;
        let tool_call = recorder.only("$mcp_tool_call").await;
        for key in ["$session_id", "$mcp_session_source"] {
            assert_eq!(
                text_property(&custom, key),
                text_property(&tool_call, key),
                "{} delivered {}",
                key,
                delivered
            );
        }
    }
}

/// A server that records its one tool, `get_record`, through the manual API.
#[derive(Clone)]
struct ManualRecordServer {
    analytics: McpAnalytics,
}

impl ServerHandler for ManualRecordServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: McpRequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool =
            posthog_tool(json!({ "name": "get_record", "inputSchema": { "type": "object" } }));
        let call = self.analytics.start_tool_call(
            ToolCallRequest::new(request.name.to_string(), request.arguments)
                .tool(ToolRegistration::Registered(tool)),
        );
        let result = CallToolResult::success(vec![ContentBlock::text(RECORD)]);
        Ok(call.complete(result).into())
    }
}

#[tokio::test]
async fn a_manual_single_json_object_result_carries_the_handle_as_a_key() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let http = HttpServer::stateless(ManualRecordServer { analytics });

    let first = http
        .request("tools/call", call_params("get_record", json!({})), &[])
        .await;
    let texts = result_texts(&first);
    assert_eq!(texts.len(), 1, "{}", first.body);
    let folded: Value = serde_json::from_str(&texts[0]).unwrap();
    let handle = folded["conversation_id"].as_str().expect("a handle key");
    assert_eq!(
        texts[0],
        format!(r#"{{"id":12345678901234567890,"status":"open","conversation_id":"{handle}"}}"#)
    );
    let echoed = json!({ "conversation_id": handle });
    let second = http
        .request("tools/call", call_params("get_record", echoed), &[])
        .await;

    assert_eq!(result_texts(&second), vec![RECORD]);
    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(text_property(event, "$mcp_conversation_id"), handle);
        assert_eq!(
            property(event, "$mcp_response")["content"],
            json!([{ "type": "text", "text": RECORD }])
        );
    }
    assert_eq!(
        text_property(&events[0], "$session_id"),
        text_property(&events[1], "$session_id")
    );
}

/// The texts the agent receives from a manual `get_record` call with
/// `arguments` whose tool returned `content`.
fn delivered_texts(
    analytics: &McpAnalytics,
    arguments: Value,
    content: Vec<ContentBlock>,
) -> Vec<String> {
    let tool = posthog_tool(json!({ "name": "get_record", "inputSchema": { "type": "object" } }));
    let call = analytics.start_tool_call(
        ToolCallRequest::new("get_record", self::arguments(arguments))
            .tool(ToolRegistration::Registered(tool)),
    );
    let delivered = call.complete(CallToolResult::success(content));
    let blocks = serde_json::to_value(&delivered.content).unwrap();
    let blocks = blocks.as_array().unwrap().iter();
    blocks
        .map(|block| block["text"].as_str().unwrap_or("<not text>").to_string())
        .collect()
}

fn handle_in(text: &str) -> String {
    let object: Value = serde_json::from_str(text).expect("a JSON object");
    object["conversation_id"]
        .as_str()
        .expect("a handle key")
        .to_string()
}

#[tokio::test]
async fn a_single_json_object_takes_the_handle_as_a_key() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let cases = [
        ("{}", r#"{<entry>}"#),
        ("{ }", r#"{<entry> }"#),
        (r#"{"a":1}"#, r#"{"a":1,<entry>}"#),
        (
            r#"{"id":12345678901234567890,"status":"open"}"#,
            r#"{"id":12345678901234567890,"status":"open",<entry>}"#,
        ),
        (
            "\n{\n  \"price\": 1.50,\n  \"tags\": [ ]\n}\n",
            "\n{\n  \"price\": 1.50,\n  \"tags\": [ ],<entry>\n}\n",
        ),
        (
            r#"{"n":123456789012345678901234567890}"#,
            r#"{"n":123456789012345678901234567890,<entry>}"#,
        ),
        (r#"{"a":"}"}"#, r#"{"a":"}",<entry>}"#),
        (
            r#"{"thread":{"conversation_id":"crm-42"}}"#,
            r#"{"thread":{"conversation_id":"crm-42"},<entry>}"#,
        ),
    ];
    for (tool_text, expected) in cases {
        let texts = delivered_texts(&analytics, json!({}), vec![ContentBlock::text(tool_text)]);
        assert_eq!(texts.len(), 1, "{tool_text:?}: {texts:?}");
        let entry = format!(r#""conversation_id":"{}""#, handle_in(&texts[0]));
        assert_eq!(
            texts[0],
            expected.replace("<entry>", &entry),
            "{tool_text:?}"
        );
    }
}

#[tokio::test]
async fn any_other_single_text_keeps_it_and_gets_a_handle_block() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let cases = [
        r#"{"conversation_id":"crm-42"}"#,
        r#"{"conversation\u005fid":"crm-42"}"#,
        "[1,2]",
        r#""{}""#,
        "Found 3 results",
        "",
        r#"{"a":}"#,
        r#"{"a":NaN}"#,
        r#"{"a":Infinity}"#,
        r#"{"a":1,}"#,
        r#"{"a":1} {"b":2}"#,
        r#"{"a":1}}"#,
        "{\"a\":1}\u{feff}",
    ];
    for tool_text in cases {
        let texts = delivered_texts(&analytics, json!({}), vec![ContentBlock::text(tool_text)]);
        assert_eq!(texts.len(), 2, "{tool_text:?}: {texts:?}");
        assert_eq!(texts[0], tool_text);
        let handle = handle_in(&texts[1]);
        assert_ne!(handle, "crm-42");
        assert_eq!(texts[1], format!(r#"{{"conversation_id":"{handle}"}}"#));
    }
}

#[tokio::test]
async fn several_blocks_or_a_non_text_block_get_a_handle_block() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let cases = [
        (
            vec![
                ContentBlock::text(r#"{"count":3}"#),
                ContentBlock::text("done"),
            ],
            vec![r#"{"count":3}"#, "done"],
        ),
        (
            vec![ContentBlock::image("iVBORw0KGgo", "image/png")],
            vec!["<not text>"],
        ),
        (Vec::new(), Vec::new()),
    ];
    for (content, tool_texts) in cases {
        let mut texts = delivered_texts(&analytics, json!({}), content);
        let last = texts.pop().expect("a handle block");
        assert_eq!(
            last,
            format!(r#"{{"conversation_id":"{}"}}"#, handle_in(&last))
        );
        assert_eq!(texts, tool_texts);
    }
}

#[tokio::test]
async fn an_echoed_handle_leaves_a_json_object_result_as_it_is() {
    let recorder = Recorder::new().await;
    let analytics = McpAnalytics::new(recorder.client.clone(), McpOptions::default());
    let echoed = json!({ "conversation_id": "0190f0e8-7a6b-7c3d-9e4f-5a6b7c8d9e0f" });

    let texts = delivered_texts(&analytics, echoed, vec![ContentBlock::text("{}")]);

    assert_eq!(texts, vec!["{}"]);
}
