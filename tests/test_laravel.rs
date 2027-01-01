#![cfg(feature = "laravel")]

use std::collections::VecDeque;
use std::future::IntoFuture;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use httpmock::prelude::*;
use laravel::auth::{Authenticatable, UserProvider};
use laravel::config::queue::ConnectionConfig;
use laravel::container::Inject;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::PasswordHash;
use laravel::queue::{Driver, Queueable, Reservation, ReservedJob};
use laravel::testing::prelude::*;
#[cfg(feature = "laravel-testing")]
use posthog::laravel::PostHogFake;
use posthog::laravel::{IdentifyUser, PostHogConfig, PostHogServiceProvider};
use posthog::{Client, RequestContext};
use serde_json::Value;

#[derive(Clone)]
struct User {
    id: u64,
}

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ButtonColor {
    Blue,
    SeafoamGreen,
}

#[laravel::feature::flag(name = "new-checkout")]
fn new_checkout(_: &User) -> bool {
    false
}

#[laravel::feature::flag(name = "button-color")]
fn button_color(_: &User) -> Option<ButtonColor> {
    Some(ButtonColor::Blue)
}

struct Team {
    id: u64,
}

impl laravel::feature::HasFeatures for Team {
    fn feature_key(&self) -> laravel::feature::ScopeKey {
        laravel::feature::ScopeKey::new("Team", self.id)
    }
}

#[laravel::feature::flag(name = "team-checkout")]
fn team_checkout(_: &Team) -> bool {
    false
}

