use std::any::Any;
use std::panic::{resume_unwind, AssertUnwindSafe};

use std::future::Future;

use futures_util::future::{select, Either};
use futures_util::FutureExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, InputRequiredResult,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};

use super::request::RequestFacts;
use super::Instrumented;
use crate::mcp::call::{
    answer_virtual_call, complete_call, end_call, is_round, is_task_result, prepare_call, CallEnd,
    CallRequest, PreparedCall, ToolExistence,
};
use crate::mcp::capture::{Failure, InputChoices};
use crate::mcp::tools::catalog::ToolFacts;
use crate::mcp::tools::virtual_tools::VirtualTool;

const TOOLS_CALL: &str = "tools/call";
const PROTOCOL_ERROR_TYPE: &str = "McpError";
const ROUTER_UNKNOWN_TOOL: &str = "tool not found";
const VALIDATION_ERROR_TYPE: &str = "validation";
const INPUT_REQUIRED_ERROR_TYPE: &str = "input_required";
const PANIC_ERROR_TYPE: &str = "Panic";
const LEGACY_INPUT_REQUIRED: &str =
    "InputRequiredResult requires negotiated protocol version 2026-07-28 or newer";

impl<H: ServerHandler> Instrumented<H> {
    pub(super) async fn traced_call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let facts = self.request_facts(&context);
        if let Some(tool) = self.virtual_tool(&request.name) {
            return Ok(self
                .answer_virtual_tool(tool, &facts, &request)
                .await
                .into());
        }

        let registered = self.registered_facts(&request.name);
        let existence = match registered {
            Some(_) => ToolExistence::Registered,
            None => ToolExistence::Unknown,
        };
        let mut call = self.prepare(&facts, &request, registered, existence);
        let mut downstream = request;
        downstream.arguments = call.dispatch_arguments.clone();

        let tool_context = call.tool_scope.context.clone();
        let cancellation = context.ct.clone();
        let handler = async { self.inner.call_tool(downstream, context).await };
        let handled = AssertUnwindSafe(tool_context.scope(handler)).catch_unwind();
        let on_connection = call.on_connection.take();
        let (handled, on_connection) =
            release_when_cancelled(handled, cancellation.cancelled(), on_connection).await;
        call.on_connection = on_connection.flatten();
        match handled {
            Ok(outcome) => self.record_outcome(call, facts.modern_protocol, outcome),
            Err(panic) => {
                let failure = Failure::panicked(PANIC_ERROR_TYPE, panic_message(panic.as_ref()));
                end_call(&self.analytics.core, call, CallEnd::Failed(failure));
                resume_unwind(panic)
            }
        }
    }

    async fn answer_virtual_tool(
        &self,
        tool: VirtualTool,
        facts: &RequestFacts,
        request: &CallToolRequestParams,
    ) -> CallToolResult {
        let registered = Some(self.virtual_facts(tool));
        let call = self.prepare(facts, request, registered, ToolExistence::Registered);
        answer_virtual_call(&self.analytics.core, tool, call).await
    }

    fn record_outcome(
        &self,
        call: PreparedCall,
        modern_protocol: bool,
        outcome: Result<CallToolResponse, McpError>,
    ) -> Result<CallToolResponse, McpError> {
        let core = &self.analytics.core;
        match outcome {
            // A failure is a final outcome, whatever the result's label says.
            Ok(CallToolResponse::Complete(result))
                if is_round(&result) && result.is_error == Some(true) =>
            {
                let failure = Failure::reported(String::new());
                end_call(core, call, CallEnd::Failed(failure));
                Ok(CallToolResponse::Complete(result))
            }
            Ok(CallToolResponse::Complete(result)) if is_round(&result) => {
                let end = match modern_protocol {
                    true => CallEnd::InputRequired(None),
                    false => legacy_round_failure(),
                };
                end_call(core, call, end);
                Ok(CallToolResponse::Complete(result))
            }
            Ok(CallToolResponse::Complete(result)) if is_task_result(&result) => {
                end_call(core, call, CallEnd::TaskCreated);
                Ok(CallToolResponse::Complete(result))
            }
            Ok(CallToolResponse::Complete(result)) => Ok(CallToolResponse::Complete(
                complete_call(core, call, result),
            )),
            Ok(CallToolResponse::InputRequired(round)) => {
                end_call(core, call, input_required_end(&round, modern_protocol));
                Ok(CallToolResponse::InputRequired(round))
            }
            Ok(CallToolResponse::Task(task)) => {
                end_call(core, call, CallEnd::TaskCreated);
                Ok(CallToolResponse::Task(task))
            }
            Ok(other) => {
                end_call(core, call, CallEnd::Unrecorded);
                Ok(other)
            }
            Err(error) => {
                let end = self.error_end(&call, &error);
                end_call(core, call, end);
                Err(error)
            }
        }
    }

    fn prepare(
        &self,
        facts: &RequestFacts,
        request: &CallToolRequestParams,
        registered: Option<ToolFacts>,
        existence: ToolExistence,
    ) -> PreparedCall {
        let call = CallRequest {
            name: &request.name,
            arguments: request.arguments.as_ref(),
            registered,
            existence,
            input_choices: request.input_responses.as_ref().map(InputChoices::of),
        };
        prepare_call(&self.analytics.core, &facts.scope(TOOLS_CALL), call)
    }

    fn registered_facts(&self, name: &str) -> Option<ToolFacts> {
        let tool = self.inner.get_tool(name)?;
        let descriptor = serde_json::to_value(tool).ok()?;
        let enabled = self.analytics.core.injection.enabled;
        Some(ToolFacts::from_descriptor(&descriptor, enabled))
    }

    /// A call naming a tool the server neither registers nor listed, which
    /// the server rejected as unroutable, is not a tool call.
    fn error_end(&self, call: &PreparedCall, error: &McpError) -> CallEnd<'static> {
        let unroutable = error.code == ErrorCode::METHOD_NOT_FOUND
            || (error.code == ErrorCode::INVALID_PARAMS && error.message == ROUTER_UNKNOWN_TOOL);
        let unknown_tool = call.facts.is_none() && unroutable;
        if unknown_tool && !call.tool_name.trim().is_empty() {
            return CallEnd::UnknownTool;
        }
        let validation =
            (error.code == ErrorCode::INVALID_PARAMS).then(|| VALIDATION_ERROR_TYPE.to_string());
        let failure = Failure::thrown(PROTOCOL_ERROR_TYPE, error.message.to_string());
        CallEnd::Failed(failure.with_explicit_type(validation))
    }
}

