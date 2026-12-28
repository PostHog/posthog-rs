use std::collections::HashMap;
#[cfg(feature = "error-tracking")]
use std::error::Error as StdError;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::{
    header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT},
    Client as HttpClient,
};
use serde::Serialize;
use serde_json::json;
#[cfg(feature = "error-tracking")]
use tracing::trace;
use tracing::{instrument, warn};

use crate::emails::{EmailTracker, Emails};
use crate::endpoints::Endpoint;
#[cfg(feature = "error-tracking")]
use crate::error_tracking::{build_exception_event, CaptureExceptionOptions};
use crate::feature_flag_evaluations::{
    EvaluateFlagsOptions, FeatureFlagEvaluations, FeatureFlagEvaluationsHost,
};
use crate::feature_flags::{match_feature_flag, FeatureFlag, FeatureFlagsResponse, FlagValue};
use crate::flag_record::UntypedFlagsLog;
use crate::http_gzip::nonblocking as http_gzip;
use crate::local_evaluation::{AsyncFlagPoller, FlagCache, LocalEvaluationConfig, LocalEvaluator};
use crate::{Error, Event};

use super::capture::ImmediateLane;
use super::common::{
    add_known_absent_keys, extract_flag_details, http_client_or_disable, report_flags_error,
    validate_known_absent_keys, DetailedFlagsResponse, EvaluationState, FlagEventHost,
};
use super::remote_config_payload::{
    authorization_header, decode_remote_config_payload, reject_unsendable_key,
    remote_config_payload_url,
};
use super::transport::{Completion, Control, LaneConfig, TransportHandle};
use super::{CaptureSummary, ClientOptions};

/// A [`Client`] facilitates interactions with the PostHog API over HTTP.
pub struct Client {
    options: ClientOptions,
    client: Option<HttpClient>,
    blocking_http_client: BlockingHttpClient,
    local_evaluator: Option<LocalEvaluator>,
    flag_poller: Option<AsyncFlagPoller>,
    flag_event_host: OnceLock<Arc<dyn FeatureFlagEvaluationsHost>>,
    untyped_flags_log: UntypedFlagsLog,
    /// Background analytics event transport. `None` for disabled clients.
    transport: Option<Arc<TransportHandle>>,
    /// Background AI event transport, spawned on the first `capture_ai*` call
    /// so clients that never emit AI events pay for no extra thread.
    ai_transport: OnceLock<Arc<TransportHandle>>,
    /// Email requests in flight, which `shutdown` waits for.
    email_tracker: EmailTracker,
    /// The client that uploads email attachments, built on the first upload.
    email_upload_client: OnceLock<HttpClient>,
    /// Receives captured events in place of the transport, for a test fake.
    #[cfg(feature = "laravel-testing")]
    recorder: Option<Recorder>,
}

/// Receives each captured event, with its context applied, in place of the
/// transport.
#[cfg(feature = "laravel-testing")]
pub(crate) type Recorder = Arc<dyn Fn(Event) + Send + Sync>;

struct BlockingHttpClient(Option<reqwest::blocking::Client>);

impl Drop for BlockingHttpClient {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            // The final reqwest blocking handle cannot be dropped on an async runtime.
            if tokio::runtime::Handle::try_current().is_ok() {
                std::thread::spawn(move || drop(client));
            } else {
                drop(client);
            }
        }
    }
}

/// Construct an async PostHog client from an API key or [`ClientOptions`].
///
/// # Parameters
///
/// - `options`: Either a project API key (for example `"phc_..."`) or a
///   configured [`ClientOptions`] value.
///
/// # Returns
///
/// A [`Client`] that performs capture and feature flag requests asynchronously.
///
/// # Remarks
///
/// This constructor is available with the default `async-client` feature and
/// must be awaited. Passing a blank API key creates a disabled client.
/// If the HTTP client cannot be built, logs a warning and creates a disabled
/// client instead.
pub async fn client<C: Into<ClientOptions>>(options: C) -> Client {
    let mut options = options.into().sanitize();
    let client = http_client_or_disable(
        options.http_client.clone().map_or_else(
            || {
                HttpClient::builder()
                    .timeout(Duration::from_secs(options.request_timeout_seconds))
                    .redirect(super::redirect_policy())
                    .build()
            },
            Ok,
        ),
        &mut options,
    );

    // Keep the last SDK-owned blocking client handle off the async runtime,
    // including disabled initialization and cancellation during polling startup.
    let blocking_http_client = BlockingHttpClient(options.blocking_http_client.take());
    let has_custom_blocking_client = blocking_http_client.0.is_some();
    let mut transport_options = options.clone();
    transport_options.blocking_http_client = blocking_http_client.0.clone();
    let spawn_transport = move || {
        if transport_options.is_disabled() {
            None
        } else {
            Some(Arc::new(TransportHandle::spawn(transport_options)))
        }
    };
    let transport = if has_custom_blocking_client && tokio::runtime::Handle::try_current().is_ok() {
        match tokio::task::spawn_blocking(spawn_transport).await {
            Ok(transport) => transport,
            Err(error) => {
                warn!("posthog-rs: failed to initialize background transport: {error}");
                None
            }
        }
    } else {
        spawn_transport()
    };

    let (local_evaluator, flag_poller) =
        if options.enable_local_evaluation && !options.is_disabled() {
            if let Some(ref secret_key) = options.secret_key {
                let cache = FlagCache::new();

                let config = LocalEvaluationConfig {
                    secret_key: secret_key.clone(),
                    project_api_key: options.api_key.clone(),
                    api_host: options.endpoints().api_host(),
                    poll_interval: Duration::from_secs(options.poll_interval_seconds),
                    request_timeout: Duration::from_secs(options.request_timeout_seconds),
                };

                let mut poller = AsyncFlagPoller::with_http_client(
                    config,
                    cache.clone(),
                    options.http_client.clone(),
                );
                poller.set_on_error(options.on_error.clone());
                poller.set_user_agent(options.sdk_identity.user_agent());
                poller.start().await;

                (Some(LocalEvaluator::new(cache)), Some(poller))
            } else {
                let warning = if options.local_evaluation_only {
                    "Missing secret_key; local-only evaluation will return empty results"
                } else {
                    "Local evaluation enabled without secret_key; using remote API fallback"
                };
                warn!("{warning}");
                (None, None)
            }
        } else {
            (None, None)
        };

    Client {
        options,
        client,
        blocking_http_client,
        local_evaluator,
        flag_poller,
        flag_event_host: OnceLock::new(),
        untyped_flags_log: UntypedFlagsLog::default(),
        transport,
        ai_transport: OnceLock::new(),
        email_tracker: EmailTracker::default(),
        email_upload_client: OnceLock::new(),
        #[cfg(feature = "laravel-testing")]
        recorder: None,
    }
}

/// A disabled client whose captured events go to `recorder`, for a test fake.
#[cfg(feature = "laravel-testing")]
pub(crate) async fn recording_client(recorder: Recorder) -> Client {
    let options = super::ClientOptionsBuilder::default()
        .api_key("phc_test_fake".to_string())
        .disabled(true)
        .build()
        .expect("every required option is set");
    let mut client = client(options).await;
    client.recorder = Some(recorder);
    client
}

impl Client {
    fn flags_request_timeout(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.timeout(Duration::from_secs(
            self.options.feature_flags_request_timeout_seconds,
        ))
    }

    /// The HTTP client, or [`Error::Connection`] if initialization failed.
    fn http(&self) -> Result<&HttpClient, Error> {
        self.client.as_ref().ok_or_else(|| {
            Error::Connection("HTTP client is unavailable; PostHog client is disabled".to_string())
        })
    }

