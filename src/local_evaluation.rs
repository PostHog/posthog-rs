use crate::client::{apply_on_error_hooks, OnErrorHook, SdkIdentity};
use crate::error::request_error_message;
use crate::feature_flags::{
    match_feature_flag_with_version, match_flag_definition, match_flag_definition_with_results,
    metadata_result, person_bucketing_id, resolve_device_id, CohortDefinition, DefinitionMetadata,
    DefinitionMetadataMap, DependencyResults, EvaluationContext, FeatureFlag, FlagValue,
    InconclusiveMatchError, KnownAbsentProperties, MatchError, WireFlag,
};
use crate::{Error, LocalEvaluationFailure, PostHogError};
use reqwest::header::{HeaderMap, ETAG, IF_NONE_MATCH, USER_AGENT};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, instrument, trace, warn};

/// Extract the ETag header value from a response's headers.
/// Returns None if the header is missing, invalid UTF-8, or empty.
fn extract_etag(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Sleep up to `duration`, waking early when `stop_signal` is set. Returns
/// `true` if a stop was requested (either already pending or observed while
/// waiting). Polling in short steps keeps shutdown latency bounded even when
/// the poll interval is large — a plain `sleep(poll_interval)` would make
/// `stop`/`Drop` block for the remainder of the current interval.
fn sleep_until_stop(stop_signal: &StopSignal, duration: Duration) -> bool {
    const STEP: Duration = Duration::from_millis(200);
    let mut remaining = duration;
    while !remaining.is_zero() {
        if stop_signal.is_set() {
            return true;
        }
        let step = remaining.min(STEP);
        std::thread::sleep(step);
        remaining -= step;
    }
    stop_signal.is_set()
}

/// A poller's stop flag. Read retries check it before each side effect
/// (sending the definitions request, publishing definitions, firing each
/// `on_error` hook), so none starts after [`Self::set`] returns. `set` does
/// not wait for a side effect that already started.
#[derive(Default)]
struct StopSignal {
    stopped: AtomicBool,
}

impl StopSignal {
    fn is_set(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn set(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

/// Shortest interval between automatic definition polls.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Raise a positive interval below [`MIN_POLL_INTERVAL`] to the minimum,
/// logging a warning. Zero, which disables automatic polling, is kept.
fn normalize_poll_interval(poll_interval: Duration) -> Duration {
    if poll_interval.is_zero() || poll_interval >= MIN_POLL_INTERVAL {
        return poll_interval;
    }
    warn!(
        requested = ?poll_interval,
        minimum_secs = MIN_POLL_INTERVAL.as_secs(),
        "Feature flag poll interval is below the minimum; raised to the minimum"
    );
    MIN_POLL_INTERVAL
}

/// Wait after the first failed definitions load before a flag read retries it,
/// while automatic polling is disabled.
const FIRST_LOAD_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// Longest wait between read-triggered retries of the first load.
const MAX_FIRST_LOAD_RETRY_BACKOFF: Duration = Duration::from_secs(60);

const POLLING_DISABLED_MESSAGE: &str = "Automatic flag definition polling is disabled; \
     definitions refresh only through reload_feature_flags (or load_flags on a standalone poller)";

fn warn_initial_load_failed(error: &Error, poll_interval: Duration) {
    if poll_interval.is_zero() {
        warn!(error = %error, "Failed to load initial flags; flag reads will retry with backoff");
    } else {
        warn!(error = %error, "Failed to load initial flags, will retry on next poll");
    }
}

/// The wait after `failed_attempts` failed loads: 5s, doubling, capped at 60s.
fn first_load_retry_backoff(failed_attempts: u32) -> Duration {
    let doublings = failed_attempts.saturating_sub(1).min(4);
    (FIRST_LOAD_RETRY_BACKOFF * 2u32.pow(doublings)).min(MAX_FIRST_LOAD_RETRY_BACKOFF)
}

/// Tracks every definition load (`load_flags`, startup and read retries) so
/// that an older load never replaces definitions published by a newer one,
/// and, while automatic polling is disabled, flag reads retry a failed first
/// load with a backoff, one load at a time, until any load succeeds. The
/// polling loop updates the cache directly and is not tracked here.
#[derive(Default)]
struct DefinitionLoads {
    /// Set once any load succeeds, so reads skip the lock from then on.
    loaded: AtomicBool,
    state: Mutex<DefinitionLoadState>,
}

#[derive(Default)]
struct DefinitionLoadState {
    loads_in_flight: u32,
    failed_attempts: u32,
    next_attempt_at: Option<Instant>,
    loads_started: u64,
    published_load: u64,
}

impl DefinitionLoads {
    fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::Acquire)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DefinitionLoadState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts a read-triggered load when no load has succeeded, none is in
    /// flight, and the backoff has passed.
    fn start_read_retry(self: &Arc<Self>, now: Instant) -> Option<LoadInFlight> {
        let mut state = self.lock();
        if self.is_loaded()
            || state.loads_in_flight > 0
            || state.next_attempt_at.is_some_and(|at| now < at)
        {
            return None;
        }
        Some(self.begin(&mut state))
    }

    /// Starts a manual or startup load, which the backoff does not limit.
    fn start_load(self: &Arc<Self>) -> LoadInFlight {
        let mut state = self.lock();
        self.begin(&mut state)
    }

    fn begin(self: &Arc<Self>, state: &mut DefinitionLoadState) -> LoadInFlight {
        state.loads_in_flight += 1;
        state.loads_started += 1;
        LoadInFlight {
            loads: self.clone(),
            load: state.loads_started,
            stop_signal: None,
            succeeded: false,
        }
    }

    fn finish_load(&self, succeeded: bool, now: Instant) {
        let mut state = self.lock();
        state.loads_in_flight = state.loads_in_flight.saturating_sub(1);
        if self.is_loaded() {
            return;
        }
        if succeeded {
            self.loaded.store(true, Ordering::Release);
            state.next_attempt_at = None;
        } else {
            state.failed_attempts += 1;
            state.next_attempt_at = Some(now + first_load_retry_backoff(state.failed_attempts));
        }
    }
}

/// A definitions load in flight. Dropping it records the result, so a
/// cancelled async load counts as failed instead of staying in flight.
struct LoadInFlight {
    loads: Arc<DefinitionLoads>,
    /// Start order of this load, used to drop results older than the cache's.
    load: u64,
    /// The poller's stop signal for read retries, which must not publish
    /// definitions or fire hooks once the poller stops.
    stop_signal: Option<Arc<StopSignal>>,
    succeeded: bool,
}

impl LoadInFlight {
    fn with_stop_signal(mut self, stop_signal: &Arc<StopSignal>) -> Self {
        self.stop_signal = Some(stop_signal.clone());
        self
    }

    /// Whether this is a read retry whose poller stopped.
    fn stopped(&self) -> bool {
        self.stop_signal.as_ref().is_some_and(|stop| stop.is_set())
    }

    fn report_error(&self, hooks: &[OnErrorHook], status: Option<u16>, error: &Error) {
        // Checked before each hook, so hooks after one that stops the poller don't run.
        for hook in hooks {
            if self.stopped() {
                return;
            }
            report_local_eval_error(std::slice::from_ref(hook), status, error);
        }
    }

    /// Replaces the cache with `data` unless the poller stopped or a load
    /// started later already published its definitions.
    fn publish(&self, cache: &FlagCache, data: LocalEvaluationResponse) {
        let mut state = self.loads.lock();
        if self.stopped() {
            return;
        }
        if self.load < state.published_load {
            debug!("Discarding flag definitions from a load overtaken by a newer one");
            return;
        }
        state.published_load = self.load;
        cache.update(data);
    }

    fn finish<T>(mut self, result: Result<T, Error>) -> Result<T, Error> {
        self.succeeded = result.is_ok();
        result
    }
}

impl Drop for LoadInFlight {
    fn drop(&mut self) {
        self.loads.finish_load(self.succeeded, Instant::now());
    }
}

/// Fire the `on_error` hooks for a failed definitions poll. The personal API
/// key is never included — only the cause and HTTP status are surfaced.
fn report_local_eval_error(hooks: &[OnErrorHook], status: Option<u16>, error: &Error) {
    if hooks.is_empty() {
        return;
    }
    let failure = PostHogError::LocalEvaluation(LocalEvaluationFailure { error, status });
    apply_on_error_hooks(hooks, &failure);
}

/// Response from the PostHog local evaluation API.
///
/// Contains feature flag definitions, group type mappings, and cohort definitions
/// that can be cached locally for flag evaluation without server round-trips.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "WireDefinitions", into = "WireDefinitions")]
#[non_exhaustive]
pub struct LocalEvaluationResponse {
    /// List of feature flag definitions
    pub flags: Vec<FeatureFlag>,
    /// Mapping from group type keys to their display names
    pub group_type_mapping: HashMap<String, String>,
    /// Cohort definitions for evaluating cohort membership
    pub cohorts: HashMap<String, Cohort>,
    /// Server-controlled gate: when `true`, `$feature_flag_called` events for
    /// non-experiment flags evaluated from these definitions are minimized to a
    /// strict property allowlist. Absent fails safe to `false` (full event).
    pub minimal_flag_called_events: bool,
    /// Property equality semantics for this snapshot. Exactly `2` selects
    /// explicit matching; absent metadata and other versions use legacy matching.
    pub property_matching_version: i64,
    /// What else the definitions in `flags` carry.
    pub(crate) flag_metadata: DefinitionMetadataMap,
}

/// [`LocalEvaluationResponse`] as it is sent.
#[derive(Serialize, Deserialize)]
struct WireDefinitions {
    flags: Vec<WireFlag>,
    #[serde(default)]
    group_type_mapping: HashMap<String, String>,
    #[serde(default)]
    cohorts: HashMap<String, Cohort>,
    #[serde(default)]
    minimal_flag_called_events: bool,
    #[serde(default = "legacy_property_matching_version")]
    property_matching_version: i64,
}

impl From<WireDefinitions> for LocalEvaluationResponse {
    fn from(wire: WireDefinitions) -> Self {
        let mut flag_metadata = DefinitionMetadataMap::new();
        let flags = wire
            .flags
            .into_iter()
            .map(|flag| {
                let (flag, metadata) = flag.into_parts();
                if metadata != DefinitionMetadata::default() {
                    flag_metadata.insert(flag.key.clone(), metadata);
                }
                flag
            })
            .collect();
        Self {
            flags,
            group_type_mapping: wire.group_type_mapping,
            cohorts: wire.cohorts,
            minimal_flag_called_events: wire.minimal_flag_called_events,
            property_matching_version: wire.property_matching_version,
            flag_metadata,
        }
    }
}

impl From<LocalEvaluationResponse> for WireDefinitions {
    fn from(response: LocalEvaluationResponse) -> Self {
        let mut flag_metadata = response.flag_metadata;
        Self {
            flags: response
                .flags
                .into_iter()
                .map(|flag| {
                    let metadata = flag_metadata.remove(&flag.key).unwrap_or_default();
                    WireFlag::new(flag, metadata)
                })
                .collect(),
            group_type_mapping: response.group_type_mapping,
            cohorts: response.cohorts,
            minimal_flag_called_events: response.minimal_flag_called_events,
            property_matching_version: response.property_matching_version,
        }
    }
}

fn legacy_property_matching_version() -> i64 {
    1
}

impl LocalEvaluationResponse {
    /// Create a local-evaluation response from feature flag definitions.
    ///
    /// Group mappings, cohorts, and minimized flag-called events default to
    /// empty or disabled and can be assigned through their public fields.
    pub fn new(flags: Vec<FeatureFlag>) -> Self {
        Self {
            flags,
            group_type_mapping: HashMap::new(),
            cohorts: HashMap::new(),
            minimal_flag_called_events: false,
            property_matching_version: legacy_property_matching_version(),
            flag_metadata: DefinitionMetadataMap::new(),
        }
    }
}

/// Parse the body of a definitions response.
///
/// A body that deserializes as a whole is returned as is. Only when it does
/// not is each flag definition tried on its own, so that a definition this SDK
/// cannot read costs local evaluation of that flag, not of every flag.
fn parse_definitions(body: &[u8]) -> Result<LocalEvaluationResponse, serde_json::Error> {
    serde_json::from_slice(body)
        .or_else(|strict_error| salvage_definitions(body).ok_or(strict_error))
}

/// The `flags` array of a definitions body, kept as its original text.
#[derive(Deserialize)]
struct RawDefinitions<'a> {
    #[serde(borrow)]
    flags: &'a RawValue,
}

#[derive(Deserialize)]
struct FlagKey {
    key: String,
}

/// Rebuild a response that failed to deserialize, leaving out the flag
/// definitions that fail on their own.
///
/// The rebuilt body is the original text without those definitions, and it
/// goes through the same strict parse, so anything else wrong with the
/// response still rejects it. `None` when no flag definition fails on its own
/// or the rest does not deserialize either.
fn salvage_definitions(body: &[u8]) -> Option<LocalEvaluationResponse> {
    let body = std::str::from_utf8(body).ok()?;
    let raw: RawDefinitions = serde_json::from_str(body).ok()?;
    let flags: Vec<&RawValue> = serde_json::from_str(raw.flags.get()).ok()?;

    let mut kept = Vec::with_capacity(flags.len());
    let mut skipped = Vec::new();
    for flag in flags {
        match serde_json::from_str::<WireFlag>(flag.get()) {
            Ok(_) => kept.push(flag.get()),
            Err(e) => skipped.push((flag.get(), e)),
        }
    }
    if skipped.is_empty() {
        return None;
    }

    // `raw.flags` borrows from `body`, so its address gives the array's position.
    let start = (raw.flags.get().as_ptr() as usize).checked_sub(body.as_ptr() as usize)?;
    let end = start.checked_add(raw.flags.get().len())?;
    let rebuilt = [
        body.get(..start)?,
        "[",
        &kept.join(","),
        "]",
        body.get(end..)?,
    ]
    .concat();
    let response = serde_json::from_str(&rebuilt).ok()?;

    for (flag, e) in skipped {
        let key = serde_json::from_str::<FlagKey>(flag)
            .ok()
            .map(|flag| flag.key);
        warn!(
            flag = key.as_deref().unwrap_or("<unknown>"),
            error = %e,
            "Skipping flag definition that failed to parse"
        );
    }
    Some(response)
}

fn read_definitions(
    response: reqwest::blocking::Response,
) -> Result<LocalEvaluationResponse, String> {
    let body = crate::http_gzip::blocking::bytes(response).map_err(|e| e.to_string())?;
    parse_definitions(&body).map_err(|e| e.to_string())
}

#[cfg(feature = "async-client")]
async fn read_definitions_async(
    response: reqwest::Response,
) -> Result<LocalEvaluationResponse, String> {
    let body = crate::http_gzip::nonblocking::bytes(response)
        .await
        .map_err(|e| e.to_string())?;
    parse_definitions(&body).map_err(|e| e.to_string())
}

/// A cohort definition for local evaluation.
///
/// Cohorts are groups of users defined by property filters, used for
/// targeting feature flags to specific user segments.
///
/// The `/flags/definitions/?send_cohorts` endpoint maps each cohort ID
/// straight to its property group, `{"type": "AND"|"OR", "values": [...]}`,
/// with no wrapping `id`/`name` fields — so this type is transparent over the
/// raw property group and the owning ID is the map key in
/// [`LocalEvaluationResponse::cohorts`].
///
/// The backend dependency loader can serialize cohort references that form a
/// cycle across map entries. Serde preserves those references as-is; cohort
/// evaluation must track active IDs before following them recursively to avoid
/// a stack overflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cohort {
    /// The raw cohort property group exactly as returned by the API, e.g.
    /// `{"type": "AND", "values": [{"key": "email", "value": "...", ...}]}`.
    /// `values` entries may be leaf property filters or nested property groups.
    pub properties: serde_json::Value,
}

/// Thread-safe cache for feature flag definitions.
///
/// Stores feature flags, group type mappings, and cohort definitions that have
/// been fetched from the PostHog API. The cache is shared between the poller
/// (which updates it) and the evaluator (which reads from it).
#[derive(Clone)]
pub struct FlagCache {
    // One lock keeps definitions and their matching version together, including
    // when a poll replaces them while an evaluation follows cohort/dependency leaves.
    snapshot: Arc<RwLock<FlagSnapshot>>,
}

struct FlagSnapshot {
    flags: HashMap<String, FeatureFlag>,
    group_type_mapping: HashMap<String, String>,
    cohorts: HashMap<String, Cohort>,
    minimal_flag_called_events: bool,
    property_matching_version: i64,
    flag_metadata: DefinitionMetadataMap,
}

impl Default for FlagSnapshot {
    fn default() -> Self {
        Self {
            flags: HashMap::new(),
            group_type_mapping: HashMap::new(),
            cohorts: HashMap::new(),
            minimal_flag_called_events: false,
            property_matching_version: legacy_property_matching_version(),
            flag_metadata: DefinitionMetadataMap::new(),
        }
    }
}

impl FlagSnapshot {
    fn cohort_definitions(&self) -> HashMap<String, CohortDefinition> {
        self.cohorts
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    CohortDefinition {
                        id: k.clone(),
                        properties: v.properties.clone(),
                    },
                )
            })
            .collect()
    }
}

