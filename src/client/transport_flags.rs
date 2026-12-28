//! Bounded flag work on the stateful request worker. Queue one wake token and
//! replace its pending request; an executing request is never interrupted.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::{ClientOptions, Control};
use crate::client::common::{extract_flag_details, remote_record_from_detail, report_flags_error};
use crate::client::retry::{self, FeatureFlagsResponseStep, FeatureFlagsTransportStep};
use crate::endpoints::Endpoint;
use crate::feature_flag_evaluations::EvaluatedFlagRecord;
use crate::feature_flags::FeatureFlagsResponse;
use crate::flag_record::UntypedFlagsLog;
use crate::http_gzip::blocking as http_gzip;
use crate::Error;

/// Deprecated: sanitized stateful flags-load failure; cached values may remain usable.
///
/// Use [`FeatureFlagsUpdate::errors_loading`](crate::stateful::FeatureFlagsUpdate::errors_loading)
/// to detect load errors, and [`Config::on_error`](crate::stateful::Config::on_error) for
/// error diagnostics.
#[deprecated(
    note = "Use `FeatureFlagsUpdate::errors_loading` to detect load errors, and `Config::on_error` for error diagnostics."
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoadError {
    Network,
    Http(u16),
    InvalidResponse,
    QuotaLimited,
}

pub(crate) struct LoadedFlags {
    pub(crate) records: HashMap<String, EvaluatedFlagRecord>,
    pub(crate) request_id: Option<String>,
    pub(crate) evaluated_at: Option<i64>,
    pub(crate) partial: bool,
    /// Whether a payload or a whole record could not be read.
    pub(crate) invalid_payloads: bool,
    /// Keys whose record was marked `failed`. A failed record supplies no
    /// value, only a diagnostic for reads that have none.
    pub(crate) failed: HashSet<String>,
    /// Whether a flag came without the typed value `/flags?v=4` sends.
    pub(crate) untyped: bool,
}

#[allow(deprecated)]
pub(crate) struct Task {
    body: Vec<u8>,
    distinct_id: Option<String>,
    complete: Box<dyn FnOnce(Result<LoadedFlags, LoadError>) -> Option<Task> + Send>,
}

#[allow(deprecated)]
impl Task {
    #[cfg(test)]
    pub(crate) fn new(
        payload: &Value,
        complete: impl FnOnce(Result<LoadedFlags, LoadError>) + Send + 'static,
    ) -> Self {
        Self::with_follow_up(payload, move |result| {
            complete(result);
            None
        })
    }

