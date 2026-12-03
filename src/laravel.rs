//! PostHog for [Laravel Rust](https://laravel.com/rust) applications.
//!
//! Register [`PostHogServiceProvider`] in `src/app.rs`:
//!
//! ```no_run
//! laravel::Application::configure().with_providers(|providers| {
//!     providers.add(posthog::laravel::PostHogServiceProvider);
//! });
//! ```
//!
//! The provider reads [`PostHogConfig`] from the environment and registers a
//! shared [`Client`]. It runs every request inside a [`RequestContext`], captures
//! the failures Laravel reports as `$exception` events, and flushes queued
//! events when the server or a queue worker stops. To identify logged-in
//! users, add [`IdentifyUser`] to the `web` or `api` middleware group.

use std::collections::VecDeque;
use std::error::Error as StdError;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};

use laravel::auth::Authenticatable;
use laravel::config::{Config, Env};
use laravel::container::{Container, Inject, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::http::{Middleware, Next, Request, Response};
use laravel::time::ToSpan;

use crate::error_tracking::{
    panic_payload_message, record_panic_stack, BoundaryStack, CaptureBoundary, RecordedStack,
};
use crate::{Client, ClientOptionsBuilder, RequestContext};

const EXCEPTION_SOURCE: &str = "laravel.error_handler";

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
    /// Whether to capture the failures Laravel reports, from
    /// `POSTHOG_CAPTURE_EXCEPTIONS`. Defaults to `true`.
    pub capture_exceptions: bool,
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
            capture_exceptions: env.get("POSTHOG_CAPTURE_EXCEPTIONS").unwrap_or(true),
        }
    }

    async fn client(&self) -> Client {
        let mut options = ClientOptionsBuilder::default();
        options
            .api_key(self.project_token.clone().unwrap_or_default())
            .disabled(!self.enabled || self.project_token.is_none());
        if let Some(host) = &self.host {
            options.host(host.clone());
        }
        let options = options.build().expect("every required option is set");
        crate::client(options).await
    }
}

/// Registers PostHog with a Laravel application.
///
/// Handlers, jobs, and services take the shared [`Client`] as
/// `Inject<posthog::Client>`. Inside a request, captures and exceptions use
/// the request's [`RequestContext`], and
/// [`Client::evaluate_flags_with_context`] takes `RequestContext::current()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PostHogServiceProvider;

impl ServiceProvider for PostHogServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(PostHogConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        let config = app.config().section::<PostHogConfig>().clone();
        // Error reporters can't await, so they read the client that `boot` built.
        let built = Arc::new(OnceLock::<Arc<Client>>::new());

        let factory = Arc::clone(&built);
        let options = config.clone();
        app.singleton_as(move |_| {
            let built = Arc::clone(&factory);
            let options = options.clone();
            async move {
                if let Some(client) = built.get() {
                    return Ok(Arc::clone(client));
                }
                let client = Arc::new(options.client().await);
                Ok(Arc::clone(built.get_or_init(|| client)))
            }
        });

        app.middleware().prepend(PostHogMiddleware {
            tracing_headers: config.tracing_headers,
        });

        if config.capture_exceptions {
            app.errors().report_all(move |error| {
                if let Some(client) = built.get() {
                    capture_failure(client, error);
                }
            });
        }

        app.ticks()
            .every(5.seconds(), flush)
            .name("posthog:flush")
            .run_on_shutdown();
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        app.resolve::<Client>().await?;
        if app.config().section::<PostHogConfig>().capture_exceptions {
            record_panic_stacks();
        }
        Ok(())
    }
}

async fn flush(client: Inject<Client>) {
    client.flush().await;
}

fn capture_failure(client: &Client, error: &laravel::Error) {
    let exception_type = error.type_name();
    let boundary = if exception_type == PANIC_TYPE {
        // The SDK's own panic hook, installed after this one, already captured it.
        if crate::error_tracking::panic_hook_installed()
            && !GLOBAL_HOOK_BEFORE.load(Ordering::Acquire)
        {
            return;
        }
        CaptureBoundary {
            exception_type: exception_type.to_string(),
            mechanism_type: "panic",
            source: EXCEPTION_SOURCE,
            stack: take_panic_stack(&error.to_string())
                .map_or(BoundaryStack::None, BoundaryStack::Recorded),
        }
    } else {
        CaptureBoundary {
            exception_type: exception_type.to_string(),
            mechanism_type: "generic",
            source: EXCEPTION_SOURCE,
            stack: error.location().map_or(BoundaryStack::None, |location| {
                BoundaryStack::Location(location.file().to_string(), location.line())
            }),
        }
    };
    let error: Box<dyn StdError + Send + Sync> = error.clone().into();
    if let Err(capture) = client.capture_boundary_exception(&*error, boundary) {
        tracing::warn!("PostHog could not capture a Laravel failure: {capture}");
    }
}

/// The type of the error Laravel makes of a caught panic.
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
/// context has the `$request_method` and `$request_path` of the request, and the
/// identity and session of the `X-PostHog-Distinct-Id` and
/// `X-PostHog-Session-Id` headers, which are analytics context and never proof
/// of who the user is. A `RequestContext` that a middleware placed in the
/// request's extensions before this one wins over the headers.
#[derive(Clone, Copy, Debug)]
pub struct PostHogMiddleware {
    tracing_headers: bool,
}

impl Middleware for PostHogMiddleware {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        let context = crate::request_context::from_http_request(
            request.headers(),
            request.method().as_str(),
            request.path(),
            request.extension::<RequestContext>(),
            self.tracing_headers,
        );
        request.extensions_mut().insert(context.clone());
        Ok(context.scope(next.run(request)).await)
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