    /// Capture the provided event, sending it to PostHog.
    ///
    /// # Parameters
    ///
    /// - `event`: Event name, distinct ID, properties, timestamp, groups, and
    ///   optional feature flag state to send.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget: the event is handed to the background worker, which
    /// batches, sends, and retries it. Returns once the event is queued — not
    /// once it is delivered, and delivery failures are not surfaced to the
    /// caller. Disabled clients and a full queue drop the event (the latter
    /// with a single warning).
    ///
    /// Use [`Client::capture_ai`] for LLM analytics events (`$ai_generation`,
    /// `$ai_span`, …): `capture` never reroutes by event name. The analytics
    /// endpoint still accepts AI events for now, but large ones need `capture_ai`.
    #[instrument(skip(self, event), level = "debug")]
    pub fn capture(&self, event: Event) {
        #[cfg(feature = "laravel-testing")]
        let Some(event) = self.record(event) else {
            return;
        };
        if let Some(transport) = &self.transport {
            if let Some(event) = crate::request_context::hold_in_current(event, transport) {
                transport.enqueue(event);
            }
        }
    }

    /// Whether captured events go anywhere: to the transport, or to a test
    /// fake's recorder.
    fn builds_events(&self) -> bool {
        #[cfg(feature = "laravel-testing")]
        if self.recorder.is_some() {
            return true;
        }
        !self.options.is_disabled()
    }

    /// Hands the event, with the current context applied and its groups in
    /// `$groups`, as it would be sent, to the recorder, if the client has one.
    /// Gives the event back otherwise.
    #[cfg(feature = "laravel-testing")]
    fn record(&self, mut event: Event) -> Option<Event> {
        let Some(recorder) = &self.recorder else {
            return Some(event);
        };
        crate::request_context::apply_current_context(&mut event);
        event.merge_groups_into_properties();
        recorder(event);
        None
    }

    /// Records each event, if the client has a recorder. Gives the events back
    /// otherwise.
    #[cfg(feature = "laravel-testing")]
    fn record_all(&self, events: Vec<Event>) -> Option<Vec<Event>> {
        if self.recorder.is_none() {
            return Some(events);
        }
        for event in events {
            self.record(event);
        }
        None
    }

    /// Captures an event the SDK already finalized, such as an MCP event after
    /// its `before_send` hook, which a scope holding events must not change.
    #[cfg(feature = "mcp")]
    pub(crate) fn capture_finalized(&self, event: Event) {
        if let Some(transport) = &self.transport {
            transport.enqueue(event);
        }
    }

    /// Capture an AI (LLM analytics) event, sending it to PostHog's AI
    /// ingestion endpoint.
    ///
    /// # Parameters
    ///
    /// - `event`: The AI event (`$ai_generation`, `$ai_span`, `$ai_trace`,
    ///   `$ai_embedding`, …) with its `$ai_*` properties.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget, like [`Client::capture`], on a separate lane: its own
    /// background worker, queue (`capture_ai_max_queue_size`), retry state, and
    /// endpoint, so a multi-MB AI event can never delay or displace analytics
    /// events. The lane batches by size (about 5 MiB per request), compresses
    /// bodies per `capture_ai_compression` (unset sends them raw; zstd is
    /// recommended), and holds each event's serialized properties to the AI
    /// event limit (`capture_ai_max_event_bytes`; 12,000,000 bytes until
    /// PostHog reports the project's cap). An event over it is sent without its
    /// content, with a warning naming only the event and its byte sizes. One
    /// that PostHog refuses for its size is sent again once without its
    /// content. An event still over the limit without content is dropped
    /// locally. The worker starts on the first call.
    ///
    /// The SDK does not inspect the event name. The backend accepts only its
    /// AI event names on this endpoint and reports anything else as a per-event
    /// `drop`, which reaches an `on_error` hook (see
    /// [`CaptureFailure::endpoint_kind`](crate::CaptureFailure::endpoint_kind)) or, with no
    /// hook, one aggregate warning per batch.
    #[instrument(skip(self, event), level = "debug")]
    pub fn capture_ai(&self, event: Event) {
        #[cfg(feature = "laravel-testing")]
        let Some(event) = self.record(event) else {
            return;
        };
        if let Some(transport) = self.ai_transport() {
            if let Some(event) = crate::request_context::hold_in_current(event, transport) {
                transport.enqueue(event);
            }
        }
    }

    /// The AI lane's transport, spawned on first use. `None` for disabled
    /// clients and once shutdown has begun (so a late `capture_ai` cannot start
    /// a worker nobody will stop).
    ///
    /// `shutdown`/`Drop` mark the analytics lane closed *before* they read the
    /// AI lane to drain (see `close_lanes`), so re-checking after `get_or_init`
    /// covers every ordering: a lane initialized before that mark is seen by
    /// the closing side; one initialized after it sees the mark here and is
    /// closed immediately (`Drop` joins it).
    fn ai_transport(&self) -> Option<&Arc<TransportHandle>> {
        let analytics = self.transport.as_ref()?;
        if analytics.is_closed() {
            return None;
        }
        let ai = self.ai_transport.get_or_init(|| {
            let mut options = self.options.clone();
            options.blocking_http_client = self.blocking_http_client.0.clone();
            Arc::new(TransportHandle::spawn_lane(options, LaneConfig::ai()))
        });
        Self::ai_lane_unless_closing(analytics, ai)
    }

