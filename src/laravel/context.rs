//! The request context, carried in Laravel's context so it reaches queued
//! jobs, `laravel::task::spawn`, background tasks, and streamed bodies.

use std::future::Future;

use laravel::context::Context;
use laravel::http::Request;

use crate::RequestContext;

/// The hidden Laravel context value that carries the PostHog context. Laravel
/// copies hidden values into queued jobs' payloads and spawned tasks, and keeps
/// them out of the logs.
const KEY: &str = "posthog";

/// The visitor's properties, which stay out of the Laravel context: Laravel
/// stores it in queued jobs' payloads, as the PHP integration keeps request
/// IPs out of its queue payload metadata.
const VISITOR_PROPERTIES: [&str; 3] = ["$ip", "$user_agent", "$raw_user_agent"];

/// Stores `context`, without the visitor's properties, in the current Laravel
/// context, so work that Laravel carries the context to can rebuild it.
pub(super) fn remember(context: &RequestContext) {
    if Context::current().is_some() {
        let mut context = context.clone();
        for key in VISITOR_PROPERTIES {
            context.properties.remove(key);
        }
        laravel::context::add_hidden(KEY, crate::request_context::to_json(&context));
    }
}

/// The PostHog context stored in the current Laravel context, if any.
pub(super) fn recall() -> Option<RequestContext> {
    Context::current()?;
    laravel::context::get_hidden::<serde_json::Value>(KEY)
        .and_then(crate::request_context::from_json)
}

/// Runs `future` in the PostHog context of the current task, or else the one
/// the Laravel context carries, such as in a queued job or a spawned task.
pub(super) async fn scoped<F: Future>(future: F) -> F::Output {
    match RequestContext::current().or_else(recall) {
        Some(context) => context.scope(future).await,
        None => future.await,
    }
}

/// The request's `$ip` and `$user_agent`, as the PHP and Python integrations send.
pub(super) fn client_properties(
    request: &Request,
    capture_ip: bool,
) -> Vec<(&'static str, String)> {
    let mut properties = Vec::new();
    if capture_ip {
        let ip = request.ip();
        if !ip.is_unspecified() {
            properties.push(("$ip", ip.to_string()));
        }
    }
    if let Some(user_agent) = request
        .header("user-agent")
        .map(str::trim)
        .filter(|user_agent| !user_agent.is_empty())
    {
        let user_agent: String = user_agent.chars().take(1000).collect();
        properties.push(("$raw_user_agent", user_agent.clone()));
        properties.push(("$user_agent", user_agent));
    }
    properties
}

/// The matched route's pattern, such as `/users/{user}`, which keeps IDs out of
/// the path. Before routing, or for an unmatched request, `None`.
pub(super) fn route_pattern(request: &Request) -> Option<String> {
    let uri = request.current_route()?.uri();
    Some(if uri.starts_with('/') {
        uri.to_string()
    } else {
        format!("/{uri}")
    })
}
