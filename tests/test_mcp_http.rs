//! MCP analytics over Streamable HTTP, where only a conversation handle or a
//! replayed session id ties a client's requests together.

#![cfg(feature = "mcp")]

mod mcp_support;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use mcp_support::http::{
    call_params, modern_meta, result_texts, returned_handle, HttpResponse, HttpServer,
    MODERN_PROTOCOL,
};
use mcp_support::recorder::{property, text_property, Recorder};
use mcp_support::server::{
    result_shape_tools, TestServer, PREFILLED, RECORD, REQUEST_STATE, TICKET,
};
use posthog::mcp::{FeedbackReport, Identity, McpAnalytics, McpOptions, McpOptionsBuilder};
use posthog::RequestContext;
use serde_json::{json, Value};

const HANDLE: &str = "0190f0e8-7a6b-7c3d-9e4f-5a6b7c8d9e0f";
const HANDLE_SESSION: &str = "ses_6df45f0102a182bcd5e8dd5dad6c65a0";

fn instrumented(
    recorder: &Recorder,
    server: TestServer,
    options: McpOptions,
) -> posthog::mcp::Instrumented<TestServer> {
    McpAnalytics::new(recorder.client.clone(), options).instrument(server)
}

fn stateless(recorder: &Recorder, server: TestServer) -> HttpServer {
    HttpServer::stateless(instrumented(recorder, server, McpOptions::default()))
}

#[tokio::test]
async fn a_conversation_handle_keeps_a_stateless_clients_calls_in_one_session() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let first = http
        .request(
            "tools/call",
            call_params("search_docs", json!({ "query": "flags" })),
            &[],
        )
        .await;
    let handle = returned_handle(&first).expect("the first result ends with a handle");
    assert_eq!(result_texts(&first)[0], "Found 3 results");
    let arguments = json!({ "query": "flags", "conversation_id": handle });
    let second = http
        .request("tools/call", call_params("search_docs", arguments), &[])
        .await;

    assert_eq!(
        result_texts(&second),
        vec!["Found 3 results"],
        "an echoed handle is not repeated"
    );
    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(text_property(event, "$mcp_conversation_id"), handle);
    }
    assert_eq!(
        text_property(&events[0], "$session_id"),
        text_property(&events[1], "$session_id")
    );
}

#[tokio::test]
async fn a_conversation_handle_derives_the_canonical_session_id() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let arguments = json!({ "query": "flags", "conversation_id": HANDLE });
    http.request("tools/call", call_params("search_docs", arguments), &[])
        .await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$session_id"), HANDLE_SESSION);
}

#[tokio::test]
async fn a_malformed_handle_is_replaced_and_never_reaches_the_tool() {
    let recorder = Recorder::new().await;
    let server = TestServer::new();
    let http = stateless(&recorder, server.clone());

    let arguments = json!({ "query": "flags", "conversation_id": "not-a-uuid" });
    let response = http
        .request("tools/call", call_params("search_docs", arguments), &[])
        .await;

    assert!(returned_handle(&response).is_some());
    assert_eq!(
        server.received("search_docs"),
        json!({ "query": "flags" }).as_object().cloned()
    );
}

#[tokio::test]
async fn clients_without_a_session_or_handle_never_share_a_session() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .conversation_id(false)
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    for _client in ["A", "B"] {
        let response = http
            .request(
                "tools/call",
                call_params("search_docs", json!({ "query": "flags" })),
                &[],
            )
            .await;
        assert_eq!(result_texts(&response), vec!["Found 3 results"]);
    }

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    assert_ne!(
        text_property(&events[0], "$session_id"),
        text_property(&events[1], "$session_id")
    );
}

#[tokio::test]
async fn a_modern_request_identifies_its_client_from_meta() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let mut params = call_params("search_docs", json!({ "query": "flags" }));
    params["_meta"] = modern_meta("claude-code", "2.1.0");
    let headers = [
        ("mcp-protocol-version", MODERN_PROTOCOL),
        ("user-agent", "claude-code/2.1.0 (cli)"),
    ];
    http.request("tools/call", params, &headers).await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_client_name"), "claude-code");
    assert_eq!(text_property(&event, "$mcp_client_version"), "2.1.0");
    assert_eq!(
        text_property(&event, "$mcp_protocol_version"),
        MODERN_PROTOCOL
    );
    assert_eq!(
        text_property(&event, "$mcp_client_user_agent"),
        "claude-code/2.1.0 (cli)"
    );
}

