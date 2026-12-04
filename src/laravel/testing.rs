//! A fake PostHog client for an application's tests.

use std::sync::{Arc, Mutex, PoisonError};

use laravel::container::Registrar;
use serde_json::Value;

use crate::Client;

/// Records the events the application captures, in place of sending them.
///
/// Enable the `laravel-testing` feature in `[dev-dependencies]` to use it.
///
/// Install it in a test application with [`PostHogFake::install`], after
/// [`PostHogServiceProvider`](super::PostHogServiceProvider), then read the
/// captured events:
///
/// ```no_run
/// use laravel::testing::prelude::*;
/// use posthog::laravel::{PostHogFake, PostHogServiceProvider};
///
/// # async fn example() {
/// let posthog = PostHogFake::new();
/// let app = Application::configure()
///     .for_testing(env!("CARGO_MANIFEST_DIR"))
///     .with_providers(|providers| {
///         providers.add(PostHogServiceProvider::new());
///     })
///     .with_services({
///         let posthog = posthog.clone();
///         move |app| posthog.install(app)
///     })
///     .create();
///
/// app.get("/checkout").await.assert_ok();
/// posthog.assert_captured("checkout completed");
/// # }
/// ```
///
/// It records every capture, including AI and immediate ones. Each event has
/// the request context applied and its groups in `$groups`, as it would be
/// sent. Feature flags evaluate as missing, and nothing reaches PostHog.
#[derive(Clone, Default)]
pub struct PostHogFake {
    events: Arc<Mutex<Vec<Value>>>,
}

impl PostHogFake {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the application's `posthog::Client` this fake.
    pub fn install(&self, app: &mut Registrar) {
        let events = Arc::clone(&self.events);
        app.singleton_as(move |_| {
            let events = Arc::clone(&events);
            async move {
                let recorder: crate::client::Recorder = Arc::new(move |event| {
                    let event = serde_json::to_value(event).unwrap_or(Value::Null);
                    events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(event);
                });
                Ok(Arc::new(crate::client::recording_client(recorder).await) as Arc<Client>)
            }
        });
    }

    /// The captured events, as JSON with `event`, `distinct_id`, and
    /// `properties`, oldest first.
    pub fn events(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The captured events named `name`.
    pub fn captured(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == name)
            .collect()
    }

    /// # Panics
    ///
    /// Panics when no event named `name` was captured.
    #[track_caller]
    pub fn assert_captured(&self, name: &str) {
        assert!(
            !self.captured(name).is_empty(),
            "expected a `{name}` event, captured: {:?}",
            self.names()
        );
    }

    /// # Panics
    ///
    /// Panics when an event named `name` was captured.
    #[track_caller]
    pub fn assert_not_captured(&self, name: &str) {
        assert!(
            self.captured(name).is_empty(),
            "expected no `{name}` event, captured: {:?}",
            self.names()
        );
    }

    /// # Panics
    ///
    /// Panics when any event was captured.
    #[track_caller]
    pub fn assert_nothing_captured(&self) {
        assert!(
            self.events().is_empty(),
            "expected no events, captured: {:?}",
            self.names()
        );
    }

    fn names(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|event| event["event"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

impl std::fmt::Debug for PostHogFake {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PostHogFake")
            .field("events", &self.names())
            .finish()
    }
}
