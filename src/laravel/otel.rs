//! Links exceptions to the OpenTelemetry trace Laravel exports.

use crate::error_tracking::{ErrorTrackingOptions, ErrorTrackingOptionsBuilder, TraceContext};

/// Error Tracking options whose exceptions carry the `$trace_id` and `$span_id`
/// of the active OpenTelemetry span, as Laravel's log lines do.
pub(super) fn error_tracking() -> ErrorTrackingOptions {
    ErrorTrackingOptionsBuilder::default()
        .trace_context_provider(active_span)
        .build()
        .expect("every Error Tracking option has a default")
}

fn active_span() -> Option<TraceContext> {
    use opentelemetry::trace::TraceContextExt;

    let context = opentelemetry::Context::current();
    if context.is_telemetry_suppressed() {
        return None;
    }
    let span = context.span();
    let span = span.span_context();
    span.is_valid()
        .then(|| TraceContext::new(span.trace_id().to_string(), span.span_id().to_string()))
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
    };

    use super::*;

    #[test]
    fn the_active_span_is_the_exceptions_trace_context() {
        assert!(active_span().is_none());

        let trace_id = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
        let span_id = SpanId::from_hex("00f067aa0ba902b7").unwrap();
        let span = SpanContext::new(
            trace_id,
            span_id,
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        );
        let _guard = opentelemetry::Context::current()
            .with_remote_span_context(span)
            .attach();

        let context = active_span().expect("a span is active");
        assert_eq!(
            format!("{context:?}"),
            format!(
                "{:?}",
                TraceContext::new("4bf92f3577b34da6a3ce929d0e0e4736", "00f067aa0ba902b7")
            )
        );
    }
}
