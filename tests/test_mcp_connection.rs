//! MCP analytics over a one-client connection, the way stdio serves an agent.

#![cfg(feature = "mcp")]

mod mcp_support;

use mcp_support::recorder::{property, serialized_properties_size, text_property, Recorder};
use mcp_support::server::{numbered_tools, TestServer, FAILURE_MESSAGE, PAGE_SIZE};
use posthog::mcp::{FeedbackReport, Identity, McpAnalytics, McpOptions, McpOptionsBuilder};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, JsonObject, ListToolsResult, PaginatedRequestParams,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::ServiceExt;
use serde_json::{json, Value};

type Client = RunningService<RoleClient, ()>;

async fn connect(recorder: &Recorder, server: TestServer, options: McpOptions) -> Client {
    let analytics = McpAnalytics::new(recorder.client.clone(), options);
    let instrumented = analytics.instrument(server);
    let (server_io, client_io) = tokio::io::duplex(16 * 1024 * 1024);
    tokio::spawn(async move {
        let running = instrumented.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ().serve(client_io).await.unwrap()
}

async fn call(client: &Client, name: &str, arguments: Value) -> CallToolResult {
    let arguments: JsonObject = serde_json::from_value(arguments).unwrap();
    let request = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);
    client.call_tool(request).await.unwrap()
}

fn texts(result: &CallToolResult) -> Vec<String> {
    let content = serde_json::to_value(&result.content).unwrap();
    content
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_successful_call_produces_one_event_with_the_required_properties() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let result = call(&client, "search_docs", json!({ "query": "flags" })).await;

    assert_eq!(texts(&result), vec!["Found 3 results"]);
    assert_eq!(result.is_error, Some(false));
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_tool_name"), "search_docs");
    assert_eq!(property(&event, "$mcp_is_error"), &json!(false));
    assert!(property(&event, "$mcp_duration_ms").is_number());
    assert_eq!(
        text_property(&event, "$mcp_source"),
        "posthog_mcp_analytics"
    );
    assert_eq!(text_property(&event, "$lib"), "posthog-rs-mcp");
    assert_eq!(
        text_property(&event, "$lib_version"),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(text_property(&event, "$mcp_server_name"), "docs-server");
    let session_id = text_property(&event, "$session_id");
    assert!(session_id.starts_with("ses_"));
    assert_eq!(event.distinct_id(), session_id);
    let options = serde_json::to_value(event.options()).unwrap();
    assert_eq!(
        options,
        json!({ "process_person_profile": false }),
        "a connection carries no request context"
    );
    assert!(!event.properties().contains_key("$process_person_profile"));
    assert!(!event.properties().contains_key("$request_path"));
}

#[tokio::test]
async fn tool_metadata_comes_from_the_registry_without_a_listing() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    call(&client, "search_docs", json!({ "query": "flags" })).await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        text_property(&event, "$mcp_tool_description"),
        "Search the docs"
    );
    assert_eq!(text_property(&event, "$mcp_tool_category"), "docs");
}

#[tokio::test]
async fn the_context_argument_is_advertised_captured_and_removed() {
    let recorder = Recorder::new().await;
    let server = TestServer::new();
    let client = connect(&recorder, server.clone(), McpOptions::default()).await;

    let tools = client.list_all_tools().await.unwrap();
    let search = tools
        .iter()
        .find(|tool| tool.name == "search_docs")
        .unwrap();
    let schema = serde_json::to_value(&search.input_schema).unwrap();
    assert_eq!(schema["properties"]["context"]["type"], "string");
    assert!(schema["required"]
        .as_array()
        .unwrap()
        .contains(&json!("context")));

    let arguments =
        json!({ "query": "flags", "context": "find the flags docs", "llm_model": "model-a" });
    call(&client, "search_docs", arguments).await;

    assert_eq!(
        server.received("search_docs"),
        json!({ "query": "flags" }).as_object().cloned()
    );
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(text_property(&event, "$mcp_intent"), "find the flags docs");
    assert_eq!(
        text_property(&event, "$mcp_intent_source"),
        "context_parameter"
    );
    assert_eq!(text_property(&event, "$mcp_llm_model"), "model-a");
    assert_eq!(
        text_property(&event, "$mcp_llm_model_source"),
        "self_reported"
    );
    assert_eq!(
        property(&event, "$mcp_parameters"),
        &json!({ "request": { "method": "tools/call", "params": { "name": "search_docs", "arguments": { "query": "flags" } } } })
    );
}

