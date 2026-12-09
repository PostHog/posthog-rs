//! PostHog for [Laravel Rust](https://laravel.com/rust) applications.
//!
//! Register [`PostHogServiceProvider`] in `src/app.rs`:
//!
//! ```no_run
//! laravel::Application::configure().with_providers(|providers| {
//!     providers.add(posthog::laravel::PostHogServiceProvider::new());
//! });
//! ```
//!
//! The provider reads [`PostHogConfig`] from the environment and registers a
//! shared [`Client`]. It runs every request inside a [`RequestContext`], captures
//! the failures Laravel reports as `$exception` events, and flushes queued
//! events when the server or a queue worker stops. To identify logged-in
//! users, add [`IdentifyUser`] to the `web` or `api` middleware group.
//!
//! This module follows Laravel Rust's beta: it builds with any Laravel Rust 0.x
//! release from 0.1.4, and its API is made of Laravel Rust types, so a minor
//! release of `posthog` may change it, or drop older Laravel Rust releases,
//! without a major release.
//!
//! Cargo resolves `posthog`'s Laravel Rust to the newest 0.x release, so an
//! application on an older 0.x, such as 0.1, can end up with two copies of
//! Laravel and fail to build, with `PostHogServiceProvider: ServiceProvider`
//! not satisfied. Upgrade the application to the newest Laravel Rust 0.x where
//! possible: newer releases carry fixes that older ones lack, such as 0.2.0's
//! limits on JSON key and validation error sizes. Until then, pin `posthog`'s
//! copy to the application's release. Name the copy by the newer minor in
//! `Cargo.lock`, 0.3 in this example:
//!
//! ```text
//! cargo update -p laravel-rust@0.3 --precise 0.1.6
//! ```

use std::collections::{HashMap, VecDeque};
use std::error::Error as StdError;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Instant;

use laravel::auth::Authenticatable;
use laravel::config::{Config, Env};
use laravel::container::{Container, Inject, Registrar};
use laravel::event::Event;
use laravel::foundation::ServiceProvider;
use laravel::http::{Middleware, Next, Request, Response};
use laravel::queue::events::JobFailed;
use laravel::time::ToSpan;

use crate::error_tracking::{
    panic_payload_message, record_panic_stack, BoundaryStack, CaptureBoundary, RecordedStack,
};
use crate::{Client, ClientOptionsBuilder, RequestContext};

mod autocapture;
mod commands;
mod context;
mod cookie;
mod features;
#[cfg(feature = "laravel-opentelemetry")]
mod otel;
#[cfg(feature = "laravel-testing")]
mod testing;

pub use features::{PostHogFeatureStore, FEATURE_STORE};
#[cfg(feature = "laravel-testing")]
pub use testing::PostHogFake;

/// The `$exception_source` of the failures that Laravel's error handler
/// reports, as the PHP integration names them.
const EXCEPTION_SOURCE: &str = "laravel.reportable";
/// The `$exception_source` of the jobs that fail for good.
const JOB_EXCEPTION_SOURCE: &str = "laravel.queue_job";

