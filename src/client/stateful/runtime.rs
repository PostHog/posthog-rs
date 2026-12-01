use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::producer::Producer;
use super::storage::{namespace, RestoredStorage};
use super::writer::{Backend, DrainOutcome, StateWriter, WriterOptions};
use super::{Config, InitializationFailure, Persistence, Snapshot};
use crate::client::common::apply_on_error_hooks;
use crate::client::transport::{
    Clock, Completion, Control, StartupFailure, SystemClock, TransportHandle,
};
use crate::client::PostHogError;

#[path = "shutdown.rs"]
mod shutdown;

/// Persistence result through a captured state revision, not an ingestion acknowledgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PersistenceOutcome {
    /// The revision has been written to the state store.
    Persisted,
    /// Persistence was intentionally disabled.
    MemoryOnly,
    /// Persistence is unavailable; live state remains in memory.
    Unavailable,
    /// A write attempt failed; dirty live state remains available for retry.
    WriteFailed,
    /// The revision was not confirmed persisted before the shutdown deadline.
    /// An already-started write may still finish afterward.
    TimedOut,
    /// Waiting would block a client worker inside its callback.
    Deferred,
    /// The client is disabled.
    Disabled,
    /// The operation did not request state persistence because the client is closing.
    NotRequested,
}

impl From<DrainOutcome> for PersistenceOutcome {
    fn from(outcome: DrainOutcome) -> Self {
        match outcome {
            DrainOutcome::Persisted => Self::Persisted,
            DrainOutcome::MemoryOnly => Self::MemoryOnly,
            DrainOutcome::Unavailable => Self::Unavailable,
            DrainOutcome::WriteFailed => Self::WriteFailed,
            DrainOutcome::TimedOut => Self::TimedOut,
            DrainOutcome::Deferred => Self::Deferred,
        }
    }
}

/// Local delivery-worker progress. No variant guarantees server ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeliveryOutcome {
    /// A flush attempt completed; retries or persisted backlog may remain.
    Attempted,
    /// The worker has stopped. Undelivered persisted records may remain.
    Stopped,
    /// The selected shutdown deadline expired before all delivery work stopped;
    /// already-started work may finish afterward.
    TimedOut,
    /// The delivery worker exited without completing this flush.
    Unavailable,
    /// The client is closing; no new flush was requested.
    Closed,
    /// Waiting would block a client worker inside its callback.
    Deferred,
    /// The client is disabled.
    Disabled,
}

/// Independent state-persistence and delivery progress for a drain operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DrainReport {
    /// Progress of the mandatory client-state snapshot.
    pub state: PersistenceOutcome,
    /// Progress of the delivery worker, not server ingestion success.
    pub delivery: DeliveryOutcome,
}

impl DrainReport {
    fn disabled() -> Self {
        Self {
            state: PersistenceOutcome::Disabled,
            delivery: DeliveryOutcome::Disabled,
        }
    }

    fn deferred() -> Self {
        Self {
            state: PersistenceOutcome::Deferred,
            delivery: DeliveryOutcome::Deferred,
        }
    }

    fn closed() -> Self {
        Self {
            state: PersistenceOutcome::NotRequested,
            delivery: DeliveryOutcome::Closed,
        }
    }
}

/// A memory-first client whose initialization has finished.
///
/// Setup always returns this type. Invalid configuration or local delivery
/// startup failure disables the client and reports through `on_error`.
/// Startup storage failures instead allow enabled memory-backed operation; once
/// running with a persistent event store, a failed event disk write reports
/// through `on_error` and drops that event while client-state write failures
/// keep live state in memory for retry. No network request is required to
/// establish readiness. Project configuration and feature flag requests run
/// independently of event delivery, on a bounded request worker that does not
/// own event storage.
///
/// Persistent namespaces permit only one live owner. A second client with the
/// same storage scope uses a generated or bootstrap identity in memory instead
/// of restoring the first client's identity. Share an `Arc<Client>` when the
/// identity should be shared; see [`Persistence`] for namespace ownership and
/// retrying persistent initialization. A shutdown timeout does not release a
/// namespace lease while already-started storage I/O can still access it.
///
/// Dropping the client shuts it down without waiting for delivery. It waits up
/// to about 1 s for local writes: pending client state and events already
/// captured. Already-started work retains its resources until completion.
/// Arbitrary destructors of application objects captured by callbacks may run
/// synchronously and block outside that waiting bound.
pub struct Client {
    disabled: bool,
    shutdown_timeout: Duration,
    shutdown: Option<shutdown::Shutdown>,
    pub(super) producer: Option<Producer>,
    pub(super) flag_loader: Option<Arc<super::flags::FlagLoader>>,
    pub(super) state: Option<StateWriter>,
    pub(super) transport: Option<TransportHandle>,
    pub(super) closed: AtomicBool,
    #[cfg(feature = "session-replay")]
    pub(super) replay: Option<Arc<super::replay::Controller>>,
}