    /// A task whose completion may return one follow-up request, which the
    /// request worker runs next unless a newer request is already waiting.
    pub(crate) fn with_follow_up(
        payload: &Value,
        complete: impl FnOnce(Result<LoadedFlags, LoadError>) -> Option<Task> + Send + 'static,
    ) -> Self {
        Self {
            // Serializing a JSON value cannot fail.
            body: serde_json::to_vec(payload).unwrap_or_default(),
            distinct_id: payload
                .get("distinct_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            complete: Box::new(complete),
        }
    }

    /// Runs the request and its completion. A request abandoned because
    /// `closed` became true runs neither its completion nor a diagnostic.
    fn run(
        self,
        http: &reqwest::blocking::Client,
        options: &ClientOptions,
        untyped_log: &UntypedFlagsLog,
        closed: &dyn Fn() -> bool,
    ) -> Option<Task> {
        let endpoint = options.endpoints().build_url(Endpoint::Flags);
        let result = fetch(http, options, &endpoint, &self.body, closed)?;
        // Shutdown discards a result that arrives after it started, so its
        // failure is not reported either.
        if closed() {
            return None;
        }
        untyped_log.note(result.as_ref().is_ok_and(|loaded| loaded.untyped));
        let failure = match &result {
            Err(error) => Some(*error),
            Ok(loaded) if loaded.invalid_payloads => Some(LoadError::InvalidResponse),
            Ok(_) => None,
        };
        if let Some(error) = failure {
            report(options, &endpoint, self.distinct_id.as_deref(), error);
        }
        // Completion invokes state integration and application notifications, never
        // under the slot lock. A callback panic cannot terminate event delivery.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.complete)(result))) {
            Ok(follow_up) => follow_up,
            Err(_) => {
                tracing::warn!("posthog-rs: feature flag completion panicked");
                None
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    task: Option<Task>,
    queued: bool,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Slot(Mutex<Pending>, UntypedFlagsLog);

impl Slot {
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        task: Task,
        tx: &mpsc::Sender<Control>,
        closed: &AtomicBool,
    ) -> bool {
        let (accepted, discarded) = {
            let mut pending = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if pending.closed || closed.load(Ordering::Acquire) {
                return false;
            }
            let old = pending.task.replace(task);
            if pending.queued {
                (true, old)
            } else {
                pending.queued = true;
                if tx.send(Control::Flags(self.clone())).is_ok() {
                    (true, old)
                } else {
                    pending.closed = true;
                    pending.queued = false;
                    (false, pending.task.take())
                }
            }
        };
        // Dropping a callback's captured values can execute destructors.
        drop(discarded);
        accepted
    }

    pub(crate) fn close(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).closed = true;
    }

    pub(super) fn is_closed(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    pub(super) fn discard(&self) {
        let discarded = {
            let mut pending = self.0.lock().unwrap_or_else(|p| p.into_inner());
            pending.closed = true;
            pending.task.take()
        };
        drop(discarded);
    }

    pub(crate) fn run(&self, http: &reqwest::blocking::Client, options: &ClientOptions) {
        let task = {
            let mut pending = self.0.lock().unwrap_or_else(|p| p.into_inner());
            pending.queued = false;
            if pending.closed {
                return;
            }
            pending.task.take()
        };
        if let Some(task) = task {
            self.run_chain(task, http, options);
        }
    }

    /// Run a task and its follow-ups under this slot's closure and supersede
    /// rules. The startup remote-config completion uses this for its flags task.
    pub(crate) fn run_chain(
        &self,
        task: Task,
        http: &reqwest::blocking::Client,
        options: &ClientOptions,
    ) {
        if self.is_closed() {
            return;
        }
        let mut next = Some(task);
        while let Some(task) = next.take() {
            let Some(follow_up) = task.run(http, options, &self.1, &|| self.is_closed()) else {
                break;
            };
            // A newer request already waiting supersedes the follow-up. Decide
            // under the lock; drop a superseded task, and its captures, after it.
            let superseded = {
                let pending = self.0.lock().unwrap_or_else(|p| p.into_inner());
                pending.closed || pending.task.is_some()
            };
            if !superseded {
                next = Some(follow_up);
            }
        }
    }
}

#[allow(deprecated)]
pub(crate) fn report(options: &ClientOptions, endpoint: &str, id: Option<&str>, error: LoadError) {
    let message = match error {
        LoadError::Network => "Feature flags request failed",
        LoadError::Http(_) => "Feature flags HTTP request failed",
        LoadError::InvalidResponse => "Invalid feature flags response or payload",
        LoadError::QuotaLimited => "Feature flags quota exceeded",
    };
    let status = match error {
        LoadError::Http(status) => Some(status),
        _ => None,
    };
    let error = Error::Connection(message.into());
    if options.on_error.is_empty() {
        tracing::warn!("posthog-rs: {message}");
    } else {
        report_flags_error(&options.on_error, endpoint, id, status, None, &error);
    }
}

/// Wait out a retry backoff. Returns false, without sending the retry, once
/// shutdown has started: shutdown discards the result, so it is abandoned.
fn backoff(delay: Duration, closed: &dyn Fn() -> bool) -> bool {
    if closed() {
        return false;
    }
    std::thread::sleep(delay);
    !closed()
}

/// The load result, or None when shutdown abandoned the request before a retry.
#[allow(deprecated)]
fn fetch(
    http: &reqwest::blocking::Client,
    options: &ClientOptions,
    endpoint: &str,
    body: &[u8],
    closed: &dyn Fn() -> bool,
) -> Option<Result<LoadedFlags, LoadError>> {
    let mut attempt = 1;
    loop {
        let request = http
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::USER_AGENT,
                options.sdk_identity.user_agent(),
            )
            .timeout(Duration::from_secs(
                options.feature_flags_request_timeout_seconds,
            ))
            .body(body.to_vec());
        match http_gzip::send(request) {
            Ok(response) => {
                let status = response.status().as_u16();
                match retry::feature_flags_after_response(options, attempt, status) {
                    FeatureFlagsResponseStep::Backoff(delay) => {
                        drop(response);
                        if !backoff(delay, closed) {
                            return None;
                        }
                        attempt += 1;
                        continue;
                    }
                    FeatureFlagsResponseStep::Done => {}
                }
                if status != 200 {
                    return Some(Err(LoadError::Http(status)));
                }
                let Ok(bytes) = http_gzip::bytes(response) else {
                    return Some(Err(LoadError::Network));
                };
                return Some(decode(&bytes));
            }
            Err(error) => match retry::feature_flags_after_transport_error(
                options,
                attempt,
                retry::is_retryable_feature_flags_error(&error),
                "Feature flags request failed".into(),
            ) {
                FeatureFlagsTransportStep::Backoff(delay) => {
                    if !backoff(delay, closed) {
                        return None;
                    }
                    attempt += 1;
                }
                FeatureFlagsTransportStep::Fail(_) => return Some(Err(LoadError::Network)),
            },
        }
    }
}

/// Envelope metadata also occurs on legacy responses. Decode it separately
/// because the shared server response enum omits those fields.
#[derive(serde::Deserialize)]
struct Envelope {
    #[serde(default, rename = "errorsWhileComputingFlags")]
    partial: bool,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "evaluatedAt")]
    evaluated_at: Option<i64>,
    #[serde(default, rename = "minimalFlagCalledEvents")]
    minimal: bool,
}