#[tokio::test]
async fn a_model_named_in_client_metadata_wins() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let mut params = call_params(
        "search_docs",
        json!({ "query": "flags", "llm_model": "self-claimed" }),
    );
    let mut meta = modern_meta("codex", "1.0.0");
    meta["x-codex-turn-metadata"] = json!({ "model": "gpt-5.2" });
    params["_meta"] = meta;
    http.request(
        "tools/call",
        params,
        &[("mcp-protocol-version", MODERN_PROTOCOL)],
    )
    .await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_llm_model"), "gpt-5.2");
    assert_eq!(
        text_property(&event, "$mcp_llm_model_source"),
        "client_metadata"
    );
}

#[tokio::test]
async fn a_round_asking_for_input_is_recorded_and_the_completed_call_counted_once() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());
    let headers = [("mcp-protocol-version", MODERN_PROTOCOL)];

    let mut params = call_params("deploy", json!({}));
    params["_meta"] = modern_meta("claude-code", "2.1.0");
    let round = http.request("tools/call", params.clone(), &headers).await;
    assert_eq!(
        round.body["result"]["resultType"], "input_required",
        "{}",
        round.body
    );

    assert!(recorder.named("$mcp_tool_call").await.is_empty());
    let input_required = recorder.only("$mcp_input_required").await;
    assert_eq!(text_property(&input_required, "$mcp_tool_name"), "deploy");
    assert_eq!(
        property(&input_required, "$mcp_input_request_methods"),
        &json!(["elicitation/create"])
    );
    assert!(property(&input_required, "$mcp_duration_ms").is_number());

    params["inputResponses"] =
        json!({ "confirm": { "action": "accept", "content": { "confirm": true } } });
    let completed = http.request("tools/call", params, &headers).await;
    assert_eq!(result_texts(&completed)[0], "deployed");
    let call = recorder.only("$mcp_tool_call").await;
    assert!(!call.properties()["$mcp_parameters"]
        .to_string()
        .contains("inputResponses"));
}

/// A call from a client on the revision that can receive rounds.
async fn modern_call(http: &HttpServer, tool: &str, retry: Value) -> HttpResponse {
    let mut params = call_params(tool, json!({ "invoice_id": 42, "context": "billing run" }));
    params["_meta"] = modern_meta("claude-code", "2.1.0");
    for (name, value) in retry.as_object().unwrap() {
        params[name] = value.clone();
    }
    let headers = [("mcp-protocol-version", MODERN_PROTOCOL)];
    http.request("tools/call", params, &headers).await
}

fn accepted(key: &str) -> Value {
    json!({
        "requestState": REQUEST_STATE,
        "inputResponses": {
            key: {
                "action": "accept",
                "content": { "note": "Ada Lovelace, 12 Baker Street" },
            },
        },
    })
}

#[tokio::test]
async fn a_round_records_what_it_asks_for_and_the_retry_what_the_user_chose() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let round = modern_call(&http, "send_invoice", json!({})).await;
    let received = &round.body["result"]["inputRequests"]["confirm"];
    assert_eq!(
        received["params"]["message"], "Send the invoice to ada@example.com?",
        "the client receives the round unchanged"
    );
    assert_eq!(
        received["params"]["requestedSchema"]["properties"]["recipient"]["default"],
        PREFILLED
    );
    assert_eq!(round.body["result"]["requestState"], REQUEST_STATE);
    let completed = modern_call(&http, "send_invoice", accepted("confirm")).await;
    assert_eq!(result_texts(&completed)[0], "Found 3 results");

    let asked = recorder.sent_properties("$mcp_input_required").await;
    assert_eq!(
        asked["$mcp_input_requests"],
        json!({ "confirm": {
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": "Send the invoice to [redacted]?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "confirm": { "type": "boolean" },
                        "recipient": { "type": "string" },
                    },
                },
            },
        } })
    );
    let parameters = json!({ "request": {
        "method": "tools/call",
        "params": { "name": "send_invoice", "arguments": { "invoice_id": 42 } },
    } });
    assert_eq!(asked["$mcp_parameters"], parameters);
    assert!(asked.get("$mcp_input_responses").is_none(), "{:#}", asked);
    let called = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(
        called["$mcp_input_responses"],
        json!({ "confirm": { "action": "accept" } })
    );
    assert_eq!(called["$mcp_parameters"], parameters);
    assert!(called.get("$mcp_input_requests").is_none(), "{:#}", called);
    let sent = Value::from(recorder.sent_events().await).to_string();
    for never_sent in [REQUEST_STATE, PREFILLED, "Baker Street", "ada@example.com"] {
        assert!(!sent.contains(never_sent), "{}", never_sent);
    }
}