#[laravel::feature::flag(name = "local-only")]
fn local_only(_: &User) -> bool {
    true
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

/// A job that captures an event in the context it was dispatched with.
#[derive(Queueable, serde::Serialize, serde::Deserialize)]
struct ShipOrder;

#[laravel::queue::job]
impl ShipOrder {
    async fn handle(self, posthog: Inject<Client>) -> laravel::Result<()> {
        posthog::laravel::with_context(async {
            let context = RequestContext::current().unwrap_or_default();
            posthog.capture(context.event("order shipped"));
        })
        .await;
        Ok(())
    }
}

#[derive(Queueable, serde::Serialize, serde::Deserialize)]
struct ChargeCard;

#[laravel::queue::job]
impl ChargeCard {
    async fn handle(self) -> laravel::Result<()> {
        Err(laravel::Error::new(500, PaymentFailed))
    }
}

/// A queue in memory, so a test runs a real worker without a database.
#[derive(Clone, Default)]
struct MemoryQueue(Arc<Mutex<VecDeque<String>>>);

struct MemoryJob(String);

impl Driver for MemoryQueue {
    type Job = MemoryJob;

    async fn push(&self, _: &str, payload: String, _: Duration) -> laravel::Result<()> {
        self.0.lock().unwrap().push_back(payload);
        Ok(())
    }

    async fn reserve(&self, _: &[String]) -> laravel::Result<Option<MemoryJob>> {
        Ok(self.0.lock().unwrap().pop_front().map(MemoryJob))
    }

    async fn clear(&self, _: &str) -> laravel::Result<u64> {
        Ok(0)
    }
}

impl ReservedJob for MemoryJob {
    fn queue(&self) -> &str {
        "default"
    }

    fn payload(&self) -> &str {
        &self.0
    }

    fn attempts(&self) -> u32 {
        1
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn release(&self, _: Duration) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }
}

/// An application whose jobs wait in memory for `queue:work`, as in
/// production. The `testing` environment would run them inline.
fn with_queue(builder: ApplicationBuilder) -> ApplicationBuilder {
    let queue = MemoryQueue::default();
    builder
        .with_envs([("APP_ENV", "local"), ("QUEUE_CONNECTION", "memory")])
        .with_config(|config, _| {
            let queue = config.section_mut::<laravel::config::queue::Queue>();
            queue.add_connection("memory", ConnectionConfig::custom("memory"));
            queue.failed = laravel::config::queue::FailedJobs::Discard;
        })
        .with_services(move |app| {
            let queue = queue.clone();
            app.queue().extend("memory", move |_, _| {
                let queue = queue.clone();
                async move { Ok(queue) }
            });
        })
}

fn configure(server: &MockServer) -> ApplicationBuilder {
    configure_with(server, PostHogServiceProvider::new())
}

fn configure_with(server: &MockServer, provider: PostHogServiceProvider) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("POSTHOG_PROJECT_TOKEN", "phc_test"),
            ("POSTHOG_HOST", server.base_url().as_str()),
        ])
        .with_providers(move |providers| {
            providers.add(provider);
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
                route.get("/users/{user}", async |posthog: Inject<Client>| {
                    let context = RequestContext::current().unwrap_or_default();
                    posthog.capture(context.event("profile viewed"));
                    "ok"
                });
                route.get("/ship", async || -> laravel::Result<&'static str> {
                    ShipOrder.dispatch().await?;
                    Ok("ok")
                });
                route.get("/charge", async || -> laravel::Result<&'static str> {
                    ChargeCard.dispatch().await?;
                    Ok("ok")
                });
                route.get("/reported", async || -> &'static str {
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    "ok"
                });
                route.get("/report-then-degrade", async || {
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    (laravel::http::StatusCode::INTERNAL_SERVER_ERROR, "degraded")
                });
                #[cfg(feature = "laravel-testing")]
                route.get("/report-twice", async |posthog: Inject<PostHogFake>| {
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    posthog.captured("$exception").len().to_string()
                });
                route.get("/purchase", async |posthog: Inject<Client>| {
                    posthog.capture(posthog::Event::new("purchase", "known-user"));
                    "ok"
                });
                route.get(
                    "/background-fail",
                    async || -> laravel::Result<&'static str> {
                        laravel::task::background(posthog::laravel::with_context(async {
                            Err(laravel::Error::new(500, PaymentFailed))
                        }))?;
                        Ok("ok")
                    },
                );
                route.get(
                    "/flags-for-others",
                    async || -> laravel::Result<&'static str> {
                        use laravel::feature::HasFeatures;
                        User { id: 42 }.features().active(new_checkout).await?;
                        User { id: 99 }.features().active(new_checkout).await?;
                        Ok("ok")
                    },
                );
                route.get("/fake-paths", async |posthog: Inject<Client>| {
                    let mut grouped = posthog::Event::new("grouped", "visitor");
                    grouped.add_group("company", "acme");
                    posthog.capture(grouped);
                    let _ = posthog
                        .capture_immediate(posthog::Event::new("immediate", "visitor"))
                        .await;
                    posthog.capture_ai(posthog::Event::new("$ai_generation", "visitor"));
                    "ok"
                });
                #[cfg(feature = "laravel-opentelemetry")]
                route.get("/report-in-span", async || {
                    use opentelemetry::trace::{
                        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
                    };
                    let span = SpanContext::new(
                        TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap(),
                        SpanId::from_hex("00f067aa0ba902b7").unwrap(),
                        TraceFlags::SAMPLED,
                        false,
                        TraceState::default(),
                    );
                    let guard = opentelemetry::Context::current()
                        .with_remote_span_context(span)
                        .attach();
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    drop(guard);
                    "ok"
                });
                route.get("/report-then-hang", async || -> &'static str {
                    laravel::report(laravel::Error::new(500, PaymentFailed));
                    std::future::pending::<()>().await;
                    "never"
                });
                route.get(
                    "/background",
                    async |posthog: Inject<Client>| -> laravel::Result<&'static str> {
                        let posthog = posthog.clone();
                        laravel::task::background(posthog::laravel::with_context(async move {
                            let context = RequestContext::current().unwrap_or_default();
                            posthog.capture(context.event("background work"));
                            Ok(())
                        }))?;
                        Ok("ok")
                    },
                );
                route.get("/stream", async |posthog: Inject<Client>| {
                    let posthog = posthog.clone();
                    laravel::http::Streamed::channel(move |sender| async move {
                        posthog::laravel::with_context(async {
                            let context = RequestContext::current().unwrap_or_default();
                            posthog.capture(context.event("streamed chunk"));
                        })
                        .await;
                        sender.send("chunk").await?;
                        Ok(())
                    })
                });
                route.get(
                    "/spawn",
                    async |posthog: Inject<Client>| -> laravel::Result<&'static str> {
                        let posthog = posthog.clone();
                        laravel::task::spawn(posthog::laravel::with_context(async move {
                            let context = RequestContext::current().unwrap_or_default();
                            posthog.capture(context.event("spawned work"));
                        }))
                        .await
                        .map_err(|error| laravel::Error::msg(error.to_string()))?;
                        Ok("ok")
                    },
                );
            });
            routing.routes(|route| {
                route.get(
                    "/reset/{token}",
                    async || -> laravel::Result<&'static str> {
                        Err(laravel::Error::new(500, PaymentFailed))
                    },
                );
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
    assert_eq!(properties["$exception_source"], "laravel.reportable");
    assert_eq!(properties["$request_path"], "/fail");
    let exception = &properties["$exception_list"][0];
    assert_eq!(exception["type"], "test_laravel::PaymentFailed");
    assert_eq!(exception["value"], "the payment provider is down");
    assert_eq!(exception["mechanism"]["type"], "middleware");
    assert_eq!(exception["mechanism"]["handled"], false);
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
    assert_eq!(exception["mechanism"]["handled"], false);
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

#[laravel::test]
async fn the_path_is_the_route_pattern_and_the_request_adds_ip_and_user_agent() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/users/42?secret=omit")
        .header("user-agent", "posthoge2e-agent/1.0")
        .with_ip([203, 0, 113, 7])
        .await
        .assert_ok();
    flush(&app).await;

    let properties = &captured.events()[0]["properties"];
    assert_eq!(properties["$request_path"], "/users/{user}");
    assert_eq!(properties["$ip"], "203.0.113.7");
    assert_eq!(properties["$user_agent"], "posthoge2e-agent/1.0");
    assert_eq!(properties["$raw_user_agent"], "posthoge2e-agent/1.0");
}