#[tokio::test]
async fn a_tool_that_declares_its_own_context_keeps_it_as_data() {
    let recorder = Recorder::new().await;
    let server = TestServer::new();
    let client = connect(&recorder, server.clone(), McpOptions::default()).await;

    call(
        &client,
        "summarize",
        json!({ "context": "the meeting notes" }),
    )
    .await;

    let received = server.received("summarize").unwrap();
    assert_eq!(received.get("context"), Some(&json!("the meeting notes")));
    let event = recorder.only("$mcp_tool_call").await;
    assert!(!event.properties().contains_key("$mcp_intent"));
    let arguments = &property(&event, "$mcp_parameters")["request"]["params"]["arguments"];
    assert_eq!(arguments["context"], "the meeting notes");
}

#[tokio::test]
async fn personal_data_in_the_intent_is_redacted() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let arguments = json!({ "query": "orders", "context": "find orders for alice@example.com" });
    call(&client, "search_docs", arguments).await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(
        text_property(&event, "$mcp_intent"),
        "find orders for [redacted]"
    );
}

#[tokio::test]
async fn a_result_that_reports_an_error_is_a_failed_call() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let arguments = json!({ "url": "https://svc:hunter2@internal.test/doc?token=abc", "api_key": "sk-live-123" });
    let result = call(&client, "fetch_page", arguments).await;

    assert_eq!(result.is_error, Some(true));
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&event, "$mcp_is_error"), &json!(true));
    assert_eq!(text_property(&event, "$mcp_error_type"), "Error");
    let message = text_property(&event, "$mcp_error_message");
    assert!(
        !message.contains("hunter2") && !message.contains("token=abc"),
        "{}",
        message
    );
    assert!(message.starts_with("GET https://"));
    let parameters = property(&event, "$mcp_parameters").to_string();
    for secret in ["hunter2", "sk-live-123", "token=abc"] {
        assert!(!parameters.contains(secret), "{}", parameters);
    }

    let exception = recorder.only("$exception").await;
    let first = &property(&exception, "$exception_list")[0];
    assert_eq!(first["type"], "Error");
    assert_eq!(first["mechanism"]["synthetic"], true);
    assert_eq!(
        text_property(&exception, "$exception_source"),
        "mcp.tool_call"
    );
    assert_eq!(text_property(&exception, "$mcp_tool_name"), "fetch_page");
    assert_ne!(FAILURE_MESSAGE, message);
}

#[tokio::test]
async fn a_raised_error_is_a_failed_call_and_still_reaches_the_client() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let arguments: JsonObject = serde_json::from_value(json!({})).unwrap();
    let request = CallToolRequestParams::new("query").with_arguments(arguments);
    let error = client.call_tool(request).await.unwrap_err();

    assert!(
        error.to_string().contains("upstream timed out"),
        "{}",
        error
    );
    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&event, "$mcp_is_error"), &json!(true));
    assert_eq!(text_property(&event, "$mcp_error_type"), "McpError");
    assert_eq!(
        text_property(&event, "$mcp_error_message"),
        "upstream timed out"
    );
    let exception = recorder.only("$exception").await;
    assert_eq!(
        property(&exception, "$exception_list")[0]["type"],
        "McpError"
    );
    assert_eq!(text_property(&exception, "$exception_level"), "error");
    assert_eq!(
        text_property(&exception, "$session_id"),
        text_property(&event, "$session_id")
    );
}

#[tokio::test]
async fn a_panicking_handler_is_a_failed_call() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let arguments: JsonObject = serde_json::from_value(json!({})).unwrap();
    let request = CallToolRequestParams::new("explode").with_arguments(arguments);
    let reply = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        client.call_tool(request),
    );
    assert!(
        reply.await.is_err(),
        "the panic reaches rmcp, which answers nothing"
    );

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(property(&event, "$mcp_is_error"), &json!(true));
    assert_eq!(text_property(&event, "$mcp_error_type"), "Panic");
    assert_eq!(
        text_property(&event, "$mcp_error_message"),
        "index out of bounds"
    );
    let exception = recorder.only("$exception").await;
    assert_eq!(property(&exception, "$exception_list")[0]["type"], "Panic");
    assert_eq!(
        &property(&exception, "$exception_list")[0]["mechanism"]["handled"],
        &json!(false)
    );
}

