//! Official Rust SDK for PostHog.
//!
//! Use [`client`] to construct a [`Client`], [`Event`] to capture analytics
//! events, and [`Client::evaluate_flags`] with [`EvaluateFlagsOptions`] for
//! feature flag evaluation.
//!
//! See the [PostHog Rust SDK documentation](https://posthog.com/docs/libraries/rust)
//! for installation, configuration, and more examples.
//!
//! # Getting started
//!
//! Add `posthog` to your `Cargo.toml`, then initialize a client with your
//! project API key.
//!
//! ```no_run
//! use posthog::{client, EvaluateFlagsOptions, Event};
//!
//! #[cfg(feature = "async-client")]
//! #[tokio::main]
//! async fn main() -> Result<(), posthog::Error> {
//!     let api_key = std::env::var("POSTHOG_API_KEY")
//!         .expect("set POSTHOG_API_KEY to your PostHog project API key");
//!
//!     let posthog = client(api_key.as_str()).await;
//!     let distinct_id = "user-123";
//!
//!     // Capture an analytics event.
//!     let mut event = Event::new("signed_up", distinct_id);
//!     event.insert_prop("plan", "pro")?;
//!     posthog.capture(event);
//!
//!     // Evaluate feature flags once, then read from the snapshot.
//!     let flags = posthog
//!         .evaluate_flags(distinct_id, EvaluateFlagsOptions::default())
//!         .await?;
//!
//!     if flags.is_enabled("new-onboarding") {
//!         let mut event = Event::new("onboarding_step_completed", distinct_id);
//!         event.with_flags(&flags.only_accessed());
//!         posthog.capture(event);
//!     }
//!
//!     Ok(())
//! }
//!
//! #[cfg(not(feature = "async-client"))]
//! fn main() -> Result<(), posthog::Error> {
//!     let api_key = std::env::var("POSTHOG_API_KEY")
//!         .expect("set POSTHOG_API_KEY to your PostHog project API key");
//!
//!     let posthog = client(api_key.as_str());
//!     let distinct_id = "user-123";
//!
//!     // Capture an analytics event.
//!     let mut event = Event::new("signed_up", distinct_id);
//!     event.insert_prop("plan", "pro")?;
//!     posthog.capture(event);
//!
//!     // Evaluate feature flags once, then read from the snapshot.
//!     let flags = posthog.evaluate_flags(distinct_id, EvaluateFlagsOptions::default())?;
//!
//!     if flags.is_enabled("new-onboarding") {
//!         let mut event = Event::new("onboarding_step_completed", distinct_id);
//!         event.with_flags(&flags.only_accessed());
//!         posthog.capture(event);
//!     }
//!
//!     Ok(())
//! }
//! ```
//!
//! # Event options
//!
//! Per-event processing controls go in an `options` map next to the
//! properties. Set them with [`Event::insert_option`]; PostHog validates them.
//!
//! ```
//! let mut event = posthog::Event::new("signed_up", "user-123");
//! event.insert_option("process_person_profile", false)?;
//! # Ok::<(), posthog::Error>(())
//! ```
//!
//! # Capture is fire-and-forget
//!
//! [`Client::capture`] and [`Client::capture_batch`] are the primary API: they
//! hand the event to a background worker that batches, sends, and retries it,
//! and return immediately. Delivery failures are not surfaced to the caller —
//! register [`ClientOptionsBuilder::on_error`] to observe them. This is the
//! right choice for essentially all analytics.
//!
//! ## Immediate delivery (advanced)
//!
//! [`Client::capture_immediate`] and [`Client::capture_batch_immediate`] send
//! inline and return a [`CaptureSummary`] once the request reaches a terminal
//! outcome (or an [`Error`] if the retry budget is spent). They bypass the
//! background worker and do not fire `on_error` — the returned value is the
//! signal. Reach for them only when the caller must know a batch persisted
//! before advancing its own durable state (for example, a server-side importer
//! committing an upstream offset); prefer fire-and-forget everywhere else.
//!
//! # AI events
//!
//! Send LLM analytics events such as `$ai_generation` with
//! [`Client::capture_ai`], not [`Client::capture`]. They go to the AI endpoint
//! on their own background lane, and `capture` never reroutes them.
//!
//! ```no_run
//! # fn send(posthog: &posthog::Client) -> Result<(), posthog::Error> {
//! let mut event = posthog::Event::new("$ai_generation", "user-123");
//! event.insert_prop("$ai_model", "gpt-4o")?;
//! posthog.capture_ai(event);
//! # Ok(())
//! # }
//! ```
//!
//! # Cargo features
//!
//! - `async-client` (default): the async [`Client`]. Without it, [`client`]
//!   returns the blocking client.
//! - `error-tracking` (default): exception capture.
//! - `tls` (default): HTTPS with reqwest's default Rustls crypto provider,
//!   `aws-lc-rs`, which offers the X25519MLKEM768 post-quantum hybrid key
//!   exchange.
//! - `tls-no-provider`: HTTPS with a Rustls `CryptoProvider` that the
//!   application installs before it creates a client. Creating a client
//!   first panics. Post-quantum key exchange depends on that provider: Rustls'
//!   `ring` provider has no ML-KEM, so connections made with it are not
//!   post-quantum.
//!
//! With `default-features = false`, enable `tls` or `tls-no-provider` to send to
//! an HTTPS host.
// The email tests share their servers with the integration tests, which name this crate.
#[cfg(test)]
extern crate self as posthog;

