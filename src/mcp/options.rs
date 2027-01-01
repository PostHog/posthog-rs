//! Configuration. Defaults follow the configuration table of PostHog's MCP
//! analytics spec.

use std::future::Future;
use std::sync::Arc;

use derive_builder::Builder;
use serde_json::{Map, Value};

use super::contract::limits::MAX_NAME_LENGTH;
use super::feedback::{FeedbackField, FeedbackHandler, FeedbackReport};
use super::identity::Identity;
use super::request_info::RequestInfo;
use super::tools::virtual_tools::VirtualTool;
use crate::client::BeforeSendHook;
use crate::Event;

pub type IdentifyCallback = Arc<dyn Fn(&RequestInfo<'_>) -> Option<Identity> + Send + Sync>;
pub type IntentFallback = Arc<dyn Fn(&RequestInfo<'_>) -> Option<String> + Send + Sync>;
pub type SessionResolver = Arc<dyn Fn(&RequestInfo<'_>) -> Option<String> + Send + Sync>;
pub type EventOptionsCallback =
    Arc<dyn Fn(&RequestInfo<'_>) -> Option<Map<String, Value>> + Send + Sync>;

/// Configures MCP analytics. Build it with [`McpOptionsBuilder`].
///
/// ```
/// use posthog::mcp::{Identity, McpOptionsBuilder};
///
/// let options = McpOptionsBuilder::default()
///     .identify(|request| {
///         let user = request.http?.extensions.get::<String>()?;
///         Some(Identity::new(user.clone()))
///     })
///     .missing_capability_tool("get_more_tools")
///     .build()
///     .unwrap();
/// # let _ = options;
/// ```
#[derive(Builder, Clone)]
#[builder(default, build_fn(validate = "Self::validate"))]
pub struct McpOptions {
    /// Advertise a required `context` argument on every tool, in which the
    /// agent says why it calls the tool, captured as `$mcp_intent` (default:
    /// `true`).
    pub(crate) context: bool,
    /// Replaces the default description of the `context` argument. Keep the
    /// default's instruction to leave out personal and identifying details.
    #[builder(setter(into, strip_option))]
    pub(crate) context_description: Option<String>,
    /// Capture the model that made each call, from the request's `_meta`, or
    /// else from an advertised `llm_model` argument (default: `true`).
    pub(crate) capture_model: bool,
    /// Replaces the default description of the `llm_model` argument.
    #[builder(setter(into, strip_option))]
    pub(crate) model_description: Option<String>,
    /// Supplies the intent of a call whose agent stated none, captured with
    /// `$mcp_intent_source: "inferred"`. It runs before the tool does, so
    /// keep it fast.
    #[builder(setter(custom))]
    pub(crate) intent_fallback: Option<IntentFallback>,
    /// Conversation anchoring: advertise an optional `conversation_id`
    /// argument, hand the agent a handle on its first call, and group the
    /// calls that echo it into one session (default: `true`). The handle is
    /// added as a `conversation_id` key to a result that is exactly one text
    /// block holding a JSON object without one, and otherwise sent as a text
    /// block of its own after the tool's content. Without anchoring, every
    /// request of a stateless HTTP client is its own session, unless its
    /// client names the conversation in `_meta`.
    pub(crate) conversation_id: bool,
    /// Resolves the person each request acts for. Nothing else does: a
    /// distinct id in the host's request context, such as `PostHogLayer`'s
    /// `x-posthog-distinct-id`, comes from the MCP client, so it identifies a
    /// call only when this callback trusts it:
    ///
    /// ```
    /// # use posthog::mcp::{Identity, McpOptionsBuilder};
    /// # use posthog::RequestContext;
    /// let options = McpOptionsBuilder::default()
    ///     .identify(|request| {
    ///         let host = request.http?.extensions.get::<RequestContext>()?;
    ///         Some(Identity::new(host.get_distinct_id()?))
    ///     })
    ///     .build()
    ///     .unwrap();
    /// # let _ = options;
    /// ```
    #[builder(setter(custom))]
    pub(crate) identify: Option<IdentifyCallback>,
    /// Returns each request's session, ahead of every other source, sent
    /// with `$mcp_session_source: "host"`. The SDK hashes the value into
    /// `$session_id`, so keep it ASCII for other SDKs to agree. `None`, an
    /// empty string, or a panic falls through to the client's conversation
    /// id, the conversation handle, and the transport's session.
    #[builder(setter(custom))]
    pub(crate) session_resolver: Option<SessionResolver>,
    /// Supplies the capture options of each request's events.
    #[builder(setter(custom))]
    pub(crate) event_options: Option<EventOptionsCallback>,
    /// Send a `$exception` next to each failed call (default: `true`).
    pub(crate) exception_autocapture: bool,
    /// Send the call's arguments as `$mcp_parameters` (default: `true`).
    pub(crate) capture_parameters: bool,
    /// Send the call's result as `$mcp_response`, successful calls included,
    /// and what an `input_required` round asks for as `$mcp_input_requests`
    /// (default: `true`). Without it, a round still says what kind of input it
    /// asks for, and a call still sends the size of its result as
    /// `$mcp_response_bytes`, rounded up to the next multiple of 1,024 bytes.
    /// Remove that property in `before_send` to keep the size out too; the SDK
    /// still measures it.
    pub(crate) capture_responses: bool,
    /// Send the failure's message as `$mcp_error_message` and the
    /// `$exception` value (default: `true`). Without it both read `Tool
    /// <name> returned an error`; the error type and `$mcp_is_error` are still
    /// sent. A panic in a task the tool spawns with `spawn_blocking` or
    /// `tokio::spawn`, or inside a fresh `RequestContext::scope` it opens,
    /// still reaches the panic hook with its raw text.
    pub(crate) capture_error_messages: bool,
    /// Modifies or drops each MCP event after redaction and size bounds.
    /// Dropping a `$mcp_tool_call` also drops its `$exception`. A panic drops
    /// the event.
    #[builder(setter(custom))]
    pub(crate) before_send: Option<BeforeSendHook>,
    /// Advertise a virtual tool of this name (`get_more_tools` when blank)
    /// that agents call to report a capability the server lacks. It is
    /// answered by [`McpAnalytics::instrument`](super::McpAnalytics::instrument),
    /// never by the manual API, and is not advertised when the server has a
    /// tool of the same name. A server that implements neither `get_tool` nor
    /// a listing on the instrumented instance cannot tell analytics it has
    /// one, so give it a name the server's own tools do not use.
    #[builder(setter(into, strip_option))]
    pub(crate) missing_capability_tool: Option<String>,
    /// Advertise a virtual tool of this name (`send_feedback` when blank)
    /// that agents call to report a missing capability, a tool that failed or
    /// confused them, or one that worked well, sent as `$mcp_feedback`. Like
    /// `missing_capability_tool`, it is answered by
    /// [`McpAnalytics::instrument`](super::McpAnalytics::instrument) only.
    #[builder(setter(into, strip_option))]
    pub(crate) feedback_tool: Option<String>,
    /// Replaces the `send_feedback` tool's description.
    #[builder(setter(into, strip_option))]
    pub(crate) feedback_description: Option<String>,
    /// Report arguments the host adds to `send_feedback`, each sent as
    /// `$mcp_feedback_<name>` when the agent's value matches its schema.
    /// Declare them with [`McpOptionsBuilder::feedback_field`] and
    /// [`McpOptionsBuilder::required_feedback_field`]. Like the other
    /// feedback options, they need `feedback_tool`.
    #[builder(setter(custom))]
    pub(crate) feedback_fields: Vec<FeedbackField>,
    /// Sees each feedback report, after its event is sent, and may return the
    /// reply the agent gets instead of the default acknowledgement. A panic
    /// or a blank reply keeps the default. The `tools/call` waits for it, so
    /// the reply can depend on async work, such as filing a ticket. The SDK
    /// logs nothing of the report, but a panic message reaches the process's
    /// panic hook as usual.
    #[builder(setter(custom))]
    pub(crate) on_feedback: Option<FeedbackHandler>,
    /// The exact build the server runs, sent as `$mcp_server_build` on every
    /// event: an immutable value such as a commit SHA or an image digest, of
    /// 1 to 256 characters. [`McpOptionsBuilder::build`] rejects any other
    /// length rather than cut it.
    #[builder(setter(into, strip_option))]
    pub(crate) server_build: Option<String>,
}

impl Default for McpOptions {
    fn default() -> Self {
        Self {
            context: true,
            context_description: None,
            capture_model: true,
            model_description: None,
            intent_fallback: None,
            conversation_id: true,
            identify: None,
            session_resolver: None,
            event_options: None,
            exception_autocapture: true,
            capture_parameters: true,
            capture_responses: true,
            capture_error_messages: true,
            before_send: None,
            missing_capability_tool: None,
            feedback_tool: None,
            feedback_description: None,
            feedback_fields: Vec::new(),
            on_feedback: None,
            server_build: None,
        }
    }
}

impl std::fmt::Debug for McpOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOptions")
            .field("context", &self.context)
            .field("capture_model", &self.capture_model)
            .field("conversation_id", &self.conversation_id)
            .field("exception_autocapture", &self.exception_autocapture)
            .field("capture_parameters", &self.capture_parameters)
            .field("capture_responses", &self.capture_responses)
            .field("capture_error_messages", &self.capture_error_messages)
            .field("missing_capability_tool", &self.missing_capability_tool)
            .field("feedback_tool", &self.feedback_tool)
            .field("feedback_description", &self.feedback_description)
            .field("feedback_fields", &self.feedback_fields)
            .field("server_build", &self.server_build)
            .finish_non_exhaustive()
    }
}

impl McpOptions {
    pub(crate) fn virtual_tool_name(&self, tool: VirtualTool) -> Option<&str> {
        match tool {
            VirtualTool::MissingCapability => self.missing_capability_tool.as_deref(),
            VirtualTool::Feedback => self.feedback_tool.as_deref(),
        }
    }
}

impl McpOptionsBuilder {
    fn validate(&self) -> Result<(), String> {
        self.validate_virtual_tool_names()?;
        self.validate_feedback_fields()?;
        self.validate_server_build()
    }

    /// Declares a report argument `send_feedback` advertises, as a JSON
    /// Schema fragment with a `"type"`, such as
    /// `json!({ "type": "string", "enum": ["flags", "replay"] })`.
    pub fn feedback_field(&mut self, name: impl Into<String>, schema: Value) -> &mut Self {
        self.add_feedback_field(name.into(), schema, false)
    }

    /// Like [`feedback_field`](Self::feedback_field), advertised as
    /// required. Agents are asked for it; a report without it is still sent.
    pub fn required_feedback_field(&mut self, name: impl Into<String>, schema: Value) -> &mut Self {
        self.add_feedback_field(name.into(), schema, true)
    }

    /// An async handler, such as
    /// `|report| async move { tickets.file(report).await.ok() }`.
    pub fn on_feedback<F, Reply>(&mut self, handle: F) -> &mut Self
    where
        F: Fn(FeedbackReport) -> Reply + Send + Sync + 'static,
        Reply: Future<Output = Option<String>> + Send + 'static,
    {
        let handler: FeedbackHandler = Arc::new(move |report| Box::pin(handle(report)));
        self.on_feedback = Some(Some(handler));
        self
    }

    fn add_feedback_field(&mut self, name: String, schema: Value, required: bool) -> &mut Self {
        let field = FeedbackField {
            name,
            schema,
            required,
        };
        self.feedback_fields
            .get_or_insert_with(Vec::new)
            .push(field);
        self
    }

    fn validate_feedback_fields(&self) -> Result<(), String> {
        let fields = self.feedback_fields.as_deref().unwrap_or_default();
        let shaped = !fields.is_empty()
            || matches!(self.feedback_description, Some(Some(_)))
            || matches!(self.on_feedback, Some(Some(_)));
        let enabled = matches!(self.feedback_tool, Some(Some(_)));
        if shaped && !enabled {
            return Err("feedback options need feedback_tool".to_string());
        }
        for (index, field) in fields.iter().enumerate() {
            if let Some(problem) = field.problem() {
                return Err(problem);
            }
            if fields[..index]
                .iter()
                .any(|earlier| earlier.name == field.name)
            {
                return Err(format!("feedback field {:?} is declared twice", field.name));
            }
        }
        Ok(())
    }

    /// Two virtual tools under one name would leave one unreachable.
    fn validate_virtual_tool_names(&self) -> Result<(), String> {
        let configured = |field: &Option<Option<String>>| field.clone().flatten();
        let missing_capability = configured(&self.missing_capability_tool);
        let feedback = configured(&self.feedback_tool);
        let names = (
            VirtualTool::MissingCapability.name(missing_capability.as_deref()),
            VirtualTool::Feedback.name(feedback.as_deref()),
        );
        match names {
            (Some(left), Some(right)) if left == right => Err(format!(
                "missing_capability_tool and feedback_tool are both named {left:?}"
            )),
            _ => Ok(()),
        }
    }

    fn validate_server_build(&self) -> Result<(), String> {
        let Some(Some(build)) = &self.server_build else {
            return Ok(());
        };
        let length = build.chars().count();
        if !build.trim().is_empty() && length <= MAX_NAME_LENGTH {
            Ok(())
        } else {
            Err(format!(
                "server_build must be 1 to {MAX_NAME_LENGTH} characters and not blank, not {length}"
            ))
        }
    }

    pub fn identify<F>(&mut self, resolve: F) -> &mut Self
    where
        F: Fn(&RequestInfo<'_>) -> Option<Identity> + Send + Sync + 'static,
    {
        self.identify = Some(Some(Arc::new(resolve)));
        self
    }

    pub fn session_resolver<F>(&mut self, resolve: F) -> &mut Self
    where
        F: Fn(&RequestInfo<'_>) -> Option<String> + Send + Sync + 'static,
    {
        self.session_resolver = Some(Some(Arc::new(resolve)));
        self
    }

    /// Sets capture options, such as `disable_skew_correction`, on every
    /// event of a request: its tool call, its `$exception`, and its listing
    /// or handshake. Options set on a [`ToolCallRequest`](super::ToolCallRequest)
    /// win over these, and these win over the request context. An anonymous
    /// request keeps `process_person_profile: false`. A `null` value sets
    /// nothing. A panic sets no options.
    pub fn event_options<F>(&mut self, options: F) -> &mut Self
    where
        F: Fn(&RequestInfo<'_>) -> Option<Map<String, Value>> + Send + Sync + 'static,
    {
        self.event_options = Some(Some(Arc::new(options)));
        self
    }

    pub fn intent_fallback<F>(&mut self, infer: F) -> &mut Self
    where
        F: Fn(&RequestInfo<'_>) -> Option<String> + Send + Sync + 'static,
    {
        self.intent_fallback = Some(Some(Arc::new(infer)));
        self
    }

    pub fn before_send<F>(&mut self, hook: F) -> &mut Self
    where
        F: FnMut(Event) -> Option<Event> + Send + 'static,
    {
        self.before_send = Some(Some(BeforeSendHook::new(hook)));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_fields_must_be_new_names_with_a_type() {
        let string = serde_json::json!({ "type": "string" });
        let cases = [
            ("product_area", string.clone(), true),
            ("summary", string.clone(), false),
            ("type", string.clone(), false),
            ("tool", string.clone(), false),
            ("context", string.clone(), false),
            ("conversation_id", string.clone(), false),
            ("llm_model", string.clone(), false),
            ("product_area", serde_json::json!({ "enum": ["a"] }), false),
            ("product_area", serde_json::json!("string"), false),
            (" ", string.clone(), false),
        ];
        for (name, schema, accepted) in cases {
            let built = McpOptionsBuilder::default()
                .feedback_tool("")
                .feedback_field(name, schema.clone())
                .build();
            assert_eq!(built.is_ok(), accepted, "{name} {schema}");
        }
        let twice = McpOptionsBuilder::default()
            .feedback_tool("")
            .feedback_field("area", string.clone())
            .feedback_field("area", string.clone())
            .build();
        assert!(twice.is_err(), "a field declared twice");
        let without_tool = McpOptionsBuilder::default()
            .feedback_field("area", string)
            .build();
        assert!(without_tool.is_err(), "a field for a tool that is off");
    }

    #[test]
    fn virtual_tools_cannot_share_a_name() {
        let cases = [
            ("ask", "ask", false),
            ("", "get_more_tools", false),
            ("send_feedback", " ", false),
            ("", "", true),
            ("ask", "tell", true),
        ];
        for (missing_capability, feedback, accepted) in cases {
            let built = McpOptionsBuilder::default()
                .missing_capability_tool(missing_capability)
                .feedback_tool(feedback)
                .build();
            assert_eq!(
                built.is_ok(),
                accepted,
                "{missing_capability:?} {feedback:?}"
            );
        }
    }

    #[test]
    fn a_server_build_is_kept_whole_or_rejected() {
        let cases = [
            (String::new(), false),
            ("   ".to_string(), false),
            ("a".repeat(256), true),
            ("a".repeat(257), false),
            ("é".repeat(256), true),
        ];
        for (build, accepted) in cases {
            let built = McpOptionsBuilder::default()
                .server_build(build.clone())
                .build();
            assert_eq!(
                built.is_ok(),
                accepted,
                "{} characters",
                build.chars().count()
            );
            if let Ok(options) = built {
                assert_eq!(options.server_build.as_deref(), Some(build.as_str()));
            }
        }
    }

    #[test]
    fn defaults_follow_the_spec() {
        let options = McpOptionsBuilder::default().build().expect("valid");
        assert!(options.context && options.capture_model && options.conversation_id);
        assert!(options.exception_autocapture && options.capture_parameters);
        assert!(options.capture_responses && options.capture_error_messages);
        assert!(options.missing_capability_tool.is_none());
    }
}