/// The PostHog settings of a Laravel application.
///
/// [`PostHogServiceProvider`] reads them from the environment. The
/// application may change them in `with_config` through
/// `config.section_mut::<PostHogConfig>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PostHogConfig {
    /// The project token, from `POSTHOG_PROJECT_TOKEN`. Without one, the
    /// client is disabled.
    pub project_token: Option<String>,
    /// The ingestion host, from `POSTHOG_HOST`. Defaults to the US host.
    pub host: Option<String>,
    /// Whether to send anything, from `POSTHOG_ENABLED`. Defaults to `true`.
    pub enabled: bool,
    /// Whether to read the `X-PostHog-Distinct-Id` and `X-PostHog-Session-Id`
    /// headers, from `POSTHOG_TRACING_HEADERS`. Defaults to `true`.
    pub tracing_headers: bool,
    /// Whether to read the identity and session of the posthog-js cookie when
    /// a request has neither tracing header, from `POSTHOG_COOKIE_FALLBACK`.
    /// Defaults to `false`: the server can't see an opt-out that posthog-js
    /// keeps in local storage.
    pub cookie_fallback: bool,
    /// How long a posthog-js session may be idle before the cookie fallback
    /// ignores it, in seconds, from `POSTHOG_SESSION_IDLE_TIMEOUT`. Defaults
    /// to 1800, and is clamped to 60 through 36000.
    pub session_idle_timeout: u64,
    /// Whether to add the request's `$ip`, from `POSTHOG_CAPTURE_IP`.
    /// Defaults to `true`. Configure Laravel's trusted proxies behind a proxy.
    pub capture_ip: bool,
    /// Whether to capture the failures Laravel reports, from
    /// `POSTHOG_CAPTURE_EXCEPTIONS`. Defaults to `true`.
    pub capture_exceptions: bool,
    /// Whether to capture a `laravel_request` event for each matched request,
    /// from `POSTHOG_CAPTURE_REQUESTS`. Defaults to `false`.
    pub capture_requests: bool,
    /// Whether to capture a `laravel_job` event when a queued job finishes,
    /// from `POSTHOG_CAPTURE_JOBS`. Defaults to `false`.
    pub capture_jobs: bool,
}

impl PostHogConfig {
    fn from_env(env: &Env) -> Self {
        let text = |key| {
            env.get::<String>(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        Self {
            project_token: text("POSTHOG_PROJECT_TOKEN"),
            host: text("POSTHOG_HOST"),
            enabled: env.get("POSTHOG_ENABLED").unwrap_or(true),
            tracing_headers: env.get("POSTHOG_TRACING_HEADERS").unwrap_or(true),
            cookie_fallback: env.get("POSTHOG_COOKIE_FALLBACK").unwrap_or(false),
            session_idle_timeout: env
                .get("POSTHOG_SESSION_IDLE_TIMEOUT")
                .unwrap_or(cookie::DEFAULT_SESSION_IDLE_SECONDS),
            capture_ip: env.get("POSTHOG_CAPTURE_IP").unwrap_or(true),
            capture_exceptions: env.get("POSTHOG_CAPTURE_EXCEPTIONS").unwrap_or(true),
            capture_requests: env.get("POSTHOG_CAPTURE_REQUESTS").unwrap_or(false),
            capture_jobs: env.get("POSTHOG_CAPTURE_JOBS").unwrap_or(false),
        }
    }

    fn sends(&self) -> bool {
        self.enabled && self.project_token.is_some()
    }

    async fn client(&self) -> Client {
        let mut options = ClientOptionsBuilder::default();
        options
            .api_key(self.project_token.clone().unwrap_or_default())
            .disabled(!self.sends());
        if let Some(host) = &self.host {
            options.host(host.clone());
        }
        #[cfg(feature = "laravel-opentelemetry")]
        options.error_tracking(otel::error_tracking());
        let options = options.build().expect("every required option is set");
        crate::client(options).await
    }
}

/// The groups of a request, such as `{ "company": "acme" }`, which every event
/// captured in the request carries. Return no groups for a request without any.
pub(crate) type GroupResolver = Arc<dyn Fn(&Request) -> HashMap<String, String> + Send + Sync>;

/// Registers PostHog with a Laravel application.
///
/// Handlers, jobs, and services take the shared [`Client`] as
/// `Inject<posthog::Client>`. Captures, exceptions, and flags evaluated with
/// [`Client::evaluate_flags_with_context`] and `RequestContext::current()` use
/// the request's [`RequestContext`]. Queued jobs, `laravel::task::spawn`,
/// background tasks, and streamed bodies carry it in Laravel's context: start
/// their work with [`with_context`] to scope it again.
///
/// To add groups to every request's events, register the provider with
/// [`PostHogServiceProvider::with_groups`].
#[derive(Clone)]
pub struct PostHogServiceProvider {
    groups: Option<GroupResolver>,
}

impl Default for PostHogServiceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for PostHogServiceProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PostHogServiceProvider")
            .field("groups", &self.groups.is_some())
            .finish()
    }
}

