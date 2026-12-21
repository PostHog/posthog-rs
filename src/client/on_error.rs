//! The `on_error` observability hook and the failure types it surfaces.
//!
//! Registering a hook via [`ClientOptionsBuilder::on_error`] lets a caller
//! observe capture delivery, remote `/flags`, local-evaluation polling, and
//! storage failures without reverting to a blocking API. The hook receives a
//! [`PostHogError`], a `#[non_exhaustive]` enum with one variant per surface so
//! more can be added without breaking callers.
//!
//! # The hook is observability-only — never emit from it
//!
//! A hook MUST NOT call back into the SDK: do not `capture`/`capture_batch`/
//! `capture_exception`, and do not `flush`/`shutdown`. Emitting an event from
//! the hook while handling a *capture* failure forms an amplification loop — a
//! transport incident that drops one batch would have the hook enqueue more
//! events, which fail, which fire the hook again. Because the hook is `Fn +
//! Send + Sync` and invoked without holding any SDK lock, it may run
//! concurrently on multiple threads and must be internally thread-safe. Filter
//! for the signal you care about and surface it (log, counter, channel) —
//! nothing more.
//!
//! [`ClientOptionsBuilder::on_error`]: crate::ClientOptionsBuilder::on_error

use std::sync::Arc;

use crate::error::Error;

use std::collections::HashMap;
use uuid::Uuid;

use crate::capture_event::{
    duplicates_dropped, CaptureErrorResponse, EventResult, EventStatus, DUPLICATE_EVENT_UUID,
};
use crate::endpoints::Endpoint;