impl Default for FlagCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FlagCache {
    /// Create an empty shared flag cache.
    pub fn new() -> Self {
        Self {
            snapshot: Arc::new(RwLock::new(FlagSnapshot::default())),
        }
    }

    /// Replace cached flags, group type mappings, and cohorts from a local
    /// evaluation API response.
    pub fn update(&self, response: LocalEvaluationResponse) {
        let flag_count = response.flags.len();
        let snapshot = FlagSnapshot {
            flags: response
                .flags
                .into_iter()
                .map(|flag| (flag.key.clone(), flag))
                .collect(),
            group_type_mapping: response.group_type_mapping,
            cohorts: response.cohorts,
            minimal_flag_called_events: response.minimal_flag_called_events,
            property_matching_version: response.property_matching_version,
            flag_metadata: response.flag_metadata,
        };
        *self.snapshot.write().unwrap() = snapshot;

        debug!(flag_count, "Updated flag cache");
    }

    /// Whether the most recent definitions poll enabled minimal
    /// `$feature_flag_called` events. `false` until definitions load, so a
    /// missing signal always yields full events.
    pub fn minimal_flag_called_events(&self) -> bool {
        self.snapshot.read().unwrap().minimal_flag_called_events
    }

    /// Return a cached feature flag by key.
    ///
    /// [`LocalEvaluator`] also uses parts of the definition that are not
    /// on [`FeatureFlag`]: early-access enrollment, experience continuity,
    /// device ID bucketing and the experiment holdout.
    pub fn get_flag(&self, key: &str) -> Option<FeatureFlag> {
        self.snapshot.read().unwrap().flags.get(key).cloned()
    }

    /// Return all cached feature flag definitions.
    pub fn get_all_flags(&self) -> Vec<FeatureFlag> {
        self.snapshot
            .read()
            .unwrap()
            .flags
            .values()
            .cloned()
            .collect()
    }

    /// Return a cached cohort by ID.
    pub fn get_cohort(&self, id: &str) -> Option<Cohort> {
        self.snapshot.read().unwrap().cohorts.get(id).cloned()
    }

    /// Return all cached cohorts, keyed by cohort ID.
    pub fn get_all_cohorts(&self) -> HashMap<String, Cohort> {
        self.snapshot.read().unwrap().cohorts.clone()
    }

    /// Get all cohorts as CohortDefinitions for evaluation context
    pub fn get_cohort_definitions(&self) -> HashMap<String, CohortDefinition> {
        self.snapshot.read().unwrap().cohort_definitions()
    }

    /// Get all flags as a HashMap for evaluation context
    pub fn get_flags_map(&self) -> HashMap<String, FeatureFlag> {
        self.snapshot.read().unwrap().flags.clone()
    }

    /// Get the group type mapping (group type index → group type name).
    pub fn get_group_type_mapping(&self) -> HashMap<String, String> {
        self.snapshot.read().unwrap().group_type_mapping.clone()
    }

    /// Remove all cached flags, group type mappings, and cohorts.
    pub fn clear(&self) {
        let mut snapshot = self.snapshot.write().unwrap();
        snapshot.flags.clear();
        snapshot.group_type_mapping.clear();
        snapshot.cohorts.clear();
        snapshot.property_matching_version = legacy_property_matching_version();
        snapshot.flag_metadata.clear();
    }
}

/// Configuration for local flag evaluation.
///
/// Specifies the credentials and settings needed to fetch feature flag
/// definitions from the PostHog API for local evaluation.
#[derive(Clone)]
pub struct LocalEvaluationConfig {
    /// Secret key for authentication.
    ///
    /// Accepts either a Personal API Key (`phx_...`) or a Project Secret API
    /// Key (`phs_...`).
    pub secret_key: String,
    /// Project API key to identify which project's flags to fetch
    pub project_api_key: String,
    /// PostHog API host URL (for example, `https://us.i.posthog.com`).
    /// Use `https://eu.i.posthog.com` for EU-hosted projects.
    pub api_host: String,
    /// How often to poll for updated flag definitions. Intervals below 5
    /// seconds are raised to 5 seconds with a warning. Zero disables automatic
    /// polling: the pollers still load definitions on start and on
    /// `load_flags`, but schedule no recurring fetch.
    pub poll_interval: Duration,
    /// Timeout for API requests
    pub request_timeout: Duration,
}

/// Leave the poller disabled when HTTP initialization fails.
fn http_client_or_warn<C, E: std::fmt::Debug>(result: Result<C, E>) -> Option<C> {
    match result {
        Ok(client) => Some(client),
        Err(err) => {
            // Debug includes the underlying builder error.
            warn!(error = ?err, "Failed to build HTTP client; flag polling is disabled");
            None
        }
    }
}

/// Synchronous poller for feature flag definitions.
///
/// Runs a background thread that periodically fetches flag definitions from
/// the PostHog API and updates the shared cache. Use this for blocking/sync
/// applications. With the `async-client` feature enabled, use
/// [`AsyncFlagPoller`] for async applications instead.
pub struct FlagPoller {
    config: LocalEvaluationConfig,
    cache: FlagCache,
    /// `None` when the HTTP client could not be built, which leaves the poller
    /// unable to fetch anything.
    client: Option<reqwest::blocking::Client>,
    stop_signal: Arc<StopSignal>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    definition_loads: Arc<DefinitionLoads>,
    /// Observability hooks, injected by the client builder before `start`.
    /// Kept here rather than on `LocalEvaluationConfig` so the public config
    /// struct stays unchanged.
    on_error: Vec<OnErrorHook>,
    /// The `User-Agent` value. The client builder replaces it for SDKs built
    /// on this one.
    user_agent: String,
    /// Timeout for a read-triggered retry, which blocks the flag read that
    /// starts it. The client builder sets the remote flags request timeout.
    read_retry_timeout: Duration,
}

impl FlagPoller {
    /// Create a synchronous flag definition poller.
    ///
    /// If the HTTP client cannot be built, logs a warning and leaves polling
    /// disabled. [`Self::load_flags`] then returns [`Error::Connection`].
    ///
    /// # Parameters
    ///
    /// - `config`: Credentials, host, polling interval, and request timeout.
    /// - `cache`: Shared cache updated by the poller.
    pub fn new(config: LocalEvaluationConfig, cache: FlagCache) -> Self {
        Self::with_http_client(config, cache, None)
    }

    pub(crate) fn with_http_client(
        mut config: LocalEvaluationConfig,
        cache: FlagCache,
        client: Option<reqwest::blocking::Client>,
    ) -> Self {
        config.poll_interval = normalize_poll_interval(config.poll_interval);
        let client = client.or_else(|| {
            http_client_or_warn(
                reqwest::blocking::Client::builder()
                    .timeout(config.request_timeout)
                    .build(),
            )
        });

        Self {
            cache,
            client,
            stop_signal: Arc::default(),
            thread_handle: None,
            definition_loads: Arc::default(),
            on_error: Vec::new(),
            user_agent: SdkIdentity::DEFAULT.user_agent(),
            read_retry_timeout: config.request_timeout,
            config,
        }
    }

    /// The HTTP client, or [`Error::Connection`] when it could not be built.
    fn http(&self) -> Result<&reqwest::blocking::Client, Error> {
        self.client.as_ref().ok_or_else(|| {
            Error::Connection("HTTP client is unavailable; flag polling is disabled".to_string())
        })
    }

    /// Register `on_error` hooks. Called by the client builder before
    /// [`FlagPoller::start`]; not part of the public flag-poller API.
    // Only the blocking client (built when `async-client` is off) injects hooks.
    #[cfg_attr(feature = "async-client", allow(dead_code))]
    pub(crate) fn set_on_error(&mut self, hooks: Vec<OnErrorHook>) {
        self.on_error = hooks;
    }

    #[cfg_attr(feature = "async-client", allow(dead_code))]
    pub(crate) fn set_user_agent(&mut self, user_agent: String) {
        self.user_agent = user_agent;
    }

    #[cfg_attr(feature = "async-client", allow(dead_code))]
    pub(crate) fn set_read_retry_timeout(&mut self, timeout: Duration) {
        self.read_retry_timeout = timeout;
    }

    /// Start the polling thread.
    ///
    /// Performs an initial synchronous load, then refreshes definitions in the
    /// background until [`FlagPoller::stop`] is called or the poller is dropped.
    /// With a zero poll interval, only the initial load runs.
    pub fn start(&mut self) {
        // Without an HTTP client the thread could only log failures, so keep
        // the poller stopped instead of starting it.
        let Some(client) = self.client.clone() else {
            warn!("No HTTP client; not starting the feature flag poller");
            return;
        };

        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            "Starting feature flag poller"
        );

        // Initial load
        match self.load_flags() {
            Ok(()) => info!("Initial flag definitions loaded successfully"),
            Err(e) => warn_initial_load_failed(&e, self.config.poll_interval),
        }

        if self.config.poll_interval.is_zero() {
            warn!("{POLLING_DISABLED_MESSAGE}");
            return;
        }

        let config = self.config.clone();
        let cache = self.cache.clone();
        let stop_signal = self.stop_signal.clone();
        let on_error = self.on_error.clone();
        let user_agent = self.user_agent.clone();