impl PostHogServiceProvider {
    pub const fn new() -> Self {
        Self { groups: None }
    }

    /// Adds the groups that `groups` returns for each request to its events.
    pub fn with_groups(
        mut self,
        groups: impl Fn(&Request) -> HashMap<String, String> + Send + Sync + 'static,
    ) -> Self {
        self.groups = Some(Arc::new(groups));
        self
    }
}

/// Runs `future` in the PostHog context of the current request, or of the
/// request that dispatched the current job or spawned the current task.
///
/// Inside a request, captures already use its context. Queued jobs,
/// `laravel::task::spawn`, `laravel::task::background`, and streamed response
/// bodies run in a task of their own: Laravel carries the PostHog context
/// there, and `with_context` scopes it again.
///
/// ```no_run
/// # struct Order;
/// async fn handle(posthog: laravel::container::Inject<posthog::Client>) -> laravel::Result<()> {
///     posthog::laravel::with_context(async {
///         let context = posthog::RequestContext::current().unwrap_or_default();
///         posthog.capture(context.event("order shipped"));
///     })
///     .await;
///     Ok(())
/// }
/// ```
pub async fn with_context<F: std::future::Future>(future: F) -> F::Output {
    context::scoped(future).await
}

impl ServiceProvider for PostHogServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(PostHogConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        let config = app.config().section::<PostHogConfig>().clone();
        // Error reporters and listeners can't wait for the client, so they read
        // the one `boot` resolved.
        let built = Arc::new(OnceLock::<Arc<Client>>::new());

        let options = config.clone();
        app.singleton_as(move |_| {
            let options = options.clone();
            async move { Ok(Arc::new(options.client().await)) }
        });

        app.middleware().prepend(PostHogMiddleware {
            config: Arc::new(config.clone()),
            groups: self.groups.clone(),
        });
        let route_middleware = RouteMiddleware {
            capture_requests: config.capture_requests,
            client: Arc::clone(&built),
        };
        let api_middleware = route_middleware.clone();
        // First in each group, so a failure in the group's other middleware
        // already has the route's pattern.
        app.middleware()
            .web(|web| {
                web.prepend(route_middleware);
            })
            .api(|api| {
                api.prepend(api_middleware);
            });

        if config.capture_exceptions {
            let reporter = Arc::clone(&built);
            app.errors()
                .report_all(move |error| {
                    if let Some(client) = reporter.get() {
                        capture_failure(client, error);
                    }
                })
                .respond(|response, error, _| {
                    if response.status().is_server_error() {
                        send_rendered_failure(error);
                    }
                    response
                });
            let jobs = Arc::clone(&built);
            app.events().listen(move |failed: Event<JobFailed>| {
                let client = jobs.get().cloned();
                async move {
                    if let Some(client) = client {
                        capture_job_failure(client, failed).await;
                    }
                }
            });
        }
        if config.capture_jobs {
            app.events().listen(autocapture::capture_job);
        }

        app.features().extend(FEATURE_STORE, |app| async move {
            Ok(PostHogFeatureStore::new(app.resolve::<Client>().await?))
        });

        // This tick only exists to flush when the server or worker stops.
        // Laravel Rust 0.1 to 0.3 have no shutdown-only hook: a tick must have
        // an interval, and `run_on_shutdown` runs it once more on exit. The
        // 365-day interval keeps it from ever firing periodically, because a
        // forced flush retries failed batches before their backoff or
        // `Retry-After` allows. The client already sends queued events every
        // 5 seconds and retries due batches on its own. Replace this with a
        // shutdown-only hook once Laravel Rust has one.
        app.ticks()
            .every(365.days(), flush)
            .name("posthog:flush")
            .run_on_shutdown();

        commands::register(app);

        app.instance(BuiltClient(built));
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        let client = app.resolve::<Client>().await?;
        let _ = app.resolve::<BuiltClient>().await?.0.set(client);
        if app.config().section::<PostHogConfig>().capture_exceptions {
            record_panic_stacks();
        }
        Ok(())
    }
}