#[laravel::test]
async fn turning_off_ip_capture_leaves_ip_out() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_CAPTURE_IP", "false")
        .create();

    app.get("/work").with_ip([203, 0, 113, 7]).await.assert_ok();
    flush(&app).await;

    assert!(captured.events()[0]["properties"].get("$ip").is_none());
}

fn posthog_js_cookie(distinct_id: &str, state: &str, session: &str) -> String {
    let now = chrono::Utc::now().timestamp_millis();
    serde_json::json!({
        "distinct_id": distinct_id,
        "$user_state": state,
        "$sesid": [now - 1000, session, now - 60_000],
    })
    .to_string()
}

#[laravel::test]
async fn the_cookie_fallback_is_off_by_default() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/work")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("cookie-user", "identified", "cookie-session"),
        )
        .await
        .assert_ok();
    flush(&app).await;

    let event = &captured.events()[0];
    assert_ne!(event["distinct_id"], "cookie-user");
    assert!(event.get("session_id").is_none_or(Value::is_null));
}

#[laravel::test]
async fn the_cookie_fallback_links_visitors_without_tracing_headers() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_COOKIE_FALLBACK", "true")
        .create();

    app.get("/work")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("anon-123", "anonymous", "cookie-session"),
        )
        .await
        .assert_ok();
    app.get("/work")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("anon-123", "anonymous", "cookie-session"),
        )
        .header("X-PostHog-Distinct-Id", "header-user")
        .await
        .assert_ok();
    app.get("/work")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("anon-123", "anonymous", "cookie-session"),
        )
        .cookie("__ph_opt_in_out_phc_test", "0")
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events[0]["distinct_id"], "anon-123");
    assert_eq!(events[0]["session_id"], "cookie-session");
    assert_eq!(events[0]["options"]["process_person_profile"], false);
    assert_eq!(events[1]["distinct_id"], "header-user");
    assert!(events[1].get("session_id").is_none_or(Value::is_null));
    assert_ne!(events[2]["distinct_id"], "anon-123");
}

