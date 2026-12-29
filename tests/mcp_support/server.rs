//! A test server whose tools act out the spec's acceptance scenarios, and
//! that records the arguments each tool received.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use posthog::{Client, Event};
use tokio::sync::Notify;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InputRequests, InputRequiredResult, InputResponses, JsonObject, ListToolsResult,
    PaginatedRequestParams, ResultType, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};

pub const FAILURE_MESSAGE: &str = "GET https://svc:hunter2@internal.test/doc?token=abc failed";
pub const PAGE_SIZE: usize = 100;
pub const REQUEST_STATE: &str = "opaque-state";
/// What a form comes pre-filled with.
pub const PREFILLED: &str = "Grace Hopper";
const INVOICE_QUESTION: &str = "Send the invoice to ada@example.com?";
/// What `get_record` returns: one JSON object with an id beyond `f64`.
pub const RECORD: &str = r#"{"id":12345678901234567890,"status":"open"}"#;
/// What `get_ticket` returns: an object with its own `conversation_id`.
pub const TICKET: &str = r#"{"conversation_id":"crm-42"}"#;

#[derive(Clone, Default)]
pub struct TestServer {
    tools: Vec<Tool>,
    received: Arc<Mutex<Vec<ReceivedCall>>>,
    custom_events: Option<Arc<CustomEvents>>,
}

/// `search_docs` waits until its query is released, then captures
/// `docs_searched` through the host's client, as a tool handler would.
struct CustomEvents {
    client: Arc<Client>,
    gates: Mutex<HashMap<String, Arc<Notify>>>,
}

impl CustomEvents {
    fn gate(&self, query: &str) -> Arc<Notify> {
        let mut gates = self.gates.lock().unwrap();
        gates.entry(query.to_string()).or_default().clone()
    }

    async fn capture_after_release(&self, query: &str) {
        self.gate(query).notified().await;
        let mut event = posthog::RequestContext::current()
            .map(|context| context.event("docs_searched"))
            .unwrap_or_else(|| Event::new_anon("docs_searched"));
        event.insert_prop("query", query).unwrap();
        self.client.capture(event);
        if query.starts_with("spread") {
            self.capture_elsewhere().await;
        }
    }

    /// A batch, an event in a nested scope, and one from work that outlives
    /// the call.
    async fn capture_elsewhere(&self) {
        let context = posthog::RequestContext::current().unwrap_or_default();
        self.client
            .capture_batch(vec![context.event("docs_batched")], false);
        let nested = context.clone().property("step", "nested").unwrap();
        let client = self.client.clone();
        let nested_capture = async move { client.capture(Event::new_anon("docs_nested")) };
        nested.scope(nested_capture).await;
        let client = self.client.clone();
        let late = context.clone().scope(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            client.capture(context.event("docs_followed_up"));
        });
        tokio::spawn(late);
    }
}

struct ReceivedCall {
    tool: String,
    arguments: Option<JsonObject>,
}

impl TestServer {
    pub fn new() -> Self {
        Self::with_tools(standard_tools())
    }

    pub fn with_tools(tools: Vec<Tool>) -> Self {
        Self {
            tools,
            ..Self::default()
        }
    }

    /// A server whose `search_docs` captures a custom event, and fails when
    /// its query starts with `fail`.
    pub fn with_custom_events(client: Arc<Client>) -> Self {
        let custom_events = CustomEvents {
            client,
            gates: Mutex::default(),
        };
        Self {
            custom_events: Some(Arc::new(custom_events)),
            ..Self::new()
        }
    }

    /// Lets the `search_docs` call for `query` go on, before or after it waits.
    pub fn release(&self, query: &str) {
        let custom_events = self.custom_events.as_ref().expect("custom events");
        custom_events.gate(query).notify_one();
    }

    /// How many calls the tool named `name` has received. A `search_docs`
    /// call is counted before it waits for its release.
    pub fn calls(&self, name: &str) -> usize {
        let received = self.received.lock().unwrap();
        received.iter().filter(|call| call.tool == name).count()
    }

    /// The arguments the tool named `name` received last.
    pub fn received(&self, name: &str) -> Option<JsonObject> {
        let received = self.received.lock().unwrap();
        let last = received.iter().rev().find(|call| call.tool == name);
        last.map(|call| call.arguments.clone().unwrap_or_default())
    }
}

pub fn tool(value: Value) -> Tool {
    serde_json::from_value(value).unwrap()
}

fn object_schema(properties: Value) -> Value {
    json!({ "type": "object", "properties": properties })
}

fn standard_tools() -> Vec<Tool> {
    let simple =
        |name: &str| tool(json!({ "name": name, "inputSchema": object_schema(json!({})) }));
    vec![
        tool(json!({
            "name": "search_docs",
            "description": "Search the docs",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "additionalProperties": false,
            },
            "_meta": { "category": "docs" },
        })),
        tool(json!({
            "name": "summarize",
            "inputSchema": object_schema(json!({ "context": { "type": "string" } })),
        })),
        tool(json!({
            "name": "fetch_page",
            "inputSchema": object_schema(json!({ "url": { "type": "string" }, "api_key": { "type": "string" } })),
        })),
        simple("query"),
        simple("get_user"),
        simple("export"),
        simple("screenshot"),
        simple("deploy"),
        simple("send_invoice"),
        simple("delete_project"),
        simple("connect"),
        simple("sign_in"),
        simple("summarize_chat"),
        simple("mislabeled"),
        simple("mislabeled_error"),
        simple("explode"),
    ]
}

