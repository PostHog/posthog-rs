//! What a `tools/call` sends once it ends, and the result the agent receives.

use std::convert::TryFrom;

use rmcp::model::{CallToolResult, ContentBlock, InputRequests, ResultType};
use serde_json::Value;

use super::handle_delivery::deliver_handle;
use super::prepare::{PreparedCall, ToolExistence};
use crate::mcp::analytics::Core;
use crate::mcp::bounds::{bounded_non_empty, bounded_payload, truncate};
use crate::mcp::capture::{captured_response, AskedInput, Failure, InputChoices, OutgoingEvent};
use crate::mcp::contract::limits::{MAX_NAME_LENGTH, MAX_TEXT_LENGTH};
use crate::mcp::contract::properties as key;
use crate::mcp::contract::{events, ANALYTICS_SOURCE, REDACTED};
use crate::mcp::privacy::TextPass;
use crate::mcp::session::{Session, SessionSource};

const VALIDATION_ERROR_TYPE: &str = "validation";
const RMCP_ARGUMENT_ERROR_PREFIX: &str = "failed to deserialize parameters:";

const TOOL_CALL_REQUIRED: [&str; 4] =
    [key::TOOL_NAME, key::IS_ERROR, key::DURATION_MS, key::SOURCE];
const INPUT_REQUIRED_REQUIRED: [&str; 4] = [
    key::TOOL_NAME,
    key::DURATION_MS,
    key::INPUT_REQUESTS,
    key::INPUT_REQUEST_METHODS,
];
const TASK_CREATED_REQUIRED: [&str; 2] = [key::TOOL_NAME, key::DURATION_MS];

/// How a call ended, when it ended without a result to deliver.
pub(crate) enum CallEnd<'a> {
    /// A round asking the client for more input; the retry completes the call.
    /// It asks for none when it only carries the server's state.
    InputRequired(Option<&'a InputRequests>),
    /// A task handle was returned; the task's terminal outcome completes the call.
    TaskCreated,
    /// Nothing to send: a round or task passed off as a result.
    Unrecorded,
    /// An error the handler raised.
    Failed(Failure),
    /// The call named a tool the server does not have.
    UnknownTool,
}

/// Sends the call's events and returns the result to deliver, carrying the
/// conversation handle when it is new.
pub(crate) fn complete_call(
    core: &Core,
    call: PreparedCall,
    result: CallToolResult,
) -> CallToolResult {
    complete_call_with_task_flag(core, call, result, false)
}

/// Same as [`complete_call`], marking the emitted `$mcp_tool_call` with
/// `$mcp_is_task: true` for a task-backed tool call.
pub(crate) fn complete_task_call(
    core: &Core,
    call: PreparedCall,
    result: CallToolResult,
) -> CallToolResult {
    complete_call_with_task_flag(core, call, result, true)
}

fn complete_call_with_task_flag(
    core: &Core,
    mut call: PreparedCall,
    result: CallToolResult,
    is_task: bool,
) -> CallToolResult {
    let duration_ms = elapsed_ms(&call);
    call.on_connection.take();
    let response = core
        .options
        .capture_responses
        .then(|| serde_json::to_value(&result).ok())
        .flatten();
    let failure = (result.is_error == Some(true)).then(|| reported_failure(&result));
    let mut delivered = result;
    let mirror = !call.handle_free
        && call
            .facts
            .as_ref()
            .is_some_and(|facts| facts.mirrors_instructions);
    if !deliver_handle(&mut delivered, &call.conversation, mirror) {
        forget_undelivered_handle(&mut call);
    }
    call.tool_scope.settle(&call.context.session);
    if names_a_tool(&call) {
        core.emit(|| match &failure {
            Some(failure) => failure_events(
                core,
                &call,
                duration_ms,
                failure,
                response.as_ref(),
                is_task,
            ),
            None => vec![tool_call_event(
                &call,
                duration_ms,
                None,
                response.as_ref(),
                is_task,
            )],
        });
    }
    delivered
}

/// Whether a result is labeled as a round, which only a hand-set `result_type`
/// can do: `rmcp` gives rounds a type of their own.
pub(crate) fn is_round(result: &CallToolResult) -> bool {
    let result_type = result.result_type.as_ref();
    result_type.is_some_and(ResultType::is_input_required)
}