/// The client `boot` resolved, for error reporters and listeners, which can't
/// wait for the container.
struct BuiltClient(Arc<OnceLock<Arc<Client>>>);

async fn flush(client: Inject<Client>) {
    client.flush().await;
}

fn capture_failure(client: &Arc<Client>, error: &laravel::Error) {
    // A job that fails for good was captured from `JobFailed` just before.
    if take_job_failure(error) {
        return;
    }
    let Some(boundary) = boundary(error, EXCEPTION_SOURCE, "generic", true) else {
        return;
    };
    let context = RequestContext::current().or_else(context::recall);
    // Built now, in the span and context the failure was reported in.
    let Some(failure) = Failure::new(client, error, context, boundary) else {
        return;
    };
    let mut failure = Some(failure);
    let earlier = REQUEST_FAILURES.try_with(|pending| {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(failure.take().expect("the failure is taken once"))
    });
    // Laravel renders a failure right after it reports it, so an earlier
    // failure that wasn't rendered was handled. Outside a request, nothing
    // renders the failure.
    if let Some(sent) = earlier.ok().flatten().or(failure) {
        sent.send();
    }
}

/// Marks the failure Laravel's error handler rendered as a `5xx` response as
/// unhandled: it escaped the request's code, as the PHP and Python
/// integrations treat a failure that reaches the framework's handler.
fn send_rendered_failure(error: &laravel::Error) {
    let rendered = REQUEST_FAILURES.try_with(|pending| {
        let mut pending = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending
            .as_ref()
            .is_some_and(|failure| same_failure(&failure.error, error))
            .then(|| pending.take())
            .flatten()
    });
    if let Some(mut failure) = rendered.ok().flatten() {
        failure.mark_unhandled();
        failure.send();
    }
}

/// A failure reported during a request, held until the response shows whether
/// it escaped the request's code.
struct Failure {
    client: Arc<Client>,
    error: laravel::Error,
    context: Option<RequestContext>,
    event: crate::Event,
}

impl Failure {
    fn new(
        client: &Arc<Client>,
        error: &laravel::Error,
        context: Option<RequestContext>,
        boundary: CaptureBoundary,
    ) -> Option<Self> {
        let build = || {
            let error: Box<dyn StdError + Send + Sync> = error.clone().into();
            client.boundary_exception_event(&*error, boundary)
        };
        let event = match context.clone() {
            Some(context) => context.sync_scope(build),
            None => build(),
        };
        match event {
            Ok(event) => event.map(|event| Self {
                client: Arc::clone(client),
                error: error.clone(),
                context,
                event,
            }),
            Err(capture) => {
                tracing::warn!("PostHog could not capture a Laravel failure: {capture}");
                None
            }
        }
    }

    fn mark_unhandled(&mut self) {
        let Some(mut exceptions) = self.event.properties().get("$exception_list").cloned() else {
            return;
        };
        if let Some(mechanism) = exceptions
            .get_mut(0)
            .and_then(|exception| exception.get_mut("mechanism"))
        {
            mechanism["handled"] = false.into();
            if mechanism["type"] == "generic" {
                mechanism["type"] = "middleware".into();
            }
        }
        self.event.set_prop("$exception_list", exceptions);
    }

    fn is_panic(&self) -> bool {
        self.event.properties()["$exception_list"][0]["mechanism"]["type"] == "panic"
    }

    fn send(self) {
        let Self {
            client,
            context,
            event,
            ..
        } = self;
        match context {
            Some(context) => context.sync_scope(|| client.capture(event)),
            None => client.capture(event),
        }
    }
}

/// The latest failure reported during the current request, before its
/// response. Only the latest can be the one Laravel renders.
type PendingFailure = Arc<Mutex<Option<Failure>>>;