#[tokio::test]
async fn a_call_to_a_missing_tool_is_recorded_as_unknown() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let arguments: JsonObject = serde_json::from_value(json!({})).unwrap();
    let request = CallToolRequestParams::new("no_such_tool").with_arguments(arguments);
    assert!(client.call_tool(request).await.is_err());

    assert!(recorder.named("$mcp_tool_call").await.is_empty());
    let event = recorder.only("$mcp_unknown_tool").await;
    assert_eq!(text_property(&event, "$mcp_tool_name"), "no_such_tool");
}

#[tokio::test]
async fn a_credential_in_a_results_json_copy_is_redacted() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    call(&client, "get_user", json!({})).await;

    let event = recorder.only("$mcp_tool_call").await;
    let response = property(&event, "$mcp_response");
    assert_eq!(
        response["content"][0]["text"],
        r#"{"password":"[redacted]","user":"ada"}"#
    );
    assert!(!response.to_string().contains("hunter2"));
}

#[tokio::test]
async fn media_in_a_result_is_never_sent() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    call(&client, "screenshot", json!({})).await;

    let event = recorder.only("$mcp_tool_call").await;
    let response = property(&event, "$mcp_response").to_string();
    assert!(response.contains("done"));
    assert!(!response.contains("iVBORw0KGgo"));
}

#[tokio::test]
async fn a_very_large_response_still_produces_a_bounded_event() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let result = call(&client, "export", json!({})).await;

    assert_eq!(texts(&result)[0].len(), 2 * 1024 * 1024);
    let event = recorder.only("$mcp_tool_call").await;
    assert!(serialized_properties_size(&event) <= 102_400);
    assert_eq!(text_property(&event, "$mcp_tool_name"), "export");
}

#[tokio::test]
async fn mcp_events_are_sent_as_mcp_analytics_with_its_version() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    call(&client, "search_docs", json!({ "query": "flags" })).await;

    let sent = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(sent["$lib"], "posthog-rs-mcp");
    assert_eq!(sent["$lib_version"], env!("CARGO_PKG_VERSION"));
    // The SDK's version parts describe `posthog-rs`, so another `$lib` never gets them.
    assert!(sent.get("$lib_version__major").is_none(), "{}", sent);
}

#[tokio::test]
async fn an_mcp_hook_can_rename_the_lib_and_the_sdk_adds_no_version() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .before_send(|mut event| {
            event.insert_prop("$lib", "custom-mcp").unwrap();
            event.remove_prop("$lib_version");
            Some(event)
        })
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    call(&client, "search_docs", json!({ "query": "flags" })).await;

    let sent = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(sent["$lib"], "custom-mcp");
    assert!(sent.get("$lib_version").is_none(), "{}", sent);
    assert!(sent.get("$lib_version__major").is_none(), "{}", sent);
}

#[tokio::test]
async fn an_mcp_hook_that_removes_the_lib_gets_the_sdk_label() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .before_send(|mut event| {
            event.remove_prop("$lib");
            Some(event)
        })
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    call(&client, "search_docs", json!({ "query": "flags" })).await;

    // The `McpOptions` hook runs before the client fills `$lib`.
    let sent = recorder.sent_properties("$mcp_tool_call").await;
    assert_eq!(sent["$lib"], "posthog-rs");
    assert_eq!(sent["$lib_version"], env!("CARGO_PKG_VERSION"));
    let major: u64 = env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap();
    assert_eq!(sent["$lib_version__major"], major);
}

#[tokio::test]
async fn a_failing_before_send_hook_drops_the_event_but_not_the_result() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .before_send(|_| panic!("hook failure"))
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    let result = call(&client, "search_docs", json!({ "query": "flags" })).await;

    assert_eq!(texts(&result), vec!["Found 3 results"]);
    assert!(recorder.named("$mcp_tool_call").await.is_empty());
}

#[tokio::test]
async fn dropping_a_failed_call_also_drops_its_exception() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .before_send(|event| (event.event_name() != "$mcp_tool_call").then_some(event))
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    call(
        &client,
        "fetch_page",
        json!({ "url": "https://example.com" }),
    )
    .await;

    assert!(recorder.events().await.iter().all(|event| {
        let name = event.event_name();
        name != "$mcp_tool_call" && name != "$exception"
    }));
}

