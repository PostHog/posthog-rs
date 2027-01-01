use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use crate::client::BeforeSendHook;
use crate::client::CaptureDefaults;
use crate::client::ClientOptions;
use crate::client::FlagsFailure;
use crate::client::OnErrorHook;
use crate::client::PostHogError;
use crate::feature_flag_evaluations::{
    EvaluateFlagsOptions, EvaluatedFlagRecord, FeatureFlagEvaluations, FeatureFlagEvaluationsHost,
    FlagCalledEventParams,
};
use crate::feature_flags::{
    FeatureFlagsResponse, FlagDetail, FlagMetadata, FlagValue, KnownAbsentProperties,
    UnresolvedFlagReason,
};
use crate::flag_record::{FlagRecord, UntypedFlagsLog};
use crate::local_evaluation::LocalEvaluator;
use crate::Error;
use crate::Event;
use tracing::{debug, error, warn};

use super::transport::TransportHandle;
use super::SdkIdentity;
use crate::constants::{LIB_PROP, LIB_VERSION_PART_PROPS, LIB_VERSION_PROP};
use crate::event::names_a_library;

/// Cap on the number of `distinct_id` entries in the `$feature_flag_called`
/// dedup cache. On overflow the entire map is reset (matches the JS SDK).
const MAX_FLAG_CALLED_CACHE_SIZE: usize = 50_000;

type FlagEventDedupCache = Mutex<HashMap<String, HashSet<String>>>;

struct RuntimeContext {
    os: String,
    os_version: String,
}

static RUNTIME_CONTEXT: OnceLock<RuntimeContext> = OnceLock::new();

fn runtime_context() -> &'static RuntimeContext {
    RUNTIME_CONTEXT.get_or_init(|| {
        let info = os_info::get();
        RuntimeContext {
            os: info.os_type().to_string(),
            os_version: info.version().to_string(),
        }
    })
}

fn apply_runtime_context(event: &mut Event) {
    let context = runtime_context();
    event.insert_prop_default("$os", serde_json::Value::String(context.os.clone()));
    event.insert_prop_default(
        "$os_version",
        serde_json::Value::String(context.os_version.clone()),
    );
}

/// A version as `[major, minor, patch]`, for the
/// `$lib_version__major/minor/patch` properties. `None` if it doesn't parse.
fn lib_version_parts(version: &str) -> Option<[u64; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse().ok());
    let parsed = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(parsed)
}

/// Fills `$lib` and `$lib_version` and their `__major/minor/patch` parts
/// with the identity the `posthog-sdk-info` header names, after every other
/// layer and before the hooks. The parts are written whenever the SDK writes
/// `$lib_version`, and only then, so they always match it.
fn apply_sdk_identity(event: &mut Event, identity: &SdkIdentity) {
    if !fill_sdk_identity(event, &identity.name, &identity.version) {
        return;
    }
    if let Some(parts) = lib_version_parts(&identity.version) {
        for (key, part) in LIB_VERSION_PART_PROPS.iter().zip(parts.iter()) {
            event.set_prop(*key, (*part).into());
        }
    }
}

/// Fills `$lib` and `$lib_version` as a pair. Only a non-empty string counts
/// as set.
///
/// - No `$lib`: both get the SDK's values, replacing a lone `$lib_version`.
/// - `$lib` is the SDK's name with no `$lib_version`: the version is filled.
/// - Any other `$lib`: both are left as they are, so another library's name
///   never gets this SDK's version.
///
/// Returns whether the version was written.
pub(super) fn fill_sdk_identity(event: &mut Event, name: &str, version: &str) -> bool {
    let properties = event.properties();
    let lib = properties.get(LIB_PROP);
    let fill_lib = !names_a_library(lib);
    if !fill_lib
        && (lib.and_then(serde_json::Value::as_str) != Some(name)
            || names_a_library(properties.get(LIB_VERSION_PROP)))
    {
        return false;
    }
    if fill_lib {
        event.set_prop(LIB_PROP, name.into());
    }
    event.set_prop(LIB_VERSION_PROP, version.into());
    true
}

fn flag_event_dedup_cache() -> FlagEventDedupCache {
    Mutex::new(HashMap::new())
}

/// Runtime-neutral host for deduplicating and enqueueing
/// `$feature_flag_called` events. Each client lazily constructs its own host so
/// snapshots from that client share one dedup cache without sharing across
/// clients.
pub(super) struct FlagEventHost {
    transport: Option<Arc<TransportHandle>>,
    dedup_cache: FlagEventDedupCache,
}

impl FlagEventHost {
    pub(super) fn new(transport: Option<Arc<TransportHandle>>) -> Self {
        Self {
            transport,
            dedup_cache: flag_event_dedup_cache(),
        }
    }
}

impl FeatureFlagEvaluationsHost for FlagEventHost {
    fn capture_flag_called_event_if_needed(&self, params: FlagCalledEventParams) {
        let dedup_key = build_dedup_key(&params.key, params.response.as_ref(), &params.groups);
        if already_reported(&self.dedup_cache, &params.distinct_id, &dedup_key) {
            return;
        }

        if let (Some(transport), Some(event)) = (&self.transport, flag_called_event(params)) {
            transport.enqueue(event);
        }
    }

    fn log_warning(&self, message: &str) {
        // Surface filter-helper misuse via tracing — users can silence these
        // with their tracing-subscriber level filter (e.g. `posthog=error`).
        warn!("{message}");
    }
}

/// Fill the configured super properties and options where the event and the
/// request context left them unset. An identify-style event already has its
/// `process_person_profile` from [`Event::apply_identify_style_person_default`],
/// unless the SDK generated its distinct ID.
fn apply_super_defaults(event: &mut Event, defaults: &CaptureDefaults) {
    for (key, value) in defaults.super_properties.iter() {
        event.insert_prop_default(key.clone(), value.clone());
    }
    for (key, value) in defaults.super_options.iter() {
        event.insert_option_default(key.clone(), value.clone());
    }
}