tokio::task_local! {
    static REQUEST_FAILURES: PendingFailure;
}

/// Runs a request, then captures the failure reported last in it, if Laravel
/// didn't render it. Failures that code reported with `laravel::report` and
/// carried on from are handled.
async fn capture_request_failures(
    response: impl std::future::Future<Output = Response>,
) -> Response {
    let pending = PendingFailures::default();
    let response = REQUEST_FAILURES
        .scope(Arc::clone(&pending.0), response)
        .await;
    pending.send(response.status().is_server_error());
    response
}

/// The failure of a request that hasn't been sent yet. A request that is
/// dropped before its response, such as when the client disconnects, sends
/// it when it drops: no response escaped, so it stays handled.
#[derive(Default)]
struct PendingFailures(PendingFailure);

impl PendingFailures {
    fn send(&self, server_error: bool) {
        let failure = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut failure) = failure {
            // Laravel renders a panic in an error renderer without its
            // responders, so a panic still pending behind a `5xx` escaped.
            if server_error && failure.is_panic() {
                failure.mark_unhandled();
            }
            failure.send();
        }
    }
}

impl Drop for PendingFailures {
    fn drop(&mut self) {
        self.send(false);
    }
}

/// Captures a job that failed for good, as `JobFailed` reports it, in the
/// PostHog context the job was dispatched with.
async fn capture_job_failure(client: Arc<Client>, failed: Event<JobFailed>) {
    let error = failed.error.clone();
    let boundary = boundary(&error, JOB_EXCEPTION_SOURCE, "task", false);
    remember_job_failure(&error);
    context::scoped(async { send_failure(&client, &error, boundary) }).await;
}

/// At most this many job failures wait for the error handler's report.
const MAX_JOB_FAILURES: usize = 32;

/// The failures `JobFailed` captured, which the error handler reports again
/// right after. Each is kept alive here, so its address identifies it until
/// it's taken.
static JOB_FAILURES: Mutex<Vec<laravel::Error>> = Mutex::new(Vec::new());

/// Whether `a` and `b` are clones of one error: clones share the error they
/// wrap, so its root cause is at the same address. Two errors with the same
/// type and message are still different failures.
fn same_failure(a: &laravel::Error, b: &laravel::Error) -> bool {
    match (a.chain().last(), b.chain().last()) {
        (Some(a), Some(b)) => std::ptr::addr_eq(a, b),
        _ => false,
    }
}

fn remember_job_failure(error: &laravel::Error) {
    let mut failures = JOB_FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if failures.len() >= MAX_JOB_FAILURES {
        drop(failures.remove(0));
    }
    failures.push(error.clone());
}

fn take_job_failure(error: &laravel::Error) -> bool {
    let mut failures = JOB_FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match failures
        .iter()
        .position(|failure| same_failure(failure, error))
    {
        Some(index) => {
            drop(failures.remove(index));
            true
        }
        None => false,
    }
}

fn boundary(
    error: &laravel::Error,
    source: &'static str,
    mechanism_type: &'static str,
    handled: bool,
) -> Option<CaptureBoundary> {
    let exception_type = error.type_name();
    if exception_type == PANIC_TYPE {
        // The SDK's own panic hook, installed after this one, already captured it.
        if crate::error_tracking::panic_hook_installed()
            && !GLOBAL_HOOK_BEFORE.load(Ordering::Acquire)
        {
            return None;
        }
        return Some(CaptureBoundary {
            exception_type: exception_type.to_string(),
            mechanism_type: "panic",
            handled,
            source,
            stack: take_panic_stack(&error.to_string())
                .map_or(BoundaryStack::None, BoundaryStack::Recorded),
        });
    }
    Some(CaptureBoundary {
        exception_type: exception_type.to_string(),
        mechanism_type,
        handled,
        source,
        stack: error.location().map_or(BoundaryStack::None, |location| {
            BoundaryStack::Location(location.file().to_string(), location.line())
        }),
    })
}