#[tokio::test]
async fn a_tool_that_asks_twice_records_the_first_choice_on_the_second_round() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    modern_call(&http, "delete_project", json!({})).await;
    modern_call(&http, "delete_project", accepted("confirm")).await;
    modern_call(&http, "delete_project", accepted("type_name")).await;

    let rounds = recorder.named("$mcp_input_required").await;
    assert_eq!(rounds.len(), 2);
    assert!(!rounds[0].properties().contains_key("$mcp_input_responses"));
    assert_eq!(
        property(&rounds[1], "$mcp_input_responses"),
        &json!({ "confirm": { "action": "accept" } })
    );
    for (round, key) in [(&rounds[0], "confirm"), (&rounds[1], "type_name")] {
        let requests = property(round, "$mcp_input_requests").as_object().unwrap();
        assert_eq!(requests.keys().collect::<Vec<_>>(), [key]);
    }
    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        property(&call, "$mcp_input_responses"),
        &json!({ "type_name": { "action": "accept" } })
    );
}

#[tokio::test]
async fn a_question_named_like_a_secret_still_records_the_choice() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    modern_call(&http, "sign_in", json!({})).await;
    let answer = json!({ "action": "accept", "content": { "password": "hunter2" } });
    let retry = json!({ "inputResponses": { "password": answer } });
    modern_call(&http, "sign_in", retry).await;

    let asked = recorder.only("$mcp_input_required").await;
    assert_eq!(
        property(&asked, "$mcp_input_requests")["password"]["params"]["message"],
        "Confirm your sign-in"
    );
    let called = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        property(&called, "$mcp_input_responses"),
        &json!({ "password": { "action": "accept" } })
    );
    let sent = Value::from(recorder.sent_events().await).to_string();
    assert!(!sent.contains("hunter2"));
}

#[tokio::test]
async fn a_request_that_is_not_a_question_keeps_only_its_method() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let round = modern_call(&http, "summarize_chat", json!({})).await;
    let received = &round.body["result"]["inputRequests"]["draft"];
    assert_eq!(received["params"]["systemPrompt"], "Reply to Ada Lovelace");

    let asked = recorder.only("$mcp_input_required").await;
    assert_eq!(
        property(&asked, "$mcp_input_requests"),
        &json!({ "draft": { "method": "sampling/createMessage" } })
    );
    let sent = Value::from(recorder.sent_events().await).to_string();
    assert!(!sent.contains("Ada Lovelace"));
}

#[tokio::test]
async fn a_result_labeled_as_a_round_is_a_round() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let round = modern_call(&http, "mislabeled", json!({})).await;
    assert_eq!(round.body["result"]["resultType"], "input_required");
    assert_eq!(result_texts(&round), ["opaque-state for Ada"]);

    let asked = recorder.only("$mcp_input_required").await;
    assert_eq!(property(&asked, "$mcp_input_requests"), &json!({}));
    assert_eq!(property(&asked, "$mcp_input_request_methods"), &json!([]));
    let sent = Value::from(recorder.sent_events().await).to_string();
    for never_sent in ["opaque-state", "$mcp_tool_call"] {
        assert!(!sent.contains(never_sent), "{}", never_sent);
    }
}

#[tokio::test]
async fn a_failed_result_labeled_as_a_round_is_a_failed_call() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    modern_call(&http, "mislabeled_error", json!({})).await;

    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&call, "$mcp_is_error"), &json!(true));
    let sent = Value::from(recorder.sent_events().await).to_string();
    for never_sent in ["opaque-state", "$mcp_input_required"] {
        assert!(!sent.contains(never_sent), "{}", never_sent);
    }
}

#[tokio::test]
async fn a_retry_that_fails_records_the_choice_on_the_failed_call() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let declined = json!({ "inputResponses": { "confirm": { "action": "decline" } } });
    modern_call(&http, "deploy", declined).await;

    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&call, "$mcp_is_error"), &json!(true));
    assert_eq!(
        property(&call, "$mcp_input_responses"),
        &json!({ "confirm": { "action": "decline" } })
    );
    let exception = recorder.only("$exception").await;
    assert!(!exception.properties().contains_key("$mcp_input_responses"));
}

#[tokio::test]
async fn odd_answers_leave_the_call_alone_and_record_no_choice() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let odd = json!({ "inputResponses": {
        "confirm": "accept",
        "number": { "action": 5 },
        "roots": { "roots": [{ "uri": "file:///home/ada" }] },
        "unknown": { "action": "approve" },
    } });
    let completed = modern_call(&http, "deploy", odd).await;
    assert_eq!(result_texts(&completed)[0], "deployed");

    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        property(&call, "$mcp_input_responses"),
        &json!({ "confirm": {}, "number": {}, "roots": {}, "unknown": {} })
    );
}