impl Client {
    /// Initialize on the current thread. Restores state before returning and
    /// waits for local delivery initialization, not network connectivity.
    /// Use `Client::init` with `async-client` to keep initialization I/O off the
    /// calling executor thread.
    pub fn init_blocking(mut config: Config) -> Self {
        config.normalize();
        Self::initialize(Arc::new(config))
    }

    /// Initialize on a short-lived standard thread, without owning or requiring
    /// an application runtime. Available with `async-client`.
    ///
    /// Cancelling this future does not interrupt filesystem work in progress;
    /// the initializer retains and shuts down an unclaimed client on its own
    /// thread, including cancellation after readiness was signalled.
    #[cfg(feature = "async-client")]
    pub async fn init(mut config: Config) -> Self {
        config.normalize();
        Self::init_with(Arc::new(config), Self::initialize).await
    }

    #[cfg(feature = "async-client")]
    async fn init_with(
        config: Arc<Config>,
        initialize: impl FnOnce(Arc<Config>) -> Self + Send + 'static,
    ) -> Self {
        let worker_config = config.clone();
        let (owner, pending) = super::initialization::handoff();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("posthog-init".into())
            .spawn(move || {
                let client = initialize(worker_config);
                owner.publish(client, tx);
            });
        if worker.is_err() {
            return Self::disabled(&config, Some("Cannot start the initialization thread"));
        }
        match rx.await {
            Ok(()) => pending.claim().unwrap_or_else(|| {
                Self::disabled(&config, Some("Initialization ended without a ready client"))
            }),
            Err(_) => Self::disabled(
                &config,
                Some("Initialization worker stopped before readiness"),
            ),
        }
    }

    #[cfg(all(test, feature = "session-replay"))]
    pub(super) fn init_with_transport_clock(mut config: Config, clock: Arc<dyn Clock>) -> Self {
        config.normalize();
        Self::initialize_with_clock(Arc::new(config), clock)
    }

    fn initialize(config: Arc<Config>) -> Self {
        Self::initialize_with_clock(config, Arc::new(SystemClock))
    }