        let handle = std::thread::spawn(move || {
            let mut last_etag: Option<String> = None;

            loop {
                if sleep_until_stop(&stop_signal, config.poll_interval) {
                    debug!("Flag poller received stop signal");
                    break;
                }

                let url = format!(
                    "{}/flags/definitions/?send_cohorts",
                    config.api_host.trim_end_matches('/')
                );

                let mut request = client
                    .get(&url)
                    .timeout(config.request_timeout)
                    .header("Authorization", format!("Bearer {}", config.secret_key))
                    .header("X-PostHog-Project-Api-Key", &config.project_api_key)
                    .header(USER_AGENT, user_agent.as_str());

                if let Some(ref etag) = last_etag {
                    request = request.header(IF_NONE_MATCH, etag.as_str());
                }

                match crate::http_gzip::blocking::send(request) {
                    Ok(response) => {
                        let status = response.status();
                        if status == StatusCode::NOT_MODIFIED {
                            debug!("Flag definitions unchanged (304 Not Modified)");
                        } else if status.is_success() {
                            // Extract ETag before consuming the response body
                            let new_etag = extract_etag(response.headers());

                            match read_definitions(response) {
                                Ok(data) => {
                                    trace!("Successfully fetched flag definitions");
                                    cache.update(data);
                                    last_etag = new_etag;
                                }
                                Err(e) => {
                                    warn!(error = %e, "Failed to parse flag response");
                                    let err = Error::Serialization(e.to_string());
                                    report_local_eval_error(&on_error, Some(status.as_u16()), &err);
                                }
                            }
                        } else {
                            warn!(status = %status, "Failed to fetch flags");
                            let err = Error::Connection(format!("HTTP {}", status));
                            report_local_eval_error(&on_error, Some(status.as_u16()), &err);
                        }
                    }
                    Err(e) => {
                        let err = Error::Connection(request_error_message(&e));
                        warn!(error = %err, "Failed to fetch flags");
                        report_local_eval_error(&on_error, None, &err);
                    }
                }
            }
        });

        self.thread_handle = Some(handle);
    }

    /// Load flags synchronously and update the cache once.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connection`] for request failures or non-success HTTP
    /// statuses, and [`Error::Serialization`] when the response cannot be
    /// parsed.
    #[instrument(skip(self), level = "debug")]
    pub fn load_flags(&self) -> Result<(), Error> {
        let http = self.http()?;
        let load = self.definition_loads.start_load();
        let result = self.fetch_definitions(http, &load, self.config.request_timeout);
        load.finish(result)
    }

    /// With automatic polling disabled and no definitions loaded yet, retry
    /// the load once the backoff after the last failed attempt has passed.
    /// Called by flag reads; does nothing otherwise.
    #[cfg_attr(feature = "async-client", allow(dead_code))]
    pub(crate) fn retry_first_load_on_read(&self) {
        if !self.config.poll_interval.is_zero()
            || self.definition_loads.is_loaded()
            || self.stop_signal.is_set()
        {
            return;
        }
        let Some(http) = self.client.as_ref() else {
            return;
        };
        let Some(load) = self.definition_loads.start_read_retry(Instant::now()) else {
            return;
        };
        let load = load.with_stop_signal(&self.stop_signal);
        // The poller may have stopped while this read waited to reserve the load.
        if load.stopped() {
            return;
        }
        debug!("Retrying the failed initial flag definitions load");
        let result = self.fetch_definitions(http, &load, self.read_retry_timeout);
        let _ = load.finish(result);
    }

    fn fetch_definitions(
        &self,
        http: &reqwest::blocking::Client,
        load: &LoadInFlight,
        timeout: Duration,
    ) -> Result<(), Error> {
        let url = format!(
            "{}/flags/definitions/?send_cohorts",
            self.config.api_host.trim_end_matches('/')
        );

        let request = http
            .get(&url)
            .header(
                "Authorization",
                format!("Bearer {}", self.config.secret_key),
            )
            .header("X-PostHog-Project-Api-Key", &self.config.project_api_key)
            .header(USER_AGENT, self.user_agent.as_str())
            .timeout(timeout);
        let response = match crate::http_gzip::blocking::send(request) {
            Ok(r) => r,
            Err(e) => {
                let err = Error::Connection(request_error_message(&e));
                error!(error = %err, "Connection error loading flags");
                load.report_error(&self.on_error, None, &err);
                return Err(err);
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            error!(status = %status, "HTTP error loading flags");
            let err = Error::Connection(format!("HTTP {}", status));
            load.report_error(&self.on_error, Some(status.as_u16()), &err);
            return Err(err);
        }

        let status = response.status().as_u16();
        let data = match read_definitions(response) {
            Ok(d) => d,
            Err(e) => {
                error!(error = %e, "Failed to parse flag response");
                let err = Error::Serialization(e.to_string());
                load.report_error(&self.on_error, Some(status), &err);
                return Err(err);
            }
        };

        load.publish(&self.cache, data);
        Ok(())
    }

    /// Lets a read retry the first load now, as if the backoff had passed.
    #[cfg(test)]
    pub(crate) fn expire_first_load_retry_backoff(&self) {
        self.definition_loads.lock().next_attempt_at.take();
    }

    /// Tell the polling thread to exit without waiting for it. It stops before
    /// its next fetch. The client's `shutdown` calls this, since it can't take
    /// the poller mutably.
    ///
    /// This doesn't wait for a read retry on another thread. A retry checks
    /// for the stop before its request, its cache update and each `on_error`
    /// hook, and skips any it hasn't started. One that passed a check just
    /// before the stop can still run that step.
    #[cfg_attr(feature = "async-client", allow(dead_code))]
    pub(crate) fn signal_stop(&self) {
        self.stop_signal.set();
    }

    /// Stop the polling thread and wait for it to exit.
    ///
    /// This doesn't wait for a read retry on another thread. A retry checks
    /// for the stop before its request, its cache update and each `on_error`
    /// hook, and skips any it hasn't started. One that passed a check just
    /// before the stop can still run that step.
    pub fn stop(&mut self) {
        debug!("Stopping flag poller");
        self.stop_signal.set();
        if let Some(handle) = self.thread_handle.take() {
            handle.join().ok();
        }
    }
}

impl Drop for FlagPoller {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Asynchronous poller for feature flag definitions.
///
/// Runs a tokio task that periodically fetches flag definitions from the
/// PostHog API and updates the shared cache. Use this for async applications.
/// For blocking/sync applications, use [`FlagPoller`] instead.
#[cfg(feature = "async-client")]
pub struct AsyncFlagPoller {
    config: LocalEvaluationConfig,
    cache: FlagCache,
    /// `None` when the HTTP client could not be built, which leaves the poller
    /// unable to fetch anything.
    client: Option<reqwest::Client>,
    stop_signal: Arc<StopSignal>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    definition_loads: Arc<DefinitionLoads>,
    read_retry_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    is_running: Arc<tokio::sync::RwLock<bool>>,
    /// Observability hooks, injected by the client builder before `start`.
    /// Kept here rather than on `LocalEvaluationConfig` so the public config
    /// struct stays unchanged.
    on_error: Vec<OnErrorHook>,
    /// The `User-Agent` value. The client builder replaces it for SDKs built
    /// on this one.
    user_agent: String,
}

#[cfg(feature = "async-client")]
impl AsyncFlagPoller {
    /// Create an asynchronous flag definition poller.
    ///
    /// If the HTTP client cannot be built, logs a warning and leaves polling
    /// disabled. [`Self::load_flags`] then returns [`Error::Connection`].
    ///
    /// # Parameters
    ///
    /// - `config`: Credentials, host, polling interval, and request timeout.
    /// - `cache`: Shared cache updated by the poller.
    pub fn new(config: LocalEvaluationConfig, cache: FlagCache) -> Self {
        Self::with_http_client(config, cache, None)
    }

    pub(crate) fn with_http_client(
        mut config: LocalEvaluationConfig,
        cache: FlagCache,
        client: Option<reqwest::Client>,
    ) -> Self {
        config.poll_interval = normalize_poll_interval(config.poll_interval);
        let client = client.or_else(|| {
            http_client_or_warn(
                reqwest::Client::builder()
                    .timeout(config.request_timeout)
                    .build(),
            )
        });

        Self {
            config,
            cache,
            client,
            stop_signal: Arc::default(),
            task_handle: None,
            definition_loads: Arc::default(),
            read_retry_task: Mutex::default(),
            is_running: Arc::new(tokio::sync::RwLock::new(false)),
            on_error: Vec::new(),
            user_agent: SdkIdentity::DEFAULT.user_agent(),
        }
    }

    /// The HTTP client, or [`Error::Connection`] when it could not be built.
    fn http(&self) -> Result<&reqwest::Client, Error> {
        self.client.as_ref().ok_or_else(|| {
            Error::Connection("HTTP client is unavailable; flag polling is disabled".to_string())
        })
    }

    /// Register `on_error` hooks. Called by the client builder before
    /// [`AsyncFlagPoller::start`]; not part of the public flag-poller API.
    pub(crate) fn set_on_error(&mut self, hooks: Vec<OnErrorHook>) {
        self.on_error = hooks;
    }

    pub(crate) fn set_user_agent(&mut self, user_agent: String) {
        self.user_agent = user_agent;
    }

    /// Start the polling task.
    ///
    /// Performs an initial async load, then refreshes definitions in the
    /// background until [`AsyncFlagPoller::stop`] is called or the poller is
    /// dropped.
    /// With a zero poll interval, only the initial load runs.
    pub async fn start(&mut self) {
        // Without an HTTP client the task could only log failures, so keep the
        // poller stopped instead of starting it.
        let Some(client) = self.client.clone() else {
            warn!("No HTTP client; not starting the feature flag poller");
            return;
        };

        // Check if already running
        {
            let mut is_running = self.is_running.write().await;
            if *is_running {
                debug!("Flag poller already running, skipping start");
                return;
            }
            *is_running = true;
        }

        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            "Starting async feature flag poller"
        );

        // Initial load
        match self.load_flags().await {
            Ok(()) => info!("Initial flag definitions loaded successfully"),
            Err(e) => warn_initial_load_failed(&e, self.config.poll_interval),
        }

        if self.config.poll_interval.is_zero() {
            warn!("{POLLING_DISABLED_MESSAGE}");
            *self.is_running.write().await = false;
            return;
        }

        let config = self.config.clone();
        let cache = self.cache.clone();
        let stop_signal = self.stop_signal.clone();
        let is_running = self.is_running.clone();
        let on_error = self.on_error.clone();
        let user_agent = self.user_agent.clone();

        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(config.poll_interval);
            // After a poll slower than the interval, wait a full interval
            // instead of firing the missed ticks back to back.
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // Skip the first immediate tick

            let mut last_etag: Option<String> = None;

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if stop_signal.is_set() {
                            debug!("Async flag poller received stop signal");
                            break;
                        }

                        let url = format!(
                            "{}/flags/definitions/?send_cohorts",
                            config.api_host.trim_end_matches('/')
                        );

                        let mut request = client
                            .get(&url)
                            .timeout(config.request_timeout)
                            .header("Authorization", format!("Bearer {}", config.secret_key))
                            .header("X-PostHog-Project-Api-Key", &config.project_api_key)
                            .header(USER_AGENT, user_agent.as_str());

                        if let Some(ref etag) = last_etag {
                            request = request.header(IF_NONE_MATCH, etag.as_str());
                        }

                        match crate::http_gzip::nonblocking::send(request).await {
                            Ok(response) => {
                                let status = response.status();
                                if status == StatusCode::NOT_MODIFIED {
                                    debug!("Flag definitions unchanged (304 Not Modified)");
                                } else if status.is_success() {
                                    // Extract ETag before consuming the response body
                                    let new_etag = extract_etag(response.headers());

                                    match read_definitions_async(response).await {
                                        Ok(data) => {
                                            trace!("Successfully fetched flag definitions");
                                            cache.update(data);
                                            last_etag = new_etag;
                                        }
                                        Err(e) => {
                                            warn!(error = %e, "Failed to parse flag response");
                                            let err = Error::Serialization(e.to_string());
                                            report_local_eval_error(&on_error, Some(status.as_u16()), &err);
                                        }
                                    }
                                } else {
                                    warn!(status = %status, "Failed to fetch flags");
                                    let err = Error::Connection(format!("HTTP {}", status));
                                    report_local_eval_error(&on_error, Some(status.as_u16()), &err);
                                }
                            }
                            Err(e) => {
                                let err = Error::Connection(request_error_message(&e));
                                warn!(error = %err, "Failed to fetch flags");
                                report_local_eval_error(&on_error, None, &err);
                            }
                        }
                        // Count the next interval from when this poll finished, so a slow
                        // response is followed by a full interval rather than an immediate poll.
                        interval.reset();
                    }
                }
            }

            // Clear running flag when task exits
            *is_running.write().await = false;
        });

        self.task_handle = Some(task);
    }

    /// Load flags asynchronously and update the cache once.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connection`] for request failures or non-success HTTP
    /// statuses, and [`Error::Serialization`] when the response cannot be
    /// parsed.
    #[instrument(skip(self), level = "debug")]
    pub async fn load_flags(&self) -> Result<(), Error> {
        let http = self.http()?;
        let load = self.definition_loads.start_load();
        let result = fetch_definitions_async(
            http,
            &self.config,
            &self.user_agent,
            &self.on_error,
            &self.cache,
            &load,
        )
        .await;
        load.finish(result)
    }

    /// With automatic polling disabled and no definitions loaded yet, start a
    /// background retry of the load once the backoff after the last failed
    /// attempt has passed. Called by flag reads, which don't wait for it.
    /// Stopping the poller cancels the retry.
    pub(crate) fn retry_first_load_on_read(&self) {
        if !self.config.poll_interval.is_zero()
            || self.definition_loads.is_loaded()
            || self.stop_signal.is_set()
        {
            return;
        }
        let Some(http) = self.client.clone() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Hold the task slot from the stop check until the handle is stored.
        // `signal_stop` sets the stop flag before taking the slot, so it either
        // makes this check fail or finds the stored handle and aborts it.
        let mut read_retry_task = self
            .read_retry_task
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.stop_signal.is_set() {
            return;
        }
        let Some(load) = self.definition_loads.start_read_retry(Instant::now()) else {
            return;
        };
        let load = load.with_stop_signal(&self.stop_signal);
        debug!("Retrying the failed initial flag definitions load");
        let config = self.config.clone();
        let cache = self.cache.clone();
        let on_error = self.on_error.clone();
        let user_agent = self.user_agent.clone();
        let task = runtime.spawn(async move {
            if load.stopped() {
                return;
            }
            let result =
                fetch_definitions_async(&http, &config, &user_agent, &on_error, &cache, &load)
                    .await;
            let _ = load.finish(result);
        });
        *read_retry_task = Some(task);
    }

    fn abort_read_retry(&self) {
        if let Some(task) = self
            .read_retry_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            task.abort();
        }
    }

    /// Lets a read retry the first load now, as if the backoff had passed.
    #[cfg(test)]
    pub(crate) fn expire_first_load_retry_backoff(&self) {
        self.definition_loads.lock().next_attempt_at.take();
    }

    /// Tell the polling task to exit without waiting for it. It stops at its
    /// next tick. The client's `shutdown` calls this, since it can't take the
    /// poller mutably.
    ///
    /// This doesn't wait for a read retry on another thread. A retry checks
    /// for the stop before its request, its cache update and each `on_error`
    /// hook, and skips any it hasn't started. One that passed a check just
    /// before the stop can still run that step.
    pub(crate) fn signal_stop(&self) {
        self.stop_signal.set();
        self.abort_read_retry();
    }

    /// Stop the polling task and cancel any read retry, without waiting for
    /// them. A retry checks for the stop before its request, its cache update
    /// and each `on_error` hook, and skips any it hasn't started. One that
    /// passed a check just before the stop can still run that step.
    pub async fn stop(&mut self) {
        debug!("Stopping async flag poller");
        self.stop_signal.set();
        self.abort_read_retry();
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
        *self.is_running.write().await = false;
    }

    /// Check if the poller currently has a running background task.
    pub async fn is_running(&self) -> bool {
        *self.is_running.read().await
    }
}