#[allow(deprecated)]
fn decode(bytes: &[u8]) -> Result<LoadedFlags, LoadError> {
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| LoadError::InvalidResponse)?;
    // Detailed responses use product names; retain compatibility with the
    // boolean form understood by the existing Rust decoder. A quota-only
    // response need not contain flag maps.
    match value.get("quotaLimited") {
        Some(Value::Array(products)) => {
            if products.iter().any(|product| !product.is_string()) {
                return Err(LoadError::InvalidResponse);
            }
            if products
                .iter()
                .any(|product| product.as_str() == Some("feature_flags"))
            {
                return Err(LoadError::QuotaLimited);
            }
            value["quotaLimited"] = Value::Bool(false);
        }
        Some(Value::Bool(true)) => return Err(LoadError::QuotaLimited),
        _ => {}
    }
    let envelope: Envelope =
        serde::Deserialize::deserialize(&value).map_err(|_| LoadError::InvalidResponse)?;
    let mut failed = HashSet::new();
    if let Some(flags) = value.get_mut("flags") {
        let flags = flags.as_object_mut().ok_or(LoadError::InvalidResponse)?;
        for (key, detail) in flags.iter() {
            if detail.get("failed") == Some(&Value::Bool(true)) {
                failed.insert(key.clone());
            }
        }
    }
    let response: FeatureFlagsResponse =
        serde_json::from_value(value).map_err(|_| LoadError::InvalidResponse)?;
    let legacy_response = matches!(&response, FeatureFlagsResponse::Legacy { .. });
    let details = extract_flag_details(response);
    if details.quota_limited {
        return Err(LoadError::QuotaLimited);
    }
    let untyped = details.untyped();
    // An unreadable record is an ordinary disabled flag, but the application
    // hears about it.
    let mut invalid_payloads = details.flags.values().any(|detail| {
        detail
            .record
            .as_ref()
            .is_some_and(|record| record.unreadable_field.is_some())
    });
    let minimal = envelope.minimal;
    let records = details
        .flags
        .into_iter()
        .map(|(key, mut detail)| {
            // Detach before the shared record conversion: its existing server policy
            // normalizes strings with a raw-string fallback. Remote string payloads
            // in both response formats are serialized JSON; decode once and omit
            // malformed strings before storing the normalized cache.
            let payload = detail
                .metadata
                .as_mut()
                .and_then(|metadata| metadata.payload.take());
            let payload = match payload {
                Some(Value::String(raw)) => match serde_json::from_str(&raw) {
                    Ok(value) => Some(value),
                    Err(_) => {
                        invalid_payloads = true;
                        None
                    }
                },
                other => other,
            };
            let mut record = remote_record_from_detail(detail, minimal);
            if legacy_response {
                // Legacy normalization synthesizes metadata only to carry payloads.
                record.id = None;
                record.version = None;
            }
            record.payload = payload;
            (key, record)
        })
        .collect();
    Ok(LoadedFlags {
        records,
        request_id: envelope.request_id,
        evaluated_at: envelope.evaluated_at,
        partial: envelope.partial || details.errors_while_computing_flags,
        invalid_payloads,
        failed,
        untyped,
    })
}

#[cfg(test)]
#[path = "transport_flags_tests.rs"]
mod tests;
