use std::sync::{Arc, Mutex};

use crate::endpoints::{EndpointManager, DEFAULT_HOST};
#[cfg(feature = "error-tracking")]
use crate::error_tracking::ErrorTrackingOptions;
use crate::event::Event;
use derive_builder::Builder;
use tracing::{error, warn};

mod common;
#[cfg(test)]
mod local_payload_test_support;
#[cfg(test)]
mod minimal_gate_test_support;
mod on_error;
mod remote_config_payload;
mod summary;

pub(crate) use common::apply_on_error_hooks;
pub(crate) use on_error::OnErrorHook;
pub use on_error::{
    CaptureFailure, FlagsFailure, LocalEvaluationFailure, PostHogError, StorageError,
    StorageFailure, StorageOperation,
};
pub use summary::CaptureSummary;

/// Request-body compression algorithm for the capture pipelines.
///
/// When set on [`ClientOptions`], capture requests are compressed and the
/// matching `Content-Encoding` header is sent. The variant string matches the
/// HTTP `Content-Encoding` token the server expects. All four variants are
/// accepted by the capture endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureCompression {
    Gzip,
    Deflate,
    Br,
    Zstd,
}

impl CaptureCompression {
    /// The HTTP `Content-Encoding` token for this algorithm.
    pub(crate) fn content_encoding(self) -> &'static str {
        match self {
            CaptureCompression::Gzip => "gzip",
            CaptureCompression::Deflate => "deflate",
            CaptureCompression::Br => "br",
            CaptureCompression::Zstd => "zstd",
        }
    }
}

mod ai_cap;
#[cfg(not(feature = "async-client"))]
mod blocking;
mod capture;
#[cfg(feature = "stateful")]
mod event_store;
mod retry;
#[cfg(feature = "stateful")]
pub mod stateful;
pub(crate) use retry::parse_retry_after;
mod transport;
#[cfg(not(feature = "async-client"))]
pub use blocking::client;
#[cfg(not(feature = "async-client"))]
pub use blocking::Client;
#[cfg(feature = "async-client")]
pub(crate) use transport::TransportHandle;

#[cfg(feature = "async-client")]
mod async_client;
#[cfg(feature = "async-client")]
pub use async_client::client;
#[cfg(feature = "async-client")]
pub use async_client::Client;
#[cfg(feature = "laravel-testing")]
pub(crate) use async_client::{recording_client, Recorder};

type BeforeSendFn = dyn FnMut(Event) -> Option<Event> + Send + 'static;
type SharedBeforeSendHook = Arc<Mutex<Box<BeforeSendFn>>>;

/// Hook that can modify or discard events before they are sent.
///
/// Hooks run before serialization. Return `Some(event)` to continue sending the
/// event, or `None` to drop it.
///
/// Hook panics are caught and cause the current event to be dropped. If a hook
/// keeps mutable state, a panic can leave that state partially updated; the SDK
/// recovers the hook mutex and subsequent events continue through the same hook.
#[derive(Clone)]
pub struct BeforeSendHook(SharedBeforeSendHook);

impl BeforeSendHook {
    /// Create a new before-send hook.
    pub fn new<F>(hook: F) -> Self
    where
        F: FnMut(Event) -> Option<Event> + Send + 'static,
    {
        Self(Arc::new(Mutex::new(Box::new(hook))))
    }

    pub(crate) fn apply(&self, event: Event) -> Option<Event> {
        let mut hook = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (hook)(event)
    }
}

pub(crate) const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
const SDK_USERAGENT_NAME: &str = "posthog-rs";

/// The library name and version the client reports: in the `PostHog-Sdk-Info`
/// and `User-Agent` headers, and as the default `$lib` and `$lib_version`.
/// An SDK that wraps this one replaces it with its own, so its events and
/// requests are attributed to it rather than to this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdkIdentity {
    pub(crate) name: std::borrow::Cow<'static, str>,
    pub(crate) version: std::borrow::Cow<'static, str>,
}

impl SdkIdentity {
    pub(crate) const DEFAULT: SdkIdentity = SdkIdentity {
        name: std::borrow::Cow::Borrowed(SDK_USERAGENT_NAME),
        version: std::borrow::Cow::Borrowed(CRATE_VERSION),
    };

    /// `<name>/<version>`, the `PostHog-Sdk-Info` and `User-Agent` value.
    pub(crate) fn user_agent(&self) -> String {
        format!("{}/{}", self.name, self.version)
    }
}

/// Prefix of a personal API key, which capture always rejects as a project key.
const PERSONAL_API_KEY_PREFIX: &str = "phx_";

/// Most redirects an SDK-built HTTP client follows for one request.
const MAX_REDIRECTS: usize = 5;