fn send_failure(client: &Client, error: &laravel::Error, boundary: Option<CaptureBoundary>) {
    let Some(boundary) = boundary else {
        return;
    };
    let error: Box<dyn StdError + Send + Sync> = error.clone().into();
    if let Err(capture) = client.capture_boundary_exception(&*error, boundary) {
        tracing::warn!("PostHog could not capture a Laravel failure: {capture}");
    }
}

/// The type of the error Laravel makes of a caught panic. Laravel Rust 0.1 to
/// 0.3 don't export their `Panic` error or the panic's location, and keep a trace
/// only in debug mode, so a panic is recognized by this type name and matched
/// to its recorded stack by its description (see [`describes`]). A Laravel
/// release that changes either loses panics' stacks, which the integration
/// tests catch.
const PANIC_TYPE: &str = "laravel::errors::panic::Panic";

/// At most this many panic stacks wait for their report; older ones are dropped.
const MAX_PANIC_STACKS: usize = 32;

/// A panic's stack, recorded by the panic hook before the stack unwound, until
/// Laravel reports the panic, maybe on another thread.
struct PanicStack {
    message: Option<String>,
    location: Option<(String, u32, u32)>,
    stack: RecordedStack,
}

static PANIC_STACKS: Mutex<VecDeque<PanicStack>> = Mutex::new(VecDeque::new());
/// Whether the SDK's global panic hook was installed before ours. Laravel's
/// hook, which runs before ours, keeps caught panics from earlier hooks.
static GLOBAL_HOOK_BEFORE: AtomicBool = AtomicBool::new(false);

/// Installs a panic hook that records each panic's stack, then runs the hook
/// it replaced. It must run after Laravel installs its own hook, which doesn't
/// pass on the panics it catches.
#[allow(deprecated)]
fn record_panic_stacks() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        GLOBAL_HOOK_BEFORE.store(
            crate::error_tracking::panic_hook_installed(),
            Ordering::Release,
        );
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            let recorded = PanicStack {
                message: panic_payload_message(panic_info),
                location: panic_info.location().map(|location| {
                    (
                        location.file().to_string(),
                        location.line(),
                        location.column(),
                    )
                }),
                stack: record_panic_stack(),
            };
            if let Ok(mut stacks) = PANIC_STACKS.try_lock() {
                if stacks.len() == MAX_PANIC_STACKS {
                    stacks.pop_front();
                }
                stacks.push_back(recorded);
            }
            previous(panic_info);
        }));
    });
}

/// Takes the latest recorded stack of the panic that Laravel describes as
/// `panic at {file}:{line}:{column}: {message}`, or `panic: {message}`.
fn take_panic_stack(description: &str) -> Option<RecordedStack> {
    let mut stacks = PANIC_STACKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = stacks
        .iter()
        .rposition(|recorded| describes(description, recorded))?;
    stacks.remove(index).map(|recorded| recorded.stack)
}

fn describes(description: &str, recorded: &PanicStack) -> bool {
    let message = recorded.message.as_deref().unwrap_or("it panicked");
    let Some(rest) = description
        .strip_suffix(message)
        .and_then(|rest| rest.strip_suffix(": "))
    else {
        return false;
    };
    match (rest.strip_prefix("panic at "), &recorded.location) {
        // Laravel shortens the file to the path from its crate or project.
        (Some(location), Some((file, line, column))) => location
            .strip_suffix(&format!(":{line}:{column}"))
            .is_some_and(|shown| file.ends_with(shown)),
        (None, None) => rest == "panic",
        _ => false,
    }
}

/// Global middleware that runs each request inside a [`RequestContext`].
///
/// [`PostHogServiceProvider`] adds it before the other global middleware. The
/// context has the request's `$request_method`, `$request_path`, `$ip`, and
/// `$user_agent`, the identity and session of the `X-PostHog-Distinct-Id` and
/// `X-PostHog-Session-Id` headers, which are analytics context and never proof
/// of who the user is, and the groups the provider resolves. With the cookie
/// fallback on, a request without either header takes them from the
/// posthog-js cookie. A `RequestContext` that a middleware placed in the
/// request's extensions before this one wins over the headers.
#[derive(Clone)]
pub(crate) struct PostHogMiddleware {
    config: Arc<PostHogConfig>,
    groups: Option<GroupResolver>,
}