    fn initialize_with_clock(config: Arc<Config>, transport_clock: Arc<dyn Clock>) -> Self {
        if config.disabled {
            return Self::disabled(&config, None);
        }
        if let Some(reason) = config.invalid_reason() {
            return Self::disabled(&config, Some(reason));
        }
        let shutdown = match shutdown::Shutdown::new() {
            Ok(shutdown) => shutdown,
            Err(_) => return Self::disabled(&config, Some("Cannot start the shutdown notifier")),
        };
        let producer = Producer::new(&config);
        let scope = namespace(&config.project_token, &config.instance_name);
        let restored = RestoredStorage::open(
            &config.persistence,
            &scope,
            config.event_limits(),
            &config.on_error,
        );
        let was_restored = restored.snapshot.is_some();
        let mut snapshot = restored.snapshot.unwrap_or_else(|| {
            let mut snapshot = Snapshot::anonymous(
                config
                    .bootstrap_anonymous_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
            );
            if let Some(id) = &config.bootstrap_identified_id {
                snapshot.identify_as(id.clone());
            }
            snapshot
        });
        let stored_session = snapshot.session.clone();
        snapshot.sessions = super::sessions::Sessions::restored(
            stored_session.as_ref(),
            config.session_mode,
            config.session_persistence,
            producer.session_clock.now(),
        );
        snapshot.session = snapshot.sessions.stored();
        let session_changed = snapshot.session != stored_session;
        let backend = match restored.state_store {
            Some(store) => Backend::Persistent {
                store: Box::new(store),
                restored: was_restored && !restored.rewrite_required && !session_changed,
            },
            None if matches!(config.persistence, Persistence::Memory) => Backend::Memory,
            None => Backend::Unavailable,
        };
        let transport = match TransportHandle::spawn_stateful_with_deadline(
            config.transport_options(),
            restored
                .event_store
                .map(|store| Box::new(store) as Box<dyn crate::client::event_store::EventStore>),
            config.max_queue_bytes,
            shutdown.deadline_handle(),
            transport_clock,
        ) {
            Ok(transport) => transport,
            Err(failure) => {
                return Self::disabled(
                    &config,
                    Some(match failure {
                        StartupFailure::Spawn => "Cannot start the delivery thread",
                        StartupFailure::Http => {
                            "Cannot initialize the local delivery HTTP/TLS client"
                        }
                        StartupFailure::WorkerStopped => "Delivery worker stopped before readiness",
                    }),
                );
            }
        };
        let state = match StateWriter::new_with_deadline(
            snapshot,
            backend,
            WriterOptions {
                coalesce: config.state_write_delay,
                shutdown_timeout: config.shutdown_timeout,
                ..WriterOptions::default()
            },
            config.on_error.clone(),
            Arc::new(SystemClock),
            shutdown.deadline_handle(),
        ) {
            Ok(state) => state,
            Err(_) => {
                // Configuration and restored records are validated before this
                // point; do not leak the started transport if that invariant fails.
                transport.request_close();
                transport.join();
                return Self::disabled(&config, Some("Invalid mandatory state configuration"));
            }
        };
        #[cfg(feature = "session-replay")]
        let mut producer = producer;
        #[cfg(feature = "session-replay")]
        let replay = super::replay::Controller::new(&state, &transport, &producer, &config);
        #[cfg(feature = "session-replay")]
        match &replay {
            Some(replay) => producer.replay = Some(Arc::downgrade(replay)),
            None => crate::client::transport::replay::report(
                &config.transport_options(),
                "Screenshot encoder could not start; analytics remains enabled",
                None,
            ),
        }
        let client = Self {
            #[cfg(feature = "session-replay")]
            replay,
            disabled: false,
            shutdown: Some(shutdown),
            shutdown_timeout: config.shutdown_timeout,
            producer: Some(producer),
            flag_loader: Some(Arc::new(super::flags::FlagLoader::new(
                config.transport_options(),
                config.on_feature_flags.clone(),
            ))),
            state: Some(state),
            transport: Some(transport),
            closed: AtomicBool::new(false),
        };
        if was_restored {
            if let Some(id) = &config.bootstrap_identified_id {
                client.reconcile_identified_bootstrap(id);
            }
        }
        client.apply_flag_bootstrap(&config);
        client
            .flag_loader
            .as_ref()
            .unwrap()
            .listeners
            .notify_ready(&client.state.as_ref().unwrap().access());
        client.load_remote_config(config.preload_feature_flags);
        client
    }

    fn disabled(config: &Config, reason: Option<&'static str>) -> Self {
        if let Some(message) = reason {
            if config.on_error.is_empty() {
                tracing::warn!("posthog-rs: {message}; stateful client disabled");
            } else {
                apply_on_error_hooks(
                    &config.on_error,
                    &PostHogError::Initialization(InitializationFailure { message }),
                );
            }
        }
        Self {
            disabled: true,
            shutdown: None,
            shutdown_timeout: config.shutdown_timeout,
            producer: None,
            #[cfg(feature = "session-replay")]
            replay: None,
            flag_loader: None,
            state: None,
            transport: None,
            closed: AtomicBool::new(false),
        }
    }

    /// Whether configuration or local startup disabled this client.
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// Return the current anonymous identity from memory. Empty when disabled.
    pub fn get_anonymous_id(&self) -> String {
        if self.disabled {
            return String::new();
        }
        self.state.as_ref().unwrap().snapshot().anonymous_id.clone()
    }

    /// Return the current distinct identity from memory. Empty when disabled.
    pub fn get_distinct_id(&self) -> String {
        if self.disabled {
            return String::new();
        }
        self.state.as_ref().unwrap().snapshot().distinct_id.clone()
    }

