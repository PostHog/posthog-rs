//! What a `tools/call` decides before the tool runs: the arguments the tool
//! receives, the call's session and conversation, and what the agent said
//! about the call.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use serde_json::{json, Map, Value};

use super::finish::withheld_message;
use super::intent::{self, Intent, INFERRED};
use super::model::{self, Model};
use super::scope::RequestScope;
use super::tool_scope::ToolScope;
use crate::mcp::analytics::Core;
use crate::mcp::capture::{EventContext, InputChoices};
use crate::mcp::contract::arguments::{CONTEXT, CONVERSATION_ID};
use crate::mcp::request_info::RequestInfo;
use crate::mcp::session::{
    CallOnConnection, Conversation, SessionClaims, SessionSource, TransportSession,
};
use crate::mcp::tools::catalog::ToolFacts;
use crate::mcp::tools::ownership::{strip_owned_arguments, ArgumentFlags};
use crate::RequestContext;

const TOOLS_CALL: &str = "tools/call";

/// Whether the server has the tool a call names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolExistence {
    Registered,
    NotRegistered,
    /// The server has no registry analytics can read.
    Unknown,
}

pub(crate) struct CallRequest<'a> {
    pub(crate) name: &'a str,
    pub(crate) arguments: Option<&'a Map<String, Value>>,
    /// The tool as the server registered it, before injection.
    pub(crate) registered: Option<ToolFacts>,
    pub(crate) existence: ToolExistence,
    /// On a retry, what the user chose in the round it answers.
    pub(crate) input_choices: Option<InputChoices>,
}

pub(crate) struct PreparedCall {
    pub(crate) tool_name: String,
    pub(crate) sent_arguments: Option<Map<String, Value>>,
    pub(crate) dispatch_arguments: Option<Map<String, Value>>,
    pub(crate) existence: ToolExistence,
    pub(crate) facts: Option<ToolFacts>,
    pub(crate) context: EventContext,
    pub(crate) conversation: Conversation,
    pub(crate) intent: Option<Intent>,
    pub(crate) model: Option<Model>,
    pub(crate) parameters: Option<Value>,
    pub(crate) input_choices: Option<InputChoices>,
    pub(crate) started: Instant,
    /// Ends the call on a one-client connection when dropped.
    pub(crate) on_connection: Option<CallOnConnection>,
    /// The client names its conversation in `_meta`, so its listing showed no
    /// `conversation_id` and no `_mcp_instructions`.
    pub(crate) handle_free: bool,
    pub(crate) tool_scope: ToolScope,
}

/// Which analytics arguments a call may strip, and which it may read.
/// Stripping needs proof that analytics added the argument; reading only
/// needs no proof that the tool declares it.
struct ArgumentAccess {
    strip: ArgumentFlags,
    read: ArgumentFlags,
}

pub(crate) fn prepare_call(
    core: &Core,
    scope: &RequestScope<'_>,
    request: CallRequest<'_>,
) -> PreparedCall {
    let CallRequest {
        name,
        arguments: sent,
        registered,
        existence,
        input_choices,
    } = request;
    let facts = merge_facts(registered, core.catalog.get(name));
    let access = argument_access(core, facts.as_ref());

    let (transport, on_connection) = scope.transport.resolve_for_call();
    let client = scope.client_identity(transport.token_client.as_ref());
    let row = client.recognized_row();
    let handle_free = row.is_some_and(|row| row.handle_free);
    let client_conversation = row.and_then(|row| row.conversation(scope.meta));
    let conversation = match client_conversation {
        Some(_) => Conversation::default(),
        None => resolve_conversation(access.read, sent, handle_free, scope.transport),
    };
    let dispatch_arguments = dispatched_arguments(sent, access.strip);
    let info = scope.request_info(Some(name), sent);
    let claims = SessionClaims {
        client: client_conversation,
        handle: conversation.id.clone(),
        transport: transport.session,
    };
    let context = core.event_context(scope, client, claims, &info);
    let pending = conversation.minted && context.session.source == SessionSource::Conversation;
    let host = RequestContext::current().or_else(|| scope.request_context());
    let tool_scope = ToolScope::new(host, &context, pending);
    let parameters = core
        .options
        .capture_parameters
        .then(|| captured_parameters(name, dispatch_arguments.as_ref(), facts.is_none()));

    let mut call = PreparedCall {
        tool_name: name.to_string(),
        sent_arguments: sent.cloned(),
        intent: call_intent(core, scope, &info, access.read),
        model: call_model(core, scope, sent, access.read),
        dispatch_arguments,
        existence,
        facts,
        context,
        conversation,
        parameters,
        input_choices,
        started: scope.started,
        on_connection,
        handle_free,
        tool_scope,
    };
    call.tool_scope.context.withheld_panic_message =
        (!core.options.capture_error_messages).then(|| withheld_message(&call));
    call
}