mod capture_event;
mod client;
mod compression;
mod constants;
mod emails;
mod endpoints;
mod error;
#[cfg(feature = "error-tracking")]
mod error_tracking;
mod event;
mod feature_flag_evaluations;
mod feature_flags;
mod flag_record;
mod global;
mod http_gzip;
#[cfg(feature = "laravel")]
pub mod laravel;
mod local_evaluation;
mod request_context;
#[cfg(feature = "async-client")]
mod reqwest_client;
#[cfg(feature = "tower")]
pub mod tower;
pub use request_context::RequestContext;
#[cfg(feature = "mcp")]
#[clippy::msrv = "1.88"]
pub mod mcp;

// Public interface - any change to this is breaking!
// Client
pub use client::client;
#[cfg(feature = "stateful")]
pub use client::stateful;
pub use client::BeforeSendHook;
pub use client::CaptureCompression;
pub use client::CaptureSummary;
pub use client::Client;
pub use client::ClientOptions;
pub use client::ClientOptionsBuilder;
pub use client::ClientOptionsBuilderError;
pub use client::{
    CaptureFailure, FlagsFailure, LocalEvaluationFailure, PostHogError, StorageError,
    StorageFailure, StorageOperation,
};

// Endpoints
pub use endpoints::{
    Endpoint, EndpointManager, DEFAULT_HOST, EU_INGESTION_ENDPOINT, US_INGESTION_ENDPOINT,
};

// Emails
pub use emails::{
    BatchEmailResult, BatchEmailStatus, BatchRecipient, CodeBatch, CodeEmail, EmailAttachment,
    EmailDeliveryStatus, EmailError, EmailErrorKind, EmailStatus, EmailTracking,
    EmailTrackingOptions, EmailWarning, Emails, SendBatch, SendBatchResult, SendEmail,
    SendEmailResult, SendEmailStatus, TemplateBatch, TemplateEmail,
};

// Error
pub use error::Error;

// Error Tracking
#[cfg(feature = "error-tracking")]
pub use error_tracking::{
    CaptureExceptionOptions, ErrorTrackingOptions, ErrorTrackingOptionsBuilder,
    ErrorTrackingOptionsBuilderError, TraceContext,
};

// Event
pub use event::Event;

// Capture wire types
pub use capture_event::{CaptureErrorResponse, CaptureResponse, EventResult, EventStatus};

// Feature Flags
pub use feature_flag_evaluations::{EvaluateFlagsOptions, FeatureFlagEvaluations};
pub use feature_flags::{
    match_feature_flag, match_feature_flag_with_context, match_property_with_context,
    CohortDefinition, EvaluationContext, FeatureFlag, FeatureFlagCondition, FeatureFlagFilters,
    FeatureFlagsResponse, FlagDetail, FlagMetadata, FlagReason, FlagValue, InconclusiveMatchError,
    MultivariateFilter, MultivariateVariant, Property, UnresolvedFlagReason,
};

// Local Evaluation
pub use local_evaluation::{
    Cohort, FlagCache, FlagPoller, LocalEvaluationConfig, LocalEvaluationResponse, LocalEvaluator,
};

#[cfg(feature = "async-client")]
pub use local_evaluation::AsyncFlagPoller;

// We expose global convenience functions (capture/flush/shutdown) that use a
// global client. flush/shutdown matter because the global singleton lives in a
// `static`, whose `Drop` never runs — they must be called to drain on exit.
pub use global::capture;
pub use global::capture_ai;
#[cfg(feature = "error-tracking")]
pub use global::capture_exception;
#[cfg(feature = "error-tracking")]
pub use global::capture_exception_with;
pub use global::disable as disable_global;
pub use global::flush;
pub use global::init_global_client as init_global;
pub use global::is_disabled as global_is_disabled;
pub use global::shutdown;

#[cfg(feature = "async-client")]
pub use reqwest_client::PostHogReqwestClient;