fn apply_capture_defaults(event: &mut Event, defaults: &CaptureDefaults) {
    event.fill_personless_default();
    if defaults.disable_geoip {
        event.insert_prop_default("$geoip_disable", serde_json::Value::Bool(true));
    }
    if defaults.is_server {
        event.insert_prop_default("$is_server", serde_json::Value::Bool(true));
    }
}

pub(super) fn preprocess_capture_event(
    mut event: Event,
    defaults: &CaptureDefaults,
    hooks: &[BeforeSendHook],
) -> Option<Event> {
    // Queued events already have a uuid from enqueue; this covers immediate sends.
    event.ensure_uuid();
    // SDK values fill only keys the caller left unset, and go in before the
    // hooks so `before_send` sees them and can change or remove them.
    // Configured values fill first so they win over the SDK's own values.
    apply_super_defaults(&mut event, defaults);
    apply_runtime_context(&mut event);
    apply_capture_defaults(&mut event, defaults);
    event.merge_groups_into_properties();
    // After every other fill, so the pair rule sees the final `$lib`.
    apply_sdk_identity(&mut event, &defaults.identity);
    // Trims after every SDK fill and before the hooks, so properties a hook
    // adds to a minimized `$feature_flag_called` event are sent.
    event.apply_minimal_flag_called_allowlist();
    event.remove_shadowed_legacy_person_property();
    apply_before_send_hooks(hooks, event)
}

pub(super) fn apply_before_send_hooks(hooks: &[BeforeSendHook], event: Event) -> Option<Event> {
    let mut current = Some(event);

    for hook in hooks {
        let event = current.take().expect("event is present between hooks");
        // The hook takes the event, so keep its name for the panic log line.
        let name = event.event_name().to_string();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook.apply(event))) {
            Ok(Some(next)) => current = Some(next),
            Ok(None) => return None,
            Err(_) => {
                // Never log the panic payload: it can hold the values the hook was redacting.
                error!("panic in PostHog before_send hook for event {name:?}; dropping event");
                return None;
            }
        }
    }

    current
}

/// Invoke each `on_error` hook with the failure, catching panics so a
/// misbehaving hook can't wedge the caller (the transport worker, a flags
/// request, or the poller). No-op when no hooks are registered, keeping the
/// common (hookless) failure path allocation-free.
pub(crate) fn apply_on_error_hooks(hooks: &[OnErrorHook], failure: &PostHogError<'_>) {
    if hooks.is_empty() {
        return;
    }
    for hook in hooks {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook.apply(failure))).is_err() {
            error!("panic in PostHog on_error hook; ignoring");
        }
    }
}

/// Report persistence errors without putting backend paths or payloads in logs.
#[cfg(feature = "stateful")]
pub(super) fn report_storage_error(
    hooks: &[OnErrorHook],
    operation: super::StorageOperation,
    error: &std::io::Error,
) {
    if hooks.is_empty() {
        tracing::warn!(?operation, kind = ?error.kind(), "posthog-rs: storage operation failed");
    } else {
        let error = super::StorageError::from_io(error);
        apply_on_error_hooks(
            hooks,
            &PostHogError::Storage(super::StorageFailure {
                operation,
                error: &error,
            }),
        );
    }
}

/// Fire the `on_error` hooks for a failed `/flags` request. Each failed request
/// reports exactly once, from the leaf that finalizes the [`Error`], so a caller
/// that degrades gracefully (e.g. [`Client::evaluate_flags`](crate::Client::evaluate_flags)
/// falling back to local results) still surfaces the failure. No-op when no
/// hooks are registered.
pub(crate) fn report_flags_error(
    hooks: &[OnErrorHook],
    endpoint: &str,
    distinct_id: Option<&str>,
    status: Option<u16>,
    body: Option<&str>,
    error: &Error,
) {
    if hooks.is_empty() {
        return;
    }
    let failure = PostHogError::FeatureFlags(FlagsFailure {
        error,
        endpoint,
        distinct_id,
        status,
        body,
    });
    apply_on_error_hooks(hooks, &failure);
}

/// Returns `true` when the helper has already shipped this
/// `(distinct_id, key, response)` combination and the caller should skip.
fn already_reported(cache: &FlagEventDedupCache, distinct_id: &str, dedup_key: &str) -> bool {
    let mut cache = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(seen) = cache.get(distinct_id) {
        if seen.contains(dedup_key) {
            return true;
        }
    }
    if cache.len() >= MAX_FLAG_CALLED_CACHE_SIZE {
        cache.clear();
    }
    cache
        .entry(distinct_id.to_string())
        .or_default()
        .insert(dedup_key.to_string());
    false
}

fn build_dedup_key(
    flag_key: &str,
    response: Option<&FlagValue>,
    groups: &HashMap<String, String>,
) -> String {
    let response_repr = match response {
        Some(FlagValue::Boolean(true)) => "true".to_string(),
        Some(FlagValue::Boolean(false)) => "false".to_string(),
        Some(FlagValue::String(s)) => s.clone(),
        None => "::null::".to_string(),
    };
    if groups.is_empty() {
        format!("{flag_key}_{response_repr}")
    } else {
        // Canonicalize so two equal group maps with different insertion orders
        // produce the same dedup key — necessary for group-scoped flags to fire
        // exactly once per distinct group context.
        let mut sorted: Vec<(&String, &String)> = groups.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        let groups_repr: String = sorted
            .iter()
            .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
            .collect::<Vec<_>>()
            .join(";");
        format!("{flag_key}_{response_repr}_{groups_repr}")
    }
}