#[laravel::test]
async fn the_group_resolver_adds_groups_to_the_requests_events() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let provider = PostHogServiceProvider::new().with_groups(|request| {
        request
            .header("x-company")
            .map(|company| [("company".to_string(), company.to_string())].into())
            .unwrap_or_default()
    });
    let app = configure_with(&server, provider).create();

    app.get("/work")
        .header("x-company", "acme")
        .await
        .assert_ok();
    flush(&app).await;

    assert_eq!(
        captured.events()[0]["properties"]["$groups"]["company"],
        "acme"
    );
}

#[laravel::test]
async fn spawned_tasks_keep_the_request_context() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/spawn")
        .header("X-PostHog-Distinct-Id", "visitor")
        .header("X-PostHog-Session-Id", "session")
        .await
        .assert_ok();
    flush(&app).await;

    let event = &captured.events()[0];
    assert_eq!(event["event"], "spawned work");
    assert_eq!(event["distinct_id"], "visitor");
    assert_eq!(event["session_id"], "session");
    assert_eq!(event["properties"]["$request_path"], "/spawn");
}

#[laravel::test]
async fn a_queued_job_keeps_the_context_of_the_request_that_dispatched_it() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = with_queue(configure(&server))
        .with_env("POSTHOG_CAPTURE_JOBS", "true")
        .create();

    app.get("/ship")
        .header("X-PostHog-Distinct-Id", "visitor")
        .header("X-PostHog-Session-Id", "session")
        .await
        .assert_ok();
    flush(&app).await;
    assert!(captured.events().is_empty(), "the job waits for a worker");
    app.command("queue:work --stop-when-empty")
        .await
        .assert_successful();
    flush(&app).await;

    let events = captured.events();
    let shipped = events
        .iter()
        .find(|event| event["event"] == "order shipped")
        .expect("the job captured its event");
    assert_eq!(shipped["distinct_id"], "visitor");
    assert_eq!(shipped["session_id"], "session");
    assert_eq!(shipped["properties"]["$request_path"], "/ship");
    let job = events
        .iter()
        .find(|event| event["event"] == "laravel_job")
        .expect("job autocapture captured the job");
    assert_eq!(job["distinct_id"], "visitor");
    assert_eq!(job["properties"]["name"], "test_laravel::ShipOrder");
    assert_eq!(job["properties"]["outcome"], "success");
    assert_eq!(job["properties"]["attempts"], 1);
}

#[laravel::test]
async fn a_job_that_fails_on_a_worker_is_captured_once_as_a_task_failure() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = with_queue(configure(&server)).create();

    app.get("/charge")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_ok();
    app.command("queue:work --stop-when-empty").await;
    flush(&app).await;

    let exceptions: Vec<_> = captured
        .events()
        .into_iter()
        .filter(|event| event["event"] == "$exception")
        .collect();
    assert_eq!(exceptions.len(), 1, "{exceptions:#?}");
    let exception = &exceptions[0];
    assert_eq!(exception["distinct_id"], "visitor");
    let properties = &exception["properties"];
    assert_eq!(properties["$exception_source"], "laravel.queue_job");
    let entry = &properties["$exception_list"][0];
    assert_eq!(entry["type"], "test_laravel::PaymentFailed");
    assert_eq!(entry["mechanism"]["type"], "task");
    assert_eq!(entry["mechanism"]["handled"], false);
}

#[laravel::test]
async fn a_job_that_fails_inline_is_captured_by_the_error_handler() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    // The `sync` connection runs the job inline and returns its error to the
    // handler, which fails the request.
    app.get("/charge")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_server_error();
    flush(&app).await;

    let exceptions: Vec<_> = captured
        .events()
        .into_iter()
        .filter(|event| event["event"] == "$exception")
        .collect();
    assert_eq!(exceptions.len(), 1, "{exceptions:#?}");
    assert_eq!(exceptions[0]["distinct_id"], "visitor");
    assert_eq!(
        exceptions[0]["properties"]["$exception_source"],
        "laravel.reportable"
    );
}