/// Tools of the spec's scenarios on where a minted handle goes, by the
/// shape of their result.
pub fn result_shape_tools() -> Vec<Tool> {
    [
        "get_record",
        "get_ticket",
        "get_report",
        "list_ids",
        "get_nothing",
    ]
    .iter()
    .map(|name| tool(json!({ "name": name, "inputSchema": object_schema(json!({})) })))
    .collect()
}

pub fn numbered_tools(count: usize) -> Vec<Tool> {
    (0..count)
        .map(|index| tool(json!({ "name": format!("tool_{index:03}"), "inputSchema": object_schema(json!({})) })))
        .collect()
}

fn text(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// A round asking for input under one key, with state only the server reads.
pub fn round(key: &str, request: Value) -> InputRequiredResult {
    let requests: InputRequests = serde_json::from_value(json!({ key: request })).unwrap();
    InputRequiredResult::new(Some(requests), Some(REQUEST_STATE.to_string()))
}

pub fn confirmation(message: &str) -> Value {
    json!({
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "message": message,
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "confirm": { "type": "boolean" },
                    "recipient": { "type": "string", "default": PREFILLED },
                },
            },
        },
    })
}

/// The round a tool answers with until the request answers its last question.
fn next_round(tool: &str, responses: Option<&InputResponses>) -> Option<InputRequiredResult> {
    let questions = match tool {
        "deploy" => vec![("confirm", confirmation("Deploy to production?"))],
        "send_invoice" => vec![("confirm", confirmation(INVOICE_QUESTION))],
        "delete_project" => vec![
            ("confirm", confirmation("Delete the project?")),
            ("type_name", confirmation("Type its name")),
        ],
        "sign_in" => vec![("password", confirmation("Confirm your sign-in"))],
        "summarize_chat" => {
            let request = json!({
                "method": "sampling/createMessage",
                "params": {
                    "systemPrompt": "Reply to Ada Lovelace",
                    "messages": [],
                    "maxTokens": 100,
                },
            });
            vec![("draft", request)]
        }
        "connect" => {
            let request = json!({
                "method": "elicitation/create",
                "params": {
                    "mode": "url",
                    "message": "Connect your account",
                    "url": "https://auth.example.com/start",
                    "elicitationId": "el-1",
                },
            });
            vec![("auth", request)]
        }
        _ => Vec::new(),
    };
    let answered = |key: &str| responses.is_some_and(|responses| responses.contains_key(key));
    let last_answered = questions.iter().rposition(|(key, _)| answered(key));
    let (key, request) = questions
        .into_iter()
        .nth(last_answered.map_or(0, |last| last + 1))?;
    Some(round(key, request))
}

fn declined(responses: Option<&InputResponses>) -> bool {
    let mut answers = responses.into_iter().flatten();
    answers.any(|(_, answer)| answer["action"] == "decline")
}

impl ServerHandler for TestServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools().build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("docs-server", "1.2.3"))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let start: usize = request
            .and_then(|request| request.cursor)
            .and_then(|cursor| cursor.parse().ok())
            .unwrap_or(0);
        let end = (start + PAGE_SIZE).min(self.tools.len());
        let mut page = ListToolsResult::with_all_items(self.tools[start..end].to_vec());
        if end < self.tools.len() {
            page.next_cursor = Some(end.to_string());
        }
        Ok(page)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.get_tool(&request.name).is_none() {
            return Err(McpError::invalid_params("tool not found", None));
        }
        let name = request.name.to_string();
        self.received.lock().unwrap().push(ReceivedCall {
            tool: name.clone(),
            arguments: request.arguments.clone(),
        });
        if let (Some(custom_events), "search_docs") = (&self.custom_events, name.as_str()) {
            let query = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("query")?.as_str());
            let query = query.unwrap_or_default().to_string();
            custom_events.capture_after_release(&query).await;
            if query.starts_with("fail") {
                return Err(McpError::internal_error("search failed", None));
            }
        }
        let responses = request.input_responses.as_ref();
        if let Some(round) = next_round(&name, responses) {
            return Ok(round.into());
        }
        if declined(responses) {
            return Ok(CallToolResult::error(vec![ContentBlock::text("declined")]).into());
        }
        let response = match name.as_str() {
            "fetch_page" => CallToolResult::error(vec![ContentBlock::text(FAILURE_MESSAGE)]).into(),
            "query" => return Err(McpError::internal_error("upstream timed out", None)),
            "get_user" => {
                let user = json!({ "user": "ada", "password": "hunter2" });
                let mut result = CallToolResult::structured(user.clone());
                result.content = vec![ContentBlock::text(user.to_string())];
                result.into()
            }
            "export" => text("x".repeat(2 * 1024 * 1024)).into(),
            "screenshot" => {
                let image = "iVBORw0KGgo".repeat(20_000);
                CallToolResult::success(vec![
                    ContentBlock::text("done"),
                    ContentBlock::image(image, "image/png"),
                ])
                .into()
            }
            "deploy" => text("deployed").into(),
            "mislabeled" => {
                let mut result = text("opaque-state for Ada");
                result.result_type = Some(ResultType::INPUT_REQUIRED);
                result.into()
            }
            "mislabeled_error" => {
                let mut result =
                    CallToolResult::error(vec![ContentBlock::text("opaque-state for Ada")]);
                result.result_type = Some(ResultType::INPUT_REQUIRED);
                result.into()
            }
            "explode" => panic!("index out of bounds"),
            "get_record" => text(RECORD).into(),
            "get_ticket" => text(TICKET).into(),
            "get_report" => CallToolResult::success(vec![
                ContentBlock::text(r#"{"count":3}"#),
                ContentBlock::text("done"),
            ])
            .into(),
            "list_ids" => text("[1,2]").into(),
            "get_nothing" => text("{}").into(),
            _ => text("Found 3 results").into(),
        };
        Ok(response)
    }
}