#[cfg(feature = "async-client")]
impl Drop for AsyncFlagPoller {
    fn drop(&mut self) {
        // Stop a read retry past its last await from publishing or firing hooks.
        self.stop_signal.set();
        // Abort the task if still running
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
        self.abort_read_retry();
    }
}

/// Fetch definitions once and replace `cache` with them.
#[cfg(feature = "async-client")]
async fn fetch_definitions_async(
    http: &reqwest::Client,
    config: &LocalEvaluationConfig,
    user_agent: &str,
    on_error: &[OnErrorHook],
    cache: &FlagCache,
    load: &LoadInFlight,
) -> Result<(), Error> {
    let url = format!(
        "{}/flags/definitions/?send_cohorts",
        config.api_host.trim_end_matches('/')
    );

    let request = http
        .get(&url)
        .header("Authorization", format!("Bearer {}", config.secret_key))
        .header("X-PostHog-Project-Api-Key", &config.project_api_key)
        .header(USER_AGENT, user_agent)
        .timeout(config.request_timeout);
    let response = match crate::http_gzip::nonblocking::send(request).await {
        Ok(r) => r,
        Err(e) => {
            let err = Error::Connection(request_error_message(&e));
            error!(error = %err, "Connection error loading flags");
            load.report_error(on_error, None, &err);
            return Err(err);
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        error!(status = %status, "HTTP error loading flags");
        let err = Error::Connection(format!("HTTP {}", status));
        load.report_error(on_error, Some(status.as_u16()), &err);
        return Err(err);
    }

    let status = response.status().as_u16();
    let data = match read_definitions_async(response).await {
        Ok(d) => d,
        Err(e) => {
            error!(error = %e, "Failed to parse flag response");
            let err = Error::Serialization(e.to_string());
            load.report_error(on_error, Some(status), &err);
            return Err(err);
        }
    };

    load.publish(cache, data);
    Ok(())
}

/// Evaluates feature flags using locally cached definitions.
///
/// The evaluator reads from a [`FlagCache`] to determine flag values without
/// making network requests. Supports cohort membership checks and flag
/// dependencies through the evaluation context.
#[derive(Clone)]
pub struct LocalEvaluator {
    cache: FlagCache,
}

pub(crate) struct LocalFlagEvaluation {
    pub(crate) result: Result<FlagValue, MatchError>,
    pub(crate) payload: Option<serde_json::Value>,
    pub(crate) has_experiment: Option<bool>,
}

fn flag_payload(flag: &FeatureFlag, value: &FlagValue) -> Option<serde_json::Value> {
    let payload_key = match value {
        FlagValue::Boolean(true) => "true",
        FlagValue::Boolean(false) => return None,
        FlagValue::String(variant) => variant.as_str(),
    };
    flag.filters.payloads.get(payload_key).cloned()
}

impl LocalEvaluator {
    /// Create an evaluator backed by a shared [`FlagCache`].
    pub fn new(cache: FlagCache) -> Self {
        Self { cache }
    }

    /// Access the underlying flag cache (e.g. to read group type mappings).
    pub fn cache(&self) -> &FlagCache {
        &self.cache
    }

    /// Evaluate a feature flag locally with full context support.
    ///
    /// Supports cohort membership checks, flag dependency evaluation, and
    /// group / mixed-targeting flags. `groups` and `group_properties` are
    /// only consulted when the flag (or one of its conditions) targets a
    /// group via `aggregation_group_type_index`; pass empty maps for
    /// person-targeted flags.
    ///
    /// The flag's definition metadata applies too, including its experiment
    /// holdout. A flag that buckets on a device ID hashes the `$device_id`
    /// person property; pass a device ID explicitly with
    /// [`EvaluateFlagsOptions::device_id`](crate::EvaluateFlagsOptions::device_id).
    ///
    /// # Returns
    ///
    /// `Ok(Some(value))` when the flag is present and evaluated,
    /// `Ok(None)` when the flag is absent from the cache.
    ///
    /// # Errors
    ///
    /// Returns [`InconclusiveMatchError`] when required properties, cohorts, or
    /// dependent flags are unavailable locally, or when a device-bucketed flag
    /// or a holdout needs a device ID or group key that wasn't passed.
    #[instrument(
        skip(self, person_properties, groups, group_properties),
        level = "trace"
    )]
    pub fn evaluate_flag(
        &self,
        key: &str,
        distinct_id: &str,
        person_properties: &HashMap<String, serde_json::Value>,
        groups: &HashMap<String, String>,
        group_properties: &HashMap<String, HashMap<String, serde_json::Value>>,
    ) -> Result<Option<FlagValue>, InconclusiveMatchError> {
        let snapshot = self.cache.snapshot.read().unwrap();
        match snapshot.flags.get(key) {
            Some(flag) => {
                let cohorts = snapshot.cohort_definitions();

                let ctx = EvaluationContext {
                    cohorts: &cohorts,
                    flags: &snapshot.flags,
                    distinct_id,
                    groups,
                    group_properties,
                    group_type_mapping: &snapshot.group_type_mapping,
                    property_matching_version: snapshot.property_matching_version,
                };

                let result = match_flag_definition(
                    flag,
                    person_properties,
                    &ctx,
                    &KnownAbsentProperties::default(),
                    &snapshot.flag_metadata,
                    resolve_device_id(None, person_properties),
                );
                trace!(key, ?result, "Local flag evaluation");
                result.map(Some).map_err(Into::into)
            }
            None => {
                trace!(key, "Flag not found in local cache");
                Ok(None)
            }
        }
    }

    /// Evaluate a feature flag locally without cohort or flag dependency
    /// support.
    ///
    /// Use this when you know the flag doesn't have cohort or flag dependency
    /// conditions.
    ///
    /// # Returns
    ///
    /// `Ok(Some(value))` when the flag is present and evaluated,
    /// `Ok(None)` when the flag is absent from the cache.
    ///
    /// # Errors
    ///
    /// Returns [`InconclusiveMatchError`] when required properties are
    /// unavailable locally.
    #[instrument(
        skip(self, person_properties, groups, group_properties),
        level = "trace"
    )]
    pub fn evaluate_flag_simple(
        &self,
        key: &str,
        distinct_id: &str,
        person_properties: &HashMap<String, serde_json::Value>,
        groups: &HashMap<String, String>,
        group_properties: &HashMap<String, HashMap<String, serde_json::Value>>,
    ) -> Result<Option<FlagValue>, InconclusiveMatchError> {
        let snapshot = self.cache.snapshot.read().unwrap();
        match snapshot.flags.get(key) {
            Some(flag) => {
                let person_bucketing_id = person_bucketing_id(
                    flag,
                    &snapshot.flag_metadata,
                    distinct_id,
                    resolve_device_id(None, person_properties),
                );
                // This evaluator supports no cohort or flag dependency, so either
                // is a definition cause here.
                let result = metadata_result(
                    flag,
                    person_properties,
                    &KnownAbsentProperties::default(),
                    &snapshot.flag_metadata,
                    person_bucketing_id,
                    groups,
                    &snapshot.group_type_mapping,
                    &HashMap::new(),
                    &HashMap::new(),
                )
                .unwrap_or_else(|| {
                    match_feature_flag_with_version(
                        flag,
                        person_bucketing_id,
                        person_properties,
                        groups,
                        group_properties,
                        &snapshot.group_type_mapping,
                        snapshot.property_matching_version,
                        &KnownAbsentProperties::default(),
                        &snapshot.flag_metadata,
                    )
                });
                trace!(key, ?result, "Local flag evaluation (simple)");
                result.map(Some).map_err(Into::into)
            }
            None => {
                trace!(key, "Flag not found in local cache");
                Ok(None)
            }
        }
    }

    /// Get all flags and evaluate them with full context support.
    ///
    /// The returned map is keyed by feature flag key. Each value can be an
    /// inconclusive error if that particular flag could not be evaluated from
    /// the supplied context.
    #[instrument(
        skip(self, person_properties, groups, group_properties),
        level = "debug"
    )]
    pub fn evaluate_all_flags(
        &self,
        distinct_id: &str,
        person_properties: &HashMap<String, serde_json::Value>,
        groups: &HashMap<String, String>,
        group_properties: &HashMap<String, HashMap<String, serde_json::Value>>,
    ) -> HashMap<String, Result<FlagValue, InconclusiveMatchError>> {
        self.evaluate_all_flags_with_details(
            distinct_id,
            person_properties,
            groups,
            group_properties,
            &KnownAbsentProperties::default(),
            None,
        )
        .into_iter()
        .map(|(key, evaluation)| (key, evaluation.result.map_err(Into::into)))
        .collect()
    }

    /// `device_id` is the caller's explicit device ID, if any.
    pub(crate) fn evaluate_all_flags_with_details(
        &self,
        distinct_id: &str,
        person_properties: &HashMap<String, serde_json::Value>,
        groups: &HashMap<String, String>,
        group_properties: &HashMap<String, HashMap<String, serde_json::Value>>,
        known_absent: &KnownAbsentProperties,
        device_id: Option<&str>,
    ) -> HashMap<String, LocalFlagEvaluation> {
        let mut results = HashMap::new();

        // Build one definitions snapshot for evaluation and its metadata.
        let snapshot = self.cache.snapshot.read().unwrap();
        let cohorts = snapshot.cohort_definitions();

        let ctx = EvaluationContext {
            cohorts: &cohorts,
            flags: &snapshot.flags,
            distinct_id,
            groups,
            group_properties,
            group_type_mapping: &snapshot.group_type_mapping,
            property_matching_version: snapshot.property_matching_version,
        };

        let device_id = resolve_device_id(device_id, person_properties);
        // Every flag shares the context, so a prerequisite is evaluated once for the whole pass.
        let dependency_results = DependencyResults::new(snapshot.flags.len());
        for flag in snapshot.flags.values() {
            let result = match_flag_definition_with_results(
                flag,
                person_properties,
                &ctx,
                known_absent,
                &snapshot.flag_metadata,
                device_id,
                &dependency_results,
            );
            let payload = result
                .as_ref()
                .ok()
                .and_then(|value| flag_payload(flag, value));
            results.insert(
                flag.key.clone(),
                LocalFlagEvaluation {
                    result,
                    payload,
                    has_experiment: flag.has_experiment,
                },
            );
        }

        debug!(flag_count = results.len(), "Evaluated all local flags");
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::definitions_with_flag;
    use crate::feature_flags::{FeatureFlagCondition, FeatureFlagFilters};
    use serde_json::json;

    fn definitions(
        active: bool,
        payload: serde_json::Value,
        has_experiment: bool,
    ) -> LocalEvaluationResponse {
        LocalEvaluationResponse {
            property_matching_version: 1,
            flags: vec![FeatureFlag {
                key: "snapshot-flag".to_string(),
                active,
                filters: FeatureFlagFilters {
                    groups: vec![FeatureFlagCondition {
                        properties: vec![],
                        rollout_percentage: Some(100.0),
                        variant: None,
                        aggregation_group_type_index: None,
                    }],
                    payloads: HashMap::from([("true".to_string(), payload)]),
                    ..Default::default()
                },
                has_experiment: Some(has_experiment),
            }],
            group_type_mapping: HashMap::new(),
            cohorts: HashMap::new(),
            minimal_flag_called_events: false,
            flag_metadata: DefinitionMetadataMap::new(),
        }
    }

    fn poller_config() -> LocalEvaluationConfig {
        LocalEvaluationConfig {
            secret_key: "phx_test".to_string(),
            project_api_key: "phc_test".to_string(),
            api_host: "http://localhost:1".to_string(),
            poll_interval: Duration::from_secs(30),
            request_timeout: Duration::from_secs(1),
        }
    }

    fn definitions_server() -> (httpmock::MockServer, LocalEvaluationConfig) {
        let server = httpmock::MockServer::start();
        let config = LocalEvaluationConfig {
            api_host: server.base_url(),
            ..poller_config()
        };
        (server, config)
    }

    fn definitions_mock(server: &httpmock::MockServer) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(200)
                .json_body(json!({"flags": [], "group_type_mapping": {}, "cohorts": {}}));
        })
    }

    #[test]
    fn poll_intervals_below_the_minimum_are_raised_with_a_warning() {
        for requested in [
            Duration::from_micros(500),
            Duration::from_millis(1),
            Duration::from_secs(1),
            Duration::from_millis(4999),
        ] {
            let (poller, logs) = crate::client::tests::with_logs(|| {
                FlagPoller::new(
                    LocalEvaluationConfig {
                        poll_interval: requested,
                        ..poller_config()
                    },
                    FlagCache::new(),
                )
            });
            assert_eq!(poller.config.poll_interval, MIN_POLL_INTERVAL);
            assert_eq!(
                logs.matches("poll interval is below the minimum").count(),
                1,
                "{}",
                logs
            );
            assert!(
                logs.contains(&format!("requested={requested:?}")),
                "{}",
                logs
            );
        }
    }

    #[test]
    fn poll_intervals_at_or_above_the_minimum_and_zero_are_kept_without_a_warning() {
        for requested in [Duration::ZERO, MIN_POLL_INTERVAL, Duration::from_secs(30)] {
            let (poller, logs) = crate::client::tests::with_logs(|| {
                FlagPoller::new(
                    LocalEvaluationConfig {
                        poll_interval: requested,
                        ..poller_config()
                    },
                    FlagCache::new(),
                )
            });
            assert_eq!(poller.config.poll_interval, requested);
            assert!(!logs.contains("below the minimum"), "{}", logs);
        }
    }

    #[test]
    fn a_zero_poll_interval_loads_once_and_starts_no_polling_thread() {
        let (server, config) = definitions_server();
        let definitions = definitions_mock(&server);
        let mut poller = disabled_polling_poller(config);

        poller.start();
        definitions.assert_calls(1);
        assert!(poller.thread_handle.is_none());

        poller.load_flags().unwrap();
        definitions.assert_calls(2);
        poller.stop();
    }

    #[test]
    fn a_zero_poll_interval_starts_no_polling_thread_after_a_failed_initial_load() {
        let mut poller = disabled_polling_poller(poller_config());

        poller.start();
        assert!(poller.thread_handle.is_none());
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn an_async_poller_raises_poll_intervals_below_the_minimum() {
        let poller = AsyncFlagPoller::new(
            LocalEvaluationConfig {
                poll_interval: Duration::from_secs(1),
                ..poller_config()
            },
            FlagCache::new(),
        );
        assert_eq!(poller.config.poll_interval, MIN_POLL_INTERVAL);
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn an_async_zero_poll_interval_loads_once_and_starts_no_polling_task() {
        let (server, config) = definitions_server();
        let definitions = definitions_mock(&server);
        let mut poller = disabled_polling_async_poller(config);

        poller.start().await;
        definitions.assert_calls_async(1).await;
        assert!(poller.task_handle.is_none());
        assert!(!poller.is_running().await);

        poller.load_flags().await.unwrap();
        definitions.assert_calls_async(2).await;
        poller.stop().await;
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn an_async_zero_poll_interval_starts_no_polling_task_after_a_failed_initial_load() {
        let mut poller = disabled_polling_async_poller(poller_config());

        poller.start().await;
        assert!(poller.task_handle.is_none());
        assert!(!poller.is_running().await);
    }

    #[test]
    fn first_load_retry_backoff_starts_at_5s_doubles_and_caps_at_60s() {
        let backoffs: Vec<u64> = (1..=7)
            .map(|failed| first_load_retry_backoff(failed).as_secs())
            .collect();
        assert_eq!(backoffs, [5, 10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn read_retries_wait_for_the_backoff_and_any_load_in_flight() {
        let loads = Arc::new(DefinitionLoads::default());
        let start = Instant::now();

        // The startup attempt fails.
        drop(loads.start_load());
        assert!(loads.start_read_retry(start).is_none());
        assert!(loads
            .start_read_retry(start + Duration::from_millis(4900))
            .is_none());

        let in_flight = loads
            .start_read_retry(start + Duration::from_secs(6))
            .expect("retry after 5s");
        assert!(
            loads
                .start_read_retry(start + Duration::from_secs(60))
                .is_none(),
            "only one load in flight"
        );
        drop(in_flight);

        // The second failure doubles the backoff.
        let failed_at = Instant::now();
        assert!(loads
            .start_read_retry(failed_at + Duration::from_secs(9))
            .is_none());
        assert!(loads
            .start_read_retry(failed_at + Duration::from_secs(11))
            .is_some());
    }

    #[test]
    fn a_manual_load_ignores_the_backoff_and_its_success_ends_read_retries() {
        let loads = Arc::new(DefinitionLoads::default());
        drop(loads.start_load());

        let manual = loads.start_load();
        assert!(manual.finish(Ok(())).is_ok());

        let later = Instant::now() + Duration::from_secs(3600);
        assert!(loads.start_read_retry(later).is_none());
        // A later failure does not restart the retries.
        let _ = loads
            .start_load()
            .finish::<()>(Err(Error::Connection("HTTP 500".to_string())));
        assert!(loads.start_read_retry(later).is_none());
    }

    fn failing_definitions_mock(server: &httpmock::MockServer) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(500);
        })
    }

    #[test]
    fn a_read_retries_a_failed_first_load_after_the_backoff_while_polling_is_disabled() {
        let (server, config) = definitions_server();
        let mut failing = failing_definitions_mock(&server);
        let mut poller = disabled_polling_poller(config);

        poller.start();
        failing.assert_calls(1);

        poller.retry_first_load_on_read();
        failing.assert_calls(1);

        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        failing.assert_calls(2);
        poller.retry_first_load_on_read();
        failing.assert_calls(2);

        failing.delete();
        let definitions = definitions_mock(&server);
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        definitions.assert_calls(1);

        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        definitions.assert_calls(1);
        poller.stop();
    }

    fn disabled_polling_poller(config: LocalEvaluationConfig) -> FlagPoller {
        FlagPoller::new(
            LocalEvaluationConfig {
                poll_interval: Duration::ZERO,
                ..config
            },
            FlagCache::new(),
        )
    }

    #[test]
    fn a_read_retry_after_stop_sends_no_request() {
        let (server, config) = definitions_server();
        let failing = failing_definitions_mock(&server);
        let poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());

        poller.signal_stop();
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        failing.assert_calls(1);
    }

    #[test]
    fn a_read_retry_stopped_after_its_first_stop_check_sends_no_request() {
        let (server, config) = definitions_server();
        let failing = failing_definitions_mock(&server);
        let poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());
        poller.expire_first_load_retry_backoff();

        std::thread::scope(|scope| {
            // Holding the load state parks the read after its first stop check,
            // before it reserves the load.
            let loads = poller.definition_loads.lock();
            let retry = scope.spawn(|| poller.retry_first_load_on_read());
            std::thread::sleep(Duration::from_millis(100));
            poller.signal_stop();
            drop(loads);
            retry.join().unwrap();
        });
        failing.assert_calls(1);
    }

    /// Starts a read retry against `response` (delayed so the request is in
    /// flight), stops the poller once the server has received it, and waits
    /// for the retry to finish.
    fn stop_during_a_read_retry(
        server: &httpmock::MockServer,
        poller: &FlagPoller,
        response: impl FnOnce(httpmock::Then),
    ) {
        let in_flight = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            response(then.delay(Duration::from_millis(500)));
        });
        std::thread::scope(|scope| {
            poller.expire_first_load_retry_backoff();
            let retry = scope.spawn(|| poller.retry_first_load_on_read());
            let deadline = Instant::now() + Duration::from_secs(5);
            while in_flight.calls() == 0 {
                assert!(Instant::now() < deadline, "retry never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            poller.signal_stop();
            retry.join().unwrap();
        });
        in_flight.assert_calls(1);
    }

    #[test]
    fn stopping_during_a_read_retry_skips_its_error_hooks() {
        let (server, config) = definitions_server();
        let mut failing = failing_definitions_mock(&server);
        let mut poller = disabled_polling_poller(config);
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hook_calls.clone();
        poller.set_on_error(vec![OnErrorHook::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        })]);
        assert!(poller.load_flags().is_err());
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        failing.delete();

        stop_during_a_read_retry(&server, &poller, |then| {
            then.status(500);
        });
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stopping_during_a_read_retry_skips_publishing_its_definitions() {
        let (server, config) = definitions_server();
        let mut failing = failing_definitions_mock(&server);
        let poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());
        failing.delete();

        stop_during_a_read_retry(&server, &poller, |then| {
            then.status(200)
                .json_body(definitions_with_flag("late-flag"));
        });
        assert!(poller.cache.get_flag("late-flag").is_none());
    }

    #[test]
    fn stopping_does_not_wait_for_a_running_error_hook_and_starts_no_later_hook() {
        use std::sync::mpsc;
        let (server, config) = definitions_server();
        failing_definitions_mock(&server);
        let mut poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());

        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let release_rx = Mutex::new(release_rx);
        let later_hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let later = later_hook_calls.clone();
        poller.set_on_error(vec![
            OnErrorHook::new(move |_| {
                entered_tx.lock().unwrap().send(()).unwrap();
                // Disconnects instead of blocking forever if the test fails.
                let _ = release_rx.lock().unwrap().recv();
            }),
            OnErrorHook::new(move |_| {
                later.fetch_add(1, Ordering::SeqCst);
            }),
        ]);

        std::thread::scope(|scope| {
            let release = release;
            poller.expire_first_load_retry_backoff();
            let retry = scope.spawn(|| poller.retry_first_load_on_read());
            entered.recv_timeout(Duration::from_secs(5)).unwrap();

            // Returns while the first hook is still running.
            poller.signal_stop();
            release.send(()).unwrap();
            retry.join().unwrap();
        });
        assert_eq!(
            later_hook_calls.load(Ordering::SeqCst),
            0,
            "a hook must not start after stop returns"
        );
    }

    #[test]
    fn an_error_hook_can_stop_the_poller_from_a_read_retry() {
        let (server, config) = definitions_server();
        failing_definitions_mock(&server);
        let mut poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());

        let stop_signal = poller.stop_signal.clone();
        let later_hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let later = later_hook_calls.clone();
        poller.set_on_error(vec![
            OnErrorHook::new(move |_| stop_signal.set()),
            OnErrorHook::new(move |_| {
                later.fetch_add(1, Ordering::SeqCst);
            }),
        ]);
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        assert!(poller.stop_signal.is_set());
        assert_eq!(
            later_hook_calls.load(Ordering::SeqCst),
            0,
            "a hook after the one that stopped the poller must not run"
        );
    }

    #[test]
    fn a_slow_read_retry_does_not_overwrite_a_newer_manual_load() {
        let (server, config) = definitions_server();
        let mut failing = failing_definitions_mock(&server);
        let poller = disabled_polling_poller(config);
        assert!(poller.load_flags().is_err());
        failing.delete();

        let mut slow_old = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(200)
                .json_body(definitions_with_flag("old-flag"))
                .delay(Duration::from_millis(500));
        });
        std::thread::scope(|scope| {
            poller.expire_first_load_retry_backoff();
            let retry = scope.spawn(|| poller.retry_first_load_on_read());
            let deadline = Instant::now() + Duration::from_secs(5);
            while slow_old.calls() == 0 {
                assert!(Instant::now() < deadline, "retry never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            slow_old.delete();
            server.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/flags/definitions/");
                then.status(200)
                    .json_body(definitions_with_flag("new-flag"));
            });
            assert!(poller.load_flags().is_ok());
            retry.join().unwrap();
        });

        assert!(poller.cache.get_flag("new-flag").is_some());
        assert!(poller.cache.get_flag("old-flag").is_none());
    }

    #[test]
    fn a_read_does_not_retry_the_first_load_while_polling_is_enabled() {
        let (server, config) = definitions_server();
        let failing = failing_definitions_mock(&server);
        let poller = FlagPoller::new(config, FlagCache::new());

        assert!(poller.load_flags().is_err());
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        failing.assert_calls(1);
    }

    #[test]
    fn disabled_polling_logs_one_warning_naming_reload_feature_flags() {
        let mut poller = disabled_polling_poller(poller_config());
        let ((), logs) = crate::client::tests::with_logs(|| poller.start());
        let lines: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("polling is disabled"))
            .collect();
        assert_eq!(lines.len(), 1, "{}", logs);
        assert!(lines[0].contains("WARN"), "{}", lines[0]);
        assert!(lines[0].contains("reload_feature_flags"), "{}", lines[0]);
        assert!(
            logs.contains("flag reads will retry with backoff"),
            "{}",
            logs
        );
        assert!(!logs.contains("will retry on next poll"), "{}", logs);

        let mut polling = FlagPoller::new(poller_config(), FlagCache::new());
        let ((), logs) = crate::client::tests::with_logs(|| polling.start());
        polling.stop();
        assert!(!logs.contains("polling is disabled"), "{}", logs);
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn an_async_read_starts_one_background_retry_of_a_failed_first_load() {
        let (server, config) = definitions_server();
        let failing = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(500).delay(Duration::from_millis(300));
        });
        let mut poller = disabled_polling_async_poller(config);

        let logs = crate::client::tests::CapturedLogs::start();
        poller.start().await;
        let logs = logs.read();
        assert_eq!(logs.matches("polling is disabled").count(), 1, "{}", logs);
        assert!(logs.contains("reload_feature_flags"), "{}", logs);
        assert!(
            logs.contains("flag reads will retry with backoff"),
            "{}",
            logs
        );
        assert!(!logs.contains("will retry on next poll"), "{}", logs);
        failing.assert_calls_async(1).await;

        poller.retry_first_load_on_read();
        tokio::time::sleep(Duration::from_millis(400)).await;
        failing.assert_calls_async(1).await;

        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        poller.retry_first_load_on_read();
        tokio::time::sleep(Duration::from_millis(100)).await;
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        tokio::time::sleep(Duration::from_millis(500)).await;
        failing.assert_calls_async(2).await;
    }

    /// Serve `/flags/definitions/` on the test runtime, delaying the response
    /// to request number `slow_request` (0-based) by `delay` of tokio time,
    /// and record when each request arrives.
    #[cfg(feature = "async-client")]
    async fn slow_definitions_server(
        slow_request: usize,
        delay: Duration,
    ) -> (String, Arc<Mutex<Vec<tokio::time::Instant>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let recorded = arrivals.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..n]);
                        if !request.windows(4).any(|w| w == b"\r\n\r\n") {
                            continue;
                        }
                        request.clear();
                        let index = {
                            let mut arrivals = recorded.lock().unwrap();
                            arrivals.push(tokio::time::Instant::now());
                            arrivals.len() - 1
                        };
                        if index == slow_request {
                            tokio::time::sleep(delay).await;
                        }
                        let body = r#"{"flags":[],"group_type_mapping":{},"cohorts":{}}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if socket.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (host, arrivals)
    }

    #[cfg(feature = "async-client")]
    #[tokio::test(start_paused = true)]
    async fn the_async_poller_waits_a_full_interval_after_a_slow_poll() {
        let poll_interval = MIN_POLL_INTERVAL;
        // Request 0 is the initial load; make the first poll take over three intervals.
        let slow_delay = poll_interval * 3 + Duration::from_secs(2);
        let (api_host, arrivals) = slow_definitions_server(1, slow_delay).await;
        let mut poller = AsyncFlagPoller::new(
            LocalEvaluationConfig {
                api_host,
                poll_interval,
                request_timeout: Duration::from_secs(3600),
                ..poller_config()
            },
            FlagCache::new(),
        );

        poller.start().await;
        // Advance the paused clock by hand: real socket IO would otherwise let
        // it jump straight to the next timer. Each step briefly sleeps in real
        // time so localhost IO completes within a step or two.
        let step = Duration::from_millis(10);
        for _ in 0..(poll_interval * 8).as_millis() / step.as_millis() {
            std::thread::sleep(Duration::from_micros(200));
            tokio::time::advance(step).await;
            tokio::task::yield_now().await;
        }
        poller.stop().await;

        let arrivals = arrivals.lock().unwrap().clone();
        assert!(
            arrivals.len() >= 4,
            "only {} requests: {:?}",
            arrivals.len(),
            arrivals
        );
        // Allow for IO landing some steps late in tokio time; requests sent
        // for missed ticks arrive milliseconds apart.
        let tolerance = poll_interval / 2;
        for pair in arrivals.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap + tolerance >= poll_interval,
                "requests {:?} apart, less than the {:?} interval: {:?}",
                gap,
                poll_interval,
                arrivals
            );
        }
        // The slow poll (request 1) completes `slow_delay` after it arrives; the
        // next poll must wait a full interval after that, not start right away.
        let slow_done = arrivals[1] + slow_delay;
        assert!(
            arrivals[2] + tolerance >= slow_done + poll_interval,
            "the poll after the slow one started {:?} after it completed, less than the {:?} interval: {:?}",
            arrivals[2].saturating_duration_since(slow_done),
            poll_interval,
            arrivals
        );
    }

    #[cfg(feature = "async-client")]
    fn disabled_polling_async_poller(config: LocalEvaluationConfig) -> AsyncFlagPoller {
        AsyncFlagPoller::new(
            LocalEvaluationConfig {
                poll_interval: Duration::ZERO,
                ..config
            },
            FlagCache::new(),
        )
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn stopping_the_async_poller_cancels_a_read_retry_and_its_error_hooks() {
        let (server, config) = definitions_server();
        let failing = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(500).delay(Duration::from_millis(200));
        });
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut poller = disabled_polling_async_poller(config);
        let counter = hook_calls.clone();
        poller.set_on_error(vec![OnErrorHook::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        })]);
        assert!(poller.load_flags().await.is_err());
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

        // A retry with its request in flight publishes nothing after stop.
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        tokio::time::sleep(Duration::from_millis(50)).await;
        failing.assert_calls_async(2).await;
        poller.signal_stop();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn a_read_retry_pending_at_stop_sends_no_request() {
        let (server, config) = definitions_server();
        let failing = failing_definitions_mock(&server);
        let poller = disabled_polling_async_poller(config);
        assert!(poller.load_flags().await.is_err());

        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        poller.signal_stop();
        tokio::time::sleep(Duration::from_millis(200)).await;
        failing.assert_calls_async(1).await;
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn dropping_the_async_poller_sets_its_stop_signal() {
        let poller = disabled_polling_async_poller(poller_config());
        let stop_signal = poller.stop_signal.clone();
        drop(poller);
        assert!(stop_signal.is_set());
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn a_slow_async_read_retry_does_not_overwrite_a_newer_manual_load() {
        let (server, config) = definitions_server();
        let mut failing = failing_definitions_mock(&server);
        let poller = disabled_polling_async_poller(config);
        assert!(poller.load_flags().await.is_err());
        failing.delete();

        let slow_old = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(200)
                .json_body(definitions_with_flag("old-flag"))
                .delay(Duration::from_millis(300));
        });
        poller.expire_first_load_retry_backoff();
        poller.retry_first_load_on_read();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while slow_old.calls_async().await == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "retry never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        slow_old.delete_async().await;
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/flags/definitions/");
            then.status(200)
                .json_body(definitions_with_flag("new-flag"));
        });
        assert!(poller.load_flags().await.is_ok());
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert!(poller.cache.get_flag("new-flag").is_some());
        assert!(poller.cache.get_flag("old-flag").is_none());
    }

    #[test]
    fn a_poller_without_an_http_client_reports_an_error_and_does_not_start() {
        let mut poller = FlagPoller::new(poller_config(), FlagCache::new());
        poller.client = None;

        assert!(matches!(poller.load_flags(), Err(Error::Connection(_))));

        poller.start();
        assert!(poller.thread_handle.is_none());
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn an_async_poller_without_an_http_client_reports_an_error_and_does_not_start() {
        let mut poller = AsyncFlagPoller::new(poller_config(), FlagCache::new());
        poller.client = None;

        assert!(matches!(
            poller.load_flags().await,
            Err(Error::Connection(_))
        ));

        poller.start().await;
        assert!(poller.task_handle.is_none());
        assert!(!poller.is_running().await);
    }

    #[test]
    fn evaluated_details_survive_a_cache_refresh() {
        let cache = FlagCache::new();
        cache.update(definitions(true, json!({"snapshot": "old"}), true));
        let evaluator = LocalEvaluator::new(cache.clone());

        let evaluations = evaluator.evaluate_all_flags_with_details(
            "user-1",
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &KnownAbsentProperties::default(),
            None,
        );
        cache.update(definitions(false, json!({"snapshot": "new"}), false));

        let evaluation = evaluations.get("snapshot-flag").unwrap();
        assert!(matches!(evaluation.result, Ok(FlagValue::Boolean(true))));
        assert_eq!(evaluation.payload, Some(json!({"snapshot": "old"})));
        assert_eq!(evaluation.has_experiment, Some(true));
    }

    mod device_bucketing {
        //! Hashes used below, from `hash_key`:
        //! - rollout of "device-flag": user-1 0.2536, user-2 0.8285,
        //!   device-2 0.1331, device-3 0.7171, fallback-device 0.3211,
        //!   acme 0.7743
        //! - variant of "device-variant-flag": user-1 0.9454, device-1 0.3674
        //! - rollout of "device-parent": user-1 0.4077, device-1 0.6172,
        //!   device-3 0.0894
        use super::*;
        use crate::UnresolvedFlagReason;

        fn evaluator(flags: serde_json::Value) -> LocalEvaluator {
            let definitions: LocalEvaluationResponse = serde_json::from_value(json!({
                "flags": flags,
                "group_type_mapping": {"0": "company", "1": "project"},
                "cohorts": {}
            }))
            .unwrap();
            let cache = FlagCache::new();
            cache.update(definitions);
            LocalEvaluator::new(cache)
        }

        fn rollout_flag(
            bucketing_identifier: serde_json::Value,
            rollout: f64,
        ) -> serde_json::Value {
            json!({
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": bucketing_identifier,
                "filters": {"groups": [{"properties": [], "rollout_percentage": rollout}]}
            })
        }

        struct Inputs<'a> {
            distinct_id: &'a str,
            device_id: Option<&'a str>,
            person_properties: HashMap<String, serde_json::Value>,
            groups: HashMap<String, String>,
            group_properties: HashMap<String, HashMap<String, serde_json::Value>>,
        }

        impl<'a> Inputs<'a> {
            fn new(distinct_id: &'a str, device_id: Option<&'a str>) -> Self {
                Self {
                    distinct_id,
                    device_id,
                    person_properties: HashMap::new(),
                    groups: HashMap::new(),
                    group_properties: HashMap::new(),
                }
            }

            fn device_id_property(mut self, value: &str) -> Self {
                self.person_properties
                    .insert("$device_id".to_string(), json!(value));
                self
            }

            fn company(mut self, key: &str) -> Self {
                self.groups.insert("company".to_string(), key.to_string());
                self.group_properties
                    .insert("company".to_string(), HashMap::new());
                self
            }
        }

        fn evaluate(
            evaluator: &LocalEvaluator,
            key: &str,
            inputs: &Inputs,
        ) -> Result<FlagValue, InconclusiveMatchError> {
            evaluator
                .evaluate_all_flags_with_details(
                    inputs.distinct_id,
                    &inputs.person_properties,
                    &inputs.groups,
                    &inputs.group_properties,
                    &KnownAbsentProperties::default(),
                    inputs.device_id,
                )
                .remove(key)
                .unwrap()
                .result
                .map_err(Into::into)
        }

        #[test]
        fn a_device_bucketed_rollout_hashes_the_device_id() {
            let evaluator = evaluator(json!([rollout_flag(json!("device_id"), 50.0)]));

            let inside = evaluate(
                &evaluator,
                "device-flag",
                &Inputs::new("user-2", Some("device-2")),
            );
            assert!(
                matches!(inside, Ok(FlagValue::Boolean(true))),
                "{:?}",
                inside
            );
            let outside = evaluate(
                &evaluator,
                "device-flag",
                &Inputs::new("user-1", Some("device-3")),
            );
            assert!(
                matches!(outside, Ok(FlagValue::Boolean(false))),
                "{:?}",
                outside
            );
        }

        #[test]
        fn a_device_bucketed_variant_hashes_the_device_id() {
            let evaluator = evaluator(json!([{
                "key": "device-variant-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {
                    "groups": [{"properties": [], "rollout_percentage": 100}],
                    "multivariate": {"variants": [
                        {"key": "control", "rollout_percentage": 50},
                        {"key": "test", "rollout_percentage": 50}
                    ]}
                }
            }]));

            let result = evaluate(
                &evaluator,
                "device-variant-flag",
                &Inputs::new("user-1", Some("device-1")),
            );
            assert!(
                matches!(result, Ok(FlagValue::String(ref v)) if v == "control"),
                "{:?}",
                result
            );
        }

        #[test]
        fn filters_bucketing_identifier_is_read_when_the_top_level_field_is_absent() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "filters": {
                    "bucketing_identifier": "device_id",
                    "groups": [{"properties": [], "rollout_percentage": 50}]
                }
            }]));

            let result = evaluate(
                &evaluator,
                "device-flag",
                &Inputs::new("user-2", Some("device-2")),
            );
            assert!(
                matches!(result, Ok(FlagValue::Boolean(true))),
                "{:?}",
                result
            );
        }

        #[test]
        fn other_bucketing_identifiers_hash_the_distinct_id() {
            for identifier in [json!(null), json!("distinct_id"), json!("device"), json!(7)] {
                let evaluator = evaluator(json!([rollout_flag(identifier.clone(), 50.0)]));

                let result = evaluate(
                    &evaluator,
                    "device-flag",
                    &Inputs::new("user-2", Some("device-2")),
                );
                assert!(
                    matches!(result, Ok(FlagValue::Boolean(false))),
                    "{}: {:?}",
                    identifier,
                    result
                );
            }
        }

        #[test]
        fn a_group_condition_keeps_hashing_the_group_key() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {
                    "aggregation_group_type_index": 0,
                    "groups": [{"properties": [], "rollout_percentage": 50}]
                }
            }]));

            // Both user-1 and device-2 fall inside the rollout; only acme does not.
            let inputs = Inputs::new("user-1", Some("device-2")).company("acme");
            let result = evaluate(&evaluator, "device-flag", &inputs);
            assert!(
                matches!(result, Ok(FlagValue::Boolean(false))),
                "{:?}",
                result
            );
        }

        #[test]
        fn the_device_id_person_property_is_the_fallback() {
            let evaluator = evaluator(json!([rollout_flag(json!("device_id"), 50.0)]));

            let from_property = Inputs::new("user-2", None).device_id_property("fallback-device");
            let result = evaluate(&evaluator, "device-flag", &from_property);
            assert!(
                matches!(result, Ok(FlagValue::Boolean(true))),
                "{:?}",
                result
            );

            let empty_explicit =
                Inputs::new("user-2", Some("")).device_id_property("fallback-device");
            let result = evaluate(&evaluator, "device-flag", &empty_explicit);
            assert!(
                matches!(result, Ok(FlagValue::Boolean(true))),
                "{:?}",
                result
            );

            let explicit_wins =
                Inputs::new("user-1", Some("device-3")).device_id_property("device-2");
            let result = evaluate(&evaluator, "device-flag", &explicit_wins);
            assert!(
                matches!(result, Ok(FlagValue::Boolean(false))),
                "{:?}",
                result
            );
        }

        #[test]
        fn the_public_evaluators_read_the_device_id_person_property() {
            let evaluator = evaluator(json!([rollout_flag(json!("device_id"), 50.0)]));
            let inputs = Inputs::new("user-2", None).device_id_property("fallback-device");

            let full = evaluator.evaluate_flag(
                "device-flag",
                inputs.distinct_id,
                &inputs.person_properties,
                &inputs.groups,
                &inputs.group_properties,
            );
            assert!(
                matches!(full, Ok(Some(FlagValue::Boolean(true)))),
                "{:?}",
                full
            );
            let simple = evaluator.evaluate_flag_simple(
                "device-flag",
                inputs.distinct_id,
                &inputs.person_properties,
                &inputs.groups,
                &inputs.group_properties,
            );
            assert!(
                matches!(simple, Ok(Some(FlagValue::Boolean(true)))),
                "{:?}",
                simple
            );
            let all = evaluator.evaluate_all_flags(
                inputs.distinct_id,
                &inputs.person_properties,
                &inputs.groups,
                &inputs.group_properties,
            );
            assert!(matches!(all["device-flag"], Ok(FlagValue::Boolean(true))));
        }

        #[test]
        fn a_missing_device_id_makes_a_hashed_person_condition_inconclusive() {
            let evaluator = evaluator(json!([rollout_flag(json!("device_id"), 50.0)]));

            for inputs in [
                Inputs::new("user-1", None),
                Inputs::new("user-1", Some("")),
                Inputs::new("user-1", None).device_id_property(""),
            ] {
                let result = evaluate(&evaluator, "device-flag", &inputs);
                assert!(result.is_err(), "{:?}", result);
            }
        }

        #[test]
        fn a_missing_device_id_makes_a_hashed_variant_inconclusive() {
            let evaluator = evaluator(json!([{
                "key": "device-variant-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {
                    "groups": [{"properties": [], "rollout_percentage": 100}],
                    "multivariate": {"variants": [
                        {"key": "control", "rollout_percentage": 50},
                        {"key": "test", "rollout_percentage": 50}
                    ]}
                }
            }]));

            let result = evaluate(
                &evaluator,
                "device-variant-flag",
                &Inputs::new("user-1", None),
            );
            assert!(result.is_err(), "{:?}", result);
        }

        #[test]
        fn a_missing_device_id_reads_the_condition_filters_first() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {"groups": [{
                    "properties": [{"key": "plan", "value": "pro", "operator": "exact", "type": "person"}],
                    "rollout_percentage": 50
                }]}
            }]));

            let mut free = Inputs::new("user-1", None);
            free.person_properties
                .insert("plan".to_string(), json!("free"));
            let excluded = evaluate(&evaluator, "device-flag", &free);
            assert!(
                matches!(excluded, Ok(FlagValue::Boolean(false))),
                "{:?}",
                excluded
            );

            let mut pro = Inputs::new("user-1", None);
            pro.person_properties
                .insert("plan".to_string(), json!("pro"));
            let missing = evaluate(&evaluator, "device-flag", &pro);
            assert!(missing.is_err(), "{:?}", missing);
        }

        fn reason_of(
            evaluator: &LocalEvaluator,
            key: &str,
            inputs: &Inputs,
        ) -> UnresolvedFlagReason {
            evaluator
                .evaluate_all_flags_with_details(
                    inputs.distinct_id,
                    &inputs.person_properties,
                    &inputs.groups,
                    &inputs.group_properties,
                    &KnownAbsentProperties::default(),
                    inputs.device_id,
                )
                .remove(key)
                .unwrap()
                .result
                .unwrap_err()
                .reason
        }

        #[test]
        fn a_missing_device_id_reports_missing_context_unless_a_filter_outranks_it() {
            let flag = |operator: &str| {
                json!({
                    "key": "device-flag",
                    "active": true,
                    "bucketing_identifier": "device_id",
                    "filters": {
                        "groups": [{
                            "properties": [{"key": "plan", "value": "pro", "operator": operator, "type": "person"}],
                            "rollout_percentage": 50
                        }],
                        "holdout": null
                    }
                })
            };
            let mut pro = Inputs::new("user-1", None);
            pro.person_properties
                .insert("plan".to_string(), json!("pro"));

            assert_eq!(
                reason_of(&evaluator(json!([flag("exact")])), "device-flag", &pro),
                UnresolvedFlagReason::MissingContext
            );
            assert_eq!(
                reason_of(
                    &evaluator(json!([flag("operator_from_the_future")])),
                    "device-flag",
                    &pro
                ),
                UnresolvedFlagReason::UnsupportedDefinition
            );

            let holdout = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {
                    "groups": [{"properties": [], "rollout_percentage": 100}],
                    "holdout": {"id": 727, "exclusion_percentage": 20}
                }
            }]));
            assert_eq!(
                reason_of(&holdout, "device-flag", &Inputs::new("user-1", None)),
                UnresolvedFlagReason::MissingContext
            );
        }

        #[test]
        fn a_holdout_missing_its_identity_reports_only_a_higher_precedence_definition_cause() {
            let flag = |filters: serde_json::Value| {
                let mut flag = json!({
                    "key": "device-flag",
                    "active": true,
                    "bucketing_identifier": "device_id",
                    "filters": {
                        "holdout": {"id": 727, "exclusion_percentage": 20},
                        "groups": [{"properties": [], "rollout_percentage": 100}]
                    }
                });
                for (key, value) in filters.as_object().unwrap() {
                    flag["filters"][key] = value.clone();
                }
                flag
            };
            let condition = |property: serde_json::Value| json!({"groups": [{"properties": [property], "rollout_percentage": 100}]});
            let unknown_operator = condition(
                json!({"key": "plan", "value": "pro", "operator": "operator_from_the_future", "type": "person"}),
            );
            let mut pro = Inputs::new("user-1", None);
            pro.person_properties
                .insert("plan".to_string(), json!("pro"));

            assert_eq!(
                reason_of(
                    &evaluator(json!([flag(unknown_operator.clone())])),
                    "device-flag",
                    &pro
                ),
                UnresolvedFlagReason::UnsupportedDefinition
            );

            let unresolved_parent = json!({
                "key": "parent",
                "active": true,
                "ensure_experience_continuity": true,
                "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}
            });
            let depends_on_parent = condition(json!({
                "key": "parent",
                "type": "flag",
                "value": true,
                "operator": "flag_evaluates_to",
                "dependency_chain": ["parent"]
            }));
            // The holdout stops evaluation, so a skipped condition's dependency
            // contributes no cause (sdk-specs: a holdout without its identity
            // skips release-condition causes). Without a holdout to stop at, the
            // dependency's cause is reported.
            let mut with_dependency = flag(depends_on_parent.clone());
            assert_eq!(
                reason_of(
                    &evaluator(json!([with_dependency.clone(), unresolved_parent.clone()])),
                    "device-flag",
                    &pro
                ),
                UnresolvedFlagReason::MissingContext
            );
            with_dependency["filters"]["holdout"]["exclusion_percentage"] = json!(0);
            assert_eq!(
                reason_of(
                    &evaluator(json!([with_dependency, unresolved_parent])),
                    "device-flag",
                    &pro
                ),
                UnresolvedFlagReason::UnresolvedDependency
            );

            // A dependency on a flag with no loaded definition is a definition
            // cause, so it still outranks the missing identity.
            assert_eq!(
                reason_of(
                    &evaluator(json!([flag(depends_on_parent)])),
                    "device-flag",
                    &pro
                ),
                UnresolvedFlagReason::UnsupportedDefinition
            );

            // The definition cause counts even when another filter would rule
            // its condition out, because no filter is evaluated.
            let mut free = Inputs::new("user-1", None);
            free.person_properties
                .insert("plan".to_string(), json!("free"));
            let ruled_out = json!({"groups": [{
                "properties": [
                    {"key": "plan", "value": "pro", "operator": "exact", "type": "person"},
                    {"key": "plan", "value": "pro", "operator": "operator_from_the_future", "type": "person"}
                ],
                "rollout_percentage": 100
            }]});
            assert_eq!(
                reason_of(&evaluator(json!([flag(ruled_out)])), "device-flag", &free),
                UnresolvedFlagReason::UnsupportedDefinition
            );

            // The group-key holdout branch combines the same way. A condition
            // skipped for the missing group key contributes no cause, so this one
            // aggregates on another group type, whose key is passed.
            let mut group_flag = flag(unknown_operator);
            group_flag["bucketing_identifier"] = json!(null);
            group_flag["filters"]["aggregation_group_type_index"] = json!(0);
            group_flag["filters"]["groups"][0]["aggregation_group_type_index"] = json!(1);
            group_flag["filters"]["groups"][0]["properties"][0]["type"] = json!("group");
            let mut project = Inputs::new("user-1", None);
            project
                .groups
                .insert("project".to_string(), "p1".to_string());
            project.group_properties.insert(
                "project".to_string(),
                HashMap::from([("plan".to_string(), json!("pro"))]),
            );
            assert_eq!(
                reason_of(&evaluator(json!([group_flag])), "device-flag", &project),
                UnresolvedFlagReason::UnsupportedDefinition
            );
        }

        #[test]
        fn a_holdout_on_an_unmapped_flag_level_group_type_is_an_unsupported_definition() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "filters": {
                    "aggregation_group_type_index": 5,
                    "holdout": {"id": 727, "exclusion_percentage": 20},
                    "groups": [{"properties": [], "rollout_percentage": 100}]
                }
            }]));

            assert_eq!(
                reason_of(
                    &evaluator,
                    "device-flag",
                    &Inputs::new("user-1", None).company("acme")
                ),
                UnresolvedFlagReason::UnsupportedDefinition
            );
        }

        #[test]
        fn a_full_holdout_without_a_device_id_is_missing_context() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {
                    "groups": [{"properties": [], "rollout_percentage": 100}],
                    "holdout": {"id": 727, "exclusion_percentage": 100}
                }
            }]));

            assert_eq!(
                reason_of(&evaluator, "device-flag", &Inputs::new("user-1", None)),
                UnresolvedFlagReason::MissingContext
            );
        }

        #[test]
        fn a_missing_device_id_makes_every_person_condition_inconclusive() {
            let evaluator = evaluator(json!([
                rollout_flag(json!("device_id"), 100.0),
                {
                    "key": "device-variant-flag",
                    "active": true,
                    "bucketing_identifier": "device_id",
                    "filters": {
                        "groups": [{"properties": [], "rollout_percentage": 100, "variant": "test"}],
                        "multivariate": {"variants": [
                            {"key": "control", "rollout_percentage": 50},
                            {"key": "test", "rollout_percentage": 50}
                        ]}
                    }
                }
            ]));
            let inputs = Inputs::new("user-1", None);

            for key in ["device-flag", "device-variant-flag"] {
                assert_eq!(
                    reason_of(&evaluator, key, &inputs),
                    UnresolvedFlagReason::MissingContext,
                    "{key}"
                );
            }
        }

        #[test]
        fn a_missing_device_id_leaves_a_later_group_condition_to_decide() {
            let evaluator = evaluator(json!([{
                "key": "device-flag",
                "active": true,
                "bucketing_identifier": "device_id",
                "filters": {"groups": [
                    {"properties": [], "rollout_percentage": 50},
                    {"properties": [], "rollout_percentage": 100, "aggregation_group_type_index": 0}
                ]}
            }]));

            let with_group = Inputs::new("user-1", None).company("acme");
            let result = evaluate(&evaluator, "device-flag", &with_group);
            assert!(
                matches!(result, Ok(FlagValue::Boolean(true))),
                "{:?}",
                result
            );

            let without_group = Inputs::new("user-1", None);
            let result = evaluate(&evaluator, "device-flag", &without_group);
            assert!(result.is_err(), "{:?}", result);
        }

        #[test]
        fn a_flag_dependency_uses_the_same_device_id() {
            let evaluator = evaluator(json!([
                {
                    "key": "device-parent",
                    "active": true,
                    "bucketing_identifier": "device_id",
                    "filters": {"groups": [{"properties": [], "rollout_percentage": 50}]}
                },
                {
                    "key": "child",
                    "active": true,
                    "filters": {"groups": [{
                        "properties": [{
                            "key": "device-parent",
                            "type": "flag",
                            "value": true,
                            "operator": "flag_evaluates_to",
                            "dependency_chain": ["device-parent"]
                        }],
                        "rollout_percentage": 100
                    }]}
                }
            ]));

            // device-parent is inside the rollout for user-1 and device-3, not device-1.
            let excluded = evaluate(
                &evaluator,
                "child",
                &Inputs::new("user-1", Some("device-1")),
            );
            assert!(
                matches!(excluded, Ok(FlagValue::Boolean(false))),
                "{:?}",
                excluded
            );
            let from_property = Inputs::new("user-1", None).device_id_property("device-1");
            let excluded = evaluate(&evaluator, "child", &from_property);
            assert!(
                matches!(excluded, Ok(FlagValue::Boolean(false))),
                "{:?}",
                excluded
            );
            let included = evaluate(
                &evaluator,
                "child",
                &Inputs::new("user-1", Some("device-3")),
            );
            assert!(
                matches!(included, Ok(FlagValue::Boolean(true))),
                "{:?}",
                included
            );
            let missing = evaluate(&evaluator, "child", &Inputs::new("user-1", None));
            assert!(missing.is_err(), "{:?}", missing);
        }

        #[test]
        fn the_bucketing_identifier_survives_serialization() {
            let definitions: LocalEvaluationResponse = serde_json::from_value(json!({
                "flags": [rollout_flag(json!("device_id"), 50.0)]
            }))
            .unwrap();
            let round_trip: LocalEvaluationResponse =
                serde_json::from_value(serde_json::to_value(definitions).unwrap()).unwrap();
            let cache = FlagCache::new();
            cache.update(round_trip);
            let evaluator = LocalEvaluator::new(cache);

            let result = evaluate(
                &evaluator,
                "device-flag",
                &Inputs::new("user-2", Some("device-2")),
            );
            assert!(
                matches!(result, Ok(FlagValue::Boolean(true))),
                "{:?}",
                result
            );
        }
    }
}