#[laravel::test]
async fn request_autocapture_sends_laravel_request_events() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_CAPTURE_REQUESTS", "true")
        .create();

    app.get("/users/42").await.assert_ok();
    app.get("/missing").await.assert_not_found();
    flush(&app).await;

    let requests: Vec<_> = captured
        .events()
        .into_iter()
        .filter(|event| event["event"] == "laravel_request")
        .collect();
    assert_eq!(requests.len(), 2, "{requests:#?}");
    let properties = &requests[0]["properties"];
    assert_eq!(properties["route"], "/users/{user}");
    assert_eq!(properties["method"], "GET");
    assert_eq!(properties["status_code"], 200);
    assert!(properties["duration_ms"].as_f64().unwrap() >= 0.0);
    assert_eq!(requests[1]["properties"]["status_code"], 404);
}

#[laravel::test]
async fn request_autocapture_is_off_by_default() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/users/42").await.assert_ok();
    flush(&app).await;

    assert!(captured
        .events()
        .iter()
        .all(|event| event["event"] != "laravel_request"));
}

#[cfg(feature = "laravel-testing")]
#[laravel::test]
async fn the_fake_records_events_without_sending_them() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let posthog = PostHogFake::new();
    let app = configure(&server)
        .with_services({
            let posthog = posthog.clone();
            move |app| posthog.install(app)
        })
        .create();

    app.get("/work")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_ok();
    app.get("/fail").await.assert_server_error();
    flush(&app).await;

    posthog.assert_captured("work completed");
    posthog.assert_captured("$exception");
    posthog.assert_not_captured("laravel_request");
    assert_eq!(
        posthog.captured("work completed")[0]["distinct_id"],
        "visitor"
    );
    assert!(captured.events().is_empty());
}

#[laravel::test]
async fn the_posthog_feature_store_reads_the_users_flags() {
    use laravel::feature::HasFeatures;

    let server = MockServer::start_async().await;
    let _captured = capture(&server);
    let flags = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .body_includes("\"distinct_id\":\"42\"");
        then.status(200).json_body(serde_json::json!({
            "flags": {
                "new-checkout": {"key": "new-checkout", "enabled": true, "variant": null},
                "button-color": {"key": "button-color", "enabled": true, "variant": "seafoam-green"},
                "posthog-only": {"key": "posthog-only", "enabled": true, "variant": null}
            }
        }));
    });
    let app = configure(&server)
        .with_env("FEATURE_STORE", "posthog")
        .create();

    app.scope(async || {
        let user = User { id: 42 };
        assert!(user.features().active(new_checkout).await.unwrap());
        assert_eq!(
            user.features().value(button_color).await.unwrap(),
            Some(ButtonColor::SeafoamGreen)
        );
        // A flag PostHog doesn't return falls back to its function.
        assert!(user.features().active(local_only).await.unwrap());
        let posthog_only = user.features().find("posthog-only").await.unwrap();
        assert!(
            posthog_only.is_some(),
            "PostHog defines flags Laravel doesn't"
        );
    })
    .await;
    // One evaluation serves every check, and the lookup by name, in the scope.
    assert_eq!(flags.calls(), 1);

    app.scope(async || {
        let user = User { id: 42 };
        assert!(user.features().active(new_checkout).await.unwrap());
        // User 7 has no mocked `/flags`, so its evaluation fails instead of
        // reading user 42's, and its `#[flag]` function decides.
        let other = User { id: 7 };
        assert!(!other.features().active(new_checkout).await.unwrap());
    })
    .await;
    // A new scope evaluates again, and another user is evaluated separately.
    assert_eq!(
        flags.calls(),
        2,
        "only user 42's /flags requests match the mock"
    );
}

#[laravel::test]
async fn an_unreadable_flag_falls_back_to_its_function() {
    use laravel::feature::HasFeatures;

    let server = MockServer::start_async().await;
    let _captured = capture(&server);
    server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200).json_body(serde_json::json!({
            "flags": {
                "local-only": {"value": false, "metadata": {"id": "5"}},
                "new-checkout": {"value": true}
            }
        }));
    });
    let app = configure(&server)
        .with_env("FEATURE_STORE", "posthog")
        .create();

    app.scope(async || {
        let user = User { id: 42 };
        assert!(user.features().active(local_only).await.unwrap());
        assert!(user.features().active(new_checkout).await.unwrap());
    })
    .await;
}

