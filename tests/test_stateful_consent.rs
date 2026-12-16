#![cfg(feature = "stateful")]

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use httpmock::{Method::POST, MockServer};
use posthog::stateful::{
    CaptureOutcome, Client, Config, DeliveryOutcome, DrainReport, Identify, Persistence,
    PersistenceOutcome,
};
use posthog::Event;
use serde_json::{json, Value};
use uuid::Uuid;

fn config() -> Config {
    let mut conf = Config::new("phc_test");
    conf.preload_feature_flags = false;
    conf.persistence = Persistence::Memory;
    conf.host = "http://127.0.0.1:1".into();
    conf.bootstrap_anonymous_id = Some("anonymous".into());
    conf.flush_at = 1000;
    conf.flush_interval = Duration::from_secs(3600);
    conf.capture_compression = None;
    conf.shutdown_timeout = Duration::ZERO;
    conf
}

fn observed(mut conf: Config) -> (Client, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    conf.before_send(move |event| {
        seen.lock().unwrap().push(event.clone());
        Some(event)
    });
    (Client::init_blocking(conf), events)
}

fn accepted(outcome: CaptureOutcome) {
    assert!(
        matches!(outcome, CaptureOutcome::Accepted { .. }),
        "{:?}",
        outcome
    );
}

struct Directory {
    path: std::path::PathBuf,
    server: MockServer,
}
impl Directory {
    fn new() -> Self {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(200);
        });
        Self {
            path: std::env::temp_dir().join(format!("posthog-consent-{}", Uuid::now_v7())),
            server,
        }
    }
    fn config(&self) -> Config {
        let mut conf = config();
        conf.persistence = Persistence::Directory(self.path.clone());
        conf.host = self.server.base_url();
        // Shutdown returns once the workers stop; the deadline only bounds the
        // wait. A loaded runner must not expire it before state is persisted
        // and storage is released.
        conf.shutdown_timeout = Duration::from_secs(30);
        conf
    }
    fn state_path(&self) -> std::path::PathBuf {
        std::fs::read_dir(&self.path)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("state.json")
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state_path()).unwrap()).unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Shuts down a client whose storage is opened again. The client releases its
/// storage only after delivery stops, so a reopen after a timed-out shutdown
/// falls back to memory.
fn close_before_reopen(client: Client) -> DrainReport {
    let report = client.shutdown_blocking(None);
    assert_eq!(report.delivery, DeliveryOutcome::Stopped);
    report
}

#[cfg(feature = "async-client")]
async fn close_before_reopen_async(client: Client) -> DrainReport {
    let report = client.shutdown(None).await;
    assert_eq!(report.delivery, DeliveryOutcome::Stopped);
    report
}

#[test]
fn concurrent_choices_coalesce_without_reverting_the_final_revision() {
    let directory = Directory::new();
    let client = Arc::new(Client::init_blocking(directory.config()));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let client = client.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    client.opt_out();
                    client.opt_in();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    client.opt_out();
    assert!(client.is_opt_out());
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    assert!(client.is_opt_out());
    assert_eq!(directory.state()["state"]["opt_out"], true);
}

#[test]
fn toggles_are_immediate_and_blocked_capture_never_runs_hooks() {
    let (client, events) = observed(config());
    assert!(!client.is_opt_out());
    accepted(client.capture("before"));
    client.opt_out();
    client.opt_out();
    assert!(client.is_opt_out());
    assert_eq!(client.capture("blocked"), CaptureOutcome::OptedOut);
    assert_eq!(client.screen("blocked"), CaptureOutcome::OptedOut);
    assert_eq!(events.lock().unwrap().len(), 1);
    client.opt_in();
    client.opt_in();
    assert!(!client.is_opt_out());
    accepted(client.capture("after"));
    assert_eq!(events.lock().unwrap().len(), 2);
}

#[test]
fn disabled_and_closed_clients_cannot_be_opted_in() {
    for disabled in [false, true] {
        let mut conf = config();
        conf.disabled = disabled;
        let client = Client::init_blocking(conf);
        if !disabled {
            client.shutdown_blocking(None);
        }
        client.opt_in();
        client.opt_out();
        client.reset();
        assert!(client.is_opt_out());
        assert_eq!(
            client.capture("blocked"),
            if disabled {
                CaptureOutcome::Disabled
            } else {
                CaptureOutcome::Closed
            }
        );
    }
}

#[test]
fn reset_restores_configured_default_and_clears_persisted_override() {
    for default in [false, true] {
        let directory = Directory::new();
        let mut conf = directory.config();
        conf.opt_out = default;
        let client = Client::init_blocking(conf);
        assert_eq!(client.is_opt_out(), default);
        if default {
            client.opt_in()
        } else {
            client.opt_out()
        }
        assert_eq!(client.is_opt_out(), !default);
        client.reset();
        assert_eq!(client.is_opt_out(), default);
        assert_ne!(client.get_distinct_id(), "anonymous");
        assert_eq!(
            close_before_reopen(client).state,
            PersistenceOutcome::Persisted
        );
        assert!(directory.state()["state"]["opt_out"].is_null());
        // Absence is not frozen to the previous launch's default.
        let mut conf = directory.config();
        conf.opt_out = !default;
        let client = Client::init_blocking(conf);
        assert_eq!(client.is_opt_out(), !default);
    }
}