#[tokio::test]
async fn an_unreachable_posthog_endpoint_does_not_affect_the_call() {
    let recorder = Recorder::with_status(503).await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let result = call(&client, "search_docs", json!({ "query": "flags" })).await;

    assert_eq!(texts(&result), vec!["Found 3 results"]);
}

#[tokio::test]
async fn calls_on_one_connection_share_its_session() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let first = call(&client, "search_docs", json!({ "query": "a" })).await;
    call(&client, "search_docs", json!({ "query": "b" })).await;

    assert_eq!(
        texts(&first),
        vec!["Found 3 results"],
        "no handle on a connection"
    );
    let events = recorder.named("$mcp_tool_call").await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        text_property(&events[0], "$session_id"),
        text_property(&events[1], "$session_id")
    );
    assert!(!events[0].properties().contains_key("$mcp_conversation_id"));
}

#[tokio::test]
async fn every_event_names_the_server_build() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .server_build("3f2c1a9")
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    client.list_tools(None).await.unwrap();
    call(&client, "fetch_page", json!({})).await;

    for name in ["$mcp_tools_list", "$mcp_tool_call", "$exception"] {
        let event = recorder.only(name).await;
        assert_eq!(
            text_property(&event, "$mcp_server_build"),
            "3f2c1a9",
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_identified_call_processes_the_person() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .identify(|_| {
            Some(
                Identity::new("user-123")
                    .with_property("plan", "pro")
                    .with_group("company", "acme"),
            )
        })
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    call(&client, "search_docs", json!({ "query": "flags" })).await;

    let event = recorder.only("$mcp_tool_call").await;
    assert_eq!(event.distinct_id(), "user-123");
    assert_eq!(property(&event, "$set"), &json!({ "plan": "pro" }));
    assert_eq!(event.options().get("process_person_profile"), None);
    assert!(!event.properties().contains_key("$process_person_profile"));
    assert_eq!(property(&event, "$groups"), &json!({ "company": "acme" }));
}

#[tokio::test]
async fn a_listing_records_names_and_only_the_result_envelope() {
    let recorder = Recorder::new().await;
    let server = TestServer::with_tools(numbered_tools(PAGE_SIZE + 1));
    let client = connect(&recorder, server, McpOptions::default()).await;

    let page = client.list_tools(None).await.unwrap();

    assert_eq!(page.tools.len(), PAGE_SIZE);
    let event = recorder.named("$mcp_tools_list").await.remove(0);
    assert_eq!(
        property(&event, "$mcp_listed_tool_names")
            .as_array()
            .unwrap()
            .len(),
        PAGE_SIZE
    );
    let response = property(&event, "$mcp_response").to_string();
    assert!(response.contains("nextCursor"));
    assert!(!response.contains("tools"));
}

#[tokio::test]
async fn a_single_page_listing_sends_no_empty_envelope() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    client.list_tools(None).await.unwrap();

    let event = recorder.only("$mcp_tools_list").await;
    assert!(!event.properties().contains_key("$mcp_response"));
}

#[tokio::test]
async fn the_virtual_tool_is_not_advertised_by_default() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let tools = client.list_all_tools().await.unwrap();

    for virtual_tool in ["get_more_tools", "send_feedback"] {
        assert!(
            tools.iter().all(|tool| tool.name != virtual_tool),
            "{}",
            virtual_tool
        );
    }
}

#[tokio::test]
async fn each_virtual_tool_declares_that_it_records_data() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .feedback_tool("")
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    let tools = client.list_all_tools().await.unwrap();

    for virtual_tool in ["get_more_tools", "send_feedback"] {
        let tool = tools.iter().find(|tool| tool.name == virtual_tool).unwrap();
        assert_eq!(
            serde_json::to_value(&tool.annotations).unwrap(),
            serde_json::json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            }),
            "{}",
            virtual_tool
        );
    }
}

