//! A small Laravel Rust application with PostHog registered.
//!
//! Run with Rust 1.99 or later:
//!   cargo run --example laravel --features laravel -- key:generate --show
//!   APP_ENV=local APP_KEY=base64:... POSTHOG_PROJECT_TOKEN=phc_... \
//!     cargo run --example laravel --features laravel -- serve
//!
//! `APP_ENV=local` lets requests to `127.0.0.1` through Laravel's trusted-host
//! check. Then send requests to http://127.0.0.1:8000:
//!
//! - `GET /work` captures an event with the request context.
//! - `POST /login/{id}` logs in user `id`; send its session cookie to later
//!   requests to identify them. It needs the `XSRF-TOKEN` cookie, from any
//!   earlier response, as the `X-XSRF-TOKEN` header.
//! - `GET /fail` returns a 500, which is captured as an `$exception`.
//! - `GET /panic` panics, which is captured as an `$exception` too.
//! - `GET /missing` returns a 404, which isn't captured.
//! - `GET /users/{user}` captures an event whose `$request_path` is `/users/{user}`.
//! - `GET /spawn` captures an event from a spawned task, in the request's context.
//! - `GET /flag` reads the `new-checkout` PostHog flag for the logged-in user, with
//!   `FEATURE_STORE=posthog`.
//!
//! Send `X-PostHog-Distinct-Id` and `X-PostHog-Session-Id` to set the request's
//! identity and session, as a frontend SDK with tracing headers does. Stop the
//! server with Ctrl-C to flush the queued events.

#[cfg(feature = "laravel")]
mod app {
    use std::process::ExitCode;

    use laravel::auth::{Auth, Authenticatable, UserProvider};
    use laravel::container::Inject;
    use laravel::hash::PasswordHash;
    use laravel::prelude::*;
    use posthog::laravel::{IdentifyUser, PostHogServiceProvider};
    use posthog::{Client, RequestContext};

    #[derive(Clone)]
    pub struct User {
        id: u64,
    }

    impl Authenticatable for User {
        type Id = u64;

        fn auth_id(&self) -> u64 {
            self.id
        }

        fn auth_password(&self) -> Option<&PasswordHash> {
            None
        }

        fn remember_token(&self) -> Option<&str> {
            None
        }
    }

    /// Every ID is a user, so the example needs no database.
    pub struct Users;

    impl UserProvider for Users {
        type User = User;

        async fn find(&self, id: &u64) -> laravel::Result<Option<User>> {
            Ok(Some(User { id: *id }))
        }

        async fn find_for_login(&self, _: &str) -> laravel::Result<Option<User>> {
            Ok(None)
        }

        async fn update_password(&self, _: &User, _: &PasswordHash) -> laravel::Result<()> {
            Ok(())
        }

        async fn update_remember_token(&self, _: &User, _: &str) -> laravel::Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct PaymentFailed;

    impl std::fmt::Display for PaymentFailed {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("the payment provider is down")
        }
    }

    impl std::error::Error for PaymentFailed {}

    async fn work(posthog: Inject<Client>, request: Request) -> &'static str {
        let context = RequestContext::current().unwrap_or_default();
        let mut event = context.event("work completed");
        if let Some(run) = request.header("x-example-run") {
            event.insert_prop("example_run", run).ok();
        }
        posthog.capture(event);
        "work completed\n"
    }

    async fn login(Params(id): Params<u64>, auth: Auth<User>) -> laravel::Result<String> {
        auth.login(&User { id }).await?;
        Ok(format!("logged in as {id}\n"))
    }

    async fn fail() -> laravel::Result<&'static str> {
        Err(laravel::Error::new(500, PaymentFailed))
    }

    async fn panics() -> &'static str {
        panic!("the cart is gone")
    }

    async fn missing() -> laravel::Result<&'static str> {
        laravel::abort!(404)
    }

    async fn profile(posthog: Inject<Client>) -> &'static str {
        let context = RequestContext::current().unwrap_or_default();
        posthog.capture(context.event("profile viewed"));
        "profile viewed\n"
    }

    async fn spawn(posthog: Inject<Client>) -> laravel::Result<&'static str> {
        laravel::task::spawn(posthog::laravel::with_context(async move {
            let context = RequestContext::current().unwrap_or_default();
            posthog.capture(context.event("spawned work"));
        }))
        .await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
        Ok("spawned work\n")
    }

    #[laravel::feature::flag(name = "new-checkout")]
    fn new_checkout(_: &User) -> bool {
        false
    }

    async fn flag(auth: Auth<User>) -> laravel::Result<String> {
        use laravel::feature::OptionalFeatures as _;
        let user = auth.user().await?;
        let active = user.as_ref().features().active(new_checkout).await?;
        Ok(format!("new-checkout: {active}\n"))
    }

    pub fn main() -> ExitCode {
        Application::configure()
            .with_providers(|providers| {
                providers.add(PostHogServiceProvider::new());
            })
            .with_auth(|auth, _| {
                auth.session::<Users>();
            })
            .with_services(|app| {
                app.instance(Users);
            })
            .with_middleware(|middleware, _| {
                middleware.web(|web| {
                    web.append(IdentifyUser::<User>::new());
                });
            })
            .with_routing(|routing, _| {
                routing.web(|route| {
                    route.get("/work", work);
                    route.post("/login/{id}", login);
                    route.get("/fail", fail);
                    route.get("/panic", panics);
                    route.get("/missing", missing);
                    route.get("/users/{user}", profile);
                    route.get("/spawn", spawn);
                    route.get("/flag", flag);
                });
            })
            .run()
    }
}

#[cfg(feature = "laravel")]
fn main() -> std::process::ExitCode {
    app::main()
}

#[cfg(not(feature = "laravel"))]
fn main() {
    eprintln!("Run this example with `--features laravel` on Rust 1.99 or later.");
}