/// Condition filters read the properties and known-absent keys of their own
/// source, as the flags service routes them in
/// `PropertyContext::resolve_for_filter`.
#[cfg(test)]
mod condition_filter_source_tests {
    use super::*;
    use serde_json::json;

    type Properties = HashMap<String, serde_json::Value>;

    fn props(entries: &[(&str, serde_json::Value)]) -> Properties {
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn keys(entries: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(group_type, keys)| {
                (
                    group_type.to_string(),
                    keys.iter().map(|key| key.to_string()).collect(),
                )
            })
            .collect()
    }

    fn evaluator(
        flags: Vec<serde_json::Value>,
        group_type_mapping: serde_json::Value,
    ) -> LocalEvaluator {
        let response: LocalEvaluationResponse = serde_json::from_value(
            json!({"flags": flags, "group_type_mapping": group_type_mapping, "cohorts": {
                "1": {"type": "AND", "values": [{"key": "plan", "value": "pro", "operator": "exact", "type": "person"}]}
            }}),
        )
        .unwrap();
        let cache = FlagCache::new();
        cache.update(response);
        LocalEvaluator::new(cache)
    }

    #[derive(Default)]
    struct Inputs {
        person_properties: Properties,
        groups: HashMap<String, String>,
        group_properties: HashMap<String, Properties>,
        person_keys_known_absent: Vec<String>,
        group_keys_known_absent: HashMap<String, Vec<String>>,
    }