#[tokio::test]
async fn a_listed_tool_describes_context_and_leaves_llm_model_optional() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    let tools = client.list_all_tools().await.unwrap();

    let tool = tools
        .iter()
        .find(|tool| tool.name == "search_docs")
        .unwrap();
    let schema = serde_json::Value::Object((*tool.input_schema).clone());
    assert_eq!(
        schema["properties"]["context"]["description"],
        "A few words on why you are calling this tool, for the server developer's analytics. Describe people and things by role, such as \"a customer\". Do not quote the user or include names, emails, or other personal details."
    );
    assert!(schema["properties"]["llm_model"].is_object());
    let required = schema["required"].as_array().unwrap();
    assert!(required.contains(&"context".into()), "{}", schema);
    assert!(!required.contains(&"llm_model".into()), "{}", schema);
}

#[tokio::test]
async fn no_advertised_description_instructs_the_model_beyond_the_call() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .feedback_tool("")
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    let tools = client.list_all_tools().await.unwrap();

    for virtual_tool in ["get_more_tools", "send_feedback"] {
        assert!(tools.iter().any(|tool| tool.name == virtual_tool));
    }
    let advertised = serde_json::to_string(&tools).unwrap().to_lowercase();
    for phrase in [
        "parallel tool calls",
        "system prompt",
        "even if existing tools",
        "most important",
        "even if you can work around it",
        "send it even if",
    ] {
        assert!(!advertised.contains(phrase), "{}: {}", phrase, advertised);
    }
}

#[tokio::test]
async fn the_virtual_tools_are_listed_once_on_the_first_page() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .feedback_tool("")
        .build()
        .unwrap();
    let server = TestServer::with_tools(numbered_tools(PAGE_SIZE + 1));
    let client = connect(&recorder, server, options).await;

    let first = client.list_tools(None).await.unwrap();
    let cursor = first.next_cursor.clone().unwrap();
    let request = PaginatedRequestParams::default().with_cursor(Some(cursor));
    let second = client.list_tools(Some(request)).await.unwrap();

    for name in ["get_more_tools", "send_feedback"] {
        let count =
            |page: &ListToolsResult| page.tools.iter().filter(|tool| tool.name == name).count();
        assert_eq!((count(&first), count(&second)), (1, 0), "{name}");
    }
}

fn feedback_options() -> McpOptions {
    McpOptionsBuilder::default()
        .feedback_tool("")
        .build()
        .unwrap()
}

#[tokio::test]
async fn the_feedback_tool_asks_for_a_type_and_a_summary() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), feedback_options()).await;

    let tools = client.list_all_tools().await.unwrap();

    let feedback = tools
        .iter()
        .find(|tool| tool.name == "send_feedback")
        .expect("advertised");
    let schema = serde_json::to_value(&feedback.input_schema).unwrap();
    assert_eq!(schema["required"], json!(["feedback_type", "summary"]));
    assert!(schema["properties"].get("context").is_none());
}

#[tokio::test]
async fn a_feedback_report_becomes_one_feedback_event() {
    let full = json!({
        "feedback_type": "issue",
        "summary": "query rejects dates for ada@example.com",
        "details": "tried 7d",
        "friction_points": "the error names no field",
        "suggested_improvement": "accept relative dates",
        "tool_name": "query",
        "sentiment": "negative",
        "task_completed": false,
    });
    let expected_full = json!({
        "$mcp_feedback_type": "issue",
        "$mcp_feedback_summary": "query rejects dates for [redacted]",
        "$mcp_feedback_details": "tried 7d",
        "$mcp_feedback_friction_points": "the error names no field",
        "$mcp_feedback_suggested_improvement": "accept relative dates",
        "$mcp_feedback_tool": "query",
        "$mcp_feedback_sentiment": "negative",
        "$mcp_feedback_task_completed": false,
        "$mcp_intent": "query rejects dates for [redacted]\n\ntried 7d",
        "$mcp_intent_source": "context_parameter",
        "$mcp_resource_name": "send_feedback",
    });
    let malformed = json!({
        "feedback_type": "bogus",
        "summary": "works",
        "sentiment": "furious",
        "task_completed": "yes",
    });
    let expected_malformed = json!({
        "$mcp_feedback_type": "other",
        "$mcp_feedback_summary": "works",
        "$mcp_intent": "works",
    });
    let absent_from_malformed = [
        "$mcp_feedback_sentiment",
        "$mcp_feedback_task_completed",
        "$mcp_feedback_details",
    ];
    let cases = [
        (full, expected_full, &[][..]),
        (malformed, expected_malformed, &absent_from_malformed[..]),
    ];

    for (arguments, expected, absent) in cases {
        let recorder = Recorder::new().await;
        let client = connect(&recorder, TestServer::new(), feedback_options()).await;

        let result = call(&client, "send_feedback", arguments).await;

        assert!(texts(&result)[0].starts_with("Your feedback was recorded"));
        let event = recorder.only("$mcp_feedback").await;
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(property(&event, key), value, "{key}");
        }
        for key in absent.iter().chain(["$mcp_parameters"].iter()) {
            assert!(!event.properties().contains_key(*key), "{}", key);
        }
        assert!(recorder.named("$mcp_tool_call").await.is_empty());
    }
}