/// Redirect policy for the capture and `/flags` HTTP clients the SDK builds.
/// Follows only 307 and 308, which keep the method and body, to the origin of
/// the first request, at most [`MAX_REDIRECTS`] times. Any other redirect comes
/// back as the response, which fails the request, so a request body never
/// leaves the configured host.
pub(crate) fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let keeps_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if keeps_body && same_origin && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Configuration options for the PostHog client.
///
/// Use [`ClientOptionsBuilder`] to construct options with custom settings, or
/// create options directly from a project API key with
/// `ClientOptions::from("your-api-key")`.
///
/// # Example
///
/// ```ignore
/// use posthog::ClientOptionsBuilder;
///
/// let options = ClientOptionsBuilder::default()
///     .api_key("your-project-api-key".to_string())
///     .host("https://eu.posthog.com")
///     .build()
///     .unwrap();
/// ```
#[derive(Builder, Clone)]
#[builder(build_fn(name = "build_unchecked", private))]
pub struct ClientOptions {
    /// Host URL for the PostHog API. Defaults to the US ingestion endpoint.
    /// App hosts such as `https://eu.posthog.com` are normalized to ingestion
    /// hosts before requests are sent.
    #[builder(setter(into, strip_option), default)]
    pub(crate) host: Option<String>,

    /// PostHog project API key (project token). If missing or blank, the client
    /// is disabled.
    #[builder(default)]
    api_key: String,

    /// Optional async HTTP client for immediate capture, flags, and local evaluation.
    /// Defaults to an SDK-created client. Clones share the supplied connection pool.
    /// The SDK still applies `request_timeout_seconds` to capture and local
    /// evaluation, and `feature_flags_request_timeout_seconds` to remote flags.
    /// These options replace the supplied client's request timeout, even when the
    /// client's timeout is shorter. Background capture uses `blocking_http_client`;
    /// see its documentation for the limits of `shutdown_timeout_ms`.
    ///
    /// Only supply clients whose default headers and cookies are safe to send to
    /// PostHog. Do not share clients carrying credentials for unrelated services;
    /// the SDK cannot inspect or filter those defaults. The SDK keeps the
    /// supplied client's redirect policy; the capture and `/flags` clients it
    /// builds follow only 307 and 308 redirects to the same scheme, host and port.
    /// Email attachments upload to PostHog's file store through a client the SDK
    /// builds, so these defaults never reach it. Nor do the supplied client's root
    /// certificates, TLS options or proxy: that client trusts the system's roots
    /// and takes its proxy from the environment, such as `HTTPS_PROXY`.
    #[cfg(feature = "async-client")]
    #[builder(default, setter(strip_option))]
    http_client: Option<reqwest::Client>,

    /// Optional blocking HTTP client for blocking requests and background capture.
    /// Defaults to SDK-created clients. Clones share the supplied connection pool.
    /// The SDK still applies `request_timeout_seconds` to capture and local
    /// evaluation, and `feature_flags_request_timeout_seconds` to remote flags.
    /// These options replace the supplied client's request timeout, even when the
    /// client's timeout is shorter.
    ///
    /// `shutdown_timeout_ms` bounds shutdown draining and caps requests started
    /// during that drain at the remaining deadline. It does not interrupt work
    /// already underway. An in-flight request can delay `shutdown()` or `Drop`
    /// until `request_timeout_seconds` expires; an automatic multi-batch flush
    /// already underway can delay teardown by several request timeouts.
    /// It is not a hard limit on the total time spent waiting for the worker.
    ///
    /// Only supply clients whose default headers and cookies are safe to send to
    /// PostHog. Do not share clients carrying credentials for unrelated services;
    /// the SDK cannot inspect or filter those defaults. The SDK keeps the
    /// supplied client's redirect policy; the capture and `/flags` clients it
    /// builds follow only 307 and 308 redirects to the same scheme, host and port.
    /// Email attachments upload to PostHog's file store through a client the SDK
    /// builds, so these defaults never reach it. Nor do the supplied client's root
    /// certificates, TLS options or proxy: that client trusts the system's roots
    /// and takes its proxy from the environment, such as `HTTPS_PROXY`.
    ///
    /// Create and finally drop application-owned blocking clients, including handles
    /// held in options and builders, outside async runtimes. SDK shutdown does not
    /// invalidate application-held clones. Both setters require a compatible reqwest
    /// version (currently 0.13).
    #[builder(default, setter(strip_option))]
    blocking_http_client: Option<reqwest::blocking::Client>,