    fn on_worker_thread(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(shutdown::Shutdown::on_worker_thread)
            || self
                .state
                .as_ref()
                .is_some_and(StateWriter::on_worker_thread)
            || self
                .transport
                .as_ref()
                .is_some_and(TransportHandle::on_worker_thread)
    }

    /// Request persistence through the current state revision and attempt
    /// delivery of earlier queued events. Does not acknowledge ingestion.
    /// Failed writes/retry cooldowns may leave work pending. An in-flight I/O
    /// operation or user callback can delay the wait. With session replay, it
    /// also waits for submitted screenshots and their `before_send` hooks on
    /// the encoder thread; don't call it while holding a lock a hook takes.
    pub fn flush_blocking(&self) -> DrainReport {
        if self.disabled {
            return DrainReport::disabled();
        }
        if self.closed.load(Ordering::Acquire) {
            return DrainReport::closed();
        }
        let state = self.state.as_ref().unwrap();
        let transport = self.transport.as_ref().unwrap();
        let revision = state.checkpoint();
        let (tx, rx) = mpsc::channel();
        let sent = transport.send_control(Control::Flush(Completion::Blocking(tx)));
        if self.must_defer_drain() {
            return DrainReport::deferred();
        }
        DrainReport {
            state: state.wait_blocking(revision).into(),
            delivery: if sent && rx.recv().is_ok() {
                DeliveryOutcome::Attempted
            } else {
                DeliveryOutcome::Unavailable
            },
        }
    }

    /// Async flush through the same captured state revision and delivery queue
    /// as `flush_blocking`. Does not require a Tokio runtime. Cancelling the
    /// wait does not cancel work already requested from the workers.
    #[cfg(feature = "async-client")]
    pub async fn flush(&self) -> DrainReport {
        if self.disabled {
            return DrainReport::disabled();
        }
        if self.closed.load(Ordering::Acquire) {
            return DrainReport::closed();
        }
        let state = self.state.as_ref().unwrap();
        let transport = self.transport.as_ref().unwrap();
        let revision = state.checkpoint();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sent = transport.send_control(Control::Flush(Completion::Async(tx)));
        if self.must_defer_drain() {
            return DrainReport::deferred();
        }
        DrainReport {
            state: state.wait_async(revision).await.into(),
            delivery: if sent && rx.await.is_ok() {
                DeliveryOutcome::Attempted
            } else {
                DeliveryOutcome::Unavailable
            },
        }
    }

    /// A drain from a client worker, a capture hook or a flag callback only
    /// requests its work:
    /// waiting there would block the work it waits for.
    fn must_defer_drain(&self) -> bool {
        self.on_worker_thread() || self.in_capture() || self.in_flag_callback()
    }

    /// Event delivery and the state writer have stopped. Shutdown does not wait
    /// for the flag request worker: it discards a flags result, so an in-flight
    /// request is abandoned, as `Drop`, posthog-ios and posthog-android do.
    fn workers_stopped(&self) -> bool {
        self.transport.as_ref().unwrap().delivery_stopped()
            && self.state.as_ref().unwrap().is_stopped()
    }

    /// Report a shutdown once its wait ends, completing it if every worker stopped.
    fn finish_shutdown(&self) -> DrainReport {
        if self.workers_stopped() {
            self.shutdown.as_ref().unwrap().complete();
        }
        DrainReport {
            state: self.state.as_ref().unwrap().shutdown_outcome().into(),
            delivery: if self.transport.as_ref().unwrap().delivery_stopped() {
                DeliveryOutcome::Stopped
            } else {
                DeliveryOutcome::TimedOut
            },
        }
    }

    fn request_shutdown(&self, timeout: Option<Duration>) {
        let deadline = Instant::now()
            + timeout
                .unwrap_or(self.shutdown_timeout)
                .min(crate::client::transport::MAX_SHUTDOWN_TIMEOUT);
        let (deadline, first) = self.shutdown.as_ref().unwrap().select(deadline);
        // Publish the selected deadline and closure before queueing any work.
        self.closed.store(true, Ordering::Release);
        if first {
            self.state.as_ref().unwrap().request_close_before(deadline);
            self.transport
                .as_ref()
                .unwrap()
                .request_close_before(deadline);
            #[cfg(feature = "session-replay")]
            if let Some(replay) = &self.replay {
                replay.close();
            }
            let callbacks = self.flag_loader.as_ref().unwrap().listeners.close();
            drop(callbacks);
        }
    }