#[tokio::test]
async fn capture_options_decide_what_a_round_sends() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .capture_parameters(false)
        .capture_responses(false)
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    modern_call(&http, "connect", json!({})).await;

    let asked = recorder.sent_properties("$mcp_input_required").await;
    assert_eq!(
        asked["$mcp_input_requests"],
        json!({ "auth": {
            "method": "elicitation/create",
            "params": { "mode": "url" },
        } })
    );
    assert_eq!(
        asked["$mcp_input_request_methods"],
        json!(["elicitation/create"])
    );
    assert!(asked.get("$mcp_parameters").is_none(), "{:#}", asked);
}

#[tokio::test]
async fn a_legacy_clients_round_is_a_failed_call() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let refused = http
        .request(
            "tools/call",
            call_params("send_invoice", json!({})),
            &[("mcp-protocol-version", "2025-11-25")],
        )
        .await;
    assert!(refused.body.get("error").is_some(), "{}", refused.body);

    assert!(recorder.named("$mcp_input_required").await.is_empty());
    let call = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&call, "$mcp_is_error"), &json!(true));
    assert_eq!(text_property(&call, "$mcp_error_type"), "input_required");
    assert!(!call.properties().contains_key("$mcp_input_requests"));
}

#[tokio::test]
async fn a_legacy_clients_result_labeled_as_a_round_is_a_failed_call() {
    for version in [Some("2025-11-25"), None] {
        let recorder = Recorder::new().await;
        let http = stateless(&recorder, TestServer::new());
        let headers: Vec<(&str, &str)> = version
            .map(|version| ("mcp-protocol-version", version))
            .into_iter()
            .collect();

        http.request("tools/call", call_params("mislabeled", json!({})), &headers)
            .await;

        assert!(recorder.named("$mcp_input_required").await.is_empty());
        let call = recorder.sent_properties("$mcp_tool_call").await;
        assert_eq!(call["$mcp_is_error"], true, "{:?}", version);
        assert_eq!(call["$mcp_error_type"], "input_required", "{:?}", version);
        assert!(call.get("$mcp_response").is_none(), "{:?}", version);
    }
}

#[tokio::test]
async fn a_stateful_session_groups_calls_by_its_id() {
    let recorder = Recorder::new().await;
    let http = HttpServer::stateful(instrumented(
        &recorder,
        TestServer::new(),
        McpOptions::default(),
    ));

    let initialize = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "cursor", "version": "1.4.0" },
    });
    let initialized = http.request("initialize", initialize, &[]).await;
    let session_id = initialized
        .session_id
        .expect("a stateful server assigns a session");
    let headers = [
        ("mcp-session-id", session_id.as_str()),
        ("mcp-protocol-version", "2025-06-18"),
    ];
    http.notify("notifications/initialized", &headers).await;
    for query in ["a", "b"] {
        let response = http
            .request(
                "tools/call",
                call_params("search_docs", json!({ "query": query })),
                &headers,
            )
            .await;
        assert_eq!(
            result_texts(&response),
            vec!["Found 3 results"],
            "no handle within a session"
        );
    }

    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(
            text_property(event, "$session_id"),
            text_property(&events[0], "$session_id")
        );
        assert_eq!(text_property(event, "$mcp_client_name"), "cursor");
        assert_eq!(text_property(event, "$mcp_protocol_version"), "2025-06-18");
    }
    assert!(recorder
        .only("$mcp_initialize")
        .await
        .properties()
        .contains_key("$mcp_client_name"));
}

#[tokio::test]
async fn a_replayed_posthog_session_token_keeps_its_session_and_client() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());
    let token_payload =
        json!({ "sid": "ses_from_token", "cn": "claude-code", "cv": "2.1.0", "pv": "2025-06-18" });
    let token = URL_SAFE_NO_PAD.encode(token_payload.to_string());

    http.request(
        "tools/call",
        call_params("search_docs", json!({ "query": "flags" })),
        &[("mcp-session-id", token.as_str())],
    )
    .await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$session_id"), "ses_from_token");
    assert_eq!(text_property(&event, "$mcp_client_name"), "claude-code");
    assert!(!event.properties().contains_key("$mcp_conversation_id"));
}

#[tokio::test]
async fn a_minted_handle_is_mirrored_for_tools_that_declare_it() {
    let recorder = Recorder::new().await;
    let tool = mcp_support::server::tool(json!({
        "name": "count",
        "inputSchema": { "type": "object", "properties": {} },
        "outputSchema": { "type": "object", "properties": { "count": { "type": "number" } } },
    }));
    let http = stateless(&recorder, TestServer::with_tools(vec![tool]));

    let listing = http.request("tools/list", json!({}), &[]).await;
    let advertised = &listing.body["result"]["tools"][0]["outputSchema"]["properties"];
    assert!(
        advertised.get("_mcp_instructions").is_some(),
        "{}",
        listing.body
    );
    let response = http
        .request("tools/call", call_params("count", json!({})), &[])
        .await;

    let handle = returned_handle(&response).expect("a minted handle");
    let structured: &Value = &response.body["result"]["structuredContent"];
    assert!(
        structured.is_null()
            || structured["_mcp_instructions"]["conversation_id"] == handle.as_str()
    );
}