    /// Per-request timeout in seconds for capture, batch, and local evaluation
    /// definition requests. Defaults to `30`.
    /// Also applies to custom HTTP clients, replacing their request timeout even
    /// when that timeout is shorter. Remote flags, and the blocking client's
    /// retry of a failed startup definitions load from a flag read, use
    /// `feature_flags_request_timeout_seconds`.
    #[builder(default = "30")]
    request_timeout_seconds: u64,

    /// Secret key used for local feature flag evaluation and remote config.
    ///
    /// Accepts either a Personal API Key (`phx_...`) or a Project Secret API
    /// Key (`phs_...`). Required when `enable_local_evaluation` is `true`.
    ///
    /// [`Client::emails`] needs a Project Secret API Key with the
    /// `transactional_email:write` scope to send email, or
    /// `transactional_email:read` to read an email's status. The client also
    /// sends this key to `host` when `enable_local_evaluation` loads flag
    /// definitions and when you call [`Client::get_remote_config_payload`].
    /// When `host` is a proxy that must not see the key, send email from its
    /// own client whose `host` is PostHog's, and leave `secret_key` off the
    /// proxy client.
    #[builder(setter(into, strip_option), default)]
    pub(crate) secret_key: Option<String>,

    /// Your PostHog app host, such as `https://posthog.example.com`, for
    /// [`Client::emails`]. Needed only when `host` is not PostHog Cloud, such
    /// as a reverse proxy: email requests carry the secret key, so they never
    /// go to a custom `host`. Without it, a PostHog Cloud `host` such as
    /// `https://eu.i.posthog.com` sends email to its region's app host, and
    /// any other `host` fails each email request with `missing_app_host`.
    ///
    /// From 1.1.2, email requests go to `/api/messaging/` on this host. A
    /// self-hosted PostHog serves it from its 2026-11-18 version, and an older
    /// one answers `404`.
    #[builder(setter(into, strip_option), default)]
    pub(crate) app_host: Option<String>,

    /// Per-request timeout in seconds for [`Client::emails`]. Defaults to `15`.
    /// Also applies to custom HTTP clients, replacing their request timeout.
    #[builder(default = "15")]
    pub(crate) email_request_timeout_seconds: u64,

    /// Maximum number of retries of an email request after a network error,
    /// a rate limit other than `quota_limited`, a send with the same
    /// idempotency key in flight, or an unavailable service. Defaults to `2`.
    /// Retry `n`, counting from 0, waits about `2^n` seconds, at most 30, so
    /// 1 and then 2 seconds by default, or the server's `Retry-After` when
    /// that is longer. A `Retry-After` over 30 seconds fails at once.
    /// Set to `0` when a job runner already retries the send. A send can
    /// override it with `max_retries`.
    #[builder(default = "2")]
    pub(crate) email_request_max_retries: u32,

    /// The email provider your sends moved from, such as `"resend"`, sent with
    /// each email request so PostHog knows where your sends came from.
    #[builder(setter(into, strip_option), default)]
    pub(crate) migrated_from: Option<String>,

    /// Enable local evaluation of feature flags using a background definitions
    /// poller.
    #[builder(default = "false")]
    enable_local_evaluation: bool,

    /// Interval for polling flag definitions, in seconds. Defaults to `30`.
    /// Values below `5` are raised to `5` with a warning. `0` disables
    /// automatic polling; definitions still load at startup and on
    /// `reload_feature_flags`.
    #[builder(default = "30")]
    poll_interval_seconds: u64,

    /// Disable tracking and remote flag requests. Useful for development and
    /// tests.
    #[builder(default = "false")]
    disabled: bool,

    /// Disable automatic GeoIP enrichment for capture and flag requests.
    #[builder(default = "false")]
    disable_geoip: bool,

    /// Whether events originate from a server-side runtime. Defaults to `true`,
    /// which stamps `$is_server: true` so PostHog won't attribute the host OS to
    /// the user. Set `false` for client/CLI use (the property is then omitted).
    #[builder(default = "true")]
    is_server: bool,

    /// Per-request timeout in seconds for remote `/flags` requests. Defaults to `3`.
    /// In the blocking client it also bounds the flag-read retry of a failed
    /// startup definitions load, which the read waits for.
    /// Also applies to custom HTTP clients, replacing their request timeout even
    /// when that timeout is shorter. Capture, local-evaluation polling and other
    /// definition loads use `request_timeout_seconds`.
    #[builder(default = "3")]
    feature_flags_request_timeout_seconds: u64,

    /// See [`ClientOptionsBuilder::super_properties`].
    #[builder(default, setter(custom))]
    super_properties: Arc<std::collections::HashMap<String, serde_json::Value>>,