impl fmt::Debug for PostHogMiddleware {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PostHogMiddleware")
            .finish_non_exhaustive()
    }
}

impl Middleware for PostHogMiddleware {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let config = &self.config;
        let mut context = crate::request_context::from_http_request(
            request.headers(),
            request.method().as_str(),
            None,
            None,
            config.tracing_headers,
        );
        let has_headers = context.get_distinct_id().is_some() || context.get_session_id().is_some();
        if config.cookie_fallback && !has_headers {
            if let Some(cookie) = config.project_token.as_deref().and_then(|token| {
                cookie::read(
                    &request,
                    token,
                    config.session_idle_timeout,
                    chrono::Utc::now(),
                )
            }) {
                if !cookie.identified {
                    context.anonymous_distinct_id = Some(cookie.distinct_id.clone());
                }
                context = context.distinct_id(cookie.distinct_id);
                if let Some(session_id) = cookie.session_id {
                    context = context.session_id(session_id);
                }
            }
        }
        for (key, value) in context::client_properties(&request, config.capture_ip) {
            context.properties.insert(key.into(), value.into());
        }
        if let Some(groups) = self.groups.as_ref().map(|groups| groups(&request)) {
            if !groups.is_empty() {
                context
                    .properties
                    .insert("$groups".into(), serde_json::json!(groups));
            }
        }
        if let Some(application) = request.extension::<RequestContext>() {
            if let Some(identity) = application.get_distinct_id() {
                context.distinct_id = Some(identity.to_string());
            }
            context.properties.extend(application.properties.clone());
            context.options.extend(application.options.clone());
        }
        context::remember(&context);
        Ok(context
            .scope(capture_request_failures(next.run(request)))
            .await)
    }
}

/// Route middleware, first in the `web` and `api` groups, that sets
/// `$request_path` to the matched route's pattern, such as `/users/{user}`,
/// and captures `laravel_request` when the application turns it on. Requests
/// outside those groups have no `$request_path`, so the raw path, which may
/// hold a token, is never sent.
#[derive(Clone)]
struct RouteMiddleware {
    capture_requests: bool,
    client: Arc<OnceLock<Arc<Client>>>,
}

impl Middleware for RouteMiddleware {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let Some(route) = context::route_pattern(&request) else {
            return Ok(next.run(request).await);
        };
        let method = request.method().to_string();
        let mut context = RequestContext::current().unwrap_or_default();
        context
            .properties
            .insert("$request_path".into(), route.clone().into());
        context::remember(&context);
        let client = self
            .capture_requests
            .then(|| self.client.get().cloned())
            .flatten();
        let started = Instant::now();
        let mut event_context = context.clone();
        let response = context
            .scope(async move {
                let response = next.run(request).await;
                if let Some(client) = client {
                    // The identity `IdentifyUser` remembered for the logged-in
                    // user, after its scope ended.
                    if let Some(remembered) = context::recall() {
                        event_context.distinct_id = remembered.distinct_id;
                        event_context.anonymous_distinct_id = remembered.anonymous_distinct_id;
                    }
                    client.capture(autocapture::request_event(
                        &event_context,
                        &route,
                        &method,
                        response.status().as_u16(),
                        started.elapsed(),
                    ));
                }
                response
            })
            .await;
        Ok(response)
    }
}