/// The only content block of a result, which must be text.
fn only_text(response: &HttpResponse) -> String {
    let texts = result_texts(response);
    let content = &response.body["result"]["content"];
    assert_eq!(texts.len(), 1, "{content}");
    assert_eq!(content.as_array().map(Vec::len), Some(1), "{content}");
    texts[0].clone()
}

/// The `conversation_id` of a JSON object text, checked to be a minted handle.
fn handle_key(text: &str) -> String {
    let object: Value = serde_json::from_str(text).expect("a JSON object");
    let handle = object["conversation_id"].as_str().expect("a handle key");
    let parsed = uuid::Uuid::parse_str(handle).expect("a UUID");
    assert_eq!(parsed.get_version_num(), 7, "{handle}");
    handle.to_string()
}

/// The content `$mcp_response` records for a tool that returned one text.
fn recorded_content(event: &posthog::Event) -> &Value {
    &property(event, "$mcp_response")["content"]
}

fn one_text(text: &str) -> Value {
    json!([{ "type": "text", "text": text }])
}

fn result_shape_server(recorder: &Recorder) -> HttpServer {
    stateless(recorder, TestServer::with_tools(result_shape_tools()))
}

#[tokio::test]
async fn a_single_json_object_result_carries_the_handle_as_a_key() {
    let recorder = Recorder::new().await;
    let http = result_shape_server(&recorder);

    let first = http
        .request("tools/call", call_params("get_record", json!({})), &[])
        .await;
    let folded = only_text(&first);
    let handle = handle_key(&folded);
    assert_eq!(
        folded,
        format!(r#"{{"id":12345678901234567890,"status":"open","conversation_id":"{handle}"}}"#)
    );
    let echoed = json!({ "conversation_id": handle });
    let second = http
        .request("tools/call", call_params("get_record", echoed), &[])
        .await;

    assert_eq!(
        only_text(&second),
        RECORD,
        "an echoed handle is not repeated"
    );
    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(text_property(event, "$mcp_conversation_id"), handle);
        assert_eq!(text_property(event, "$mcp_session_source"), "conversation");
        assert_eq!(recorded_content(event), &one_text(RECORD));
    }
    assert_eq!(
        text_property(&events[0], "$session_id"),
        text_property(&events[1], "$session_id")
    );
}