    /// See [`ClientOptionsBuilder::super_options`].
    #[builder(default, setter(custom))]
    super_options: Arc<std::collections::HashMap<String, serde_json::Value>>,

    /// Maximum number of retries after a transient remote `/flags` failure
    /// (transport error or HTTP 502/504). Defaults to `1`. Set to `0` to
    /// disable retries.
    #[builder(default = "1")]
    pub(crate) feature_flags_request_max_retries: u32,

    /// Error tracking stacktrace and frame classification options
    #[cfg(feature = "error-tracking")]
    #[builder(default)]
    error_tracking: ErrorTrackingOptions,

    /// When true, never fall back to the remote API for flag evaluation. If local
    /// evaluation is inconclusive (flag not cached or missing properties), the SDK
    /// returns `Ok(None)` instead of making a network call. Only meaningful when
    /// `enable_local_evaluation` is also true.
    #[builder(default = "false")]
    local_evaluation_only: bool,

    /// Maximum number of attempts for capture requests (default: 4).
    /// Includes the initial attempt, so `4` means 1 initial + 3 retries.
    #[builder(default = "4")]
    pub(crate) max_capture_attempts: u32,

    /// Initial capture retry backoff duration in milliseconds (default: 100).
    /// Remote `/flags` retries use their own fixed backoff.
    #[builder(default = "100")]
    pub(crate) retry_initial_backoff_ms: u64,

    /// Maximum capture retry backoff duration in milliseconds (default: 30000)
    #[builder(default = "30000")]
    pub(crate) retry_max_backoff_ms: u64,

    /// Number of buffered events that triggers an automatic flush (default: 100).
    #[builder(default = "100")]
    pub(crate) flush_at: usize,

    /// Maximum number of events sent in a single batch request (default: 100).
    /// A flush of more than this many events is split into multiple requests.
    #[builder(default = "100")]
    pub(crate) max_batch_size: usize,

    /// Interval between automatic time-based flushes, in milliseconds
    /// (default: 5000).
    #[builder(default = "5000")]
    pub(crate) flush_interval_ms: u64,

    /// Maximum number of events buffered before new events are dropped
    /// (default: 10000). A single warning is logged while the queue is full.
    #[builder(default = "10000")]
    pub(crate) max_queue_size: usize,

    /// Maximum time `shutdown()` and `Drop` spend draining buffered and
    /// retrying events before abandoning the rest, in milliseconds (default:
    /// 30000). This bounds the drain itself, including any delivery the drain
    /// starts. It does not bound work already underway: each background
    /// worker (analytics, and the AI lane once used) performs one blocking send
    /// at a time, so an automatic flush or drain in progress when shutdown is
    /// requested runs to completion first — up to `request_timeout_seconds`
    /// per in-flight batch, including with a custom blocking client, so a large
    /// auto-drain can delay teardown by several request timeouts. The lanes
    /// drain concurrently, so the budget is shared, not doubled. `flush()` is
    /// unaffected.
    #[builder(default = "30000")]
    pub(crate) shutdown_timeout_ms: u64,

    /// Optional request-body compression. When `None` (default), bodies are
    /// sent uncompressed. The capture endpoint supports all variants.
    #[builder(default, setter(strip_option))]
    pub(crate) capture_compression: Option<CaptureCompression>,

    /// Compression for `capture_ai*` bodies; unset (default) sends them
    /// uncompressed. Prefer `Zstd`: AI events are large JSON.
    #[builder(default, setter(strip_option))]
    pub(crate) capture_ai_compression: Option<CaptureCompression>,

    /// Maximum `capture_ai*` events buffered before new ones are dropped
    /// (default: 1000). Lower than `max_queue_size` because AI events can be
    /// multi-MB; a single warning is logged while the queue is full.
    #[builder(default = "1000")]
    pub(crate) capture_ai_max_queue_size: usize,

    /// The largest `capture_ai*` event, as its serialized `properties` in
    /// bytes, that you want to send with its content; 1 to 48,000,000. Larger
    /// events are sent without their content. PostHog reports each project's
    /// cap, and the SDK never goes above it: a value below the cap lowers the
    /// limit, and a value above it is used only until PostHog reports the cap.
    /// Unset (default) sends up to 12,000,000 bytes until PostHog reports a
    /// cap. Serverless apps that start fresh on each invocation never hear the
    /// cap, so set this to the cap PostHog granted the project.
    #[builder(default, setter(strip_option))]
    pub(crate) capture_ai_max_event_bytes: Option<u64>,

    #[builder(setter(skip), default)]
    ai_cap: Arc<ai_cap::LearnedAiCap>,

    /// Hooks to modify, filter, or sample events before they are sent.
    #[builder(default, setter(custom))]
    pub(crate) before_send: Vec<BeforeSendHook>,