type OnErrorFn = dyn Fn(&PostHogError<'_>) + Send + Sync + 'static;
type SharedOnErrorHook = Arc<OnErrorFn>;

/// A registered `on_error` hook.
///
/// Crate-internal: callers register hooks through
/// [`ClientOptionsBuilder::on_error`](crate::ClientOptionsBuilder::on_error)
/// and never name this type. Cloning shares the same underlying closure (it is
/// `Arc`-backed), so a hook can be invoked from whichever thread reaches a
/// failure (the transport worker, a flags request, or the poller).
#[derive(Clone)]
pub(crate) struct OnErrorHook(SharedOnErrorHook);

impl OnErrorHook {
    pub(crate) fn new<F>(hook: F) -> Self
    where
        F: Fn(&PostHogError<'_>) + Send + Sync + 'static,
    {
        Self(Arc::new(hook))
    }

    /// Invoke the hook.
    pub(crate) fn apply(&self, failure: &PostHogError<'_>) {
        (self.0)(failure)
    }
}

/// A delivery, feature flag, local evaluation, remote configuration, storage,
/// or initialization failure, passed by reference to each registered `on_error`
/// hook.
///
/// `#[non_exhaustive]`: new variants may be added as more surfaces gain hook
/// coverage, so a `match` must include a wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum PostHogError<'a> {
    /// A capture batch the SDK gave up delivering (permanent reject, exhausted
    /// retries, serialization failure) or — on the V1 pipeline — a `2xx` whose
    /// per-event verdicts left events unpersisted after the retry budget.
    Capture(CaptureFailure<'a>),
    /// A remote `/flags` request that failed (transport error, non-success
    /// status, or an unparseable response body).
    FeatureFlags(FlagsFailure<'a>),
    /// A background local-evaluation definitions poll that failed (transport
    /// error, non-success status, or an unparseable response body). The SDK
    /// keeps serving the previously cached definitions.
    LocalEvaluation(LocalEvaluationFailure<'a>),
    /// A persistence operation failed. For queued events, a failed write or
    /// read loses that event. For client state, the in-memory state remains
    /// usable, and what could not be persisted may be lost when the process
    /// exits.
    Storage(StorageFailure<'a>),
    /// A stateful client could not be enabled. The returned client is disabled.
    #[cfg(feature = "stateful")]
    Initialization(InitializationFailure),
    /// A stateful remote-configuration request failed. Cached settings remain usable.
    #[cfg(feature = "stateful")]
    RemoteConfig(RemoteConfigFailure),
    /// A screenshot failed encoding, validation or terminal delivery.
    #[cfg(feature = "session-replay")]
    Replay(ReplayFailure),
}

/// A sanitized screenshot failure; never contains pixels, tokens or attribution.
#[cfg(feature = "session-replay")]
#[derive(Debug)]
#[non_exhaustive]
pub struct ReplayFailure {
    pub(crate) message: &'static str,
    pub(crate) status: Option<u16>,
}
#[cfg(feature = "session-replay")]
impl ReplayFailure {
    pub fn message(&self) -> &str {
        self.message
    }
    pub fn status(&self) -> Option<u16> {
        self.status
    }
}

/// A remote-configuration diagnostic without tokens, URLs or response bodies.
#[cfg(feature = "stateful")]
#[derive(Debug)]
#[non_exhaustive]
pub struct RemoteConfigFailure {
    pub(crate) message: &'static str,
    pub(crate) status: Option<u16>,
}

#[cfg(feature = "stateful")]
impl RemoteConfigFailure {
    /// Sanitized description of the load failure.
    pub fn message(&self) -> &str {
        self.message
    }

    /// Unsuccessful HTTP status, if the request received one.
    pub fn status(&self) -> Option<u16> {
        self.status
    }
}

/// A sanitized initialization diagnostic. It never contains the project token.
#[cfg(feature = "stateful")]
#[derive(Debug)]
#[non_exhaustive]
pub struct InitializationFailure {
    pub(crate) message: &'static str,
}

#[cfg(feature = "stateful")]
impl InitializationFailure {
    /// The configuration or local startup problem that disabled the client.
    pub fn message(&self) -> &str {
        self.message
    }
}

/// The persistence operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StorageOperation {
    /// Opening or acquiring exclusive ownership of a store.
    Open,
    /// Reading or decoding persisted data.
    Read,
    /// Writing or replacing persisted data.
    Write,
    /// Removing a persisted record.
    Remove,
}

/// Details of a storage failure. The callback runs on the thread performing
/// storage I/O, not on an ordinary capture caller.
///
/// For client state, a failed write does not roll back the in-memory state.
/// For queued events, a failed write leaves no record and the event is
/// dropped. An event whose record could not be removed after it left the
/// queue (delivered, reported lost, evicted, or unreadable) can come back
/// after a restart, as can an event in flight at shutdown.
#[derive(Debug)]
#[non_exhaustive]
pub struct StorageFailure<'a> {
    pub(crate) operation: StorageOperation,
    pub(crate) error: &'a StorageError,
}

/// An immutable snapshot of an I/O or decoding error. It preserves the error
/// kind, OS code and display message without retaining a backend's mutable source.
#[derive(Debug)]
#[non_exhaustive]
pub struct StorageError {
    kind: std::io::ErrorKind,
    raw_os_error: Option<i32>,
    message: String,
}

impl StorageError {
    #[cfg(any(feature = "stateful", test))]
    pub(crate) fn from_io(error: &std::io::Error) -> Self {
        Self {
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    /// The classification of the original I/O error.
    pub fn kind(&self) -> std::io::ErrorKind {
        self.kind
    }

    /// The OS error code, when the original error supplied one.
    pub fn raw_os_error(&self) -> Option<i32> {
        self.raw_os_error
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StorageError {}

impl StorageFailure<'_> {
    /// The operation that failed.
    pub fn operation(&self) -> StorageOperation {
        self.operation
    }

    /// An immutable diagnostic for the I/O or decoding error. The message may
    /// contain paths or other application context supplied by the backend.
    pub fn error(&self) -> &StorageError {
        self.error
    }
}

/// Details of a terminal capture batch failure.
///
/// Fields are read through accessors; the struct is `#[non_exhaustive]`.
///
/// Does not fire for shutdown-timeout, queue-full, `before_send`, or local
/// oversize-AI-event drops — those are not delivery failures.
#[derive(Debug)]
#[non_exhaustive]
pub struct CaptureFailure<'a> {
    pub(crate) endpoint: Endpoint,
    pub(crate) error: Option<&'a Error>,
    pub(crate) status: Option<u16>,
    pub(crate) attempt: u32,
    pub(crate) event_count: usize,
    pub(crate) historical_migration: bool,
    pub(crate) request_id: Option<&'a Uuid>,
    pub(crate) results: &'a HashMap<Uuid, EventResult>,
    pub(crate) error_response: Option<&'a CaptureErrorResponse>,
}

impl<'a> CaptureFailure<'a> {
    /// The capture endpoint the failed batch targeted: [`Endpoint::Capture`]
    /// for `capture`/`capture_batch`, [`Endpoint::CaptureAi`] for
    /// `capture_ai`/`capture_ai_batch`. Lets one hook tell the lanes apart.
    /// [`FlagsFailure::endpoint`] is the request URL instead.
    pub fn endpoint_kind(&self) -> Endpoint {
        self.endpoint
    }

    /// The batch-level cause: a permanent reject, exhausted transport/HTTP
    /// retries, or a serialization failure.
    ///
    /// `None` when the request succeeded (`2xx`) but individual events were
    /// rejected or exhausted finite retries. With persistent delivery, permanent
    /// failures can be reported while retryable events remain queued; `None`
    /// does not mean the original batch has finished. Inspect
    /// [`event_results`](Self::event_results).
    pub fn error(&self) -> Option<&Error> {
        self.error
    }

    /// The HTTP status of the final attempt, or `None` when no response was
    /// received (a transport error or a serialization failure before sending).
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The failing attempt number (equals the configured maximum on exhaustion).
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Number of events this failure dropped (lost).
    ///
    /// Counts only undelivered events (`retry`/`drop`). With finite retries this
    /// includes losses finalized on earlier attempts. Persistent delivery counts
    /// only permanent losses in this callback, not retained retryable events or
    /// losses reported by earlier callbacks. This can be smaller than
    /// [`event_results`](Self::event_results)`.len()`, which also reports persisted
    /// `ok`/`warning` verdicts; filter by status before treating an entry as lost.
    ///
    /// It also counts each copy capture dropped because an earlier event in the
    /// same request had its uuid, as reported by an entry's
    /// [`duplicates_dropped`](EventResult::duplicates_dropped).
    pub fn event_count(&self) -> usize {
        self.event_count
    }

    /// Whether the batch was a historical-migration batch.
    pub fn historical_migration(&self) -> bool {
        self.historical_migration
    }

    /// The capture `posthog-request-id` of the final attempt, when one was
    /// sent. `None` for a serialization failure where no request reached the
    /// wire.
    pub fn request_id(&self) -> Option<&Uuid> {
        self.request_id
    }

    /// Per-event server verdicts for the capture batch.
    ///
    /// Maps event UUID to its [`EventResult`]. Includes persisted (`ok`/`warning`)
    /// as well as lost (`retry`/`drop`) verdicts, so this map can be larger than
    /// [`event_count`](Self::event_count); filter by
    /// [`EventStatus`](crate::EventStatus) to isolate the failures.
    ///
    /// With finite retries, includes all verdicts the batch collected: complete
    /// when [`error`](Self::error) is `None`, or possibly partial on a batch-level
    /// failure. With persistent delivery, a callback can report permanent failures
    /// before the batch finishes. Retained retryable events are absent from this
    /// map, and later callbacks can omit verdicts reported by earlier callbacks.
    ///
    /// An entry's [`duplicates_dropped`](EventResult::duplicates_dropped) counts
    /// lost copies that shared its uuid; they have no entry of their own.
    pub fn event_results(&self) -> &HashMap<Uuid, EventResult> {
        self.results
    }

    /// One line with every `drop` and `retry` reason in the batch and its count, drops first
    /// and most frequent first, for example `drop/invalid_options=2, retry/not_persisted=1`,
    /// or an empty string when nothing was lost. Dropped duplicate copies show as
    /// `drop/duplicate_event_uuid`.
    ///
    /// Reasons come from the server, so the summary strips control characters and line
    /// separators, cuts each reason to 64 characters, and shows a missing one as `unspecified`.
    ///
    /// ```no_run
    /// use posthog::{ClientOptionsBuilder, PostHogError};
    ///
    /// let options = ClientOptionsBuilder::default()
    ///     .api_key("phc_example".to_string())
    ///     .on_error(|failure| {
    ///         if let PostHogError::Capture(capture) = failure {
    ///             eprintln!(
    ///                 "{} event(s) lost: {}",
    ///                 capture.event_count(),
    ///                 capture.verdict_summary()
    ///             );
    ///         }
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn verdict_summary(&self) -> String {
        verdict_summary(self.results)
    }

    /// The structured error body returned by the capture backend on a
    /// non-`2xx` response (`error`, `error_description`, `error_uri`), when the
    /// body parsed as one. `None` for a transport error, a `2xx`, or an
    /// unrecognizable body — the raw body remains available via
    /// [`error`](Self::error).
    pub fn error_response(&self) -> Option<&CaptureErrorResponse> {
        self.error_response
    }
}

/// Longest server reason a verdict summary shows, in characters.
const MAX_SUMMARY_REASON_CHARS: usize = 64;

fn verdict_summary(results: &HashMap<Uuid, EventResult>) -> String {
    let duplicates = duplicates_dropped(results);
    let mut entries = Vec::new();
    for (status, label) in [(EventStatus::Drop, "drop"), (EventStatus::Retry, "retry")] {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for r in results.values().filter(|r| r.result == status) {
            *counts
                .entry(summary_reason(r.details.as_deref()))
                .or_insert(0) += 1;
        }
        if status == EventStatus::Drop && duplicates > 0 {
            *counts.entry(DUPLICATE_EVENT_UUID.to_string()).or_insert(0) += duplicates;
        }
        let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        entries.extend(
            ranked
                .into_iter()
                .map(|(reason, n)| format!("{label}/{reason}={n}")),
        );
    }
    entries.join(", ")
}

/// Clip a server reason and strip characters that would split the log line it lands in.
fn summary_reason(details: Option<&str>) -> String {
    let reason: String = details
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .take(MAX_SUMMARY_REASON_CHARS)
        .collect();
    if reason.trim().is_empty() {
        "unspecified".to_string()
    } else {
        reason
    }
}

/// Details of a failed remote `/flags` request.
///
/// Fields are read through accessors; the struct is `#[non_exhaustive]`.
#[derive(Debug)]
#[non_exhaustive]
pub struct FlagsFailure<'a> {
    pub(crate) error: &'a Error,
    pub(crate) endpoint: &'a str,
    pub(crate) distinct_id: Option<&'a str>,
    pub(crate) status: Option<u16>,
    pub(crate) body: Option<&'a str>,
}

impl<'a> FlagsFailure<'a> {
    /// The cause of the failure ([`Error::Connection`] for transport or
    /// non-success status, [`Error::Serialization`] for an unparseable body).
    pub fn error(&self) -> &Error {
        self.error
    }

    /// The `/flags` endpoint URL the request targeted.
    pub fn endpoint(&self) -> &str {
        self.endpoint
    }

    /// The `distinct_id` the request was evaluating flags for, when known.
    pub fn distinct_id(&self) -> Option<&str> {
        self.distinct_id
    }

    /// The HTTP status, or `None` when no response was received (a transport
    /// error or an exhausted transient-retry budget).
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The response body, when one was read (present on a non-success status).
    pub fn body(&self) -> Option<&str> {
        self.body
    }
}

/// Details of a failed local-evaluation definitions poll.
///
/// Fields are read through accessors; the struct is `#[non_exhaustive]`.
/// Credentials (the personal API key) are never surfaced here.
#[derive(Debug)]
#[non_exhaustive]
pub struct LocalEvaluationFailure<'a> {
    pub(crate) error: &'a Error,
    pub(crate) status: Option<u16>,
}

impl<'a> LocalEvaluationFailure<'a> {
    /// The cause of the failure ([`Error::Connection`] for transport or
    /// non-success status, [`Error::Serialization`] for an unparseable body).
    pub fn error(&self) -> &Error {
        self.error
    }

    /// The HTTP status, or `None` when no response was received (a transport
    /// error).
    pub fn status(&self) -> Option<u16> {
        self.status
    }
}

#[cfg(test)]
pub(crate) fn verdicts(entries: &[(EventStatus, Option<&str>)]) -> HashMap<Uuid, EventResult> {
    entries
        .iter()
        .map(|(result, details)| {
            (
                Uuid::now_v7(),
                EventResult {
                    result: result.clone(),
                    details: details.map(str::to_string),
                    duplicates_dropped: None,
                    limit: None,
                    size: None,
                },
            )
        })
        .collect()
}

/// A verdict whose first copy got `result` while capture dropped `dropped` later copies.
#[cfg(test)]
pub(crate) fn duplicate_verdict(result: EventStatus, dropped: u32) -> (Uuid, EventResult) {
    (
        Uuid::now_v7(),
        EventResult {
            result,
            details: None,
            duplicates_dropped: Some(dropped),
            limit: None,
            size: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use EventStatus::{Drop, Ok, Retry, Warning};

    #[test]
    fn storage_failure_uses_the_shared_error_hook() {
        use std::sync::{Arc, Mutex};

        let observed = Arc::new(Mutex::new(None));
        let output = Arc::clone(&observed);
        let opts = crate::ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .on_error(move |failure| {
                if let PostHogError::Storage(failure) = failure {
                    *output.lock().unwrap() = Some((failure.operation(), failure.error().kind()));
                }
            })
            .build()
            .unwrap();
        let error = StorageError::from_io(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "write failed",
        ));
        super::super::common::apply_on_error_hooks(
            &opts.on_error,
            &PostHogError::Storage(StorageFailure {
                operation: StorageOperation::Write,
                error: &error,
            }),
        );
        assert_eq!(
            *observed.lock().unwrap(),
            Some((
                StorageOperation::Write,
                std::io::ErrorKind::PermissionDenied
            ))
        );
    }

    #[test]
    fn storage_diagnostics_preserve_error_details_and_unwind_safety() {
        fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        unwind_safe::<crate::PostHogError<'static>>();
        unwind_safe::<StorageFailure<'static>>();
        unwind_safe::<StorageError>();

        let source = std::io::Error::from_raw_os_error(2);
        let diagnostic = StorageError::from_io(&source);
        assert_eq!(diagnostic.kind(), source.kind());
        assert_eq!(diagnostic.raw_os_error(), source.raw_os_error());
        assert_eq!(diagnostic.to_string(), source.to_string());
        let custom = StorageError::from_io(&std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid record",
        ));
        assert_eq!(custom.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(custom.raw_os_error(), None);
        assert_eq!(custom.to_string(), "invalid record");
    }

    #[test]
    fn verdict_summary_lists_every_lost_reason_in_order() {
        let mut entries: Vec<(EventStatus, Option<&str>)> = Vec::new();
        for (reason, n) in [
            ("r1", 1),
            ("r2", 3),
            ("r3", 1),
            ("r4", 2),
            ("r5", 1),
            ("r6", 1),
        ] {
            entries.extend(std::iter::repeat((Drop, Some(reason))).take(n));
        }
        entries.extend([
            (Retry, Some("not_persisted")),
            (Ok, None),
            (Warning, Some("person_processing_disabled")),
        ]);
        let mut results = verdicts(&entries);
        results.extend([duplicate_verdict(Ok, 2), duplicate_verdict(Drop, 1)]);
        assert_eq!(
            verdict_summary(&results),
            "drop/duplicate_event_uuid=3, drop/r2=3, drop/r4=2, drop/r1=1, drop/r3=1, drop/r5=1, \
             drop/r6=1, drop/unspecified=1, retry/not_persisted=1"
        );
    }

    #[test]
    fn verdict_summary_is_empty_when_nothing_was_lost() {
        let mut results = verdicts(&[(Ok, None), (Warning, None)]);
        results.extend([duplicate_verdict(Ok, 0)]);
        assert_eq!(verdict_summary(&results), "");
    }

    #[test]
    fn verdict_summary_sanitizes_server_reasons() {
        let long = "x".repeat(100);
        let results = verdicts(&[
            (Drop, Some(long.as_str())),
            (Drop, Some("bad\nreason")),
            (Drop, Some("split\u{2028}line\u{2029}")),
            (Drop, None),
            (Retry, Some(" ")),
        ]);
        assert_eq!(
            verdict_summary(&results),
            format!(
                "drop/badreason=1, drop/splitline=1, drop/unspecified=1, drop/{}=1, retry/unspecified=1",
                "x".repeat(64)
            )
        );
    }
}
