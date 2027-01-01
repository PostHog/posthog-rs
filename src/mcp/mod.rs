//! MCP analytics for servers built on [`rmcp`]: every tool call, with its
//! intent, model, latency, outcome and session, sent to PostHog as
//! `$mcp_*` events, with credentials and personal data redacted first.
//! Implements PostHog's cross-SDK MCP analytics spec.
//!
//! Enabled by the `mcp` feature, which needs Rust 1.88.
//!
//! ```no_run
//! # use rmcp::{ServerHandler, ServiceExt};
//! # async fn example<H: ServerHandler>(server: H) -> Result<(), Box<dyn std::error::Error>> {
//! let posthog = std::sync::Arc::new(posthog::client("phc_project_api_key").await);
//! let server = posthog::mcp::instrument(server, posthog.clone());
//! server.serve(rmcp::transport::stdio()).await?.waiting().await?;
//! posthog.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! # Request context
//!
//! Over HTTP, every event takes the [`RequestContext`](crate::RequestContext)
//! that `PostHogLayer` or the host's middleware placed in the request
//! extensions, as other events take the context of their scope. A context
//! scoped around the code that sends the event wins over it. The identity from
//! [`McpOptionsBuilder::identify`] stays the distinct ID; an anonymous event
//! keeps its MCP session ID and the `process_person_profile: false` option.
//! Context properties and options fill only the keys the event leaves unset,
//! before [`McpOptionsBuilder::before_send`] runs.
//!
//! # Sessions
//!
//! Every event's `$session_id` comes from the first of these that names one,
//! and its `$mcp_session_source` says which:
//!
//! 1. `"host"`: [`McpOptionsBuilder::session_resolver`].
//! 2. `"client_metadata"`: the conversation id a recognized client sends in a
//!    tool call's `_meta`: `openai/session` from ChatGPT and other
//!    `openai-mcp/` clients, Codex's `sessionId`, VS Code's
//!    `vscode.conversationId`, Claude's `com.anthropic/session`, or Cursor's
//!    `gen_ai.conversation.id`. ChatGPT sends one on every call, so it is
//!    offered no `conversation_id` argument.
//! 3. `"conversation"`: the conversation handle the agent echoes as
//!    `conversation_id`.
//! 4. `"transport"`: a replayed `Mcp-Session-Id`.
//! 5. `"generated"`: a session the SDK made for a one-client connection, such
//!    as stdio, or for a single stateless HTTP request.
//!
//! The value of a client's conversation id is hashed into `$session_id` and
//! never sent.
//!
//! Events a tool captures itself, through [`Client::capture`](crate::Client::capture),
//! carry its call's `$session_id` and `$mcp_session_source`: the handler runs
//! in a [`RequestContext`](crate::RequestContext) that holds them, and, when
//! [`McpOptionsBuilder::identify`] resolves a person, their distinct ID and
//! `$groups`; an anonymous call's context has neither, as its MCP events do. Build such an event with `RequestContext::current()` and
//! [`RequestContext::event`](crate::RequestContext::event) to take that
//! distinct ID. Work the handler spawns onto another task takes the context
//! only when scoped with [`RequestContext::scope`](crate::RequestContext::scope).
//! With the manual API, run the tool in
//! [`StartedToolCall::request_context`] for the same.
//! On a call that hands the agent a new conversation handle, these events wait
//! until the call ends, then take the call's final session; an immediate
//! capture, which cannot wait, carries no session.
//!
//! # Event options
//!
//! [`McpOptionsBuilder::event_options`] sets capture options on each request's
//! events, and [`ToolCallRequest::event_option`] on one call's. The call's
//! option wins over the callback's, and both win over the request context. An
//! anonymous event keeps `process_person_profile: false` over all of them.
//!
//! ```
//! use posthog::mcp::{McpOptionsBuilder, ToolCallRequest};
//!
//! let options = McpOptionsBuilder::default()
//!     .event_options(|_request| {
//!         let mut options = serde_json::Map::new();
//!         options.insert("disable_skew_correction".into(), true.into());
//!         Some(options)
//!     })
//!     .build()
//!     .unwrap();
//! let call = ToolCallRequest::new("search_docs", None)
//!     .event_option("product_tour_id", "onboarding")?;
//! # let _ = (options, call);
//! # Ok::<(), posthog::Error>(())
//! ```
//!
//! # Turn off payload capture
//!
//! Each call's arguments, result and failure message are sent by default, after
//! credential redaction. These payloads can still contain personal data, such
//! as email addresses. [`McpOptionsBuilder::capture_parameters`] and
//! [`McpOptionsBuilder::capture_responses`] turn off `$mcp_parameters` and
//! `$mcp_response`, and [`McpOptionsBuilder::capture_error_messages`] makes
//! `$mcp_error_message` and the `$exception` value read `Tool <name> returned
//! an error`. The error type and `$mcp_is_error` are still sent. An option that
//! is off leaves its payload out of the event.
//!
//! Each call that returns a result also sends its size as
//! `$mcp_response_bytes`: the UTF-8 bytes of the result's `content` and
//! `structuredContent` as JSON, before redaction and truncation. With
//! `capture_responses` off the size is still sent, rounded up to the next
//! multiple of 1,024 bytes. To leave it out, remove the property in
//! [`McpOptionsBuilder::before_send`]. That removes the number from the event,
//! not the work of measuring it.
//!
//! A panic inside a tool is covered only when it unwinds through the tool's own
//! future, in the call's [`RequestContext`](crate::RequestContext). One in a
//! task the tool starts with `spawn_blocking` or `tokio::spawn`, or in a fresh
//! `RequestContext::scope` the tool opens, reaches the process's panic hook
//! with its raw text, whatever these options say.
//!
//! An `isError` result's content is part of `$mcp_response`, so turn responses
//! off too to keep a failure's text out of the events.
//!
//! ```
//! use posthog::mcp::McpOptionsBuilder;
//!
//! let options = McpOptionsBuilder::default()
//!     .capture_parameters(false)
//!     .capture_responses(false)
//!     .capture_error_messages(false)
//!     .build()
//!     .unwrap();
//! # let _ = options;
//! ```
//!
//! # Client capabilities
//!
//! On the 2026-07-28 revision a client declares, on every request, the
//! optional capabilities it supports, in `_meta` under
//! `io.modelcontextprotocol/clientCapabilities`. Each MCP event of that
//! request, except a failed call's `$exception`, carries the declaration as
//! `$mcp_client_capabilities`: a sorted array of tokens built from the
//! object's keys, never its values. A key whose value is an object is a token,
//! and so is `<key>.<child>` for each of its keys whose value is an object, such
//! as `["elicitation", "elicitation.form", "sampling"]`. An empty
//! `elicitation` adds `elicitation.form`. Tokens over 128 Unicode code points are left
//! out, and at most 32 are sent. A request that declares nothing optional sends
//! `[]`; one without the key, or with a value that is not an object, sends no
//! property. The value comes only from the request's own `_meta`, whatever the
//! protocol revision and whether or not parameters are captured, never from the
//! handshake or an earlier request. `rmcp` rejects a 2026-07-28 request whose
//! declaration does not fit its own types before the server sees it. With the
//! manual API, pass the request's `_meta` as received, reserved keys included,
//! to [`ToolCallRequest::meta`].
//!
//! # Tools that ask for more input
//!
//! On the 2026-07-28 revision, a tool can answer a call with an
//! `InputRequiredResult`, such as a form asking the user to confirm. The client
//! asks the user, then retries the call with the answers. The round that asks
//! is not a tool call, so tool-call counts stay the same whether or not a tool
//! asks first:
//!
//! | Event | Sent for | Adds |
//! | --- | --- | --- |
//! | `$mcp_input_required` | Each round the client receives | `$mcp_input_requests`, what the round asks for, and `$mcp_input_request_methods` |
//! | `$mcp_tool_call` | The retry that completes or fails the call | `$mcp_input_responses`, what the user chose, such as `{"confirm": {"action": "accept"}}` |
//!
//! A retry that asks again is another `$mcp_input_required`, with both the new
//! requests and the choices made in the round before it. Both events carry the
//! call's arguments as `$mcp_parameters`.
//!
//! Only a question to the user keeps what it asks. Any other request, such as
//! sampling, keeps only its `method`, because it is a prompt built from the
//! conversation.
//!
//! Questions are redacted like `$mcp_response`. A question's `message` also has
//! emails, phone numbers, card numbers, IP addresses and social security numbers
//! removed, because servers often write the user's details into the question,
//! and is cut to 2,048 characters. Values a form comes pre-filled with (`default`
//! in `requestedSchema`) are dropped. An answer keeps only its `action`
//! (`accept`, `decline` or `cancel`), never what the user typed, and
//! `requestState` is never read. With [`McpOptionsBuilder::capture_responses`]
//! off, a question keeps only its `method` and `mode`.
//!
//! A client on an earlier revision cannot receive a round, so
//! [`McpAnalytics::instrument`] records its call as a failed `$mcp_tool_call`
//! with `$mcp_error_type: "input_required"`. The manual API records what the
//! caller says the client got: for such a client, end the call with
//! [`StartedToolCall::fail`] and the error type `input_required`, not with
//! [`StartedToolCall::input_required`].
//!
//! With the manual API, pass each request's `inputResponses` as received, and
//! finish a round with [`StartedToolCall::input_required`]. A round is not a
//! result to [`StartedToolCall::complete`] a call with:
//!
//! ```no_run
//! # use posthog::mcp::{McpAnalytics, ToolCallRequest};
//! # use rmcp::model::{CallToolRequestParams, CallToolResponse};
//! # fn run(
//! #     analytics: McpAnalytics,
//! #     params: CallToolRequestParams,
//! #     dispatch: impl Fn(&CallToolRequestParams) -> CallToolResponse,
//! # ) -> CallToolResponse {
//! let request = ToolCallRequest::new(params.name.clone(), params.arguments.clone())
//!     .input_responses(&params.input_responses);
//! let call = analytics.start_tool_call(request);
//! match dispatch(&params) {
//!     CallToolResponse::InputRequired(round) => {
//!         call.input_required(&round);
//!         round.into()
//!     }
//!     CallToolResponse::Complete(result) => call.complete(result).into(),
//!     task => task,
//! }
//! # }
//! ```

mod analytics;
mod bounds;
mod call;
mod capture;
mod contract;
mod feedback;
mod identity;
mod manual;
mod number;
mod options;
mod privacy;
mod request_info;
mod server;
mod session;
mod tools;

pub use analytics::McpAnalytics;
pub use feedback::{FeedbackHandler, FeedbackReport};
pub use identity::Identity;
pub use manual::{StartedToolCall, ToolCallError, ToolCallRequest, ToolRegistration};
pub use options::{
    EventOptionsCallback, IdentifyCallback, IntentFallback, McpOptions, McpOptionsBuilder,
    McpOptionsBuilderError, SessionResolver,
};
pub use request_info::RequestInfo;
pub use server::{instrument, Instrumented};
pub use session::{Connection, TransportSession};