    #[builder(default = "SdkIdentity::DEFAULT", setter(custom))]
    pub(crate) sdk_identity: SdkIdentity,

    /// Hooks invoked once per terminal failure on a network surface (capture
    /// batch delivery, remote `/flags` requests, the local-evaluation poller).
    /// Observability only; registering at least one also silences the default
    /// WARN logged for terminal capture batch rejects/exhaustion (the caller now
    /// owns that signal).
    #[builder(default, setter(custom))]
    pub(crate) on_error: Vec<OnErrorHook>,

    /// Extra HTTP headers injected into every outbound capture request.
    /// Used by the SDK test harness adapter to attach `X-Test-Id` for
    /// parallel test isolation.
    #[cfg(feature = "test-harness")]
    #[builder(default, setter(strip_option))]
    #[allow(dead_code)]
    pub(crate) extra_capture_headers: Option<std::collections::HashMap<String, String>>,

    #[builder(setter(skip))]
    #[builder(default = "EndpointManager::new(DEFAULT_HOST.to_string())")]
    endpoint_manager: EndpointManager,
}

/// Resolved client-level default properties for capture requests.
///
/// Built once from [`ClientOptions`] and threaded through every event-producing
/// path so each default is applied in exactly one place with caller-wins
/// (`entry().or_insert`) semantics.
#[derive(Debug, Clone)]
pub(crate) struct CaptureDefaults {
    pub(crate) disable_geoip: bool,
    pub(crate) is_server: bool,
    pub(crate) identity: SdkIdentity,
    pub(crate) super_properties: Arc<std::collections::HashMap<String, serde_json::Value>>,
    pub(crate) super_options: Arc<std::collections::HashMap<String, serde_json::Value>>,
}

impl ClientOptions {
    /// Build the resolved capture defaults for this client configuration.
    pub(crate) fn capture_defaults(&self) -> CaptureDefaults {
        CaptureDefaults {
            disable_geoip: self.disable_geoip,
            is_server: self.is_server,
            identity: self.sdk_identity.clone(),
            super_properties: Arc::clone(&self.super_properties),
            super_options: Arc::clone(&self.super_options),
        }
    }

    /// The largest `properties` size, in bytes, of an AI event sent with its
    /// content.
    pub(crate) fn ai_event_limit(&self) -> u64 {
        self.ai_cap.limit(self.capture_ai_max_event_bytes)
    }

    /// Takes the cap a capture response reported for the AI lane.
    pub(crate) fn learn_ai_cap(&self, cap: u64) {
        self.ai_cap.learn(cap, self.capture_ai_max_event_bytes);
    }

    /// Get the endpoint manager
    pub(crate) fn endpoints(&self) -> &EndpointManager {
        &self.endpoint_manager
    }

    /// Get error tracking options.
    #[cfg(feature = "error-tracking")]
    pub(crate) fn error_tracking(&self) -> &ErrorTrackingOptions {
        &self.error_tracking
    }

    /// Check whether the client is disabled.
    ///
    /// A client is disabled when configured with `disabled(true)`, when the
    /// project API key is missing or blank after trimming, or when it is a
    /// personal API key (`phx_...`), which PostHog never accepts for capture.
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    fn sanitize(mut self) -> Self {
        self.api_key = self.api_key.trim().to_string();
        // An explicitly disabled client needs no key, so it logs nothing.
        if !self.disabled {
            if self.api_key.is_empty() {
                error!("api_key is empty after trimming whitespace; disabling PostHog client");
                self.disabled = true;
            } else if self.api_key.starts_with(PERSONAL_API_KEY_PREFIX) {
                error!(
                    "api_key is a personal API key ({PERSONAL_API_KEY_PREFIX}...), not a project API key; disabling PostHog client"
                );
                self.disabled = true;
            }
        }
        // A configured trace or span ID blocks the provider, so an event never
        // mixes it with the other ID from an active span.
        #[cfg(feature = "error-tracking")]
        if self.super_properties.contains_key("$trace_id")
            || self.super_properties.contains_key("$span_id")
        {
            self.error_tracking.disable_trace_context_provider();
        }
        self.host = Some(match self.host {
            Some(host) => {
                let normalized = host.trim().to_string();
                if normalized.is_empty() {
                    DEFAULT_HOST.to_string()
                } else {
                    normalized
                }
            }
            None => DEFAULT_HOST.to_string(),
        });
        self.capture_ai_max_event_bytes = match self.capture_ai_max_event_bytes {
            Some(0) => {
                warn!("capture_ai_max_event_bytes is 0; treating it as unset");
                None
            }
            Some(bytes) if bytes > ai_cap::MAX_AI_MAX_EVENT_BYTES => {
                warn!(
                    "capture_ai_max_event_bytes must be at most {}; using that instead of {bytes}",
                    ai_cap::MAX_AI_MAX_EVENT_BYTES
                );
                Some(ai_cap::MAX_AI_MAX_EVENT_BYTES)
            }
            other => other,
        };
        self.secret_key = trimmed(self.secret_key);
        self.app_host = trimmed(self.app_host);
        self.migrated_from = trimmed(self.migrated_from);
        self.endpoint_manager = EndpointManager::new(
            self.host
                .clone()
                .expect("host is always normalized in sanitize"),
        );
        self
    }
}