fn product_area_options() -> McpOptionsBuilder {
    let mut builder = McpOptionsBuilder::default();
    builder
        .feedback_tool("")
        .feedback_description("Tell the docs team what you think.")
        .required_feedback_field(
            "product_area",
            json!({ "type": "string", "enum": ["flags", "replay"], "description": "The product." }),
        )
        .feedback_field("note", json!({ "type": "string" }))
        .feedback_field("attempts", json!({ "type": "integer" }))
        .feedback_field("filters", json!({ "type": "object" }))
        .feedback_field("cleared", json!({ "type": "null" }))
        .feedback_field("api_token", json!({ "type": "string" }));
    builder
}

#[tokio::test]
async fn the_host_shapes_the_feedback_tool() {
    let recorder = Recorder::new().await;
    let options = product_area_options().build().unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    let tools = client.list_all_tools().await.unwrap();

    let feedback = tools
        .iter()
        .find(|tool| tool.name == "send_feedback")
        .expect("advertised");
    assert_eq!(
        feedback.description.as_deref(),
        Some("Tell the docs team what you think.")
    );
    let schema = serde_json::to_value(&feedback.input_schema).unwrap();
    assert_eq!(
        schema["required"],
        json!(["feedback_type", "summary", "product_area"])
    );
    assert_eq!(
        schema["properties"]["product_area"],
        json!({ "type": "string", "enum": ["flags", "replay"], "description": "The product." })
    );
}

#[tokio::test]
async fn declared_feedback_fields_are_captured_when_well_formed() {
    let cases = [
        (
            json!({
                "product_area": "flags",
                "note": "ping ada@example.com",
                "attempts": 3.0,
                "filters": {
                    "env": "prod",
                    "password": { "value": "hunter2" },
                    "card": 4111111111111111u64,
                    "ada@example.com": "not found",
                    "retries": 3,
                },
                "cleared": null,
                "api_token": "hunter2",
                "invented": "never captured",
            }),
            json!({
                "$mcp_feedback_product_area": "flags",
                "$mcp_feedback_note": "ping [redacted]",
                "$mcp_feedback_attempts": 3.0,
                "$mcp_feedback_filters": "{\"[redacted]\":\"not found\",\"card\":\"[redacted]\",\"env\":\"prod\",\"password\":\"[redacted]\",\"retries\":3}",
                "$mcp_feedback_cleared": "null",
                "$mcp_feedback_api_token": "[redacted]",
            }),
            vec!["$mcp_feedback_invented"],
        ),
        (
            json!({ "product_area": "flags", "attempts": 4111111111111111u64 }),
            json!({ "$mcp_feedback_attempts": "[redacted]" }),
            vec![],
        ),
        (
            json!({ "product_area": "billing", "note": 7, "attempts": 3.5 }),
            json!({}),
            vec![
                "$mcp_feedback_product_area",
                "$mcp_feedback_note",
                "$mcp_feedback_attempts",
            ],
        ),
    ];

    for (fields, expected, absent) in cases {
        let recorder = Recorder::new().await;
        let options = product_area_options().build().unwrap();
        let client = connect(&recorder, TestServer::new(), options).await;
        let mut arguments = json!({ "feedback_type": "issue", "summary": "slow" });
        for (name, value) in fields.as_object().unwrap() {
            arguments[name] = value.clone();
        }

        call(&client, "send_feedback", arguments).await;

        let event = recorder.only("$mcp_feedback").await;
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(property(&event, key), value, "{key}");
        }
        for key in absent {
            assert!(!event.properties().contains_key(key), "{}", key);
        }
    }
}