#[laravel::test]
async fn posthog_doctor_checks_the_configuration_without_a_network_request() {
    let server = MockServer::start_async().await;
    let ok = configure(&server).create();
    ok.command("posthog:doctor").await.assert_successful();

    let missing = configure(&server)
        .with_env("POSTHOG_PROJECT_TOKEN", "")
        .create();
    missing.command("posthog:doctor").await.assert_failed();

    let personal = configure(&server)
        .with_env("POSTHOG_PROJECT_TOKEN", "phx_personal")
        .create();
    personal.command("posthog:doctor").await.assert_failed();
}

#[laravel::test]
async fn posthog_test_sends_one_event_only_when_asked() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.command("posthog:test").await.assert_failed();
    assert!(captured.events().is_empty());

    app.command("posthog:test --send").await.assert_successful();
    let events = captured.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "posthog test event");
    assert!(events[0]["distinct_id"]
        .as_str()
        .unwrap()
        .starts_with("posthog-test-"));
}

#[laravel::test]
async fn a_reported_error_is_captured_as_handled() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/reported")
        .header("X-PostHog-Distinct-Id", "visitor")
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1, "{events:#?}");
    let exception = &events[0]["properties"]["$exception_list"][0];
    assert_eq!(events[0]["distinct_id"], "visitor");
    assert_eq!(exception["mechanism"]["type"], "generic");
    assert_eq!(exception["mechanism"]["handled"], true);
}

#[laravel::test]
async fn background_tasks_and_streamed_bodies_keep_the_request_context() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    for path in ["/background", "/stream"] {
        app.get(path)
            .header("X-PostHog-Distinct-Id", "visitor")
            .header("X-PostHog-Session-Id", "session")
            .await
            .assert_ok();
    }
    app.scope(async || {}).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    flush(&app).await;

    let events = captured.events();
    for (name, path) in [
        ("background work", "/background"),
        ("streamed chunk", "/stream"),
    ] {
        let event = events
            .iter()
            .find(|event| event["event"] == name)
            .unwrap_or_else(|| panic!("no {:?} event in {:#?}", name, events));
        assert_eq!(event["distinct_id"], "visitor");
        assert_eq!(event["session_id"], "session");
        assert_eq!(event["properties"]["$request_path"], path);
    }
}

#[laravel::test]
async fn a_failure_reported_before_the_request_is_cancelled_is_still_captured() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    let request = app
        .get("/report-then-hang")
        .header("X-PostHog-Distinct-Id", "visitor")
        .into_future();
    // The client gives up, so the request's future is dropped mid-flight.
    assert!(tokio::time::timeout(Duration::from_millis(200), request)
        .await
        .is_err());
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1, "{events:#?}");
    assert_eq!(events[0]["event"], "$exception");
    assert_eq!(events[0]["distinct_id"], "visitor");
}

fn flags_mock<'a>(server: &'a MockServer, distinct_id: &str) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .body_includes(format!("\"distinct_id\":\"{distinct_id}\""));
        then.status(200).json_body(serde_json::json!({
            "flags": {
                "new-checkout": {"key": "new-checkout", "enabled": true, "variant": null},
                "team-checkout": {"key": "team-checkout", "enabled": true, "variant": null}
            }
        }));
    })
}

fn named<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["event"] == name)
        .collect()
}

#[laravel::test]
async fn an_explicit_identity_isnt_the_anonymous_cookie_visitor() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_COOKIE_FALLBACK", "true")
        .create();

    app.get("/purchase")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("anon-123", "anonymous", "cookie-session"),
        )
        .await
        .assert_ok();
    flush(&app).await;

    let event = &captured.events()[0];
    assert_eq!(event["distinct_id"], "known-user");
    assert!(
        event["options"].get("process_person_profile").is_none(),
        "{:#?}",
        event
    );
}

#[laravel::test]
async fn request_autocapture_attributes_the_request_to_the_logged_in_user() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_CAPTURE_REQUESTS", "true")
        .create();

    app.get("/users/42")
        .header("X-PostHog-Distinct-Id", "visitor")
        .acting_as(&User { id: 42 })
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    let request = named(&events, "laravel_request")[0];
    assert_eq!(request["distinct_id"], "42");
}