    /// Close admission and wait for SDK workers until the first selected deadline.
    /// `None` uses Config::shutdown_timeout; `Some` overrides it (at most one day).
    /// Repeated calls share that deadline. The wait stops at that deadline even if
    /// local writes have not finished; dropping the client afterward waits up to
    /// about 1 s for pending local writes, whereas exiting immediately without
    /// dropping can lose events not yet written to disk. Already-started work owns
    /// its resources through completion; return does not promise every event
    /// reached disk. An in-flight remote configuration or feature flags request is
    /// not awaited or retried; its result is discarded, and a failure that arrives
    /// after shutdown starts is not reported to `on_error`.
    /// Application callback-capture destructors may run synchronously and block
    /// outside the SDK-controlled waiting bound. Worker callbacks and synchronous
    /// capture hooks request closure but return Deferred instead of waiting.
    pub fn shutdown_blocking(&self, timeout: Option<Duration>) -> DrainReport {
        if self.disabled {
            return DrainReport::disabled();
        }
        self.request_shutdown(timeout);
        if self.must_defer_drain() {
            return DrainReport::deferred();
        }
        self.shutdown
            .as_ref()
            .unwrap()
            .wait_blocking(|| self.workers_stopped());
        self.finish_shutdown()
    }

    /// Runtime-independent async shutdown with the same deadline and application
    /// destructor boundary as `shutdown_blocking`. Cancelling a waiter does not
    /// reopen admission, extend the deadline, or cancel already-requested teardown.
    #[cfg(feature = "async-client")]
    pub async fn shutdown(&self, timeout: Option<Duration>) -> DrainReport {
        if self.disabled {
            return DrainReport::disabled();
        }
        self.request_shutdown(timeout);
        if self.must_defer_drain() {
            return DrainReport::deferred();
        }
        self.shutdown
            .as_ref()
            .unwrap()
            .wait_async(|| self.workers_stopped())
            .await;
        if self.on_worker_thread() {
            return DrainReport::deferred();
        }
        self.finish_shutdown()
    }
}

/// The longest `Drop` waits for local writes: pending client state and
/// events already captured.
const DROP_LOCAL_WRITE_WAIT: Duration = Duration::from_secs(1);

/// Dropping the client does not wait for delivery, as in posthog-ios and
/// posthog-android: queued events stay on disk for the next start. It waits up
/// to about 1 s for local writes only: pending client state, which those SDKs
/// write as soon as it changes, and events already captured, which it writes
/// to disk before releasing storage. It ends an earlier shutdown's deadline at
/// once instead of waiting for it. An upload already in flight finishes in the
/// background. Call `shutdown_blocking` to also attempt delivery first.
impl Drop for Client {
    fn drop(&mut self) {
        if self.disabled {
            return;
        }
        let budget = Instant::now() + DROP_LOCAL_WRITE_WAIT;
        let on_worker = self.on_worker_thread();
        let defer = self.must_defer_drain();
        // Wait for pending client state even after an earlier shutdown: the
        // deadline is shortened to now below, after which the writer no
        // longer saves.
        if !defer {
            let state = self.state.as_ref().unwrap();
            let revision = state.checkpoint();
            let _ = state.wait_blocking_until(revision, budget);
        }
        self.request_shutdown(Some(Duration::ZERO));
        // An earlier shutdown may have selected a later deadline. End it now
        // and wake both workers to read it, so they release storage within
        // Drop's budget.
        let now = Instant::now();
        if self.shutdown.as_ref().unwrap().shorten_to(now) {
            self.state.as_ref().unwrap().request_close_before(now);
            self.transport.as_ref().unwrap().request_close_before(now);
        }
        if !defer {
            let transport = self.transport.as_ref().unwrap();
            let state = self.state.as_ref().unwrap();
            self.shutdown
                .as_ref()
                .unwrap()
                .wait_blocking_until(budget, || {
                    transport.coordinator_stopped() && state.is_stopped()
                });
            if self.workers_stopped() {
                self.shutdown.as_ref().unwrap().complete();
            }
        }
        if on_worker {
            // Field destruction must preserve the same no-join rule as explicit
            // shutdown from either worker, not only the state writer's thread.
            if let Some(state) = self.state.take() {
                state.close_without_join();
            }
        }
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