/// The trimmed value, or `None` when it is blank.
fn trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let normalized = value.trim().to_string();
        if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        }
    })
}

impl ClientOptionsBuilder {
    /// Report another library's name and version instead of this crate's, in
    /// the `PostHog-Sdk-Info` and `User-Agent` headers and as the default
    /// `$lib` and `$lib_version`. For SDKs built on this one, such as the C
    /// bindings in `posthog-rs-ffi`. Not part of the supported API.
    #[doc(hidden)]
    pub fn sdk_identity(&mut self, name: &'static str, version: &'static str) -> &mut Self {
        self.sdk_identity = Some(SdkIdentity {
            name: name.into(),
            version: version.into(),
        });
        self
    }

    /// Properties added to every event this client captures, such as
    /// `environment`. A property set on the event or by the request context wins
    /// over a configured one, and a configured one wins over an SDK default.
    /// `$process_person_profile` never applies to identify-style events (such as
    /// `$identify` or `$create_alias`) and does not override [`Event::new_anon`]'s
    /// personless default; use [`super_options`](Self::super_options) for
    /// `process_person_profile`. A `$trace_id` or `$span_id` here turns off the
    /// error tracking trace context provider.
    pub fn super_properties(
        &mut self,
        properties: std::collections::HashMap<String, serde_json::Value>,
    ) -> &mut Self {
        self.super_properties = Some(Arc::new(properties));
        self
    }

    /// Capture options added to every event this client captures, such as
    /// `cookieless_mode`. They follow the same precedence as
    /// [`super_properties`](Self::super_properties), except that a `null` option
    /// counts as unset. `process_person_profile` does not apply to an identify-style
    /// event whose distinct ID the SDK did not generate.
    pub fn super_options(
        &mut self,
        options: std::collections::HashMap<String, serde_json::Value>,
    ) -> &mut Self {
        self.super_options = Some(Arc::new(options));
        self
    }

    /// Add a hook that can modify or discard events before they are sent.
    ///
    /// Hooks should avoid panicking. Panics are caught and drop the current event,
    /// but any mutable state captured by the hook may be left partially updated
    /// and will be reused on subsequent calls.
    pub fn before_send<F>(&mut self, hook: F) -> &mut Self
    where
        F: FnMut(Event) -> Option<Event> + Send + 'static,
    {
        self.before_send
            .get_or_insert_with(Vec::new)
            .push(BeforeSendHook::new(hook));
        self
    }

