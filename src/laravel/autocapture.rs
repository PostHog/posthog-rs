//! Server events that the provider captures when the application turns them
//! on, with the names and properties of the PHP integration.

use std::time::Duration;

use laravel::event::Event;
use laravel::queue::events::{JobOutcome, JobProcessed};

use crate::{Client, RequestContext};

/// The `laravel_request` event: one per matched request.
pub(super) fn request_event(
    route: &str,
    method: &str,
    status_code: u16,
    duration: Duration,
) -> crate::Event {
    let mut event = RequestContext::current()
        .unwrap_or_default()
        .event("laravel_request");
    let _ = event.insert_prop("route", route);
    let _ = event.insert_prop("method", method);
    let _ = event.insert_prop("status_code", status_code);
    let _ = event.insert_prop("duration_ms", duration_ms(duration));
    event
}

/// The `laravel_job` event: one per attempt that ends a job, successfully or not.
pub(super) fn job_event(processed: &JobProcessed) -> Option<crate::Event> {
    let outcome = match processed.outcome {
        JobOutcome::Succeeded => "success",
        JobOutcome::Failed => "failed",
        _ => return None,
    };
    let context = RequestContext::current()
        .or_else(super::context::recall)
        .unwrap_or_default();
    let mut event = context.event("laravel_job");
    let _ = event.insert_prop("name", processed.job.name.as_str());
    let _ = event.insert_prop("outcome", outcome);
    let _ = event.insert_prop("attempts", processed.job.attempt);
    let _ = event.insert_prop("duration_ms", duration_ms(*processed.duration));
    Some(event)
}

pub(super) async fn capture_job(
    processed: Event<JobProcessed>,
    client: laravel::container::Inject<Client>,
) {
    if let Some(event) = job_event(&processed) {
        client.capture(event);
    }
}

fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