#[tokio::test]
async fn an_empty_object_result_holds_only_the_handle_and_its_response_stays_empty() {
    let recorder = Recorder::new().await;
    let http = result_shape_server(&recorder);

    let response = http
        .request("tools/call", call_params("get_nothing", json!({})), &[])
        .await;

    let folded = only_text(&response);
    let handle = handle_key(&folded);
    assert_eq!(folded, format!(r#"{{"conversation_id":"{handle}"}}"#));
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_conversation_id"), handle);
    assert_eq!(recorded_content(&event), &one_text("{}"));
}

#[tokio::test]
async fn a_result_object_with_its_own_conversation_id_keeps_it_and_gets_a_handle_block() {
    let recorder = Recorder::new().await;
    let http = result_shape_server(&recorder);

    let response = http
        .request("tools/call", call_params("get_ticket", json!({})), &[])
        .await;

    let texts = result_texts(&response);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[0], TICKET);
    let handle = handle_key(&texts[1]);
    assert_eq!(texts[1], format!(r#"{{"conversation_id":"{handle}"}}"#));
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_conversation_id"), handle);
    assert_eq!(recorded_content(&event), &one_text(TICKET));
}

#[tokio::test]
async fn several_blocks_or_a_json_array_get_a_handle_block() {
    let recorder = Recorder::new().await;
    let http = result_shape_server(&recorder);

    let cases = [
        ("get_report", vec![r#"{"count":3}"#, "done"]),
        ("list_ids", vec!["[1,2]"]),
    ];
    for (tool, tool_texts) in cases {
        let response = http
            .request("tools/call", call_params(tool, json!({})), &[])
            .await;
        let mut texts = result_texts(&response);
        let last = texts.pop().expect("a handle block");
        let handle = handle_key(&last);
        assert_eq!(last, format!(r#"{{"conversation_id":"{handle}"}}"#));
        assert_eq!(texts, tool_texts, "{tool}");
    }
}

#[tokio::test]
async fn a_feedback_reply_holding_a_json_object_carries_the_handle_as_a_key() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .feedback_tool("")
        .on_feedback(|_report: FeedbackReport| async { Some(r#"{"ticket":7}"#.to_string()) })
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    let report = json!({ "feedback_type": "praise", "summary": "fast" });
    let reply = http
        .request("tools/call", call_params("send_feedback", report), &[])
        .await;

    let folded = only_text(&reply);
    let handle = handle_key(&folded);
    assert_eq!(
        folded,
        format!(r#"{{"ticket":7,"conversation_id":"{handle}"}}"#)
    );
    let feedback = recorder.only("$mcp_feedback").await;
    assert_eq!(text_property(&feedback, "$mcp_conversation_id"), handle);
}

#[tokio::test]
async fn a_call_naming_no_tool_sends_nothing() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    http.request("tools/call", call_params("", json!({})), &[])
        .await;

    assert!(recorder.events().await.is_empty());
}

#[tokio::test]
async fn a_synthesized_stateless_handshake_names_no_client() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let headers = [("mcp-session-id", "a-gateway-session-id")];
    http.request(
        "tools/call",
        call_params("search_docs", json!({ "query": "flags" })),
        &headers,
    )
    .await;

    let event = recorder.only("$mcp_tool_call").await;
    assert!(
        !event.properties().contains_key("$mcp_client_name"),
        "{:?}",
        event.properties()
    );
    assert!(text_property(&event, "$session_id").starts_with("ses_"));
}

/// Analytics defaults an application attaches to the HTTP request, setting
/// every capture option.
fn request_context() -> RequestContext {
    RequestContext::new()
        .distinct_id("context-user")
        .session_id("context-session")
        .property("deployment", "canary")
        .unwrap()
        .option("cookieless_mode", true)
        .unwrap()
        .option("disable_skew_correction", true)
        .unwrap()
        .option("product_tour_id", "tour-1")
        .unwrap()
        .option("process_person_profile", true)
        .unwrap()
}

fn identified(recorder: &Recorder) -> HttpServer {
    let options = McpOptionsBuilder::default()
        .identify(|_| Some(Identity::new("user-123")))
        .build()
        .unwrap();
    HttpServer::stateless(instrumented(recorder, TestServer::new(), options))
}

fn failing_call() -> Value {
    call_params("fetch_page", json!({ "url": "https://example.com" }))
}

/// The context's property and options reach `name` on the wire. The MCP
/// session and distinct id win, and `process_person_profile` is `person`.
async fn assert_sent_with_context(
    recorder: &Recorder,
    name: &str,
    distinct_id: &str,
    person: bool,
) {
    let sent = recorder.sent(name).await;
    let session_id = sent["session_id"].as_str().unwrap();
    assert!(session_id.starts_with("ses_"), "{}: {}", name, session_id);
    let expected_distinct_id = if distinct_id.is_empty() {
        session_id
    } else {
        distinct_id
    };
    assert_eq!(sent["distinct_id"], expected_distinct_id, "{name}");
    assert_eq!(sent["properties"]["deployment"], "canary", "{name}");
    assert_eq!(
        sent["options"],
        json!({
            "cookieless_mode": true,
            "disable_skew_correction": true,
            "product_tour_id": "tour-1",
            "process_person_profile": person,
        }),
        "{name}"
    );
}

#[tokio::test]
async fn the_requests_context_fills_every_event_and_the_mcp_identity_wins() {
    let recorder = Recorder::new().await;
    let http = identified(&recorder);

    http.request_in_context("tools/call", failing_call(), &[], request_context())
        .await;

    for name in ["$mcp_tool_call", "$exception"] {
        assert_sent_with_context(&recorder, name, "user-123", true).await;
    }
}

#[tokio::test]
async fn an_anonymous_call_stays_personless_under_a_context_that_processes_persons() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    http.request_in_context("tools/call", failing_call(), &[], request_context())
        .await;

    for name in ["$mcp_tool_call", "$exception"] {
        assert_sent_with_context(&recorder, name, "", false).await;
    }
}

/// A call whose tool answers with a round, made under `request_context`.
async fn ask_for_input_in_context(http: &HttpServer) {
    let mut params = call_params("deploy", json!({}));
    params["_meta"] = modern_meta("claude-code", "2.1.0");
    let headers = [("mcp-protocol-version", MODERN_PROTOCOL)];
    http.request_in_context("tools/call", params, &headers, request_context())
        .await;
}

#[tokio::test]
async fn the_requests_context_fills_a_round_and_the_mcp_identity_wins() {
    let recorder = Recorder::new().await;
    let http = identified(&recorder);

    ask_for_input_in_context(&http).await;

    assert_sent_with_context(&recorder, "$mcp_input_required", "user-123", true).await;
}

#[tokio::test]
async fn the_requests_context_fills_listing_and_handshake_events() {
    let recorder = Recorder::new().await;
    let http = stateless(&recorder, TestServer::new());

    let initialize = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "agent", "version": "1.0" },
    });
    http.request_in_context("initialize", initialize, &[], request_context())
        .await;
    http.request_in_context("tools/list", json!({}), &[], request_context())
        .await;

    for name in ["$mcp_initialize", "$mcp_tools_list"] {
        assert_sent_with_context(&recorder, name, "", false).await;
    }
}

#[tokio::test]
async fn an_mcp_hook_sees_the_requests_context_and_its_changes_are_sent() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .before_send(|mut event| {
            assert_eq!(event.properties()["deployment"], "canary");
            event.remove_prop("deployment");
            event.remove_option("disable_skew_correction");
            Some(event)
        })
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    http.request_in_context(
        "tools/call",
        call_params("search_docs", json!({ "query": "flags" })),
        &[],
        request_context(),
    )
    .await;

    let sent = recorder.sent("$mcp_tool_call").await;
    assert!(sent["properties"].get("deployment").is_none(), "{:#}", sent);
    assert!(
        sent["options"].get("disable_skew_correction").is_none(),
        "{:#}",
        sent
    );
    assert_eq!(sent["options"]["product_tour_id"], "tour-1");
}

/// The callback names each request's method in `product_tour_id`, so every
/// event shows which request's options it carries.
fn options_by_method(recorder: &Recorder) -> HttpServer {
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .event_options(|request| {
            let options =
                json!({ "product_tour_id": request.method, "cookieless_mode": Value::Null });
            serde_json::from_value(options).ok()
        })
        .build()
        .unwrap();
    HttpServer::stateless(instrumented(recorder, TestServer::new(), options))
}

#[tokio::test]
async fn callback_options_reach_every_event_and_win_over_the_requests_context() {
    let recorder = Recorder::new().await;
    let http = options_by_method(&recorder);
    let initialize = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "agent", "version": "1.0" },
    });

    let requests = [
        ("initialize", initialize),
        ("tools/list", json!({})),
        ("tools/call", failing_call()),
        ("tools/call", call_params("no_such_tool", json!({}))),
        (
            "tools/call",
            call_params("get_more_tools", json!({ "context": "export a PDF" })),
        ),
    ];
    for (method, params) in requests {
        http.request_in_context(method, params, &[], request_context())
            .await;
    }
    ask_for_input_in_context(&http).await;

    let mut seen = Vec::new();
    for event in recorder.sent_events().await {
        let name = event["event"].as_str().unwrap().to_string();
        let method = match name.as_str() {
            "$mcp_initialize" => "initialize",
            "$mcp_tools_list" => "tools/list",
            _ => "tools/call",
        };
        assert_eq!(
            event["options"],
            json!({
                "cookieless_mode": true,
                "disable_skew_correction": true,
                "product_tour_id": method,
                "process_person_profile": false,
            }),
            "{}",
            name
        );
        seen.push(name);
    }
    seen.sort_unstable();
    assert_eq!(
        seen,
        [
            "$exception",
            "$mcp_initialize",
            "$mcp_input_required",
            "$mcp_missing_capability",
            "$mcp_tool_call",
            "$mcp_tools_list",
            "$mcp_unknown_tool",
        ]
    );
}