fn pct(s: &str) -> String {
    s.replace('%', "%25")
        .replace('=', "%3D")
        .replace(';', "%3B")
}

fn flag_called_event(params: FlagCalledEventParams) -> Option<Event> {
    let mut event = Event::new("$feature_flag_called".to_string(), params.distinct_id);
    if params.minimal {
        // Marks the event so the capture pipeline trims it to the minimal
        // allowlist after system context and SDK metadata are stamped on.
        event.mark_minimal_flag_called();
    }
    for (k, v) in params.properties {
        if event.insert_prop(k, v).is_err() {
            return None;
        }
    }
    for (group_name, group_id) in &params.groups {
        event.add_group(group_name, group_id);
    }
    // A per-call value is the event's own, so it fills before the context. The client
    // defaults fill later, in `preprocess_capture_event`, under the super properties.
    if let Some(disable_geoip) = params.disable_geoip {
        event.insert_prop_default("$geoip_disable", serde_json::Value::Bool(disable_geoip));
    }
    params.context.apply_to_event(&mut event);
    Some(event)
}

/// Normalised view of a detailed `/flags` response surfacing the per-flag detail
/// shape needed by the snapshot path.
pub(super) struct DetailedFlagsResponse {
    pub(super) flags: HashMap<String, FlagDetail>,
    pub(super) request_id: Option<String>,
    pub(super) errors_while_computing_flags: bool,
    pub(super) quota_limited: bool,
    /// The `minimalFlagCalledEvents` gate as reported by this `/flags`
    /// response. Pinned here so it travels with the flags it evaluated, rather
    /// than being re-read from shared state when an event is later captured.
    pub(super) minimal_flag_called_events: bool,
}

impl DetailedFlagsResponse {
    /// Logs a response without typed values, and reports one flag whose record
    /// could not be read. Neither fails the response.
    pub(super) fn report_problems(
        &self,
        untyped_log: &UntypedFlagsLog,
        hooks: &[OnErrorHook],
        endpoint: &str,
        distinct_id: &str,
        status: u16,
    ) {
        let mut flags = self.flags.values();
        untyped_log.note(flags.any(|flag| FlagRecord::is_untyped(flag.record.as_ref())));
        let unreadable = self
            .flags
            .iter()
            .find_map(|(key, flag)| Some((key, flag.unreadable_field()?)));
        if let Some((key, field)) = unreadable {
            let error = Error::Serialization(format!(
                "Failed to read the record of feature flag {key:?}: {field} has the wrong type"
            ));
            report_flags_error(
                hooks,
                endpoint,
                Some(distinct_id),
                Some(status),
                None,
                &error,
            );
        }
    }
}

pub(super) fn extract_flag_details(response: FeatureFlagsResponse) -> DetailedFlagsResponse {
    match response {
        FeatureFlagsResponse::V2 {
            flags,
            request_id,
            errors_while_computing_flags,
            quota_limited,
            minimal_flag_called_events,
        } => DetailedFlagsResponse {
            flags,
            request_id,
            errors_while_computing_flags,
            quota_limited,
            minimal_flag_called_events,
        },
        FeatureFlagsResponse::Legacy {
            feature_flags,
            feature_flag_payloads,
            errors,
        } => {
            let mut flags = HashMap::new();
            for (key, value) in feature_flags {
                let (enabled, variant) = match value {
                    FlagValue::Boolean(b) => (b, None),
                    FlagValue::String(s) => (true, Some(s)),
                };
                let payload = feature_flag_payloads.get(&key).cloned();
                flags.insert(
                    key.clone(),
                    FlagDetail {
                        key,
                        enabled,
                        variant,
                        reason: None,
                        metadata: payload.map(|payload| FlagMetadata {
                            id: 0,
                            version: 0,
                            description: None,
                            payload: Some(payload),
                            has_experiment: None,
                        }),
                        record: None,
                    },
                );
            }
            DetailedFlagsResponse {
                flags,
                request_id: None,
                errors_while_computing_flags: errors.is_some_and(|e| !e.is_empty()),
                quota_limited: false,
                // The legacy response shape carries no minimization gate, so it
                // fails safe to the full event shape.
                minimal_flag_called_events: false,
            }
        }
    }
}

/// The flags service rejects a known-absent key list longer than this, counting
/// duplicates, and per group type for group keys.
const MAX_KNOWN_ABSENT_KEYS: usize = 1000;

/// Rejects known-absent key lists the flags service would reject, so the caller
/// gets a local error instead of a failed `/flags` request.
pub(super) fn validate_known_absent_keys(options: &EvaluateFlagsOptions) -> Result<(), Error> {
    if options
        .person_property_keys_known_absent
        .as_ref()
        .is_some_and(|keys| keys.len() > MAX_KNOWN_ABSENT_KEYS)
    {
        return Err(Error::InvalidArgument(format!(
            "person_property_keys_known_absent allows at most {MAX_KNOWN_ABSENT_KEYS} keys"
        )));
    }
    if let Some((group_type, _)) = options
        .group_property_keys_known_absent
        .iter()
        .flatten()
        .find(|(_, keys)| keys.len() > MAX_KNOWN_ABSENT_KEYS)
    {
        return Err(Error::InvalidArgument(format!(
            "group_property_keys_known_absent allows at most {MAX_KNOWN_ABSENT_KEYS} keys per group type, and group type {group_type:?} has more"
        )));
    }
    Ok(())
}