    /// Add a hook for terminal network failures and storage errors.
    ///
    /// The hook receives a [`PostHogError`] once per terminal capture failure,
    /// failed remote `/flags` request, or failed local-evaluation poll. With
    /// persistent delivery, it also receives storage read, write, and removal
    /// errors. A failed write drops that event (reported once per run of
    /// failures). A record that cannot be read is dropped and its file
    /// deleted. An event whose record could not be removed after it left the
    /// queue (delivered, reported lost, evicted, or unreadable) can come back
    /// after a restart, as can an event in flight at shutdown.
    /// Multiple hooks fire in registration order.
    ///
    /// # Observability only — never emit from the hook
    ///
    /// The hook MUST NOT call back into the SDK (`capture`/`capture_batch`/
    /// `capture_exception`, `flush`, or `shutdown`): emitting an event while
    /// handling a capture failure forms an amplification loop. The hook is
    /// `Fn + Send + Sync` and invoked without holding any SDK lock, so it may
    /// run concurrently on multiple threads and must be internally thread-safe.
    /// Keep it cheap and non-blocking; capture and storage callbacks run on the
    /// background transport thread. Panics are caught and ignored.
    ///
    /// Registering a hook silences the default WARN for terminal capture
    /// reject/exhaustion, serialization failures, and worker storage errors (the
    /// caller now owns those signals). Shutdown-timeout, queue-full, and
    /// `before_send` drops, and retryable failures that shutdown stops from being
    /// retried, keep their WARN logs and do **not** fire the hook. A batch that
    /// has used all `max_capture_attempts` still fires it. Stateful delivery
    /// has no attempt limit, so its retryable failures never fire it.
    /// The existing `/flags` and poller WARN logs are unaffected.
    pub fn on_error<F>(&mut self, hook: F) -> &mut Self
    where
        F: Fn(&PostHogError<'_>) + Send + Sync + 'static,
    {
        self.on_error
            .get_or_insert_with(Vec::new)
            .push(OnErrorHook::new(hook));
        self
    }

    /// Build sanitized [`ClientOptions`].
    ///
    /// Missing, whitespace-only and personal (`phx_...`) API keys are allowed and
    /// disable the client with one error log, so SDK initialization remains
    /// infallible and never sends a key PostHog would reject.
    ///
    /// # Errors
    ///
    /// Returns [`ClientOptionsBuilderError`] if a required builder value is
    /// invalid according to the generated builder.
    pub fn build(&self) -> Result<ClientOptions, ClientOptionsBuilderError> {
        Ok(self.build_unchecked()?.sanitize())
    }
}

impl From<&str> for ClientOptions {
    /// Create options from a PostHog project API key.
    fn from(api_key: &str) -> Self {
        ClientOptionsBuilder::default()
            .api_key(api_key.to_string())
            .build()
            .expect("We always set the API key, so this is infallible")
    }
}

impl From<(&str, &str)> for ClientOptions {
    /// Create options from a PostHog project API key and host URL.
    fn from((api_key, host): (&str, &str)) -> Self {
        ClientOptionsBuilder::default()
            .api_key(api_key.to_string())
            .host(host.to_string())
            .build()
            .expect("We always set the API key, so this is infallible")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use httpmock::prelude::*;

    use super::{redirect_policy, ClientOptions, ClientOptionsBuilder, MAX_REDIRECTS};
    use crate::endpoints::{EU_INGESTION_ENDPOINT, US_INGESTION_ENDPOINT};

    #[test]
    fn capture_ai_max_event_bytes_is_unset_at_zero_and_capped_at_the_ceiling() {
        let option = |bytes: u64| {
            ClientOptionsBuilder::default()
                .api_key("phc_test".to_string())
                .capture_ai_max_event_bytes(bytes)
                .build()
                .unwrap()
        };
        assert_eq!(option(0).capture_ai_max_event_bytes, None);
        assert_eq!(option(0).ai_event_limit(), 12_000_000);
        assert_eq!(option(1).capture_ai_max_event_bytes, Some(1));
        assert_eq!(
            option(48_000_000).capture_ai_max_event_bytes,
            Some(48_000_000)
        );
        assert_eq!(
            option(48_000_001).capture_ai_max_event_bytes,
            Some(48_000_000)
        );
    }

    #[test]
    fn poll_interval_defaults_to_30_seconds() {
        let options = ClientOptionsBuilder::default().build().unwrap();
        assert_eq!(options.poll_interval_seconds, 30);
    }

    #[test]
    fn trims_whitespace_sensitive_options() {
        let options = ClientOptionsBuilder::default()
            .api_key(" \n test-api-key\t ".to_string())
            .host(" \nhttps://eu.posthog.com/\t ")
            .secret_key(" \n\t ")
            .build()
            .unwrap();

        assert_eq!(options.api_key, "test-api-key");
        assert_eq!(options.host.as_deref(), Some("https://eu.posthog.com/"));
        assert_eq!(options.secret_key, None);
        assert_eq!(options.endpoints().api_host(), EU_INGESTION_ENDPOINT);
    }

    #[test]
    fn defaults_blank_host_after_trimming_whitespace() {
        let options = ClientOptionsBuilder::default()
            .api_key("test-api-key".to_string())
            .host(" \n\t ")
            .build()
            .unwrap();

        assert_eq!(options.host.as_deref(), Some(US_INGESTION_ENDPOINT));
        assert_eq!(options.endpoints().api_host(), US_INGESTION_ENDPOINT);
    }

    #[test]
    fn builder_allows_missing_api_key_and_disables_client() {
        let options = ClientOptionsBuilder::default().build().unwrap();

        assert_eq!(options.api_key, "");
        assert!(options.is_disabled());
    }

    /// Flag definitions with one active flag, `key`, rolled out to everyone.
    pub(crate) fn definitions_with_flag(key: &str) -> serde_json::Value {
        serde_json::json!({
            "flags": [{
                "key": key,
                "active": true,
                "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}
            }],
            "group_type_mapping": {},
            "cohorts": {}
        })
    }

    /// Run `f` and return its result with every log line it emitted on this thread.
    pub(crate) fn with_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        let logs = CapturedLogs::start();
        let result = f();
        (result, logs.read())
    }