    /// `None` when the flag is inconclusive.
    fn evaluate(evaluator: &LocalEvaluator, key: &str, inputs: &Inputs) -> Option<FlagValue> {
        let known_absent = KnownAbsentProperties::new(
            Some(&inputs.person_keys_known_absent),
            Some(&inputs.group_keys_known_absent),
        );
        evaluator
            .evaluate_all_flags_with_details(
                "user-1",
                &inputs.person_properties,
                &inputs.groups,
                &inputs.group_properties,
                &known_absent,
                None,
            )
            .remove(key)
            .expect("the flag is defined")
            .result
            .ok()
    }

    /// A `company` flag whose condition filters `project` (index 1) on `tier`.
    fn company_flag_with_a_project_filter(
        operator: &str,
        value: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "key": "project-tier",
            "active": true,
            "filters": {
                "aggregation_group_type_index": 0,
                "groups": [{
                    "properties": [{"key": "tier", "value": value, "operator": operator, "type": "group", "group_type_index": 1}],
                    "rollout_percentage": 100
                }]
            }
        })
    }

    fn company_and_project() -> serde_json::Value {
        json!({"0": "company", "1": "project"})
    }

    fn company_and_project_inputs() -> Inputs {
        Inputs {
            groups: HashMap::from([
                ("company".to_string(), "acme".to_string()),
                ("project".to_string(), "p1".to_string()),
            ]),
            group_properties: HashMap::from([("company".to_string(), Properties::new())]),
            ..Inputs::default()
        }
    }

    #[test]
    fn group_filter_does_not_read_the_condition_groups_known_absent_keys() {
        let evaluator = evaluator(
            vec![company_flag_with_a_project_filter(
                "is_not_set",
                json!(null),
            )],
            company_and_project(),
        );
        let inputs = Inputs {
            group_keys_known_absent: keys(&[("company", &["tier"])]),
            ..company_and_project_inputs()
        };

        assert_eq!(evaluate(&evaluator, "project-tier", &inputs), None);
    }

    #[test]
    fn group_filter_reads_its_own_groups_known_absent_keys() {
        let evaluator = evaluator(
            vec![company_flag_with_a_project_filter(
                "is_not_set",
                json!(null),
            )],
            company_and_project(),
        );
        let inputs = Inputs {
            group_keys_known_absent: keys(&[("project", &["tier"])]),
            ..company_and_project_inputs()
        };

        assert_eq!(
            evaluate(&evaluator, "project-tier", &inputs),
            Some(FlagValue::Boolean(true))
        );
    }

    #[test]
    fn group_filter_reads_its_own_groups_properties() {
        let evaluator = evaluator(
            vec![company_flag_with_a_project_filter("exact", json!("pro"))],
            company_and_project(),
        );
        for (company_tier, project_tier, expected) in
            [("pro", "free", false), ("free", "pro", true)]
        {
            let mut inputs = company_and_project_inputs();
            inputs.group_properties = HashMap::from([
                (
                    "company".to_string(),
                    props(&[("tier", json!(company_tier))]),
                ),
                (
                    "project".to_string(),
                    props(&[("tier", json!(project_tier))]),
                ),
            ]);
            assert_eq!(
                evaluate(&evaluator, "project-tier", &inputs),
                Some(FlagValue::Boolean(expected)),
                "project tier {project_tier}"
            );
        }
    }

    #[test]
    fn group_filter_without_a_usable_key_reads_the_supplied_properties_as_complete() {
        let evaluator = evaluator(
            vec![company_flag_with_a_project_filter(
                "is_not_set",
                json!(null),
            )],
            company_and_project(),
        );
        for project_key in [None, Some("")] {
            for (project_properties, expected) in [
                (None, true),
                (Some(props(&[("name", json!("P1"))])), true),
                (Some(props(&[("tier", json!("pro"))])), false),
            ] {
                let mut inputs = company_and_project_inputs();
                inputs.groups.remove("project");
                if let Some(project_key) = project_key {
                    inputs
                        .groups
                        .insert("project".to_string(), project_key.to_string());
                }
                if let Some(project_properties) = project_properties.clone() {
                    inputs
                        .group_properties
                        .insert("project".to_string(), project_properties);
                }
                assert_eq!(
                    evaluate(&evaluator, "project-tier", &inputs),
                    Some(FlagValue::Boolean(expected)),
                    "project key {project_key:?}, properties {project_properties:?}"
                );
            }
        }
    }

    #[test]
    fn group_filter_without_a_usable_key_still_evaluates_a_flag_dependency() {
        let flag = json!({
            "key": "project-dependent",
            "active": true,
            "filters": {
                "aggregation_group_type_index": 0,
                "groups": [{
                    "properties": [{"key": "parent", "value": true, "operator": "flag_evaluates_to", "type": "flag", "group_type_index": 1}],
                    "rollout_percentage": 100
                }]
            }
        });
        let parent = json!({
            "key": "parent",
            "active": true,
            "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}
        });
        let evaluator = evaluator(vec![flag, parent], company_and_project());
        let mut inputs = company_and_project_inputs();
        inputs.groups.remove("project");

        assert_eq!(
            evaluate(&evaluator, "project-dependent", &inputs),
            Some(FlagValue::Boolean(true))
        );
    }

    #[test]
    fn group_filter_with_an_unmapped_index_needs_no_group_context() {
        let flag = json!({
            "key": "unmapped",
            "active": true,
            "filters": {"groups": [{
                "properties": [{"key": "tier", "operator": "is_not_set", "type": "group", "group_type_index": 3}],
                "rollout_percentage": 100
            }]}
        });
        let evaluator = evaluator(vec![flag], company_and_project());

        assert_eq!(
            evaluate(&evaluator, "unmapped", &Inputs::default()),
            Some(FlagValue::Boolean(true))
        );
        let with_a_group = Inputs {
            groups: HashMap::from([("company".to_string(), "acme".to_string())]),
            ..Inputs::default()
        };
        assert_eq!(
            evaluate(&evaluator, "unmapped", &with_a_group),
            Some(FlagValue::Boolean(false))
        );
        let with_group_properties = Inputs {
            group_properties: HashMap::from([(
                "company".to_string(),
                props(&[("tier", json!("pro"))]),
            )]),
            ..Inputs::default()
        };
        assert_eq!(
            evaluate(&evaluator, "unmapped", &with_group_properties),
            Some(FlagValue::Boolean(false))
        );
    }

    #[test]
    fn group_filter_index_survives_a_definitions_round_trip() {
        let response: LocalEvaluationResponse = serde_json::from_value(json!({
            "flags": [company_flag_with_a_project_filter("is_not_set", json!(null))],
            "group_type_mapping": company_and_project()
        }))
        .unwrap();
        let serialized = serde_json::to_value(&response).unwrap();

        assert_eq!(
            serialized["flags"][0]["filters"]["groups"][0]["properties"][0]["group_type_index"],
            json!(1)
        );
    }

    /// An `organization` flag whose condition holds a person filter on `plan`,
    /// at the top or as a cohort leaf.
    fn organization_flag_with_a_person_filter(filter: serde_json::Value) -> serde_json::Value {
        json!({
            "key": "org-pro",
            "active": true,
            "filters": {
                "aggregation_group_type_index": 0,
                "groups": [{"properties": [filter], "rollout_percentage": 100}]
            }
        })
    }

    fn person_plan_pro() -> serde_json::Value {
        json!({"key": "plan", "value": "pro", "operator": "exact", "type": "person"})
    }

    fn person_in_cohort() -> serde_json::Value {
        json!({"key": "id", "value": 1, "operator": "in", "type": "cohort"})
    }

    fn free_person_in_a_pro_organization() -> Inputs {
        Inputs {
            person_properties: props(&[("plan", json!("free"))]),
            groups: HashMap::from([("organization".to_string(), "org-1".to_string())]),
            group_properties: HashMap::from([(
                "organization".to_string(),
                props(&[("plan", json!("pro"))]),
            )]),
            ..Inputs::default()
        }
    }

    #[test]
    fn person_filter_in_a_group_condition_reads_person_properties() {
        for filter in [person_plan_pro(), person_in_cohort()] {
            let evaluator = evaluator(
                vec![
                    organization_flag_with_a_person_filter(filter.clone()),
                    json!({
                        "key": "dependent",
                        "active": true,
                        "filters": {"groups": [{
                            "properties": [{"key": "org-pro", "value": true, "operator": "flag_evaluates_to", "type": "flag"}],
                            "rollout_percentage": 100
                        }]}
                    }),
                ],
                json!({"0": "organization"}),
            );
            for (person_plan, expected) in [("free", false), ("pro", true)] {
                let mut inputs = free_person_in_a_pro_organization();
                inputs.person_properties = props(&[("plan", json!(person_plan))]);
                for key in ["org-pro", "dependent"] {
                    assert_eq!(
                        evaluate(&evaluator, key, &inputs),
                        Some(FlagValue::Boolean(expected)),
                        "{key}, person plan {person_plan}, filter {filter}"
                    );
                }
                let direct = evaluator
                    .evaluate_flag(
                        "org-pro",
                        "user-1",
                        &inputs.person_properties,
                        &inputs.groups,
                        &inputs.group_properties,
                    )
                    .ok()
                    .flatten();
                assert_eq!(
                    direct,
                    Some(FlagValue::Boolean(expected)),
                    "evaluate_flag, person plan {person_plan}, filter {filter}"
                );
            }
        }
    }

    #[test]
    fn person_filter_in_a_group_condition_reads_the_person_known_absent_keys() {
        let filter = json!({"key": "plan", "operator": "is_not_set", "type": "person"});
        let mut cohort_flag = organization_flag_with_a_person_filter(person_in_cohort());
        cohort_flag["key"] = json!("org-cohort");
        let response: LocalEvaluationResponse = serde_json::from_value(json!({
            "flags": [organization_flag_with_a_person_filter(filter.clone()), cohort_flag],
            "group_type_mapping": {"0": "organization"},
            "cohorts": {"1": {"type": "AND", "values": [filter]}}
        }))
        .unwrap();
        let cache = FlagCache::new();
        cache.update(response);
        let evaluator = LocalEvaluator::new(cache);
        let inputs = Inputs {
            person_properties: Properties::new(),
            person_keys_known_absent: vec!["plan".to_string()],
            ..free_person_in_a_pro_organization()
        };

        for key in ["org-pro", "org-cohort"] {
            assert_eq!(
                evaluate(&evaluator, key, &inputs),
                Some(FlagValue::Boolean(true)),
                "{key}"
            );
        }
    }

    #[test]
    fn group_filter_and_group_cohort_leaf_in_a_group_condition_read_the_group() {
        let filter = json!({"key": "plan", "value": "pro", "operator": "exact", "type": "group"});
        let mut cohort_flag = organization_flag_with_a_person_filter(person_in_cohort());
        cohort_flag["key"] = json!("org-cohort");
        let response: LocalEvaluationResponse = serde_json::from_value(json!({
            "flags": [organization_flag_with_a_person_filter(filter.clone()), cohort_flag],
            "group_type_mapping": {"0": "organization"},
            "cohorts": {"1": {"type": "AND", "values": [filter]}}
        }))
        .unwrap();
        let cache = FlagCache::new();
        cache.update(response);
        let evaluator = LocalEvaluator::new(cache);

        for key in ["org-pro", "org-cohort"] {
            assert_eq!(
                evaluate(&evaluator, key, &free_person_in_a_pro_organization()),
                Some(FlagValue::Boolean(true)),
                "{key}"
            );
        }
    }
}