/// Runs `handler` to its end, as the wrapped server would, but releases
/// `held` once the call is cancelled: `rmcp` only signals cancellation, so a
/// handler that ignores it could otherwise hold `held` for good. Gives `held`
/// back when the handler ended first.
async fn release_when_cancelled<T, H>(
    handler: impl Future<Output = T>,
    cancelled: impl Future<Output = ()>,
    held: H,
) -> (T, Option<H>) {
    let handler = std::pin::pin!(handler);
    let cancelled = std::pin::pin!(cancelled);
    match select(handler, cancelled).await {
        Either::Left((output, _)) => (output, Some(held)),
        Either::Right(((), handler)) => {
            drop(held);
            (handler.await, None)
        }
    }
}

/// `rmcp` answers a legacy client's round with an error, which ends the call
/// without a final outcome.
fn input_required_end(round: &InputRequiredResult, modern_protocol: bool) -> CallEnd<'_> {
    if !modern_protocol {
        return legacy_round_failure();
    }
    CallEnd::InputRequired(round.input_requests.as_ref())
}

/// A legacy client cannot take a round, so the call ends there.
fn legacy_round_failure() -> CallEnd<'static> {
    let failure = Failure::reported(LEGACY_INPUT_REQUIRED.to_string());
    CallEnd::Failed(failure.with_explicit_type(Some(INPUT_REQUIRED_ERROR_TYPE.to_string())))
}

/// `panic!` carries a `&str` or a `String`; anything else has no message.
fn panic_message(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::*;

    struct Released(Arc<AtomicBool>);

    impl Drop for Released {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_cancelled_call_releases_its_hold_while_its_handler_runs_on() {
        for cancelled in [true, false] {
            let released = Arc::new(AtomicBool::new(false));
            let (finish, finished) = tokio::sync::oneshot::channel::<()>();
            let (cancel, cancellation) = tokio::sync::oneshot::channel::<()>();
            let watched = released.clone();
            let handler = async move {
                finished.await.ok();
                watched.load(Ordering::SeqCst)
            };
            let cancellation = async move {
                if cancellation.await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            let run = tokio::spawn(release_when_cancelled(
                handler,
                cancellation,
                Released(released.clone()),
            ));

            if cancelled {
                cancel.send(()).unwrap();
            } else {
                drop(cancel);
            }
            tokio::task::yield_now().await;
            finish.send(()).unwrap();
            let (released_before_handler_ended, held) = run.await.unwrap();

            assert_eq!(released_before_handler_ended, cancelled);
            assert_eq!(held.is_some(), !cancelled);
        }
    }
}