/// Ownership comes from what the agent was shown, when this server listed
/// the tool; descriptions come from the registry, the server's own word.
fn merge_facts(registered: Option<ToolFacts>, listed: Option<ToolFacts>) -> Option<ToolFacts> {
    match (registered, listed) {
        (Some(registered), Some(listed)) => Some(ToolFacts {
            description: registered.description.or(listed.description),
            category: registered.category.or(listed.category),
            input_schema: registered.input_schema.or(listed.input_schema),
            injected: listed.injected,
            mirrors_instructions: listed.mirrors_instructions,
        }),
        (registered, listed) => registered.or(listed),
    }
}

fn argument_access(core: &Core, facts: Option<&ToolFacts>) -> ArgumentAccess {
    let owned = facts.map(|facts| facts.injected);
    ArgumentAccess {
        strip: owned.unwrap_or_default(),
        read: owned.unwrap_or(core.injection.enabled),
    }
}

/// An echoed handle wins. Without one, a request with no transport session
/// gets a new handle, the only way its later calls can join it, unless its
/// client names every conversation itself.
fn resolve_conversation(
    readable: ArgumentFlags,
    sent: Option<&Map<String, Value>>,
    handle_free: bool,
    transport: &TransportSession,
) -> Conversation {
    if !readable.conversation_id {
        return Conversation::default();
    }
    let echoed = sent
        .and_then(|arguments| arguments.get(CONVERSATION_ID))
        .and_then(Value::as_str);
    let conversation = Conversation::echoed(echoed);
    if conversation.is_present() || transport.carries_session() || handle_free {
        conversation
    } else {
        Conversation::minted()
    }
}

fn dispatched_arguments(
    sent: Option<&Map<String, Value>>,
    strip: ArgumentFlags,
) -> Option<Map<String, Value>> {
    let mut arguments = sent.cloned()?;
    strip_owned_arguments(&mut arguments, strip);
    Some(arguments)
}

fn call_intent(
    core: &Core,
    scope: &RequestScope<'_>,
    info: &RequestInfo<'_>,
    readable: ArgumentFlags,
) -> Option<Intent> {
    let can_read_context = core.options.context && readable.context;
    intent::from_client_metadata(scope)
        .or_else(|| sent_intent(info.arguments, can_read_context))
        .or_else(|| fallback_intent(core, info))
}

fn sent_intent(sent: Option<&Map<String, Value>>, can_read_context: bool) -> Option<Intent> {
    can_read_context
        .then(|| intent::from_context_argument(sent))
        .flatten()
}

fn call_model(
    core: &Core,
    scope: &RequestScope<'_>,
    sent: Option<&Map<String, Value>>,
    readable: ArgumentFlags,
) -> Option<Model> {
    core.options
        .capture_model
        .then(|| model::resolve(scope, sent, readable.llm_model))
        .flatten()
}

fn fallback_intent(core: &Core, info: &RequestInfo<'_>) -> Option<Intent> {
    let infer = core.options.intent_fallback.as_ref()?;
    match catch_unwind(AssertUnwindSafe(|| infer(info))) {
        Ok(inferred) => Intent::new(&inferred?, INFERRED),
        Err(_) => {
            tracing::warn!("MCP analytics intent fallback panicked; the call has no intent");
            None
        }
    }
}

/// The JSON-RPC request with only `name` and `arguments`: a retry's state is
/// never captured, and its answers only as `$mcp_input_responses`. When
/// analytics cannot tell who owns `context`, it is left out, because only the
/// intent gets personal data redacted.
fn captured_parameters(
    name: &str,
    dispatch_arguments: Option<&Map<String, Value>>,
    ownership_unknown: bool,
) -> Value {
    let mut arguments = dispatch_arguments.cloned().unwrap_or_default();
    if ownership_unknown {
        arguments.remove(CONTEXT);
    }
    json!({ "request": {
        "method": TOOLS_CALL,
        "params": { "name": name, "arguments": arguments },
    } })
}