/// Route middleware that makes the logged-in `U` the distinct ID of the rest
/// of the request, in place of the `X-PostHog-Distinct-Id` header.
///
/// Global middleware run before the session starts, so add it to the `web` or
/// `api` group, or to routes, after authentication:
///
/// ```no_run
/// # #[derive(Clone)] struct User;
/// # impl laravel::auth::Authenticatable for User {
/// #     type Id = u64;
/// #     fn auth_id(&self) -> u64 { 1 }
/// #     fn auth_password(&self) -> Option<&laravel::hash::PasswordHash> { None }
/// #     fn remember_token(&self) -> Option<&str> { None }
/// # }
/// use posthog::laravel::IdentifyUser;
///
/// laravel::Application::configure().with_middleware(|middleware, _| {
///     middleware.web(|web| {
///         web.append(IdentifyUser::<User>::new());
///     });
/// });
/// ```
///
/// A guest keeps the context it had. A failure to load the user is left to
/// the handler, which loads the user again.
pub struct IdentifyUser<U>(PhantomData<fn() -> U>);

impl<U> IdentifyUser<U> {
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<U> Default for IdentifyUser<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U> Clone for IdentifyUser<U> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<U> Copy for IdentifyUser<U> {}

impl<U> fmt::Debug for IdentifyUser<U> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("IdentifyUser")
    }
}

impl<U: Authenticatable> Middleware for IdentifyUser<U> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let Some(distinct_id) = user_distinct_id::<U>(&request).await else {
            return Ok(next.run(request).await);
        };
        let context = RequestContext::current()
            .unwrap_or_default()
            .distinct_id(distinct_id);
        context::remember(&context);
        Ok(context.scope(next.run(request)).await)
    }
}

async fn user_distinct_id<U: Authenticatable>(request: &Request) -> Option<String> {
    let user = request.user::<U>().await.ok()??;
    match serde_json::to_value(user.auth_id()).ok()? {
        serde_json::Value::String(id) => Some(id),
        serde_json::Value::Null => None,
        id => Some(id.to_string()),
    }
    .filter(|id| !id.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded(message: Option<&str>, location: Option<(&str, u32, u32)>) -> PanicStack {
        PanicStack {
            message: message.map(str::to_string),
            location: location.map(|(file, line, column)| (file.to_string(), line, column)),
            stack: RecordedStack::empty(),
        }
    }

    #[test]
    fn only_clones_of_one_job_failure_are_the_same_failure() {
        #[derive(Debug)]
        struct Failed;
        impl fmt::Display for Failed {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("the job failed")
            }
        }
        impl StdError for Failed {}

        let failed = laravel::Error::new(500, Failed);
        let same = failed.clone().context("while shipping");
        let other = laravel::Error::new(500, Failed);

        remember_job_failure(&failed);
        assert!(
            !take_job_failure(&other),
            "an equal error isn't the same failure"
        );
        assert!(
            take_job_failure(&same),
            "a clone with context is the same failure"
        );
        assert!(!take_job_failure(&same), "a failure is taken once");
    }

    #[test]
    fn a_description_matches_the_panic_it_names() {
        let panic = recorded(
            Some("the cart is gone"),
            Some(("/home/app/src/http/cart.rs", 12, 9)),
        );

        assert!(describes(
            "panic at src/http/cart.rs:12:9: the cart is gone",
            &panic
        ));
        assert!(!describes(
            "panic at src/http/cart.rs:13:9: the cart is gone",
            &panic
        ));
        assert!(!describes(
            "panic at src/http/order.rs:12:9: the cart is gone",
            &panic
        ));
        assert!(!describes(
            "panic at src/http/cart.rs:12:9: the cart is full",
            &panic
        ));
    }

    #[test]
    fn a_panic_without_a_location_or_message_matches_its_description() {
        assert!(describes(
            "panic: the cart is gone",
            &recorded(Some("the cart is gone"), None)
        ));
        assert!(describes(
            "panic at src/cart.rs:1:1: it panicked",
            &recorded(None, Some(("src/cart.rs", 1, 1)))
        ));
        assert!(!describes(
            "panic: the cart is gone",
            &recorded(Some("the cart is gone"), Some(("src/cart.rs", 1, 1)))
        ));
    }
}