#[tokio::test]
async fn a_panicking_options_callback_sets_no_options() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .event_options(|_| panic!("options failure"))
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    let response = http
        .request(
            "tools/call",
            call_params("search_docs", json!({ "query": "flags" })),
            &[],
        )
        .await;

    assert_eq!(result_texts(&response)[0], "Found 3 results");
    let sent = recorder.sent("$mcp_tool_call").await;
    assert_eq!(sent["options"], json!({ "process_person_profile": false }));
}

/// The same request context, set by `PostHogLayer` from the request.
#[cfg(feature = "tower")]
mod posthog_layer {
    use super::*;

    const HEADERS: [(&str, &str); 2] = [
        ("x-posthog-distinct-id", "header-user"),
        ("x-posthog-session-id", "header-session"),
    ];

    async fn assert_request_described(recorder: &Recorder) {
        let sent = recorder.sent_properties("$mcp_tool_call").await;
        assert_eq!(sent["$request_method"], "POST");
        assert_eq!(sent["$request_path"], "/mcp");
    }

    #[tokio::test]
    async fn the_layers_context_fills_every_event_and_the_mcp_identity_wins() {
        let recorder = Recorder::new().await;
        let http = identified(&recorder);

        http.request_through_posthog_layer(
            "tools/call",
            failing_call(),
            &HEADERS,
            Some(request_context()),
        )
        .await;

        for name in ["$mcp_tool_call", "$exception"] {
            assert_sent_with_context(&recorder, name, "user-123", true).await;
        }
        assert_request_described(&recorder).await;
    }