#[cfg(feature = "laravel-opentelemetry")]
#[laravel::test]
async fn a_reported_failure_keeps_the_span_it_was_reported_in() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/report-in-span").await.assert_ok();
    flush(&app).await;

    let properties = &captured.events()[0]["properties"];
    assert_eq!(properties["$trace_id"], "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(properties["$span_id"], "00f067aa0ba902b7");
}

#[laravel::test]
async fn a_reported_failure_stays_handled_when_the_handler_returns_a_500() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/report-then-degrade").await.assert_server_error();
    flush(&app).await;

    let events = captured.events();
    assert_eq!(events.len(), 1, "{:#?}", events);
    let mechanism = &events[0]["properties"]["$exception_list"][0]["mechanism"];
    assert_eq!(mechanism["type"], "generic");
    assert_eq!(mechanism["handled"], true);
}

#[cfg(feature = "laravel-testing")]
#[laravel::test]
async fn only_the_latest_reported_failure_waits_for_the_response() {
    let server = MockServer::start_async().await;
    let posthog = PostHogFake::new();
    let app = configure(&server)
        .with_services({
            let posthog = posthog.clone();
            move |app| {
                posthog.install(app);
                app.instance(posthog);
            }
        })
        .create();

    app.get("/report-twice").await.assert_ok().assert_see("1");
    assert_eq!(posthog.captured("$exception").len(), 2);
}

#[laravel::test]
async fn the_cookie_value_is_decoded_once() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server)
        .with_env("POSTHOG_COOKIE_FALLBACK", "true")
        .create();

    app.get("/work")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("customer%2Fwest", "identified", "cookie-session"),
        )
        .await
        .assert_ok();
    flush(&app).await;

    assert_eq!(captured.events()[0]["distinct_id"], "customer%2Fwest");
}

#[laravel::test]
async fn a_route_outside_the_web_and_api_groups_keeps_its_raw_path_out() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/reset/secret-token-999")
        .await
        .assert_server_error();
    flush(&app).await;

    let event = &captured.events()[0];
    assert_eq!(event["event"], "$exception");
    assert!(
        !event.to_string().contains("secret-token-999"),
        "{:#?}",
        event
    );
}

#[laravel::test]
async fn a_failing_background_task_keeps_the_request_context() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = configure(&server).create();

    app.get("/background-fail")
        .header("X-PostHog-Distinct-Id", "visitor-bg")
        .header("X-PostHog-Session-Id", "session-bg")
        .await
        .assert_ok();
    app.scope(async || {}).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    flush(&app).await;

    let events = captured.events();
    let exception = named(&events, "$exception")[0];
    assert_eq!(exception["distinct_id"], "visitor-bg");
    assert_eq!(exception["session_id"], "session-bg");
}

#[laravel::test]
async fn queued_jobs_carry_no_visitor_ip_or_user_agent() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let app = with_queue(configure(&server)).create();

    app.get("/ship")
        .header("X-PostHog-Distinct-Id", "visitor")
        .header("user-agent", "posthoge2e-agent/1.0")
        .with_ip([203, 0, 113, 7])
        .await
        .assert_ok();
    app.command("queue:work --stop-when-empty")
        .await
        .assert_successful();
    flush(&app).await;

    let events = captured.events();
    let shipped = named(&events, "order shipped")[0];
    assert_eq!(shipped["distinct_id"], "visitor");
    let properties = &shipped["properties"];
    assert!(properties.get("$ip").is_none(), "{:#?}", properties);
    assert!(properties.get("$user_agent").is_none(), "{:#?}", properties);
    assert!(
        properties.get("$raw_user_agent").is_none(),
        "{:#?}",
        properties
    );
}

#[cfg(feature = "laravel-testing")]
#[laravel::test]
async fn the_fake_records_every_capture_path_as_it_would_be_sent() {
    let server = MockServer::start_async().await;
    let posthog = PostHogFake::new();
    let app = configure(&server)
        .with_services({
            let posthog = posthog.clone();
            move |app| posthog.install(app)
        })
        .create();

    app.get("/fake-paths").await.assert_ok();

    assert_eq!(
        posthog.captured("grouped")[0]["properties"]["$groups"]["company"],
        "acme"
    );
    posthog.assert_captured("immediate");
    posthog.assert_captured("$ai_generation");
}