/// Adds the caller's known-absent keys to a `/flags` request body, leaving out
/// a field or group type the caller didn't provide or left empty.
pub(super) fn add_known_absent_keys(
    payload: &mut serde_json::Value,
    options: &EvaluateFlagsOptions,
) {
    if let Some(keys) = options
        .person_property_keys_known_absent
        .as_ref()
        .filter(|keys| !keys.is_empty())
    {
        payload["person_property_keys_known_absent"] = serde_json::json!(keys);
    }
    let groups: HashMap<&String, &Vec<String>> = options
        .group_property_keys_known_absent
        .iter()
        .flatten()
        .filter(|(_, keys)| !keys.is_empty())
        .collect();
    if !groups.is_empty() {
        payload["group_property_keys_known_absent"] = serde_json::json!(groups);
    }
}

/// Shared policy for combining local and remote flag evaluations. The clients
/// retain their concrete HTTP and async/blocking boundaries; this state owns
/// only the runtime-neutral decisions on whether to fetch and how to merge.
pub(super) struct EvaluationState {
    distinct_id: String,
    options: EvaluateFlagsOptions,
    records: HashMap<String, EvaluatedFlagRecord>,
    unresolved: HashMap<String, UnresolvedFlagReason>,
    request_id: Option<String>,
    errors_while_computing: bool,
    quota_limited: bool,
}

impl EvaluationState {
    pub(super) fn new(
        distinct_id: String,
        mut options: EvaluateFlagsOptions,
        local_evaluator: Option<&LocalEvaluator>,
    ) -> Self {
        options.groups.get_or_insert_with(HashMap::new);
        options.group_properties.get_or_insert_with(HashMap::new);

        let mut state = Self {
            distinct_id,
            options,
            records: HashMap::new(),
            unresolved: HashMap::new(),
            request_id: None,
            errors_while_computing: false,
            quota_limited: false,
        };
        state.evaluate_locally(local_evaluator);
        state
    }

    fn evaluate_locally(&mut self, local_evaluator: Option<&LocalEvaluator>) {
        let Some(evaluator) = local_evaluator else {
            return;
        };

        let mut person_properties = self.options.person_properties.clone().unwrap_or_default();
        person_properties
            .entry("distinct_id".to_string())
            .or_insert_with(|| serde_json::json!(self.distinct_id.clone()));
        let groups = self.options.groups.clone().unwrap_or_default();
        let group_properties = self.options.group_properties.clone().unwrap_or_default();
        let known_absent = KnownAbsentProperties::new(
            self.options.person_property_keys_known_absent.as_ref(),
            self.options.group_property_keys_known_absent.as_ref(),
        );
        let local_results = evaluator.evaluate_all_flags_with_details(
            &self.distinct_id,
            &person_properties,
            &groups,
            &group_properties,
            &known_absent,
            self.options.device_id.as_deref(),
        );

        // Pin the gate from the definitions snapshot that produced each local
        // result rather than re-reading shared state when an event is captured.
        let minimal_flag_called_events = evaluator.cache().minimal_flag_called_events();
        for (key, result) in local_results {
            if self
                .options
                .flag_keys
                .as_ref()
                .is_some_and(|filter| !filter.iter().any(|candidate| candidate == &key))
            {
                continue;
            }
            match result.result {
                Ok(value) => {
                    self.records.insert(
                        key,
                        local_record(
                            value,
                            result.payload,
                            result.has_experiment,
                            minimal_flag_called_events,
                        ),
                    );
                }
                Err(error) => {
                    self.unresolved.insert(key, error.reason);
                }
            }
        }
    }

    /// Without an explicit key filter, local definitions cannot prove that they
    /// contain every project flag, so remote discovery remains necessary.
    pub(super) fn should_fetch_remote(&self, local_evaluation_only: bool) -> bool {
        let local_covers_request = self
            .options
            .flag_keys
            .as_ref()
            .is_some_and(|keys| keys.iter().all(|key| self.records.contains_key(key)));

        !self.options.only_evaluate_locally && !local_evaluation_only && !local_covers_request
    }

    pub(super) fn distinct_id(&self) -> &str {
        &self.distinct_id
    }

    pub(super) fn options(&self) -> &EvaluateFlagsOptions {
        &self.options
    }

    #[cfg_attr(not(feature = "async-client"), allow(dead_code))]
    pub(super) fn apply_remote_result(
        &mut self,
        result: Result<DetailedFlagsResponse, Error>,
    ) -> Result<(), Error> {
        match self.record_remote_result(result) {
            // Unresolved flags carry reasons the caller can read, so the
            // snapshot is still returned.
            Some(error) if self.records.is_empty() && self.unresolved.is_empty() => Err(error),
            _ => Ok(()),
        }
    }

    /// Applies the `/flags` result and returns its error, if any. A failure
    /// always leaves a usable state, marked with `errors_while_computing`, so its
    /// `$feature_flag_called` events report the failure.
    /// [`Self::apply_remote_result`] instead turns a failure into an error when
    /// local evaluation left neither a value nor an unresolved flag.
    pub(super) fn record_remote_result(
        &mut self,
        result: Result<DetailedFlagsResponse, Error>,
    ) -> Option<Error> {
        match result {
            Ok(response) => {
                self.request_id = response.request_id;
                self.errors_while_computing = response.errors_while_computing_flags;
                self.quota_limited = response.quota_limited;
                if response.quota_limited {
                    warn!(
                        "/flags reports the project's feature flag quota is spent; \
                         remote flags are not evaluated until it resets"
                    );
                }
                let minimal_flag_called_events = response.minimal_flag_called_events;
                for (key, detail) in response.flags {
                    // An unreadable record has no value to fill the gap with.
                    if detail.unreadable_field().is_some() && self.unresolved.contains_key(&key) {
                        continue;
                    }
                    // A successful local evaluation is authoritative. Remote
                    // evaluation only fills flags that local evaluation could
                    // not resolve.
                    self.records.entry(key).or_insert_with(|| {
                        remote_record_from_detail(detail, minimal_flag_called_events)
                    });
                }
                None
            }
            Err(error) => {
                debug!(
                    error = error.to_string(),
                    local_count = self.records.len(),
                    unresolved_count = self.unresolved.len(),
                    "/flags fetch failed; returning snapshot from local results only"
                );
                self.errors_while_computing = true;
                Some(error)
            }
        }
    }