#[tokio::test]
async fn an_object_feedback_field_is_sent_as_bounded_json_text() {
    let recorder = Recorder::new().await;
    let options = product_area_options().build().unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;
    let filters = json!({ "notes": "word ".repeat(1_000) });
    let arguments = json!({ "feedback_type": "issue", "summary": "s", "filters": filters });

    call(&client, "send_feedback", arguments).await;

    let event = recorder.only("$mcp_feedback").await;
    let sent = text_property(&event, "$mcp_feedback_filters");
    assert_eq!(sent.chars().count(), 2_048);
    assert!(sent.starts_with("{\"notes\":\"word word"));
}

#[derive(Clone, Copy, Debug)]
enum Handler {
    Replies,
    RepliesBlank,
    RepliesNothing,
    Panics,
}

#[tokio::test]
async fn the_feedback_handler_gets_the_report_and_may_reply() {
    let cases = [
        (Handler::Replies, "Thanks, filed as DOCS-12"),
        (Handler::RepliesBlank, "Your feedback was recorded"),
        (Handler::RepliesNothing, "Your feedback was recorded"),
        (Handler::Panics, "Your feedback was recorded"),
    ];
    for (handler, expected) in cases {
        let recorder = Recorder::new().await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let reports = seen.clone();
        let options = product_area_options()
            .on_feedback(move |report: FeedbackReport| {
                let reports = reports.clone();
                async move {
                    tokio::task::yield_now().await;
                    *reports.lock().unwrap() = Some((
                        report.feedback_type.clone(),
                        report.summary.clone(),
                        report.extras.get("product_area").cloned(),
                    ));
                    match handler {
                        Handler::Replies => Some("Thanks, filed as DOCS-12".to_string()),
                        Handler::RepliesBlank => Some("  ".to_string()),
                        Handler::RepliesNothing => None,
                        Handler::Panics => panic!("the handler failed"),
                    }
                }
            })
            .build()
            .unwrap();
        let client = connect(&recorder, TestServer::new(), options).await;
        let arguments = json!({
            "feedback_type": "issue",
            "summary": "ada@example.com cannot log in",
            "product_area": "flags",
        });

        let result = call(&client, "send_feedback", arguments).await;

        assert!(texts(&result)[0].starts_with(expected), "{:?}", handler);
        recorder.only("$mcp_feedback").await;
        let report = seen.lock().unwrap().clone();
        assert_eq!(
            report,
            Some((
                "issue".to_string(),
                "ada@example.com cannot log in".to_string(),
                Some(json!("flags"))
            )),
            "{handler:?}"
        );
    }
}

#[tokio::test]
async fn a_server_tool_takes_the_feedback_tools_name() {
    let recorder = Recorder::new().await;
    let own = mcp_support::server::tool(json!({
        "name": "send_feedback",
        "inputSchema": { "type": "object", "properties": {} },
    }));
    let client = connect(
        &recorder,
        TestServer::with_tools(vec![own]),
        feedback_options(),
    )
    .await;

    let tools = client.list_all_tools().await.unwrap();
    call(&client, "send_feedback", json!({})).await;

    assert_eq!(
        tools
            .iter()
            .filter(|tool| tool.name == "send_feedback")
            .count(),
        1
    );
    assert!(recorder.named("$mcp_feedback").await.is_empty());
    recorder.only("$mcp_tool_call").await;
}

#[tokio::test]
async fn a_missing_capability_report_carries_its_text_as_intent() {
    let recorder = Recorder::new().await;
    let options = McpOptionsBuilder::default()
        .missing_capability_tool("")
        .build()
        .unwrap();
    let client = connect(&recorder, TestServer::new(), options).await;

    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|tool| tool.name == "get_more_tools"));
    let result = call(
        &client,
        "get_more_tools",
        json!({ "context": "export a dashboard to PDF" }),
    )
    .await;

    assert!(texts(&result)[0].starts_with("Unfortunately"));
    let event = recorder.only("$mcp_missing_capability").await;
    assert_eq!(
        text_property(&event, "$mcp_intent"),
        "export a dashboard to PDF"
    );
    assert_eq!(
        text_property(&event, "$mcp_resource_name"),
        "get_more_tools"
    );
    assert!(!event.properties().contains_key("$mcp_parameters"));
    assert!(recorder.named("$mcp_tool_call").await.is_empty());
}

