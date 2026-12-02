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

use std::error::Error as StdError;
use std::fmt;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

use laravel::auth::Authenticatable;
use laravel::config::{Config, Env};
use laravel::container::{Container, Inject, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::http::{Middleware, Next, Request, Response};
use laravel::time::ToSpan;

use crate::error_tracking::CaptureBoundary;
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
            .every(1.hours(), flush)
            .name("posthog:flush")
            .run_on_shutdown();
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        app.resolve::<Client>().await?;
        Ok(())
    }
}

async fn flush(client: Inject<Client>) {
    client.flush().await;
}

fn capture_failure(client: &Client, error: &laravel::Error) {
    let boundary = CaptureBoundary {
        exception_type: error.type_name().to_string(),
        source: EXCEPTION_SOURCE,
        location: error
            .location()
            .map(|location| (location.file().to_string(), location.line())),
    };
    let error: Box<dyn StdError + Send + Sync> = error.clone().into();
    if let Err(capture) = client.capture_boundary_exception(&*error, boundary) {
        tracing::warn!("PostHog could not capture a Laravel failure: {capture}");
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