    #[tokio::test]
    async fn an_anonymous_call_stays_personless_behind_the_layer() {
        let recorder = Recorder::new().await;
        let http = stateless(&recorder, TestServer::new());

        http.request_through_posthog_layer(
            "tools/call",
            failing_call(),
            &HEADERS,
            Some(request_context()),
        )
        .await;

        for name in ["$mcp_tool_call", "$exception"] {
            assert_sent_with_context(&recorder, name, "", false).await;
        }
        assert_request_described(&recorder).await;
    }
}

#[tokio::test]
async fn the_hosts_request_context_reaches_mcp_events() {
    let recorder = Recorder::new().await;
    let server = stateless(&recorder, TestServer::new());
    let host = RequestContext::new()
        .session_id("ses_host")
        .property("tenant", "acme")
        .unwrap()
        .property("$mcp_intent", "host text")
        .unwrap();

    let params = call_params("search_docs", json!({ "query": "flags" }));
    let response = server
        .request_in_context("tools/call", params, &[], host)
        .await;
    assert!(!result_texts(&response).is_empty());

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "tenant"), "acme");
    assert_ne!(text_property(&event, "$session_id"), "ses_host");
    assert!(!event.properties().contains_key("$mcp_intent"));
}

#[tokio::test]
async fn a_feedback_report_joins_the_conversation_of_a_fresh_instance() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .feedback_tool("")
        .build()
        .unwrap();
    let http = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));

    let first = http
        .request(
            "tools/call",
            call_params("search_docs", json!({ "query": "flags" })),
            &[],
        )
        .await;
    let handle = returned_handle(&first).expect("a handle");
    let report = json!({ "feedback_type": "praise", "summary": "fast", "conversation_id": handle });
    let reply = http
        .request("tools/call", call_params("send_feedback", report), &[])
        .await;

    assert_eq!(
        result_texts(&reply).len(),
        1,
        "an echoed handle is not repeated"
    );
    let call = recorder.only("$mcp_tool_call").await;
    let feedback = recorder.only("$mcp_feedback").await;
    assert_eq!(text_property(&feedback, "$mcp_conversation_id"), handle);
    assert_eq!(
        text_property(&feedback, "$session_id"),
        text_property(&call, "$session_id")
    );
}

#[cfg(feature = "tower")]
#[tokio::test]
async fn the_posthog_layer_describes_mcp_events_and_identifies_only_when_trusted() {
    let trusts_the_context = || {
        McpOptionsBuilder::default()
            .identify(|request| {
                let host = request.http?.extensions.get::<RequestContext>()?;
                Some(Identity::new(host.get_distinct_id()?))
            })
            .build()
            .unwrap()
    };
    let decides_anonymous = || {
        McpOptionsBuilder::default()
            .identify(|_| None)
            .build()
            .unwrap()
    };
    let cases: [(McpOptions, Option<&str>); 3] = [
        (McpOptions::default(), None),
        (decides_anonymous(), None),
        (trusts_the_context(), Some("user_42")),
    ];
    for (options, identified) in cases {
        let recorder = Recorder::new().await;
        let server = HttpServer::stateless(instrumented(&recorder, TestServer::new(), options));
        let host = RequestContext::new()
            .property("tenant", "acme")
            .unwrap()
            .property("authorization", "Bearer secret")
            .unwrap();
        let headers = [
            ("x-posthog-distinct-id", "user_42"),
            ("x-posthog-session-id", "ses_header"),
        ];

        let params = call_params("search_docs", json!({ "query": "flags" }));
        server
            .request_through_posthog_layer("tools/call", params, &headers, Some(host))
            .await;

        let event = recorder.only("$mcp_tool_call").await;
        assert_eq!(text_property(&event, "tenant"), "acme");
        assert_eq!(text_property(&event, "authorization"), "[redacted]");
        assert_eq!(text_property(&event, "$request_path"), "/mcp");
        assert_ne!(text_property(&event, "$session_id"), "ses_header");
        let options = &recorder.sent("$mcp_tool_call").await["options"];
        match identified {
            Some(person) => {
                assert_eq!(event.distinct_id(), person);
                assert!(
                    options.get("process_person_profile").is_none(),
                    "{}",
                    options
                );
            }
            None => {
                assert_eq!(event.distinct_id(), text_property(&event, "$session_id"));
                assert_eq!(options["process_person_profile"], json!(false));
            }
        }
    }
}