    pub(super) fn into_evaluations(
        self,
        host: Arc<dyn FeatureFlagEvaluationsHost>,
    ) -> FeatureFlagEvaluations {
        FeatureFlagEvaluations::new(
            host,
            self.distinct_id,
            self.records,
            self.options.groups.unwrap_or_default(),
            self.options.disable_geoip,
            self.request_id,
            None,
            self.errors_while_computing,
            self.quota_limited,
        )
        .with_unresolved(self.unresolved)
    }
}

fn local_record(
    value: FlagValue,
    payload: Option<serde_json::Value>,
    has_experiment: Option<bool>,
    minimal_flag_called_events: bool,
) -> EvaluatedFlagRecord {
    let (enabled, variant) = match value {
        FlagValue::Boolean(b) => (b, None),
        FlagValue::String(s) => (true, Some(s)),
    };
    EvaluatedFlagRecord {
        enabled,
        variant,
        // The definitions manifest stores payloads the same way `/flags`
        // returns them, so they go through the same normalisation.
        payload: payload.map(normalize_payload),
        id: None,
        version: None,
        reason: Some("Evaluated locally".to_string()),
        locally_evaluated: true,
        has_experiment,
        minimal_flag_called_events,
        unreadable: false,
        record: None,
    }
}

pub(super) fn remote_record_from_detail(
    detail: FlagDetail,
    minimal_flag_called_events: bool,
) -> EvaluatedFlagRecord {
    let unreadable = detail.unreadable_field().is_some();
    let metadata = detail.metadata;
    let reason = detail
        .reason
        .and_then(|r| r.description.or(Some(r.code)))
        .filter(|s| !s.is_empty());
    // The public metadata reads an absent ID or version as 0; the record doesn't.
    let record = detail.record;
    let id = record.as_ref().and_then(|record| record.id);
    let version = record.as_ref().and_then(|record| record.version);
    let has_experiment = metadata.as_ref().and_then(|m| m.has_experiment);
    let payload = metadata.and_then(|m| m.payload).map(normalize_payload);
    EvaluatedFlagRecord {
        enabled: detail.enabled,
        variant: detail.variant,
        payload,
        id,
        version,
        reason,
        locally_evaluated: false,
        has_experiment,
        minimal_flag_called_events,
        unreadable,
        record,
    }
}

/// `metadata.payload` from `/flags` is sometimes a JSON-encoded string
/// (e.g. `"{\"color\":\"blue\"}"`) rather than already-parsed JSON. Try to
/// parse a `String` payload as JSON and fall back to the raw string on
/// failure so users can branch on a uniform [`serde_json::Value`].
pub(super) fn normalize_payload(payload: serde_json::Value) -> serde_json::Value {
    match payload {
        serde_json::Value::String(raw) => {
            serde_json::from_str(&raw).unwrap_or(serde_json::Value::String(raw))
        }
        other => other,
    }
}