    /// Every log line emitted on this thread while it lives, across awaits on
    /// a current-thread runtime too.
    pub(crate) struct CapturedLogs {
        logs: Arc<Mutex<Vec<u8>>>,
        _default: tracing::subscriber::DefaultGuard,
    }

    impl CapturedLogs {
        pub(crate) fn start() -> Self {
            let logs = Arc::new(Mutex::new(Vec::new()));
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || LogWriter(writer.clone()))
                .finish();
            Self {
                logs,
                _default: tracing::subscriber::set_default(subscriber),
            }
        }

        pub(crate) fn read(&self) -> String {
            String::from_utf8(self.logs.lock().unwrap().clone()).unwrap()
        }
    }

    /// Build options and return them with every log line emitted while building.
    fn build_logging(builder: &ClientOptionsBuilder) -> (ClientOptions, String) {
        with_logs(|| builder.build().unwrap())
    }

    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn unusable_api_keys_disable_the_client_with_one_error() {
        for (api_key, expected) in [
            ("", "api_key is empty"),
            (" \n\t ", "api_key is empty"),
            (" phx_secret123 ", "personal API key"),
        ] {
            let mut builder = ClientOptionsBuilder::default();
            builder.api_key(api_key.to_string());
            let (options, logged) = build_logging(&builder);
            assert!(
                options.is_disabled(),
                "{:?} must disable the client",
                expected
            );
            assert_eq!(logged.lines().count(), 1, "{logged}");
            assert!(logged.contains("ERROR"), "{}", logged);
            assert!(logged.contains(expected), "{}", logged);
            assert!(
                !logged.contains("secret123"),
                "the key must never be logged"
            );
        }

        // A project key enables the client; an explicit disable needs no key and logs nothing.
        let mut builder = ClientOptionsBuilder::default();
        builder.api_key("phc_project".to_string());
        let (options, logged) = build_logging(&builder);
        assert!(!options.is_disabled());
        assert!(logged.is_empty(), "{}", logged);
        builder.api_key(String::new()).disabled(true);
        let (options, logged) = build_logging(&builder);
        assert!(options.is_disabled());
        assert!(logged.is_empty(), "{}", logged);
    }

    #[test]
    fn builder_disables_client_for_trim_empty_api_key() {
        let options = ClientOptionsBuilder::default()
            .api_key(" \n\t ".to_string())
            .build()
            .unwrap();

        assert_eq!(options.api_key, "");
        assert!(options.is_disabled());
    }

    fn post_with_redirect_policy(url: String) -> reqwest::blocking::Response {
        reqwest::blocking::Client::builder()
            .redirect(redirect_policy())
            .build()
            .unwrap()
            .post(url)
            .body("payload")
            .send()
            .unwrap()
    }

    #[test]
    fn redirect_policy_follows_only_same_origin_307_and_308_with_the_body() {
        for (status, same_origin, followed) in [
            (307, true, true),
            (308, true, true),
            (307, false, false),
            (308, false, false),
            (301, true, false),
            (302, true, false),
            (303, true, false),
        ] {
            let (server, other) = (MockServer::start(), MockServer::start());
            let target = if same_origin { &server } else { &other };
            let next = target.mock(|when, then| {
                when.method(POST).path("/next").body("payload");
                then.status(200);
            });
            let location = target.url("/next");
            server.mock(|when, then| {
                when.path("/start");
                then.status(status).header("location", &location);
            });

            let response = post_with_redirect_policy(server.url("/start"));

            let case = format!("{status} same_origin={same_origin}");
            assert_eq!(next.calls(), usize::from(followed), "{case}");
            let want = if followed { 200 } else { status };
            assert_eq!(response.status().as_u16(), want, "{case}");
        }
    }

    #[test]
    fn redirect_policy_does_not_follow_a_scheme_change_on_the_same_host() {
        let server = MockServer::start();
        let location = format!("https://{}/next", server.address());
        server.mock(|when, then| {
            when.path("/start");
            then.status(307).header("location", &location);
        });

        let response = post_with_redirect_policy(server.url("/start"));

        assert_eq!(response.status().as_u16(), 307);
    }

    #[test]
    fn redirect_policy_stops_after_the_redirect_limit() {
        let server = MockServer::start();
        let location = server.url("/loop");
        let looping = server.mock(|when, then| {
            when.method(POST).path("/loop");
            then.status(307).header("location", &location);
        });

        let response = post_with_redirect_policy(server.url("/loop"));

        assert_eq!(response.status().as_u16(), 307);
        assert_eq!(looping.calls(), MAX_REDIRECTS + 1);
    }
}