    /// The post-init half of [`Self::ai_transport`]: hand out the AI lane unless
    /// shutdown began meanwhile, in which case close it and hand out nothing.
    fn ai_lane_unless_closing<'a>(
        analytics: &TransportHandle,
        ai: &'a Arc<TransportHandle>,
    ) -> Option<&'a Arc<TransportHandle>> {
        if analytics.is_closed() {
            ai.request_close();
            return None;
        }
        Some(ai)
    }

    /// Every transport lane that exists: analytics, plus the AI lane once it
    /// has been spawned. Empty for disabled clients.
    fn lanes(&self) -> impl Iterator<Item = &Arc<TransportHandle>> {
        self.transport.iter().chain(self.ai_transport.get())
    }

    /// Merge two distinct IDs onto the same person by sending a `$create_alias`
    /// event.
    ///
    /// See <https://posthog.com/docs/product-analytics/identify#alias-assigning-multiple-distinct-ids-to-the-same-user>.
    ///
    /// # Parameters
    ///
    /// - `previous_id`: ID already known to PostHog, such as an anonymous ID.
    /// - `distinct_id`: ID it should be merged into, such as a logged-in user ID.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget, like [`Client::capture`]. A blank ID on either side
    /// cannot describe a merge, so the event is dropped with a warning rather
    /// than sent.
    ///
    /// The event sends `process_person_profile: true`, so a request context
    /// cannot turn person processing off for it. To set options on it, build it
    /// with [`Event::alias`] and capture it.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() {
    /// let client = posthog::client("phc_project_api_key").await;
    ///
    /// // The visitor browsed anonymously, then logged in.
    /// client.alias("anon-abc123", "user-42");
    /// # }
    /// ```
    pub fn alias<P: Into<String>, D: Into<String>>(&self, previous_id: P, distinct_id: D) {
        match Event::alias(previous_id, distinct_id) {
            Ok(event) => self.capture(event),
            Err(error) => warn!("alias() dropped the $create_alias event: {error}"),
        }
    }

    /// Create or update a group and set its properties by sending a `$groupidentify`
    /// event.
    ///
    /// See <https://posthog.com/docs/product-analytics/group-analytics#set-group-properties>.
    ///
    /// # Parameters
    ///
    /// - `group_type`: Group type, such as `"company"`, `"project"`, or `"organization"`.
    /// - `group_key`: Unique identifier for the group, such as an ID in your database.
    /// - `properties`: Any serializable object or JSON map representing group properties.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget, like [`Client::capture`], for a blank `group_type` or
    /// `group_key`: the event is dropped with a warning rather than sent.
    ///
    /// The event sends `process_person_profile: true`, so a request context
    /// cannot turn person processing off for it. To set options on it, build it
    /// with [`Event::group_identify`] and capture it.
    ///
    /// The event's distinct id is the request context's distinct id when one is
    /// set, else `$<group_type>_<group_key>`. The context session id is never added.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Serialization`] if `properties` fails to serialize to
    /// JSON, or if it does not serialize to a JSON object (PostHog requires
    /// `$group_set` to be an object).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), posthog::Error> {
    /// use serde_json::json;
    ///
    /// let client = posthog::client("phc_project_api_key").await;
    ///
    /// client.group_identify(
    ///     "company",
    ///     "company_id_in_your_db",
    ///     json!({
    ///         "name": "Awesome Inc.",
    ///         "employees": 11,
    ///     }),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn group_identify<T: Into<String>, K: Into<String>, P: Serialize>(
        &self,
        group_type: T,
        group_key: K,
        properties: P,
    ) -> Result<(), Error> {
        match Event::group_identify(group_type, group_key, properties) {
            Ok(event) => self.capture(event),
            Err(Error::InvalidArgument(reason)) => {
                warn!("group_identify() dropped the $groupidentify event: {reason}")
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Flush queued events, returning once the worker has attempted delivery of
    /// everything queued before this call. Transient failures are kept for retry
    /// (the call still returns without error). A no-op for disabled clients.
    pub async fn flush(&self) {
        // Request every lane's flush first, then await them, so the lanes drain
        // concurrently rather than back to back.
        let mut waits = Vec::new();
        for transport in self.lanes() {
            if transport.is_closed() {
                continue;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            if transport.send_control(Control::Flush(Completion::Async(tx))) {
                waits.push(rx);
            }
        }
        for rx in waits {
            let _ = rx.await;
        }
    }

    /// Transactional email: send email from templates made in PostHog or from
    /// content your code rendered, and read the status of each email sent.
    ///
    /// Send a [`CodeEmail`](crate::CodeEmail) or a
    /// [`TemplateEmail`](crate::TemplateEmail) with [`Emails::send`], and read
    /// its status with [`Emails::get`]. Needs `secret_key` set to a Project
    /// Secret API Key with the `transactional_email:write` scope, and
    /// `app_host` when `host` isn't PostHog Cloud. See [`Emails`] for setup,
    /// attachments and retries.
    ///
    /// Needs `posthog` 1.0.0 or later, or `posthog-rs` 0.31.0 or later.
    /// Use 1.1.2 or later of either: earlier releases call the
    /// `/api/projects/@current/messaging/` routes, which PostHog is removing.
    pub fn emails(&self) -> Emails<'_> {
        Emails::new(
            &self.options,
            self.client.as_ref(),
            &self.email_upload_client,
            &self.email_tracker,
        )
    }

    /// Whether the client is disabled (no transport; capture is a no-op). Used
    /// by the panic hook to skip building an event it could never send.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn is_disabled(&self) -> bool {
        self.options.is_disabled()
    }

    /// The client's Error Tracking options, used by the panic hook to build
    /// panic exception events with the client's configured policy.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn error_tracking_options(&self) -> &crate::error_tracking::ErrorTrackingOptions {
        self.options.error_tracking()
    }

    /// Unbounded synchronous flush: blocks until the worker has attempted
    /// delivery of everything queued. Test-only; the panic hook uses
    /// `flush_blocking_timeout`.
    #[cfg(test)]
    pub(crate) fn flush_blocking(&self) {
        for transport in self.lanes() {
            transport.flush_blocking();
        }
    }

    /// Synchronous, time-bounded flush for the panic hook: blocks (no runtime
    /// needed) up to `timeout` for the worker to attempt delivery, then returns.
    /// A no-op for disabled clients.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn flush_blocking_timeout(&self, timeout: Duration) {
        if let Some(transport) = &self.transport {
            transport.flush_blocking_timeout(timeout);
        }
    }

    /// True when the calling thread is the worker thread of one of this
    /// client's lanes (analytics or AI) — the panic hook skips capturing there.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn on_transport_worker(&self) -> bool {
        self.lanes().any(|t| t.on_worker_thread())
    }

    /// Enqueue a panic `$exception` without the tracing `capture` performs:
    /// `capture` is `#[instrument]` and its enqueue warns once on a full queue,
    /// both of which run subscriber code — unsafe on the already-panicking
    /// thread. The send still happens on the worker thread.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn enqueue_panic_event(&self, event: Event) {
        if let Some(transport) = &self.transport {
            transport.enqueue_panic(event);
        }
    }

    /// Flush, stop the background worker, and join it. Idempotent: subsequent
    /// calls are no-ops. Also stops the local evaluation poller at its next
    /// tick. After shutdown, `capture` drops events and
    /// [`emails`](Self::emails) refuses requests with `client_closed`. Email
    /// requests already in flight, retries included, get until
    /// `shutdown_timeout_ms` from the start of shutdown to finish. When called
    /// from a transport callback, queues shutdown without waiting for email
    /// requests or joining the current worker thread.
    ///
    /// In a web server, call this after the server future resolves, such as
    /// after `HttpServer::run().await` (actix) or `axum::serve(..).await`
    /// (axum) returns.
    pub async fn shutdown(&self) {
        let deadline =
            std::time::Instant::now() + Duration::from_millis(self.options.shutdown_timeout_ms);
        let called_from_transport_worker = self
            .transport
            .as_ref()
            .is_some_and(|transport| transport.on_worker_thread())
            || self
                .ai_transport
                .get()
                .is_some_and(|transport| transport.on_worker_thread());
        self.email_tracker.close();
        if let Some(poller) = &self.flag_poller {
            poller.signal_stop();
        }
        self.shutdown_transport().await;
        if !called_from_transport_worker {
            self.email_tracker.wait_idle(deadline).await;
        }
    }

    async fn shutdown_transport(&self) {
        let Some(analytics) = &self.transport else {
            return;
        };
        // Order matters: mark the analytics lane closed FIRST. `ai_transport()`
        // re-checks that mark after initializing, so every AI lane that exists
        // after this line either shows up in the read below or closes itself.
        // Reading the AI lane before marking would let a first `capture_ai`
        // slip a worker in between that this shutdown never drains.
        let mut waits = Vec::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        if analytics.request_shutdown(Completion::Async(tx)) {
            waits.push(rx);
        }
        let mut lanes: Vec<&TransportHandle> = vec![analytics.as_ref()];
        if let Some(ai) = self.ai_transport.get() {
            lanes.push(ai.as_ref());
            let (tx, rx) = tokio::sync::oneshot::channel();
            if ai.request_shutdown(Completion::Async(tx)) {
                waits.push(rx);
            }
        }
        // From a worker's own callback, only queue the shutdowns: waiting for or
        // joining the current worker would deadlock.
        if lanes.iter().any(|t| t.on_worker_thread()) {
            return;
        }
        // Requests are queued on both lanes before awaiting, so their drains
        // overlap within one `shutdown_timeout_ms`.
        for rx in waits {
            let _ = rx.await;
        }
        // Always join for external callers — even if this caller lost the
        // `begin_close` race or its shutdown wait was cancelled — so every
        // external shutdown/drop path waits for the workers and the flush stays
        // durable.
        for transport in lanes {
            transport.join();
        }
    }

    /// Blocking form of [`Self::shutdown`] with the same lane ordering, for
    /// `Drop`.
    fn close_lanes_blocking(&self) {
        let Some(analytics) = &self.transport else {
            return;
        };
        let mut waits = Vec::new();
        let (tx, rx) = std::sync::mpsc::channel();
        if analytics.request_shutdown(Completion::Blocking(tx)) {
            waits.push(rx);
        }
        let mut lanes: Vec<&TransportHandle> = vec![analytics.as_ref()];
        if let Some(ai) = self.ai_transport.get() {
            lanes.push(ai.as_ref());
            let (tx, rx) = std::sync::mpsc::channel();
            if ai.request_shutdown(Completion::Blocking(tx)) {
                waits.push(rx);
            }
        }
        if lanes.iter().any(|t| t.on_worker_thread()) {
            return;
        }
        for rx in waits {
            let _ = rx.recv();
        }
        for transport in lanes {
            transport.join();
        }
    }

    /// Capture a Rust error personlessly, sending it to PostHog Error Tracking.
    ///
    /// The error's type, message, and full `source()` chain are sent as
    /// `$exception_list`, with a stacktrace of the capture site attached to
    /// the first entry (see `ErrorTrackingOptions::capture_stacktrace`).
    ///
    /// Accepts any [`std::error::Error`], including `&dyn Error`. A
    /// `Box<dyn Error>` does not implement `Error` itself, so pass the
    /// dereferenced trait object: `capture_exception(&*boxed)`.
    ///
    /// To associate the exception with a person or attach custom properties,
    /// groups, a fingerprint, or a severity level, use
    /// [`Client::capture_exception_with`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), posthog::Error> {
    /// let client = posthog::client("phc_project_api_key").await;
    /// let error = std::io::Error::other("checkout failed");
    ///
    /// client.capture_exception(&error).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "error-tracking")]
    pub async fn capture_exception<E>(&self, error: &E) -> Result<(), Error>
    where
        E: StdError + ?Sized,
    {
        self.capture_exception_with(error, CaptureExceptionOptions::default())
            .await
    }

    /// Capture a Rust error with optional context, sending it to PostHog
    /// Error Tracking.
    ///
    /// Set [`CaptureExceptionOptions::distinct_id`] to associate the exception
    /// with a person; without it the exception is captured personlessly.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), posthog::Error> {
    /// use posthog::CaptureExceptionOptions;
    ///
    /// let client = posthog::client("phc_project_api_key").await;
    /// let error = std::io::Error::other("checkout failed");
    ///
    /// client
    ///     .capture_exception_with(
    ///         &error,
    ///         CaptureExceptionOptions::new()
    ///             .distinct_id("user-123")
    ///             .property("route", "/checkout")?,
    ///     )
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "error-tracking")]
    pub async fn capture_exception_with<E>(
        &self,
        error: &E,
        options: CaptureExceptionOptions,
    ) -> Result<(), Error>
    where
        E: StdError + ?Sized,
    {
        if !self.builds_events() {
            trace!("Client is disabled, skipping exception capture");
            return Ok(());
        }

        self.capture(build_exception_event(
            error,
            options,
            self.options.error_tracking(),
        )?);
        Ok(())
    }

    /// Captures an exception for a framework integration's error boundary,
    /// such as an error handler that can't await.
    #[cfg(feature = "laravel")]
    pub(crate) fn capture_boundary_exception<E>(
        &self,
        error: &E,
        boundary: crate::error_tracking::CaptureBoundary,
    ) -> Result<(), Error>
    where
        E: StdError + ?Sized,
    {
        if let Some(event) = self.boundary_exception_event(error, boundary)? {
            self.capture(event);
        }
        Ok(())
    }

    /// The `$exception` event of a framework integration's error boundary, in
    /// the current context and trace, for an integration that captures it
    /// later. `None` when the client captures nothing.
    #[cfg(feature = "laravel")]
    pub(crate) fn boundary_exception_event<E>(
        &self,
        error: &E,
        boundary: crate::error_tracking::CaptureBoundary,
    ) -> Result<Option<Event>, Error>
    where
        E: StdError + ?Sized,
    {
        if !self.builds_events() {
            return Ok(None);
        }
        crate::error_tracking::build_exception_event_at(
            error,
            CaptureExceptionOptions::default(),
            self.options.error_tracking(),
            Some(boundary),
        )
        .map(Some)
    }

    /// Capture a collection of events.
    ///
    /// # Parameters
    ///
    /// - `events`: Events to send in the batch.
    /// - `historical_migration`: Set to `true` to route events to the
    ///   historical ingestion topic, bypassing the main pipeline.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget, like [`Client::capture`]. The batch is enqueued per event
    /// rather than atomically, so if the bounded queue fills partway through, the
    /// remaining events are dropped (with the usual single full-queue warning).
    #[instrument(
        skip(self, events),
        fields(event_count = events.len(), historical_migration),
        level = "debug"
    )]
    pub fn capture_batch(&self, events: Vec<Event>, historical_migration: bool) {
        #[cfg(feature = "laravel-testing")]
        let Some(events) = self.record_all(events) else {
            return;
        };
        if let Some(transport) = &self.transport {
            let events = if historical_migration {
                events
            } else {
                crate::request_context::hold_all_in_current(events, transport)
            };
            transport.enqueue_batch(events, historical_migration);
        }
    }

    /// Capture a batch of AI events on the AI lane.
    ///
    /// # Parameters
    ///
    /// - `events`: AI events to send.
    ///
    /// # Remarks
    ///
    /// Fire-and-forget, like [`Client::capture_ai`]. Events are enqueued per
    /// event, so if the bounded queue fills partway through, the remaining
    /// events are dropped (with the usual single full-queue warning). The lane
    /// splits the batch into requests of about 5 MiB each.
    #[instrument(
        skip(self, events),
        fields(event_count = events.len()),
        level = "debug"
    )]
    pub fn capture_ai_batch(&self, events: Vec<Event>) {
        #[cfg(feature = "laravel-testing")]
        let Some(events) = self.record_all(events) else {
            return;
        };
        if let Some(transport) = self.ai_transport() {
            let events = crate::request_context::hold_all_in_current(events, transport);
            transport.enqueue_batch(events, false);
        }
    }

    // ----- Immediate (inline) capture -------------------------------------
    //
    // `capture`/`capture_batch` above are fire-and-forget: they enqueue onto the
    // background worker and never report the outcome. The `*_immediate` variants
    // send inline and await a terminal result, for the rare caller that must know
    // a batch persisted before advancing its own durable state (e.g. committing
    // an upstream offset). They bypass the worker queue and do NOT fire `on_error`
    // hooks — the returned `Result`/`CaptureSummary` is the delivery signal.

    /// Capture a single event and await confirmation that the request completed.
    ///
    /// The immediate-delivery counterpart to [`Client::capture`]. This is a
    /// convenience wrapper over [`Client::capture_batch_immediate`] with a
    /// one-event batch; see it for full semantics.
    #[must_use = "the delivery outcome should be inspected"]
    pub async fn capture_immediate(&self, event: Event) -> Result<CaptureSummary, Error> {
        self.capture_batch_immediate(vec![event], false).await
    }

    /// Capture a single AI event and await confirmation that the request
    /// completed.
    ///
    /// The immediate-delivery counterpart to [`Client::capture_ai`]. This is a
    /// convenience wrapper over [`Client::capture_ai_batch_immediate`] with a
    /// one-event batch; see it for full semantics.
    #[must_use = "the delivery outcome should be inspected"]
    pub async fn capture_ai_immediate(&self, event: Event) -> Result<CaptureSummary, Error> {
        self.capture_ai_batch_immediate(vec![event]).await
    }

    /// Capture a batch of AI events and await confirmation that every request
    /// completed, returning a [`CaptureSummary`] describing the outcome.
    ///
    /// The immediate-delivery counterpart to [`Client::capture_ai_batch`].
    ///
    /// # Parameters
    ///
    /// - `events`: AI events to send.
    ///
    /// # Behavior
    ///
    /// Like [`Client::capture_batch_immediate`], but on the AI endpoint with
    /// `capture_ai_compression`, and the batch is split into requests of about 5 MiB
    /// each, sent in order. Each request retries transient failures and
    /// per-event `retry` verdicts per the client's retry configuration; the
    /// summary merges every request's verdicts. An event whose serialized
    /// `properties` are over the AI event limit (`capture_ai_max_event_bytes`;
    /// 12,000,000 bytes until PostHog reports the project's cap) is sent
    /// without its content. One that PostHog refuses for its size is sent again
    /// once without its content, and only the second verdict counts. An event
    /// still over the limit without content is not sent, as the backend would
    /// refuse it. It gets a local `drop` verdict with `details`
    /// `ai_event_too_big` in the summary, and counts in
    /// [`CaptureSummary::submitted`] and [`CaptureSummary::not_persisted`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] as soon as one request is rejected with a terminal
    /// status or exhausts its retry budget; requests sent before it may already
    /// have persisted. An `Err` therefore means "not confirmed", not "nothing
    /// was stored".
    #[must_use = "the delivery outcome should be inspected"]
    #[instrument(
        skip(self, events),
        fields(event_count = events.len()),
        level = "debug"
    )]
    pub async fn capture_ai_batch_immediate(
        &self,
        events: Vec<Event>,
    ) -> Result<CaptureSummary, Error> {
        #[cfg(feature = "laravel-testing")]
        let Some(events) = self.record_all(events) else {
            return Ok(CaptureSummary::default());
        };
        let mut events = events;
        for event in &mut events {
            crate::request_context::apply_current_context(event);
        }
        if self.options.is_disabled() || events.is_empty() {
            return Ok(CaptureSummary::default());
        }
        self.send_immediate(ImmediateLane::ai(), events, false)
            .await
    }

    /// Capture a batch of events and await confirmation that the request
    /// completed, returning a [`CaptureSummary`] describing the outcome.
    ///
    /// The immediate-delivery counterpart to [`Client::capture_batch`]. Prefer
    /// the fire-and-forget [`Client::capture`]/[`Client::capture_batch`] for
    /// normal analytics; reach for this only when the caller must know the batch
    /// persisted before advancing its own durable state.
    ///
    /// # Parameters
    ///
    /// - `events`: Events to send in a single request.
    /// - `historical_migration`: Route events to the historical ingestion topic.
    ///
    /// # Behavior
    ///
    /// Sends inline (bypassing the background worker) and retries transient
    /// failures per the client's retry configuration. A returned `Ok` can still
    /// report unpersisted events — inspect
    /// [`CaptureSummary::all_persisted`]. Does NOT fire `on_error` hooks: the
    /// returned `Result` is the delivery signal. Disabled clients and an empty
    /// (or fully `before_send`-filtered) batch return a default `CaptureSummary`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] when the request is rejected with a terminal status or
    /// the retry budget is exhausted without a successful response.
    #[must_use = "the delivery outcome should be inspected"]
    #[instrument(
        skip(self, events),
        fields(event_count = events.len(), historical_migration),
        level = "debug"
    )]
    pub async fn capture_batch_immediate(
        &self,
        events: Vec<Event>,
        historical_migration: bool,
    ) -> Result<CaptureSummary, Error> {
        #[cfg(feature = "laravel-testing")]
        let Some(events) = self.record_all(events) else {
            return Ok(CaptureSummary::default());
        };
        let mut events = events;
        for event in &mut events {
            crate::request_context::apply_current_context(event);
        }
        if self.options.is_disabled() || events.is_empty() {
            return Ok(CaptureSummary::default());
        }
        self.send_immediate(ImmediateLane::analytics(), events, historical_migration)
            .await
    }

    /// Inline capture: prepare once via the shared sans-I/O helpers, then for
    /// each prepared request loop send/classify, awaiting `tokio::time::sleep`
    /// between retries. The setup and classification are shared with the
    /// blocking client; only this loop differs. The analytics lane yields one
    /// request; the AI lane yields one per byte-sized chunk, sent in order, and
    /// the first terminal failure ends the call.
    async fn send_immediate(
        &self,
        lane: ImmediateLane,
        events: Vec<Event>,
        historical_migration: bool,
    ) -> Result<CaptureSummary, Error> {
        use super::capture::{self, Step};

        let compression = lane.compression(&self.options);
        let plan = capture::prepare_immediate(&self.options, lane, events, historical_migration);
        let mut submitted = plan.local_results.len();
        let mut final_results = plan.local_results;

        for mut prep in plan.requests {
            let mut attempt: u32 = 1;
            // A size resend is a new attempt that spends none of the retry budget.
            let mut resends: u32 = 0;
            loop {
                let (headers, body) = capture::build_attempt_parts(
                    &self.options,
                    compression,
                    &prep.request_id,
                    attempt,
                    &prep.created_at,
                    prep.historical_migration,
                    &prep.pending,
                )?;

                let request = self
                    .http()?
                    .post(&prep.url)
                    .timeout(Duration::from_secs(self.options.request_timeout_seconds))
                    .headers(headers)
                    .body(body);
                let step = match http_gzip::send(request).await {
                    Err(e) => capture::after_transport_error(
                        &self.options,
                        &prep.request_id,
                        attempt - resends,
                        &e,
                    ),
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let headers = response.headers().clone();
                        let text = http_gzip::text(response)
                            .await
                            .unwrap_or_else(|_| "Unknown error".to_string());
                        capture::after_response(
                            &self.options,
                            lane.endpoint,
                            &prep.request_id,
                            attempt - resends,
                            status,
                            &headers,
                            &text,
                            &mut prep.pending,
                            &mut final_results,
                        )
                    }
                };

                match step {
                    Step::Done => {
                        submitted += prep.submitted;
                        break;
                    }
                    Step::Fail(e) => return Err(e),
                    Step::Resend => {
                        attempt += 1;
                        resends += 1;
                    }
                    Step::Backoff(delay) => {
                        attempt += 1;
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        Ok(CaptureSummary::from_results(submitted, final_results))
    }

    /// Number of events accepted but not yet delivered or dropped — those still
    /// in the channel, in the worker's current batch, or held for retry. Returns
    /// 0 for a disabled client.
    ///
    /// Gated behind the `test-harness` feature: it exposes internal queue depth
    /// for the SDK compliance harness and is not part of the normal public API.
    #[cfg(feature = "test-harness")]
    pub fn pending_events(&self) -> usize {
        self.lanes().map(|t| t.pending()).sum()
    }

    /// Fetch the payload of a remote config flag by key, with no distinct ID.
    ///
    /// Use this method, not [`Client::evaluate_flags`] with
    /// [`FeatureFlagEvaluations::get_flag_payload`], for a remote config flag, and
    /// always when the payload is encrypted: flag evaluation through `/flags` does
    /// not return a remote config flag that has an encrypted payload. The method
    /// needs `secret_key`. A personal API key (`phx_...`) returns an encrypted
    /// payload decrypted, and a project secret API key (`phs_...`) returns it
    /// redacted.
    ///
    /// Remote config flags serve one payload to everyone. This method reads it
    /// from the PostHog API, so it works without local evaluation and sends no
    /// `$feature_flag_called` event.
    ///
    /// # Parameters
    ///
    /// - `flag_key`: Key of the remote config flag. The SDK percent-encodes it as
    ///   one URL path segment.
    ///
    /// # Returns
    ///
    /// The payload as JSON. PostHog stores the payload as a JSON string, so the
    /// SDK parses a string value a second time. A string that is not JSON is
    /// returned as `Value::String`. Returns `Ok(None)` when PostHog answers with an
    /// empty body, which means the flag has no payload. Returns `Ok(None)` without
    /// a request when the client is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unauthorized`] when `secret_key` is missing, or PostHog
    /// answers 401. Returns [`Error::Connection`] for a request failure, a timeout
    /// (`feature_flags_request_timeout_seconds`), or a status the SDK has no
    /// specific error for, such as 404. Returns [`Error::RateLimit`],
    /// [`Error::BadRequest`] or [`Error::ServerError`] for 429, 400 or 413, and 5xx.
    /// Returns [`Error::BadRequest`] for an empty, `.` or `..` flag key. Returns
    /// [`Error::Serialization`] when the body is not empty and is not JSON. The request is not
    /// retried and does not call the `on_error` hooks.
    #[must_use = "remote config payload result should be used"]
    pub async fn get_remote_config_payload<K: Into<String>>(
        &self,
        flag_key: K,
    ) -> Result<Option<serde_json::Value>, Error> {
        if self.options.is_disabled() {
            return Ok(None);
        }

        let Some(secret_key) = self.options.secret_key.as_deref() else {
            warn!("get_remote_config_payload requires secret_key to be set");
            return Err(Error::Unauthorized);
        };
        let flag_key = flag_key.into();
        reject_unsendable_key(&flag_key)?;

        let url = remote_config_payload_url(&self.options, &flag_key)?;
        let request = self
            .http()?
            .get(url)
            .header(AUTHORIZATION, authorization_header(secret_key)?)
            .header(USER_AGENT, self.options.sdk_identity.user_agent());
        let response = http_gzip::send(self.flags_request_timeout(request))
            .await
            .map_err(|e| {
                Error::Connection(crate::error::request_error_message(&e.without_url()))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = http_gzip::text(response).await.unwrap_or_default();
            if let Some(err) = Error::from_http_response(status.as_u16(), body) {
                return Err(err);
            }
            return Err(Error::Connection(format!(
                "Unexpected HTTP status {status}"
            )));
        }

        let body = http_gzip::bytes(response)
            .await
            .map_err(|e| Error::Connection(e.without_url().to_string()))?;
        decode_remote_config_payload(&body)
    }

    /// Evaluate a supplied feature flag definition locally.
    ///
    /// `groups` and `group_properties` are only consulted when the flag (or one
    /// of its conditions) targets a group; pass empty maps for person flags.
    ///
    /// # Parameters
    ///
    /// - `flag`: Feature flag definition to evaluate.
    /// - `distinct_id`: User distinct ID.
    /// - `person_properties`: Person properties available to release
    ///   conditions.
    /// - `groups`: Group keys for group-targeted flags.
    /// - `group_properties`: Group properties for group-targeted release
    ///   conditions.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InconclusiveMatch`] when the flag cannot be evaluated
    /// locally with the supplied context.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_feature_flag_locally(
        &self,
        flag: &FeatureFlag,
        distinct_id: &str,
        person_properties: &HashMap<String, serde_json::Value>,
        groups: &HashMap<String, String>,
        group_properties: &HashMap<String, HashMap<String, serde_json::Value>>,
    ) -> Result<FlagValue, Error> {
        let group_type_mapping = self
            .local_evaluator
            .as_ref()
            .map(|ev| ev.cache().get_group_type_mapping())
            .unwrap_or_default();
        match_feature_flag(
            flag,
            distinct_id,
            person_properties,
            groups,
            group_properties,
            &group_type_mapping,
        )
        .map_err(|e| Error::InconclusiveMatch(e.message))
    }

    /// Uses this context's identity and pins defaults for later flag access events.
    pub async fn evaluate_flags_with_context(
        &self,
        context: &crate::RequestContext,
        options: EvaluateFlagsOptions,
    ) -> Result<FeatureFlagEvaluations, Error> {
        let mut flags = self
            .evaluate_flags(context.get_distinct_id().unwrap_or(""), options)
            .await?;
        flags.request_context = context.clone();
        Ok(flags)
    }

    /// Fetches local feature flag definitions now and returns once they are in
    /// use, so the next local evaluation sees them. The background poller keeps
    /// its own schedule.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] when local evaluation is not
    /// configured (`enable_local_evaluation` with a `secret_key`), and
    /// [`Error::Connection`] or [`Error::Serialization`] when the request fails
    /// or its response cannot be parsed.
    pub async fn reload_feature_flags(&self) -> Result<(), Error> {
        let poller = self.flag_poller.as_ref().ok_or_else(|| {
            Error::InvalidArgument(
                "local evaluation is not configured: set enable_local_evaluation and secret_key"
                    .to_string(),
            )
        })?;
        poller.load_flags().await
    }

    /// Evaluate feature flags for `distinct_id`, returning a
    /// [`FeatureFlagEvaluations`] snapshot.
    ///
    /// Each `is_enabled` / `get_flag` call on the returned snapshot fires a
    /// dedup-aware `$feature_flag_called` event with full metadata, and the
    /// snapshot can be passed to [`Event::with_flags`] so a downstream
    /// [`Client::capture`] inherits `$feature/<key>` and `$active_feature_flags`
    /// without an extra `/flags` request.
    ///
    /// # Parameters
    ///
    /// - `distinct_id`: User distinct ID. Empty values return an empty snapshot.
    /// - `options`: Optional groups, properties, device ID, GeoIP override,
    ///   local-only mode, and flag-key filtering.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connection`] or [`Error::Serialization`] when remote
    /// evaluation is required and the `/flags` request fails when local
    /// evaluation produced no value and left no flag unresolved.
    ///
    /// When local evaluation produced values or left flags unresolved, a failed
    /// `/flags` request returns the snapshot instead, so the values and
    /// [`FeatureFlagEvaluations::unresolved_flags`] can be read. The snapshot's
    /// `$feature_flag_called` events report the failure. To observe the failed
    /// request itself, register a hook with
    /// [`ClientOptionsBuilder::on_error`](crate::ClientOptionsBuilder::on_error),
    /// which receives it as [`PostHogError::FeatureFlags`](crate::PostHogError::FeatureFlags).
    ///
    /// Returns [`Error::InvalidArgument`] when a known-absent key list in
    /// `options` has more than 1000 keys.
    ///
    /// [`Event::with_flags`]: crate::Event::with_flags
    pub async fn evaluate_flags<S: Into<String>>(
        &self,
        distinct_id: S,
        options: EvaluateFlagsOptions,
    ) -> Result<FeatureFlagEvaluations, Error> {
        let distinct_id: String = distinct_id.into();
        let host = self.flag_event_host();
        validate_known_absent_keys(&options)?;
        if distinct_id.is_empty() || self.options.is_disabled() {
            return Ok(FeatureFlagEvaluations::empty(host));
        }

        if options.flag_keys.as_ref().is_some_and(Vec::is_empty) {
            return Ok(FeatureFlagEvaluations::new(
                host,
                distinct_id,
                HashMap::new(),
                options.groups.unwrap_or_default(),
                options.disable_geoip,
                None,
                None,
                false,
                false,
            ));
        }

        if let Some(poller) = &self.flag_poller {
            poller.retry_first_load_on_read();
        }
        let mut state = EvaluationState::new(distinct_id, options, self.local_evaluator.as_ref());
        if state.should_fetch_remote(self.options.local_evaluation_only) {
            let response = self
                .fetch_flag_details(state.distinct_id(), state.options())
                .await;
            state.apply_remote_result(response)?;
        }

        Ok(state.into_evaluations(host))
    }

    fn flag_event_host(&self) -> Arc<dyn FeatureFlagEvaluationsHost> {
        self.flag_event_host
            .get_or_init(|| {
                Arc::new(FlagEventHost::new(
                    self.options.capture_defaults(),
                    self.transport.clone(),
                )) as Arc<dyn FeatureFlagEvaluationsHost>
            })
            .clone()
    }

    async fn send_feature_flags_request(
        &self,
        flags_endpoint: &str,
        payload: &serde_json::Value,
    ) -> Result<reqwest::Response, Error> {
        let mut attempt = 1;
        loop {
            let request = self
                .http()?
                .post(flags_endpoint)
                .header(CONTENT_TYPE, "application/json")
                .header(USER_AGENT, self.options.sdk_identity.user_agent())
                .json(payload);
            let request = self.flags_request_timeout(request);
            #[cfg(feature = "test-harness")]
            let request = {
                let mut request = request;
                if let Some(ref extra) = self.options.extra_capture_headers {
                    for (k, v) in extra {
                        request = request.header(k.as_str(), v.as_str());
                    }
                }
                request
            };
            let result = http_gzip::send(request).await;

            match result {
                Ok(response) => match super::retry::feature_flags_after_response(
                    &self.options,
                    attempt,
                    response.status().as_u16(),
                ) {
                    super::retry::FeatureFlagsResponseStep::Backoff(delay) => {
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                    }
                    super::retry::FeatureFlagsResponseStep::Done => return Ok(response),
                },
                Err(e) => {
                    let err_msg = crate::error::request_error_message(&e);
                    match super::retry::feature_flags_after_transport_error(
                        &self.options,
                        attempt,
                        super::retry::is_retryable_feature_flags_error(&e),
                        err_msg,
                    ) {
                        super::retry::FeatureFlagsTransportStep::Backoff(delay) => {
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                        }
                        super::retry::FeatureFlagsTransportStep::Fail(err) => {
                            report_flags_error(
                                &self.options.on_error,
                                flags_endpoint,
                                payload.get("distinct_id").and_then(|v| v.as_str()),
                                None,
                                None,
                                &err,
                            );
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    async fn fetch_flag_details(
        &self,
        distinct_id: &str,
        options: &EvaluateFlagsOptions,
    ) -> Result<DetailedFlagsResponse, Error> {
        let flags_endpoint = self.options.endpoints().build_url(Endpoint::Flags);

        let person_properties = options.person_properties.clone().unwrap_or_default();
        let groups = options.groups.clone().unwrap_or_default();
        let group_properties = options.group_properties.clone().unwrap_or_default();
        let effective_disable_geoip = options.disable_geoip.unwrap_or(self.options.disable_geoip);

        let mut payload = json!({
            "api_key": self.options.api_key,
            "distinct_id": distinct_id,
            "groups": groups,
            "person_properties": person_properties,
            "group_properties": group_properties,
            "geoip_disable": effective_disable_geoip,
        });
        if let Some(flag_keys) = &options.flag_keys {
            payload["flag_keys_to_evaluate"] = json!(flag_keys);
        }
        if let Some(device_id) = options.device_id.as_deref().filter(|id| !id.is_empty()) {
            payload["device_id"] = json!(device_id);
        }
        add_known_absent_keys(&mut payload, options);

        let response = self
            .send_feature_flags_request(&flags_endpoint, &payload)
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let text = http_gzip::text(response)
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            let err = Error::Connection(format!("API request failed with status {status}: {text}"));
            report_flags_error(
                &self.options.on_error,
                &flags_endpoint,
                Some(distinct_id),
                Some(status.as_u16()),
                Some(&text),
                &err,
            );
            return Err(err);
        }

        let status = response.status().as_u16();
        let parsed = match http_gzip::json::<FeatureFlagsResponse>(response).await {
            Ok(p) => p,
            Err(e) => {
                let err =
                    Error::Serialization(format!("Failed to parse feature flags response: {e}"));
                report_flags_error(
                    &self.options.on_error,
                    &flags_endpoint,
                    Some(distinct_id),
                    Some(status),
                    None,
                    &err,
                );
                return Err(err);
            }
        };
        let details = extract_flag_details(parsed);
        details.report_problems(
            &self.untyped_flags_log,
            &self.options.on_error,
            &flags_endpoint,
            distinct_id,
            status,
        );
        Ok(details)
    }
}

impl Drop for Client {
    /// Best-effort flush and worker join on drop. A blocking drain (the async
    /// `shutdown` can't run in a destructor), so dropping a `Client` inside an
    /// async task blocks that executor thread until the drain completes (up to
    /// `shutdown_timeout_ms` plus any in-flight request) — prefer an explicit
    /// `shutdown().await` first, which makes this a no-op. A drop from a transport
    /// callback instead queues shutdown without waiting for or joining the current
    /// worker thread.
    fn drop(&mut self) {
        self.close_lanes_blocking();
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;
    use std::sync::{mpsc, Mutex};

    fn lane_test_client_options(host: String) -> ClientOptions {
        lane_test_client_options_with_key("phc_test", host)
    }

    /// An empty API key yields a disabled client (no transport at all).
    fn lane_test_client_options_with_key(api_key: &str, host: String) -> ClientOptions {
        crate::ClientOptionsBuilder::default()
            .api_key(api_key.to_string())
            .host(host)
            .flush_interval_ms(60_000u64)
            .shutdown_timeout_ms(1_000u64)
            .max_capture_attempts(1u32)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn ai_lane_is_not_spawned_until_capture_ai_is_called() {
        let client = client(lane_test_client_options("http://localhost:0".to_string())).await;
        client.capture(Event::new("clicked", "user-1"));
        client.flush().await;
        assert!(
            client.ai_transport.get().is_none(),
            "analytics use never starts the AI lane"
        );

        client.capture_ai(Event::new("$ai_generation", "user-1"));
        let first = Arc::clone(
            client
                .ai_transport
                .get()
                .expect("spawned on first capture_ai"),
        );
        client.capture_ai(Event::new("$ai_span", "user-1"));
        assert!(
            Arc::ptr_eq(&first, client.ai_transport.get().unwrap()),
            "spawned exactly once"
        );
        client.shutdown().await;
        assert!(first.is_closed(), "shutdown closes the AI lane too");
    }

    #[tokio::test]
    async fn ai_lane_spawned_during_shutdown_is_closed_by_the_recheck() {
        // Simulate the race: shutdown has marked the analytics lane closed but the
        // AI lane already came into being (here: spawned earlier). `ai_transport`
        // must see the mark after `get_or_init` and close the AI lane instead of
        // handing it out.
        let client = client(lane_test_client_options("http://localhost:0".to_string())).await;
        client.capture_ai(Event::new("$ai_generation", "user-1"));
        let ai = Arc::clone(client.ai_transport.get().unwrap());
        let analytics = client.transport.as_ref().unwrap();
        assert!(Client::ai_lane_unless_closing(analytics, &ai).is_some());
        analytics.request_close(); // what `shutdown` does before its lane snapshot
        assert!(Client::ai_lane_unless_closing(analytics, &ai).is_none());
        assert!(
            ai.is_closed(),
            "the re-check requested the AI lane's shutdown"
        );
        assert!(client.ai_transport().is_none());
        client.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_racing_a_first_capture_ai_always_closes_the_ai_lane() {
        // Review finding: a first `capture_ai` landing between shutdown's lane
        // read and its close mark could leave an AI worker running after
        // `shutdown` returned. Race the two repeatedly; whatever the interleaving,
        // any AI lane that exists once shutdown returns must be closed.
        for _ in 0..100 {
            let client =
                Arc::new(client(lane_test_client_options("http://localhost:0".to_string())).await);
            let racer = Arc::clone(&client);
            let t = std::thread::spawn(move || {
                racer.capture_ai(Event::new("$ai_generation", "user-1"));
            });
            client.shutdown().await;
            t.join().unwrap();
            if let Some(ai) = client.ai_transport.get() {
                assert!(ai.is_closed(), "AI lane left open after shutdown returned");
            }
        }
    }

    #[tokio::test]
    async fn capture_ai_after_shutdown_does_not_spawn_a_lane() {
        let client = client(lane_test_client_options("http://localhost:0".to_string())).await;
        client.shutdown().await;
        client.capture_ai(Event::new("$ai_generation", "user-1"));
        assert!(client.ai_transport.get().is_none());
    }

    #[tokio::test]
    async fn disabled_client_ignores_capture_ai() {
        let client = client(lane_test_client_options_with_key(
            "",
            "http://localhost:0".to_string(),
        ))
        .await;
        assert!(client.transport.is_none());
        client.capture_ai(Event::new("$ai_generation", "user-1"));
        client.capture_ai_batch(vec![Event::new("$ai_generation", "user-1")]);
        assert!(client.ai_transport.get().is_none());
        let summary = client
            .capture_ai_immediate(Event::new("$ai_generation", "user-1"))
            .await
            .unwrap();
        assert_eq!(summary.submitted(), 0);
        client.flush().await;
        client.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_from_worker_callback_closes_without_blocking() {
        let client_slot = Arc::new(Mutex::new(None::<Arc<Client>>));
        let callback_slot = Arc::clone(&client_slot);
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let options = crate::ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .host("http://localhost:0".to_string())
            .flush_at(1usize)
            .before_send(move |_| {
                let client = Arc::clone(
                    callback_slot
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .expect("client installed before capture"),
                );
                futures::executor::block_on(client.shutdown());
                shutdown_tx.send(()).unwrap();
                None
            })
            .build()
            .unwrap();
        let client = Arc::new(client(options).await);
        client.transport.as_ref().unwrap().tick();
        *client_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&client));

        client.capture(Event::new("shutdown-in-callback", "user-1"));
        shutdown_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client shutdown blocked its transport worker");
        client_slot.lock().unwrap_or_else(|p| p.into_inner()).take();

        // Reap the worker externally and verify repeated shutdown is safe.
        client.shutdown().await;
        client.shutdown().await;
        assert!(client.transport.as_ref().unwrap().is_closed());
    }

    #[tokio::test]
    async fn shutdown_from_worker_callback_waits_for_no_email_request() {
        let client_slot = Arc::new(Mutex::new(None::<Arc<Client>>));
        let callback_slot = Arc::clone(&client_slot);
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let options = crate::ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .host("http://localhost:0".to_string())
            .flush_at(1usize)
            .shutdown_timeout_ms(10_000u64)
            .before_send(move |_| {
                let client = Arc::clone(
                    callback_slot
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .expect("client installed before capture"),
                );
                futures::executor::block_on(client.shutdown());
                shutdown_tx.send(()).unwrap();
                None
            })
            .build()
            .unwrap();
        let client = Arc::new(client(options).await);
        client.transport.as_ref().unwrap().tick();
        *client_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&client));
        let email_in_flight = client
            .email_tracker
            .admit(false, "nothing was sent")
            .unwrap();

        client.capture(Event::new("shutdown-in-callback", "user-1"));
        shutdown_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown from the transport worker waited for an email request");

        drop(email_in_flight);
        client_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn drop_from_worker_callback_closes_without_blocking() {
        let client_slot = Arc::new(Mutex::new(None::<Client>));
        let callback_slot = Arc::clone(&client_slot);
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let options = crate::ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .host("http://localhost:0".to_string())
            .flush_at(1usize)
            .before_send(move |_| {
                let client = callback_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                    .expect("client installed before capture");
                drop(client);
                dropped_tx.send(()).unwrap();
                None
            })
            .build()
            .unwrap();
        let client = client(options).await;
        let transport = Arc::clone(client.transport.as_ref().unwrap());
        // Wait for the worker to finish HTTP/TLS client initialization before
        // starting the drop timeout.
        transport.tick();
        *client_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(client);

        client_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .unwrap()
            .capture(Event::new("drop-in-callback", "user-1"));
        dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client drop blocked its transport worker");

        // Reap the worker from an external thread and verify repeated close is safe.
        transport.close_blocking();
        transport.close_blocking();
        assert!(transport.is_closed());
    }
}

#[cfg(test)]
mod minimal_gate_tests {
    use super::*;
    use crate::client::minimal_gate_test_support::{
        assert_gate_was_pinned, assert_has_experiment_was_threaded, definitions, gate_test_fixture,
    };

    fn test_client(cache: FlagCache, host: Arc<dyn FeatureFlagEvaluationsHost>) -> Client {
        let options = ClientOptions::from(("phc_test", "http://localhost:0"));
        let client = Client {
            options,
            blocking_http_client: BlockingHttpClient(None),
            client: Some(HttpClient::builder().build().unwrap()),
            local_evaluator: Some(LocalEvaluator::new(cache)),
            flag_poller: None,
            flag_event_host: OnceLock::new(),
            untyped_flags_log: UntypedFlagsLog::default(),
            transport: None,
            ai_transport: OnceLock::new(),
            email_tracker: EmailTracker::default(),
            email_upload_client: OnceLock::new(),
            #[cfg(feature = "laravel-testing")]
            recorder: None,
        };
        client
            .flag_event_host
            .set(host)
            .unwrap_or_else(|_| panic!("host already set"));
        client
    }

    async fn evaluate(client: &Client) -> FeatureFlagEvaluations {
        client
            .evaluate_flags(
                "user-1",
                EvaluateFlagsOptions {
                    only_evaluate_locally: true,
                    ..Default::default()
                },
            )
            .await
            .expect("local evaluate_flags")
    }

    /// The minimization gate must be pinned to the definitions snapshot that
    /// produced the flag value, not re-read from the shared cache when the
    /// deferred event finally fires. Mutating the cache in the gap between
    /// evaluation and event capture must not reshape the event.
    #[tokio::test]
    async fn local_gate_pinned_at_evaluation_survives_cache_mutation_to_off() {
        let fixture = gate_test_fixture(Some(false), true);
        let client = test_client(fixture.cache.clone(), Arc::clone(&fixture.host) as _);

        let snapshot = evaluate(&client).await;
        // Poller refresh flips the gate OFF after the snapshot was produced.
        fixture.cache.update(definitions(Some(false), false));

        assert_gate_was_pinned(&snapshot, fixture.host.as_ref(), true);
    }

    #[tokio::test]
    async fn local_gate_pinned_at_evaluation_survives_cache_mutation_to_on() {
        let fixture = gate_test_fixture(Some(false), false);
        let client = test_client(fixture.cache.clone(), Arc::clone(&fixture.host) as _);

        let snapshot = evaluate(&client).await;
        // Poller refresh flips the gate ON after the snapshot was produced.
        fixture.cache.update(definitions(Some(false), true));

        assert_gate_was_pinned(&snapshot, fixture.host.as_ref(), false);
    }

    #[tokio::test]
    async fn local_has_experiment_is_threaded_from_definitions() {
        let fixture = gate_test_fixture(Some(false), true);
        let client = test_client(fixture.cache.clone(), Arc::clone(&fixture.host) as _);

        let snapshot = evaluate(&client).await;
        assert_has_experiment_was_threaded(&snapshot, fixture.host.as_ref());
    }
}

#[cfg(test)]
mod local_payload_tests {
    use super::*;
    use crate::client::local_payload_test_support::{
        assert_payload_is_absent_without_match, assert_payload_is_keyed_by_matched_variant,
        assert_payloads_match_remote_shape, payload_definitions,
    };
    use crate::client::minimal_gate_test_support::RecordingHost;

    async fn snapshot() -> FeatureFlagEvaluations {
        let cache = FlagCache::new();
        cache.update(payload_definitions());
        let options = ClientOptions::from(("phc_test", "http://localhost:0"));
        let client = Client {
            options,
            blocking_http_client: BlockingHttpClient(None),
            client: Some(HttpClient::builder().build().unwrap()),
            local_evaluator: Some(LocalEvaluator::new(cache)),
            flag_poller: None,
            flag_event_host: OnceLock::new(),
            untyped_flags_log: UntypedFlagsLog::default(),
            transport: None,
            ai_transport: OnceLock::new(),
            email_tracker: EmailTracker::default(),
            email_upload_client: OnceLock::new(),
            #[cfg(feature = "laravel-testing")]
            recorder: None,
        };
        client
            .flag_event_host
            .set(Arc::new(RecordingHost::default()) as _)
            .unwrap_or_else(|_| panic!("host already set"));
        client
            .evaluate_flags(
                "user-1",
                EvaluateFlagsOptions {
                    only_evaluate_locally: true,
                    ..Default::default()
                },
            )
            .await
            .expect("local evaluate_flags")
    }

    /// Payloads live in the definitions manifest, so local evaluation must
    /// surface them the same way `/flags` does — including the JSON decoding,
    /// or the same flag would yield different payloads depending on which path
    /// evaluated it.
    #[tokio::test]
    async fn local_evaluation_surfaces_payloads_matching_the_remote_shape() {
        let snapshot = snapshot().await;
        assert_payloads_match_remote_shape(&snapshot);
    }

    #[tokio::test]
    async fn local_payload_is_keyed_by_the_matched_variant() {
        let snapshot = snapshot().await;
        assert_payload_is_keyed_by_matched_variant(&snapshot);
    }

    #[tokio::test]
    async fn local_payload_is_absent_without_a_matching_payload() {
        let snapshot = snapshot().await;
        assert_payload_is_absent_without_match(&snapshot);
    }
}

#[cfg(test)]
mod first_load_retry_tests {
    use super::*;

    async fn disabled_polling_client(server: &httpmock::MockServer) -> Client {
        client(
            crate::ClientOptionsBuilder::default()
                .api_key("phc_test".to_string())
                .host(server.base_url())
                .secret_key("phs_test")
                .enable_local_evaluation(true)
                .local_evaluation_only(true)
                .poll_interval_seconds(0u64)
                .build()
                .unwrap(),
        )
        .await
    }

    #[tokio::test]
    async fn evaluate_flags_retries_a_failed_first_load_in_the_background_after_the_backoff() {
        let server = httpmock::MockServer::start_async().await;
        let mut failing = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(500);
        });
        let client = disabled_polling_client(&server).await;
        failing.assert_calls_async(1).await;

        let during_backoff = client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .await
            .unwrap();
        assert_eq!(during_backoff.get_flag("retry-flag"), None);
        tokio::time::sleep(Duration::from_millis(100)).await;
        failing.assert_calls_async(1).await;

        failing.delete();
        let definitions = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(200)
                .json_body(crate::client::tests::definitions_with_flag("retry-flag"));
        });
        let poller = client.flag_poller.as_ref().unwrap();
        poller.expire_first_load_retry_backoff();
        client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let flags = client
                .evaluate_flags("user-1", EvaluateFlagsOptions::default())
                .await
                .unwrap();
            if flags.get_flag("retry-flag") == Some(FlagValue::Boolean(true)) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "retry never loaded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        definitions.assert_calls_async(1).await;

        poller.expire_first_load_retry_backoff();
        client
            .evaluate_flags("user-1", EvaluateFlagsOptions::default())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        definitions.assert_calls_async(1).await;
    }
}