#[laravel::test]
async fn bulk_loading_evaluates_users_concurrently() {
    let server = MockServer::start_async().await;
    let _captured = capture(&server);
    server.mock(|when, then| {
        when.method(POST).path("/flags/");
        then.status(200)
            .delay(Duration::from_millis(300))
            .json_body(serde_json::json!({ "flags": {} }));
    });
    let app = configure(&server)
        .with_env("FEATURE_STORE", "posthog")
        .create();

    let elapsed = app
        .scope(async || {
            let users: Vec<_> = (1..=4).map(|id| User { id }).collect();
            let started = std::time::Instant::now();
            laravel::feature::load(new_checkout, &users).await.unwrap();
            started.elapsed()
        })
        .await;
    assert!(elapsed < Duration::from_millis(900), "{:?}", elapsed);
}

#[laravel::test]
async fn a_team_and_a_user_with_the_same_id_are_evaluated_separately() {
    use laravel::feature::HasFeatures;

    let server = MockServer::start_async().await;
    let _captured = capture(&server);
    let flags = flags_mock(&server, "42");
    let app = configure(&server)
        .with_env("FEATURE_STORE", "posthog")
        .create();

    app.scope(async || {
        assert!(User { id: 42 }
            .features()
            .active(new_checkout)
            .await
            .unwrap());
        assert!(Team { id: 42 }
            .features()
            .active(team_checkout)
            .await
            .unwrap());
    })
    .await;
    assert_eq!(flags.calls(), 2);
}

#[laravel::test]
async fn flags_use_the_request_groups_only_for_the_requests_own_identity() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let with_groups = server.mock(|when, then| {
        when.method(POST)
            .path("/flags/")
            .body_includes("\"distinct_id\":\"42\"")
            .body_includes("\"groups\":{\"company\":\"acme\"}");
        then.status(200).json_body(serde_json::json!({
            "flags": {"new-checkout": {"key": "new-checkout", "enabled": true, "variant": null}}
        }));
    });
    let others = flags_mock(&server, "99");
    let provider = PostHogServiceProvider::new()
        .with_groups(|_| [("company".to_string(), "acme".to_string())].into());
    let app = configure_with(&server, provider)
        .with_env("FEATURE_STORE", "posthog")
        .create();

    app.get("/flags-for-others")
        .header("X-PostHog-Session-Id", "session")
        .acting_as(&User { id: 42 })
        .await
        .assert_ok();
    flush(&app).await;

    assert_eq!(with_groups.calls(), 1, "user 42's /flags has the groups");
    assert_eq!(others.calls(), 1);
    let events = captured.events();
    let other = named(&events, "$feature_flag_called")
        .into_iter()
        .find(|event| event["distinct_id"] == "99")
        .expect("user 99's flag was called");
    assert!(other["properties"].get("$groups").is_none(), "{:#?}", other);
    assert!(
        other.get("session_id").is_none_or(Value::is_null),
        "{:#?}",
        other
    );
}

#[laravel::test]
async fn another_users_flags_dont_take_the_anonymous_cookie_visitor() {
    let server = MockServer::start_async().await;
    let captured = capture(&server);
    let _user = flags_mock(&server, "42");
    let _other = flags_mock(&server, "99");
    let app = configure(&server)
        .with_env("FEATURE_STORE", "posthog")
        .with_env("POSTHOG_COOKIE_FALLBACK", "true")
        .create();

    app.get("/flags-for-others")
        .cookie(
            "ph_phc_test_posthog",
            posthog_js_cookie("anon-123", "anonymous", "cookie-session"),
        )
        .await
        .assert_ok();
    flush(&app).await;

    let events = captured.events();
    let called = named(&events, "$feature_flag_called");
    assert_eq!(called.len(), 2, "{:#?}", events);
    for event in called {
        assert!(
            event["options"].get("process_person_profile").is_none(),
            "{:#?}",
            event
        );
    }
}