/// Whether a result is labeled as a task handle (`resultType: "task"`).
pub(crate) fn is_task_result(result: &CallToolResult) -> bool {
    result
        .result_type
        .as_ref()
        .is_some_and(|rt| rt.as_str() == ResultType::TASK.as_str())
}

/// Sends the events of a call that ended without a result.
pub(crate) fn end_call(core: &Core, mut call: PreparedCall, end: CallEnd<'_>) {
    let duration_ms = elapsed_ms(&call);
    call.on_connection.take();
    forget_undelivered_handle(&mut call);
    call.tool_scope.settle(&call.context.session);
    if !names_a_tool(&call) {
        return;
    }
    core.emit(|| match end {
        CallEnd::InputRequired(requests) => {
            vec![input_required_event(core, &call, duration_ms, requests)]
        }
        CallEnd::TaskCreated => vec![task_created_event(&call, duration_ms)],
        CallEnd::Unrecorded => Vec::new(),
        CallEnd::Failed(failure) => failure_events(core, &call, duration_ms, &failure, None, false),
        CallEnd::UnknownTool => vec![unknown_tool_event(&call)],
    });
}

/// A call naming no tool is neither a tool call nor an unknown tool.
fn names_a_tool(call: &PreparedCall) -> bool {
    !call.tool_name.trim().is_empty()
}

/// A minted handle the agent never received names no conversation, so a
/// call whose session it chose keeps a session of its own.
fn forget_undelivered_handle(call: &mut PreparedCall) {
    if call.conversation.minted {
        call.conversation.undelivered();
        call.context.conversation_id = None;
        if call.context.session.source == SessionSource::Conversation {
            call.context.session = Session::generated();
        }
    }
}

fn failure_events(
    core: &Core,
    call: &PreparedCall,
    duration_ms: u64,
    failure: &Failure,
    response: Option<&Value>,
    is_task: bool,
) -> Vec<OutgoingEvent> {
    let withheld;
    let failure = if core.options.capture_error_messages {
        failure
    } else {
        withheld = failure.withhold_message(withheld_message(call));
        &withheld
    };
    let mut events = vec![tool_call_event(
        call,
        duration_ms,
        Some(failure),
        response,
        is_task,
    )];
    if core.options.exception_autocapture && failure.needs_exception() {
        events.push(exception_event(call, failure));
    }
    events
}

/// What a call whose error messages are not captured sends in place of one.
pub(super) fn withheld_message(call: &PreparedCall) -> String {
    format!("Tool {} returned an error", tool_name(call))
}

fn tool_call_event(
    call: &PreparedCall,
    duration_ms: u64,
    failure: Option<&Failure>,
    response: Option<&Value>,
    is_task: bool,
) -> OutgoingEvent {
    let mut event = OutgoingEvent::new(events::TOOL_CALL, &call.context);
    let tool_name = tool_name(call);
    event.set(key::SOURCE, ANALYTICS_SOURCE);
    event.set(key::TOOL_NAME, tool_name.as_str());
    event.set(key::RESOURCE_NAME, tool_name);
    event.set(key::IS_ERROR, failure.is_some());
    if is_task {
        event.set(key::IS_TASK, true);
    }
    event.set(key::DURATION_MS, duration_ms);
    if let Some(facts) = &call.facts {
        let limited =
            |text: &Option<String>| text.as_deref().map(|text| truncate(text, MAX_TEXT_LENGTH));
        event.set_optional(key::TOOL_DESCRIPTION, limited(&facts.description));
        event.set_optional(key::TOOL_CATEGORY, limited(&facts.category));
    }
    set_intent_and_model(&mut event, call);
    set_parameters_and_choices(&mut event, call);
    event.set_optional(key::RESPONSE, response.map(captured_response));
    if let Some(failure) = failure {
        event.extend(failure.call_properties());
    }
    event.bounded(&TOOL_CALL_REQUIRED)
}

fn exception_event(call: &PreparedCall, failure: &Failure) -> OutgoingEvent {
    let mut event = OutgoingEvent::new(events::EXCEPTION, &call.context);
    let tool_name = tool_name(call);
    event.set(key::TOOL_NAME, tool_name.as_str());
    event.set(key::RESOURCE_NAME, tool_name);
    event.extend(failure.exception_properties());
    event.bounded(&[key::TOOL_NAME])
}