/// Disable the client when HTTP initialization fails, for example when the
/// system has no CA certificates.
pub(super) fn http_client_or_disable<C, E: std::fmt::Debug>(
    result: Result<C, E>,
    options: &mut ClientOptions,
) -> Option<C> {
    match result {
        Ok(client) => Some(client),
        Err(err) => {
            // Debug includes the underlying builder error.
            warn!("Failed to build HTTP client ({err:?}); disabling PostHog client");
            options.disabled = true;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn groups(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn defaults(disable_geoip: bool, is_server: bool) -> CaptureDefaults {
        CaptureDefaults {
            super_properties: Default::default(),
            super_options: Default::default(),
            disable_geoip,
            is_server,
            identity: SdkIdentity::DEFAULT,
        }
    }

    fn local_evaluator() -> LocalEvaluator {
        use crate::feature_flags::{FeatureFlag, FeatureFlagCondition, FeatureFlagFilters};
        use crate::local_evaluation::{FlagCache, LocalEvaluationResponse};

        let flag = |key: &str| FeatureFlag {
            key: key.to_string(),
            active: true,
            has_experiment: Some(false),
            filters: FeatureFlagFilters {
                groups: vec![FeatureFlagCondition {
                    properties: Vec::new(),
                    rollout_percentage: Some(100.0),
                    variant: None,
                    aggregation_group_type_index: None,
                }],
                multivariate: None,
                payloads: HashMap::new(),
                aggregation_group_type_index: None,
                early_exit: false,
            },
        };

        let cache = FlagCache::new();
        cache.update(LocalEvaluationResponse {
            property_matching_version: 1,
            flags: vec![flag("local"), flag("filtered-out")],
            group_type_mapping: HashMap::new(),
            cohorts: HashMap::new(),
            minimal_flag_called_events: true,
            ..LocalEvaluationResponse::new(vec![])
        });
        LocalEvaluator::new(cache)
    }

    fn remote_detail(key: &str, enabled: bool, id: u64) -> FlagDetail {
        FlagDetail {
            key: key.to_string(),
            enabled,
            variant: None,
            reason: Some(crate::feature_flags::FlagReason {
                code: "condition_match".to_string(),
                condition_index: Some(0),
                description: Some("Matched remotely".to_string()),
            }),
            metadata: Some(FlagMetadata {
                id,
                version: 7,
                description: None,
                payload: Some(json!({"source": "remote"})),
                has_experiment: Some(true),
            }),
            record: Some(Arc::new(FlagRecord {
                id: Some(id),
                version: Some(7),
                ..FlagRecord::default()
            })),
        }
    }

    #[test]
    fn evaluation_state_filters_local_results_and_preserves_local_wins_merge_metadata() {
        let evaluator = local_evaluator();
        let options = EvaluateFlagsOptions {
            flag_keys: Some(vec!["local".to_string(), "remote".to_string()]),
            groups: Some(groups(&[("organization", "org-a")])),
            ..Default::default()
        };

        let mut state = EvaluationState::new("user-1".to_string(), options, Some(&evaluator));
        assert_eq!(state.records.len(), 1);
        assert!(state.records.contains_key("local"));
        assert!(!state.records.contains_key("filtered-out"));
        assert!(state.should_fetch_remote(false));

        let local_before_merge = &state.records["local"];
        assert!(local_before_merge.enabled);
        assert!(local_before_merge.locally_evaluated);
        assert!(local_before_merge.minimal_flag_called_events);

        let response = DetailedFlagsResponse {
            flags: HashMap::from([
                ("local".to_string(), remote_detail("local", false, 101)),
                ("remote".to_string(), remote_detail("remote", true, 202)),
            ]),
            request_id: Some("req-policy".to_string()),
            errors_while_computing_flags: true,
            quota_limited: true,
            minimal_flag_called_events: false,
        };
        state.apply_remote_result(Ok(response)).unwrap();

        let local = &state.records["local"];
        assert!(local.enabled, "successful local evaluation must win");
        assert!(local.locally_evaluated);
        assert_eq!(local.id, None);
        assert!(local.minimal_flag_called_events);

        let remote = &state.records["remote"];
        assert!(remote.enabled);
        assert!(!remote.locally_evaluated);
        assert_eq!(remote.id, Some(202));
        assert_eq!(remote.version, Some(7));
        assert_eq!(remote.reason.as_deref(), Some("Matched remotely"));
        assert_eq!(remote.payload, Some(json!({"source": "remote"})));
        assert_eq!(remote.has_experiment, Some(true));
        assert!(!remote.minimal_flag_called_events);

        assert_eq!(state.request_id.as_deref(), Some("req-policy"));
        assert!(state.errors_while_computing);
        assert!(state.quota_limited);
        assert_eq!(
            state.options.groups.as_ref().unwrap().get("organization"),
            Some(&"org-a".to_string())
        );
    }

    #[test]
    fn evaluation_state_characterizes_fetch_gates_and_partial_fallback() {
        let evaluator = local_evaluator();

        let covered_options = EvaluateFlagsOptions {
            flag_keys: Some(vec!["local".to_string()]),
            ..Default::default()
        };
        let covered = EvaluationState::new("user-1".to_string(), covered_options, Some(&evaluator));
        assert!(!covered.should_fetch_remote(false));

        let local_only_options = EvaluateFlagsOptions {
            only_evaluate_locally: true,
            ..Default::default()
        };
        let local_only =
            EvaluationState::new("user-1".to_string(), local_only_options, Some(&evaluator));
        assert!(!local_only.should_fetch_remote(false));

        let project_local_only = EvaluationState::new(
            "user-1".to_string(),
            EvaluateFlagsOptions::default(),
            Some(&evaluator),
        );
        assert!(!project_local_only.should_fetch_remote(true));

        let partial_options = EvaluateFlagsOptions {
            flag_keys: Some(vec!["local".to_string(), "missing".to_string()]),
            ..Default::default()
        };
        let mut partial =
            EvaluationState::new("user-1".to_string(), partial_options, Some(&evaluator));
        partial
            .apply_remote_result(Err(Error::Connection("remote failed".to_string())))
            .expect("local results degrade a remote failure to a partial snapshot");
        assert_eq!(partial.records.len(), 1);
        assert!(partial.records.contains_key("local"));
        assert!(partial.errors_while_computing);
        assert_eq!(partial.request_id, None);
        assert!(!partial.quota_limited);

        let mut empty =
            EvaluationState::new("user-1".to_string(), EvaluateFlagsOptions::default(), None);
        assert!(empty
            .apply_remote_result(Err(Error::Connection("remote failed".to_string())))
            .is_err());

        let unknown_key_options = EvaluateFlagsOptions {
            flag_keys: Some(vec!["missing".to_string()]),
            ..Default::default()
        };
        let mut unknown_key =
            EvaluationState::new("user-1".to_string(), unknown_key_options, Some(&evaluator));
        assert!(
            unknown_key.records.is_empty() && unknown_key.unresolved.is_empty(),
            "flags outside the requested keys stay out of the snapshot"
        );
        assert!(unknown_key
            .apply_remote_result(Err(Error::Connection("remote failed".to_string())))
            .is_err());
    }

    #[test]
    fn a_failed_fallback_keeps_a_state_with_only_unresolved_flags() {
        let mut state =
            EvaluationState::new("user-1".to_string(), EvaluateFlagsOptions::default(), None);
        state.unresolved.insert(
            "checkout".to_string(),
            UnresolvedFlagReason::ExperienceContinuity,
        );
        state
            .apply_remote_result(Err(Error::Connection("remote failed".to_string())))
            .expect("unresolved flags make the snapshot worth returning");
        assert!(state.records.is_empty());
        assert!(state.errors_while_computing);
    }

    #[test]
    fn an_unreadable_record_leaves_an_unresolved_flag_unresolved() {
        let mut state =
            EvaluationState::new("user-1".to_string(), EvaluateFlagsOptions::default(), None);
        for key in ["broken", "healthy"] {
            state
                .unresolved
                .insert(key.to_string(), UnresolvedFlagReason::ExperienceContinuity);
        }
        let response = serde_json::from_value(json!({"flags": {
            "broken": {"value": true, "metadata": {"id": "5"}},
            "healthy": {"value": true}
        }}))
        .unwrap();
        state
            .apply_remote_result(Ok(extract_flag_details(response)))
            .unwrap();
        assert!(!state.records.contains_key("broken"));
        assert!(state.unresolved.contains_key("broken"));
        assert!(state.records.contains_key("healthy"));
    }

    #[test]
    fn record_remote_result_keeps_a_usable_state_on_failure() {
        let mut empty =
            EvaluationState::new("user-1".to_string(), EvaluateFlagsOptions::default(), None);
        let error = empty.record_remote_result(Err(Error::Connection("remote failed".to_string())));
        assert!(matches!(error, Some(Error::Connection(_))));
        assert!(empty.records.is_empty());
        assert!(
            empty.errors_while_computing,
            "events from this snapshot report the failure"
        );
    }

    fn flag_params(
        properties: HashMap<String, serde_json::Value>,
        groups: HashMap<String, String>,
        disable_geoip: Option<bool>,
    ) -> FlagCalledEventParams {
        FlagCalledEventParams {
            distinct_id: "user-1".to_string(),
            key: "alpha".to_string(),
            response: Some(FlagValue::Boolean(true)),
            groups,
            disable_geoip,
            properties,
            minimal: false,
            context: crate::RequestContext::default(),
        }
    }

    /// The event as `before_send` would see it, after the client defaults fill.
    fn processed_flag_called_event(
        params: FlagCalledEventParams,
        defaults: &CaptureDefaults,
    ) -> Event {
        let event = flag_called_event(params).expect("valid flag-called event");
        preprocess_capture_event(event, defaults, &[]).expect("no hook drops the event")
    }

    #[test]
    fn dedup_key_canonicalizes_group_order_and_escapes_separators() {
        let first = build_dedup_key(
            "alpha",
            Some(&FlagValue::Boolean(true)),
            &groups(&[("organization", "org-a"), ("team", "red")]),
        );
        let second = build_dedup_key(
            "alpha",
            Some(&FlagValue::Boolean(true)),
            &groups(&[("team", "red"), ("organization", "org-a")]),
        );
        assert_eq!(first, second);

        let with_separator_in_key = build_dedup_key(
            "alpha",
            Some(&FlagValue::Boolean(true)),
            &groups(&[("a=b", "c")]),
        );
        let with_separator_in_value = build_dedup_key(
            "alpha",
            Some(&FlagValue::Boolean(true)),
            &groups(&[("a", "b=c")]),
        );
        assert_ne!(with_separator_in_key, with_separator_in_value);
    }

    #[test]
    fn flag_called_event_applies_defaults_groups_and_preserves_caller_properties() {
        let mut properties = HashMap::new();
        properties.insert("$is_server".to_string(), json!(false));
        properties.insert("$geoip_disable".to_string(), json!(false));

        let event = processed_flag_called_event(
            flag_params(properties, groups(&[("organization", "org-a")]), Some(true)),
            &defaults(true, true),
        );

        assert_eq!(
            event.properties().get("$groups"),
            Some(&json!({"organization": "org-a"}))
        );
        assert_eq!(event.properties().get("$is_server"), Some(&json!(false)));
        assert_eq!(
            event.properties().get("$geoip_disable"),
            Some(&json!(false))
        );
    }

    #[test]
    fn flag_called_event_adds_defaults_when_missing() {
        let event = processed_flag_called_event(
            flag_params(HashMap::new(), HashMap::new(), None),
            &defaults(true, true),
        );

        assert_eq!(event.properties().get("$is_server"), Some(&json!(true)));
        assert_eq!(event.properties().get("$geoip_disable"), Some(&json!(true)));
    }

    #[test]
    fn flag_called_event_sends_a_per_call_geoip_value_over_context_and_client() {
        let context = crate::RequestContext::new()
            .property("$geoip_disable", true)
            .unwrap();
        for (per_call, client_default, expected) in [
            (Some(true), false, Some(json!(true))),
            (Some(false), true, Some(json!(false))),
            (None, true, Some(json!(true))),
            (None, false, None),
        ] {
            let mut params = flag_params(HashMap::new(), HashMap::new(), per_call);
            let event =
                processed_flag_called_event(params.clone(), &defaults(client_default, true));
            assert_eq!(
                event.properties().get("$geoip_disable"),
                expected.as_ref(),
                "per call {per_call:?}, client {client_default}"
            );

            // The per-call value beats a context value; without one the context wins.
            params.context = context.clone();
            let event = processed_flag_called_event(params, &defaults(client_default, true));
            assert_eq!(
                event.properties().get("$geoip_disable"),
                Some(&json!(per_call.unwrap_or(true))),
                "with context: per call {per_call:?}, client {client_default}"
            );
        }
    }

    #[test]
    fn flag_event_hosts_keep_dedup_state_separate() {
        let first = FlagEventHost::new(None);
        let second = FlagEventHost::new(None);
        let params = flag_params(HashMap::new(), HashMap::new(), None);

        first.capture_flag_called_event_if_needed(params.clone());
        first.capture_flag_called_event_if_needed(params.clone());

        let first_cache = first.dedup_cache.lock().unwrap();
        assert_eq!(first_cache.get("user-1").map(HashSet::len), Some(1));
        drop(first_cache);
        assert!(second.dedup_cache.lock().unwrap().is_empty());

        second.capture_flag_called_event_if_needed(params);
        assert_eq!(
            second
                .dedup_cache
                .lock()
                .unwrap()
                .get("user-1")
                .map(HashSet::len),
            Some(1)
        );
    }

    #[test]
    fn runtime_context_adds_missing_os_properties_only() {
        let mut event = Event::new("test", "user-1");
        event.insert_prop("$os", "custom-os").unwrap();

        apply_runtime_context(&mut event);

        assert_eq!(event.properties().get("$os"), Some(&json!("custom-os")));
        assert!(event.properties().contains_key("$os_version"));
        assert!(!event.properties().contains_key("$os_arch"));
    }

    fn version_parts(event: &Event) -> Vec<Option<&serde_json::Value>> {
        LIB_VERSION_PART_PROPS
            .iter()
            .map(|key| event.properties().get(*key))
            .collect()
    }

    #[test]
    fn sdk_version_parts_are_the_crate_version_as_numbers() {
        let mut event = Event::new("test", "user-1");

        apply_sdk_identity(&mut event, &SdkIdentity::DEFAULT);

        let expected: Vec<serde_json::Value> = [
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH"),
        ]
        .iter()
        .map(|part| json!(part.parse::<u64>().unwrap()))
        .collect();
        assert_eq!(
            version_parts(&event),
            expected.iter().map(Some).collect::<Vec<_>>()
        );
    }

    #[test]
    fn lib_version_parts_parse_semver_cores_only() {
        assert_eq!(lib_version_parts("1.2.3"), Some([1, 2, 3]));
        assert_eq!(lib_version_parts("0.1.0-beta.1"), Some([0, 1, 0]));
        assert_eq!(lib_version_parts("1.2.3+build"), Some([1, 2, 3]));
        assert_eq!(lib_version_parts("1.2"), None);
        assert_eq!(lib_version_parts("1.2.3.4"), None);
        assert_eq!(lib_version_parts("x.y.z"), None);
    }

    #[test]
    fn sdk_version_parts_replace_the_callers_only_with_the_sdk_version() {
        // The SDK writes `$lib_version`, so its parts replace the caller's.
        let mut filled = Event::new("test", "user-1");
        filled.insert_prop("$lib_version", "9.9.9").unwrap();
        filled.insert_prop("$lib_version__major", 9u64).unwrap();
        apply_sdk_identity(&mut filled, &SdkIdentity::DEFAULT);
        let mut sdk = Event::new("test", "user-1");
        apply_sdk_identity(&mut sdk, &SdkIdentity::DEFAULT);
        assert_eq!(version_parts(&filled), version_parts(&sdk));

        // The caller named the library, so its parts stay and none are added.
        let mut kept = Event::new("test", "user-1");
        kept.insert_prop("$lib", "custom-lib").unwrap();
        kept.insert_prop("$lib_version__major", 9u64).unwrap();
        apply_sdk_identity(&mut kept, &SdkIdentity::DEFAULT);
        assert_eq!(version_parts(&kept), vec![Some(&json!(9)), None, None]);
    }

    #[test]
    fn flag_called_event_leaves_runtime_context_to_capture_path() {
        let event = flag_called_event(flag_params(HashMap::new(), HashMap::new(), None))
            .expect("valid flag-called event");

        assert!(!event.properties().contains_key("$os"));
        assert!(!event.properties().contains_key("$os_version"));
        assert!(!event.properties().contains_key("$os_arch"));
    }

    #[test]
    fn before_send_hooks_mutate_and_drop_events() {
        let options = crate::ClientOptionsBuilder::default()
            .api_key("test-key".to_string())
            .before_send(|mut event| {
                event.insert_prop("from_hook", true).unwrap();
                Some(event)
            })
            .before_send(|event| {
                if event.event_name() == "drop" {
                    None
                } else {
                    Some(event)
                }
            })
            .build()
            .unwrap();

        let event = apply_before_send_hooks(&options.before_send, Event::new("keep", "user-1"))
            .expect("event should be kept");
        assert_eq!(event.properties().get("from_hook"), Some(&json!(true)));

        assert!(
            apply_before_send_hooks(&options.before_send, Event::new("drop", "user-1")).is_none()
        );
    }

    #[test]
    fn before_send_hook_panic_drops_event_and_logs_only_its_name() {
        let options = crate::ClientOptionsBuilder::default()
            .api_key("test-key".to_string())
            .before_send(|_event| panic!("secret-payload"))
            .build()
            .unwrap();

        let (kept, logs) = crate::client::tests::with_logs(|| {
            apply_before_send_hooks(&options.before_send, Event::new("signed_up", "user-1"))
        });
        assert!(kept.is_none());
        assert!(
            logs.contains(
                r#"panic in PostHog before_send hook for event "signed_up"; dropping event"#
            ),
            "{}",
            logs
        );
        assert!(!logs.contains("secret-payload"), "{}", logs);
    }

    #[test]
    fn panicking_on_error_hook_does_not_skip_later_hooks() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let first = calls.clone();
        let second = calls.clone();
        let hooks = vec![
            OnErrorHook::new(move |_| {
                first.lock().unwrap().push("first");
                panic!("broken hook");
            }),
            OnErrorHook::new(move |_| second.lock().unwrap().push("second")),
        ];
        for _ in 0..2 {
            report_flags_error(
                &hooks,
                "http://localhost/flags/",
                Some("user"),
                Some(500),
                Some("failure"),
                &Error::Connection("failure".into()),
            );
        }
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["first", "second", "first", "second"]
        );
    }

    #[test]
    fn http_client_build_failure_disables_client() {
        let mut options = crate::ClientOptionsBuilder::default()
            .api_key("phc_test".to_string())
            .build()
            .unwrap();
        assert!(!options.is_disabled());

        let client = http_client_or_disable(
            Err::<(), _>("failed to load native root certificates"),
            &mut options,
        );

        assert!(client.is_none());
        assert!(options.is_disabled());
    }
}