#[test]
fn persisted_explicit_choice_wins_over_opposite_startup_default() {
    for choice in [false, true] {
        let directory = Directory::new();
        let client = Client::init_blocking(directory.config());
        if choice {
            client.opt_out()
        } else {
            client.opt_in()
        }
        assert_eq!(
            close_before_reopen(client).state,
            PersistenceOutcome::Persisted
        );
        assert_eq!(directory.state()["version"], 1);
        assert_eq!(directory.state()["state"]["opt_out"], choice);
        let mut conf = directory.config();
        conf.opt_out = !choice;
        let (client, events) = observed(conf);
        assert_eq!(client.is_opt_out(), choice);
        if choice {
            assert_eq!(client.capture("early"), CaptureOutcome::OptedOut);
            assert!(events.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn identify_while_out_changes_identity_without_link_replay_or_property_dedup() {
    let (client, events) = observed(config());
    client.opt_out();
    let mut input = Identify::new("A");
    input.set.insert("plan".into(), json!("pro"));
    client.identify(input.clone());
    client.identify(input.clone());
    assert_eq!(client.get_distinct_id(), "A");
    assert!(events.lock().unwrap().is_empty());
    client.opt_in();
    client.identify("A");
    assert!(events.lock().unwrap().is_empty());
    client.identify(input.clone());
    client.identify(input);
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].event_name(), "$set");
    assert_eq!(seen[0].distinct_id(), "A");
}

#[test]
fn alias_is_a_noop_while_out_and_properties_remain_retryable() {
    let mut conf = config();
    conf.opt_out = true;
    let (client, events) = observed(conf);
    client.alias("alias");
    client.opt_in();
    accepted(client.capture("still-anonymous"));
    assert_eq!(
        events.lock().unwrap()[0].options()["process_person_profile"],
        false
    );
    client.create_person_profile();
    assert_eq!(events.lock().unwrap()[1].event_name(), "$set");
    client.opt_out();
    let set = HashMap::from([("plan".into(), json!("pro"))]);
    client.set_person_properties(set.clone());
    assert_eq!(events.lock().unwrap().len(), 2);
    client.opt_in();
    client.set_person_properties(set.clone());
    client.set_person_properties(set);
    assert_eq!(events.lock().unwrap().len(), 3);
}

#[test]
fn profile_creation_while_out_turns_processing_on_without_an_event() {
    let mut conf = config();
    conf.opt_out = true;
    let (client, events) = observed(conf);
    client.create_person_profile();
    assert!(events.lock().unwrap().is_empty());
    client.opt_in();
    accepted(client.capture("processed"));
    // Processing is already on, so no $set follows.
    client.create_person_profile();
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].options()["process_person_profile"], true);
}

#[test]
fn restored_opt_out_precedes_bootstrap_reconciliation_and_hooks() {
    for same_id in [false, true] {
        let directory = Directory::new();
        let client = Client::init_blocking(directory.config());
        client.opt_out();
        assert_eq!(
            close_before_reopen(client).state,
            PersistenceOutcome::Persisted
        );
        let mut conf = directory.config();
        conf.bootstrap_anonymous_id = None;
        let id = if same_id { "anonymous" } else { "A" };
        conf.bootstrap_identified_id = Some(id.into());
        let (client, events) = observed(conf);
        assert!(client.is_opt_out());
        assert_eq!(client.get_distinct_id(), id);
        assert!(events.lock().unwrap().is_empty());
        client.opt_in();
        assert_eq!(client.get_distinct_id(), id);
        client.identify(id);
        assert!(events.lock().unwrap().is_empty());
    }
}

#[test]
fn permitted_hook_can_finish_after_opt_out_and_nested_capture_checks_new_consent() {
    for reenable in [false, true] {
        let server = MockServer::start();
        let request = server.mock(|when, then| {
            when.method(POST).body_includes("permitted");
            then.status(200);
        });
        let holder = Arc::new(Mutex::new(Weak::<Client>::new()));
        let hook_holder = holder.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut conf = config();
        conf.host = server.base_url();
        conf.before_send(move |event| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let client = hook_holder.lock().unwrap().upgrade().unwrap();
            client.opt_out();
            assert_eq!(client.capture("nested"), CaptureOutcome::OptedOut);
            if reenable {
                client.opt_in();
            }
            Some(event)
        });
        let client = Arc::new(Client::init_blocking(conf));
        *holder.lock().unwrap() = Arc::downgrade(&client);
        let capturing = client.clone();
        let thread = std::thread::spawn(move || capturing.capture("permitted"));
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        client.opt_out();
        assert_eq!(client.capture("blocked"), CaptureOutcome::OptedOut);
        release_tx.send(()).unwrap();
        accepted(thread.join().unwrap());
        assert_eq!(client.is_opt_out(), !reenable);
        client.flush_blocking();
        request.assert_calls(1);
    }
}