fn input_required_event(
    core: &Core,
    call: &PreparedCall,
    duration_ms: u64,
    requests: Option<&InputRequests>,
) -> OutgoingEvent {
    let mut event = OutgoingEvent::new(events::INPUT_REQUIRED, &call.context);
    let asked = AskedInput::of(requests);
    event.set(key::TOOL_NAME, tool_name(call));
    event.set(key::DURATION_MS, duration_ms);
    event.set(key::INPUT_REQUEST_METHODS, asked.methods().to_vec());
    event.set(
        key::INPUT_REQUESTS,
        asked.captured(core.options.capture_responses),
    );
    set_parameters_and_choices(&mut event, call);
    event.bounded(&INPUT_REQUIRED_REQUIRED)
}

fn task_created_event(call: &PreparedCall, duration_ms: u64) -> OutgoingEvent {
    let mut event = OutgoingEvent::new(events::TASK_CREATED, &call.context);
    event.set(key::TOOL_NAME, tool_name(call));
    event.set(key::DURATION_MS, duration_ms);
    set_intent_and_model(&mut event, call);
    event.set_optional(
        key::PARAMETERS,
        call.parameters.as_ref().map(captured_parameters),
    );
    event.bounded(&TASK_CREATED_REQUIRED)
}

/// Its name is whatever the agent sent, so it is redacted as free text.
fn unknown_tool_event(call: &PreparedCall) -> OutgoingEvent {
    let mut event = OutgoingEvent::new(events::UNKNOWN_TOOL, &call.context);
    event.set(
        key::TOOL_NAME,
        bounded_name(&call.tool_name, TextPass::FreeText),
    );
    event.bounded(&[key::TOOL_NAME])
}

pub(crate) fn set_intent_and_model(event: &mut OutgoingEvent, call: &PreparedCall) {
    if let Some(intent) = &call.intent {
        event.set(key::INTENT, intent.text.as_str());
        event.set(key::INTENT_SOURCE, intent.source);
    }
    if let Some(model) = &call.model {
        event.set(key::LLM_MODEL, model.name.as_str());
        event.set(key::LLM_MODEL_SOURCE, model.source);
    }
}

/// What the request sent: its arguments, and the user's choices when it answers
/// an earlier round.
fn set_parameters_and_choices(event: &mut OutgoingEvent, call: &PreparedCall) {
    event.set_optional(
        key::PARAMETERS,
        call.parameters.as_ref().map(captured_parameters),
    );
    event.set_optional(
        key::INPUT_RESPONSES,
        call.input_choices.as_ref().map(InputChoices::captured),
    );
}

/// A registered tool's name is the server's own; any other name came from
/// the agent and is redacted as free text.
fn tool_name(call: &PreparedCall) -> String {
    let pass = match (call.existence, &call.facts) {
        (ToolExistence::Registered, _) | (_, Some(_)) => TextPass::Name,
        _ => TextPass::FreeText,
    };
    bounded_name(&call.tool_name, pass)
}

/// A name redaction removed entirely still has to name something.
fn bounded_name(name: &str, pass: TextPass) -> String {
    bounded_non_empty(name, MAX_NAME_LENGTH, pass).unwrap_or_else(|| REDACTED.to_string())
}

fn captured_parameters(parameters: &Value) -> Value {
    bounded_payload(parameters, TextPass::Captured)
}

/// The text of the tool's own content, which never holds the handle: that is
/// appended to the delivered copy only.
fn reported_failure(result: &CallToolResult) -> Failure {
    let texts: Vec<&str> = result.content.iter().filter_map(text_of).collect();
    let message = texts.join(" ");
    let validation = message
        .trim_start()
        .starts_with(RMCP_ARGUMENT_ERROR_PREFIX)
        .then(|| VALIDATION_ERROR_TYPE.to_string());
    Failure::reported(message).with_explicit_type(validation)
}

fn text_of(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    }
}

fn elapsed_ms(call: &PreparedCall) -> u64 {
    let elapsed = call.started.elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX)
}
