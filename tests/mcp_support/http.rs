//! Raw JSON-RPC over `rmcp`'s Streamable HTTP service, so a test controls
//! every header and `_meta` field a client sends.

use std::sync::atomic::{AtomicU64, Ordering};

use http_body_util::BodyExt;
use posthog::mcp::Instrumented;
use posthog::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServerHandler;
use serde_json::{json, Value};

use super::server::TestServer;

pub const MODERN_PROTOCOL: &str = "2026-07-28";

/// Serves the instrumented test server, or any other handler, such as one
/// that records its calls through the manual API.
pub struct HttpServer<S: ServerHandler = Instrumented<TestServer>> {
    service: StreamableHttpService<S, LocalSessionManager>,
    next_id: AtomicU64,
}

pub struct HttpResponse {
    pub session_id: Option<String>,
    pub body: Value,
}

impl<S: ServerHandler + Clone> HttpServer<S> {
    /// Every request is served by a fresh clone, with no session.
    pub fn stateless(server: S) -> Self {
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_sse_keep_alive(None);
        Self::new(server, config)
    }

    /// Legacy sessions, each bound to its `Mcp-Session-Id`.
    pub fn stateful(server: S) -> Self {
        let config = StreamableHttpServerConfig::default()
            .with_json_response(true)
            .with_sse_keep_alive(None);
        Self::new(server, config)
    }

    fn new(server: S, config: StreamableHttpServerConfig) -> Self {
        let service =
            StreamableHttpService::new(move || Ok(server.clone()), Default::default(), config);
        Self {
            service,
            next_id: AtomicU64::new(1),
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        headers: &[(&str, &str)],
    ) -> HttpResponse {
        self.send(self.http_request(method, params, headers)).await
    }

    /// A request carrying `context` as an extension, as application middleware
    /// attaches it.
    pub async fn request_in_context(
        &self,
        method: &str,
        params: Value,
        headers: &[(&str, &str)],
        context: RequestContext,
    ) -> HttpResponse {
        let mut request = self.http_request(method, params, headers);
        request.extensions_mut().insert(context);
        self.send(request).await
    }

    /// A request served behind `PostHogLayer`, with an application `context`
    /// extension when one is given.
    #[cfg(feature = "tower")]
    pub async fn request_through_posthog_layer(
        &self,
        method: &str,
        params: Value,
        headers: &[(&str, &str)],
        context: Option<RequestContext>,
    ) -> HttpResponse {
        use tower::{Layer, ServiceExt};

        let mut request = self.http_request(method, params, headers);
        if let Some(context) = context {
            request.extensions_mut().insert(context);
        }
        let layered = posthog::tower::PostHogLayer::new().layer(self.service.clone());
        let response = layered.oneshot(request).await.unwrap();
        read_response(response).await
    }

    pub async fn notify(&self, method: &str, headers: &[(&str, &str)]) {
        let message = json!({ "jsonrpc": "2.0", "method": method });
        self.send(post(message, headers)).await;
    }

    fn http_request(
        &self,
        method: &str,
        params: Value,
        headers: &[(&str, &str)],
    ) -> http::Request<String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let name = params["name"].as_str().unwrap_or_default().to_string();
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut all_headers = headers.to_vec();
        if is_modern(headers) {
            all_headers.push(("mcp-method", method));
            if !name.is_empty() {
                all_headers.push(("mcp-name", name.as_str()));
            }
        }
        post(message, &all_headers)
    }

    async fn send(&self, request: http::Request<String>) -> HttpResponse {
        read_response(self.service.handle(request).await).await
    }
}

fn post(message: Value, headers: &[(&str, &str)]) -> http::Request<String> {
    let mut request = http::Request::builder()
        .method("POST")
        .uri("http://localhost/mcp")
        .header("host", "localhost")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(message.to_string()).unwrap()
}

async fn read_response<B>(response: http::Response<B>) -> HttpResponse
where
    B: BodyExt,
    B::Error: std::fmt::Debug,
{
    let session_id = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    HttpResponse {
        session_id,
        body: parse_body(&String::from_utf8_lossy(&bytes)),
    }
}

/// 2026-07-28 requests repeat their method and name as standard headers.
fn is_modern(headers: &[(&str, &str)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("mcp-protocol-version") && *value == MODERN_PROTOCOL
    })
}

/// A JSON body, or the first message of a server-sent event stream.
fn parse_body(body: &str) -> Value {
    if let Ok(value) = serde_json::from_str(body) {
        return value;
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .find(|message| message.get("id").is_some())
        .unwrap_or(Value::Null)
}

/// `_meta` for a 2026-07-28 request, which carries its client on every call.
pub fn modern_meta(client_name: &str, client_version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": client_name, "version": client_version },
    })
}

pub fn call_params(name: &str, arguments: Value) -> Value {
    json!({ "name": name, "arguments": arguments })
}

pub fn result_texts(response: &HttpResponse) -> Vec<String> {
    let content = response.body["result"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    content
        .iter()
        .filter_map(|block| block["text"].as_str().map(str::to_string))
        .collect()
}

/// The handle a result's last content block carries, if it carries one.
pub fn returned_handle(response: &HttpResponse) -> Option<String> {
    let last = result_texts(response).pop()?;
    let block: Value = serde_json::from_str(&last).ok()?;
    block["conversation_id"].as_str().map(str::to_string)
}