#[test]
fn a_missing_consent_choice_follows_the_configured_default_and_keeps_the_identity() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    close_before_reopen(client);
    let mut state = directory.state();
    state["state"].as_object_mut().unwrap().remove("opt_out");
    let bytes = serde_json::to_vec(&state).unwrap();
    std::fs::write(directory.state_path(), &bytes).unwrap();
    let errors = Arc::new(Mutex::new(0));
    let seen_errors = errors.clone();
    let mut conf = directory.config();
    conf.opt_out = true;
    conf.on_error(move |error| {
        if matches!(error, posthog::PostHogError::Storage(_)) {
            *seen_errors.lock().unwrap() += 1;
        }
    });
    let client = Client::init_blocking(conf);
    assert!(!client.is_disabled());
    assert!(client.is_opt_out());
    assert_eq!(client.get_distinct_id(), "anonymous");
    assert_eq!(client.capture("blocked"), CaptureOutcome::OptedOut);
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    assert_eq!(
        *errors.lock().unwrap(),
        0,
        "the state file is still readable"
    );
    close_before_reopen(client);
    assert_eq!(directory.state()["state"]["opt_out"], Value::Null);
    let restored = Client::init_blocking(directory.config());
    assert!(!restored.is_opt_out());
    assert_eq!(restored.get_anonymous_id(), "anonymous");
    restored.shutdown_blocking(None);
}

#[test]
fn failed_write_does_not_revert_live_consent_and_recovery_persists_latest() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    let temporary = directory.state_path().with_file_name("state.json.tmp");
    std::fs::create_dir(&temporary).unwrap();
    client.opt_out();
    assert_eq!(
        client.flush_blocking().state,
        PersistenceOutcome::WriteFailed
    );
    assert!(client.is_opt_out());
    assert_eq!(client.capture("blocked"), CaptureOutcome::OptedOut);
    client.opt_in();
    client.opt_out();
    std::fs::remove_dir(temporary).unwrap();
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    let client = Client::init_blocking(directory.config());
    assert!(client.is_opt_out());
}

#[test]
fn admitted_event_recovers_and_delivers_with_restored_opt_out() {
    let directory = Directory::new();
    let server = MockServer::start();
    let mut reject = server.mock(|when, then| {
        when.method(POST);
        then.status(503).header("Retry-After", "3600");
    });
    let mut conf = directory.config();
    conf.host = server.base_url();
    // Keep the shutdown budget shorter than the clamped 30 s retry wait so
    // shutdown stops without resending the 503 batch, while still leaving
    // enough headroom for a loaded runner to release storage before reopen.
    conf.shutdown_timeout = Duration::from_secs(15);
    let client = Client::init_blocking(conf);
    // Readiness does not wait for recovery's temporary capacity reservations.
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    accepted(client.capture("admitted-before-opt-out"));
    client.opt_out();
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    assert!(reject.calls() >= 1);
    reject.delete();
    let accept = server.mock(|when, then| {
        when.method(POST).body_includes("admitted-before-opt-out");
        then.status(200);
    });
    let mut conf = directory.config();
    conf.host = server.base_url();
    let client = Client::init_blocking(conf);
    assert!(client.is_opt_out());
    assert_eq!(client.capture("new-blocked"), CaptureOutcome::OptedOut);
    client.flush_blocking();
    accept.assert_calls(1);
    assert!(client.is_opt_out());
}

#[cfg(feature = "async-client")]
#[test]
fn async_initialization_and_drains_resolve_consent_without_an_application_runtime() {
    let directory = Directory::new();
    futures::executor::block_on(async {
        let mut conf = directory.config();
        conf.opt_out = true;
        let client = Client::init(conf).await;
        assert!(client.is_opt_out());
        client.opt_in();
        assert!(!client.is_opt_out());
        assert_eq!(client.flush().await.state, PersistenceOutcome::Persisted);
        close_before_reopen_async(client).await;
    });
    let client = Client::init_blocking(directory.config());
    assert!(!client.is_opt_out());
}

#[test]
fn screen_while_opted_out_does_not_change_the_screen_name_on_later_events() {
    let (client, events) = observed(config());
    accepted(client.screen("Home"));
    client.opt_out();
    assert_eq!(client.screen("Private"), CaptureOutcome::OptedOut);
    client.opt_in();
    accepted(client.capture("after"));
    let seen = events.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].event_name(), "after");
    assert_eq!(
        seen[1].properties()["$screen_name"],
        "Home",
        "a screen() call refused as OptedOut changed the screen name on a later event"
    );
}