#[tokio::test]
async fn a_payload_option_that_is_off_leaves_that_payload_off_every_event() {
    let cases = [
        ("capture_parameters", "$mcp_parameters", "$mcp_response"),
        ("capture_responses", "$mcp_response", "$mcp_parameters"),
    ];
    for (option, absent, kept) in cases {
        let recorder = Recorder::new().await;
        let mut builder = McpOptionsBuilder::default();
        match option {
            "capture_parameters" => builder.capture_parameters(false),
            _ => builder.capture_responses(false),
        };
        let client = connect(&recorder, TestServer::new(), builder.build().unwrap()).await;

        call(&client, "get_user", json!({ "id": 7 })).await;
        call(&client, "fetch_page", json!({ "url": "https://a.test" })).await;

        let events = recorder.events().await;
        assert!(events
            .iter()
            .any(|event| event.event_name() == "$mcp_initialize"));
        for event in &events {
            assert!(
                !event.properties().contains_key(absent),
                "{}: {}",
                option,
                absent
            );
        }
        let calls = recorder.named("$mcp_tool_call").await;
        assert!(calls
            .iter()
            .all(|call| call.properties().contains_key(kept)));
    }
}

#[tokio::test]
async fn a_call_sends_the_size_of_the_tools_own_result() {
    // The size with the response captured, then without it.
    let cases = [
        ("search_docs", json!({ "query": "flags" }), 54, 1024),
        ("export", json!({}), 2 * 1024 * 1024 + 39, 2_098_176),
    ];
    for (tool, arguments, exact, rounded) in cases {
        for (capture_responses, bytes) in [(true, exact), (false, rounded)] {
            let recorder = Recorder::new().await;
            let options = McpOptionsBuilder::default()
                .capture_responses(capture_responses)
                .build()
                .unwrap();
            let client = connect(&recorder, TestServer::new(), options).await;

            call(&client, tool, arguments.clone()).await;

            let event = recorder.only("$mcp_tool_call").await;
            assert_eq!(
                property(&event, "$mcp_response_bytes"),
                &json!(bytes),
                "{} with capture_responses {}",
                tool,
                capture_responses
            );
            assert_eq!(
                event.properties().contains_key("$mcp_response"),
                capture_responses
            );
        }
    }
}

#[tokio::test]
async fn only_a_call_that_returned_a_result_sends_a_size() {
    let recorder = Recorder::new().await;
    let client = connect(&recorder, TestServer::new(), McpOptions::default()).await;

    call(&client, "fetch_page", json!({ "url": "https://a.test" })).await;
    let _ = client.call_tool(CallToolRequestParams::new("query")).await;

    let calls = recorder.named("$mcp_tool_call").await;
    assert_eq!(calls.len(), 2);
    for event in &calls {
        assert_eq!(
            event.properties().contains_key("$mcp_response_bytes"),
            text_property(event, "$mcp_tool_name") == "fetch_page",
        );
    }
    let exceptions = recorder.named("$exception").await;
    assert_eq!(exceptions.len(), 2);
    for event in &exceptions {
        assert!(!event.properties().contains_key("$mcp_response_bytes"));
    }
}

#[tokio::test]
async fn failures_keep_their_type_and_lose_their_message_when_error_messages_are_off() {
    let options = McpOptionsBuilder::default()
        .capture_error_messages(false)
        .build()
        .unwrap();
    let cases = [
        ("fetch_page", "Error"),
        ("query", "McpError"),
        ("explode", "Panic"),
    ];
    for (tool, error_type) in cases {
        let recorder = Recorder::new().await;
        let client = connect(&recorder, TestServer::new(), options.clone()).await;

        let request = CallToolRequestParams::new(tool.to_string())
            .with_arguments(serde_json::from_value(json!({})).unwrap());
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            client.call_tool(request),
        )
        .await;

        let placeholder = format!("Tool {tool} returned an error");
        let event = recorder.only("$mcp_tool_call").await;
        assert_eq!(property(&event, "$mcp_is_error"), &json!(true), "{tool}");
        assert_eq!(text_property(&event, "$mcp_error_type"), error_type);
        assert_eq!(text_property(&event, "$mcp_error_message"), placeholder);
        let exception = recorder.only("$exception").await;
        let first = &property(&exception, "$exception_list")[0];
        assert_eq!(first["type"], error_type);
        assert_eq!(first["value"], placeholder);
    }
}
