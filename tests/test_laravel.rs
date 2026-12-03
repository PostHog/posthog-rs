#![cfg(feature = "laravel")]

use std::sync::{Arc, Mutex};

use httpmock::prelude::*;
use laravel::auth::{Authenticatable, UserProvider};
use laravel::container::Inject;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::PasswordHash;
use laravel::testing::prelude::*;
use posthog::laravel::{IdentifyUser, PostHogConfig, PostHogServiceProvider};
use posthog::{Client, RequestContext};
use serde_json::Value;

#[derive(Clone)]
struct User {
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

struct Users;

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

#[derive(Debug, thiserror::Error)]
#[error("the payment provider is down")]
struct PaymentFailed;

fn configure(server: &MockServer) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("POSTHOG_PROJECT_TOKEN", "phc_test"),
            ("POSTHOG_HOST", server.base_url().as_str()),
        ])
        .with_providers(|providers| {
            providers.add(PostHogServiceProvider);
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
                route.get("/work", async |posthog: Inject<Client>| {
                    let context = RequestContext::current().expect("the request has a context");
                    posthog.capture(context.event("work completed"));
                    "ok"
                });
                route.get("/fail", async || -> laravel::Result<&'static str> {
                    Err(laravel::Error::new(500, PaymentFailed))
                });
                route.get("/panic", async || -> &'static str {
                    panic!("the cart is gone")
                });
                route.get("/missing", async || -> laravel::Result<&'static str> {
                    laravel::abort!(404)
                });
            });
        })
}

struct Captured(Arc<Mutex<Vec<Value>>>);

impl Captured {
    fn events(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }
}

/// Records each event the client sends to the mock.
fn capture(server: &MockServer) -> Captured {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    server.mock(move |when, then| {
        when.method(POST)
            .path("/i/v1/analytics/events")
            .is_true(move |request| {
                let body: Value = serde_json::from_slice(request.body_ref()).unwrap();
                if let Some(batch) = body["batch"].as_array() {
                    sink.lock().unwrap().extend(batch.iter().cloned());
                }
                true
            });
        then.status(200)
            .json_body(serde_json::json!({ "results": {} }));
    });
    Captured(events)
}

async fn flush(app: &Application) {
    app.resolve::<Client>().await.flush().await;
}

#[laravel::test]
async fn captures_take_the_tracing_headers_and_request_metadata() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/work?secret=omit")
        .header("X-PostHog-Distinct-Id", " visitor ")
        .header("X-PostHog-Session-Id", "session")
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "work completed");
    assert_eq!(events[0]["distinct_id"], "visitor");
    assert_eq!(events[0]["session_id"], "session");
    let properties = &events[0]["properties"];
    assert_eq!(properties["$request_method"], "GET");
    assert_eq!(properties["$request_path"], "/work");
}

#[laravel::test]
async fn the_logged_in_user_wins_over_the_header() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/work")
        .header("X-PostHog-Distinct-Id", "visitor")
        .header("X-PostHog-Session-Id", "session")
        .acting_as(&User { id: 42 })
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events[0]["distinct_id"], "42");
    assert_eq!(events[0]["session_id"], "session");
}

#[laravel::test]
async fn ignoring_tracing_headers_keeps_the_request_personless() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_TRACING_HEADERS", "false")
        .create();

    app.get("/work")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    assert_ne!(events[0]["distinct_id"], "visitor");
    assert_eq!(events[0]["options"]["process_person_profile"], false);
}

#[laravel::test]
async fn failures_are_captured_with_the_request_context() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/fail")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_server_error();
    app.get("/missing").await.assert_not_found();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1, "a 404 is not a failure: {events:?}");
    let event = &events[0];
    assert_eq!(event["event"], "$exception");
    assert_eq!(event["distinct_id"], "visitor");
    let properties = &event["properties"];
    assert_eq!(properties["$exception_source"], "laravel.error_handler");
    assert_eq!(properties["$request_path"], "/fail");
    let exception = &properties["$exception_list"][0];
    assert_eq!(exception["type"], "test_laravel::PaymentFailed");
    assert_eq!(exception["value"], "the payment provider is down");
    assert_eq!(exception["mechanism"]["type"], "generic");
    assert_eq!(exception["mechanism"]["handled"], true);
    let frame = &exception["stacktrace"]["frames"][0];
    assert!(frame["filename"]
        .as_str()
        .unwrap()
        .ends_with("tests/test_laravel.rs"));
}

#[laravel::test]
async fn disabling_exception_capture_skips_failures() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_CAPTURE_EXCEPTIONS", "false")
        .create();

    app.get("/fail").await.assert_server_error();
    flush(&app).await;

    assert!(captured.events().is_empty());
}

#[laravel::test]
async fn the_application_can_change_the_settings() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_config(|config, _| {
            config.section_mut::<PostHogConfig>().enabled = false;
        })
        .create();

    app.get("/work").await.assert_ok();
    app.get("/fail").await.assert_server_error();
    flush(&app).await;

    assert!(captured.events().is_empty());
}

#[laravel::test]
async fn the_flush_tick_sends_queued_events() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/work").await.assert_ok();
    app.tick("posthog:flush").await.unwrap();

    assert_eq!(captured.events().len(), 1);
}

#[laravel::test]
async fn panics_are_captured() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/panic").await.assert_server_error();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1);
    let exception = &events[0]["properties"]["$exception_list"][0];
    assert_eq!(exception["type"], "laravel::errors::panic::Panic");
    assert_eq!(exception["mechanism"]["type"], "panic");
    assert_eq!(exception["mechanism"]["handled"], true);
    let frames = exception["stacktrace"]["frames"]
        .as_array()
        .expect("the panic has a stack trace");
    let handler = frames
        .iter()
        .rposition(|frame| {
            frame["function"]
                .as_str()
                .is_some_and(|function| function.contains("test_laravel"))
        })
        .expect("the stack has the handler that panicked");
    assert!(frames[handler]["in_app"].as_bool().unwrap());
    assert!(exception["value"]
        .as_str()
        .unwrap()
        .ends_with("the cart is gone"));
}
