#![cfg(feature = "stateful")]

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use httpmock::{Method::POST, MockServer};
use posthog::stateful::{
    Capture, CaptureOutcome, Client, Config, DeliveryOutcome, DrainReport, Persistence,
    PersistenceOutcome, SessionMode, SessionPersistence,
};
use posthog::Event;
use serde_json::{json, Value};
use uuid::Uuid;

fn config() -> Config {
    let mut config = Config::new("phc_test");
    config.preload_feature_flags = false;
    config.persistence = Persistence::Memory;
    config.host = "http://127.0.0.1:1".into();
    config.flush_at = 1000;
    config.flush_interval = Duration::from_secs(3600);
    config.shutdown_timeout = Duration::ZERO;
    config.capture_compression = None;
    config
}
fn observed(mut config: Config) -> (Client, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    config.before_send(move |event| {
        seen.lock().unwrap().push(event);
        None
    });
    (Client::init_blocking(config), events)
}
struct Directory(std::path::PathBuf);
impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("posthog-sessions-{}", Uuid::now_v7())))
    }
    fn config(&self) -> Config {
        let mut conf = config();
        conf.persistence = Persistence::Directory(self.0.clone());
        conf.session_persistence = SessionPersistence::Persistent;
        // Shutdown returns once the workers stop; the deadline only bounds the
        // wait. A loaded runner must not expire it before state is persisted
        // and storage is released.
        conf.shutdown_timeout = Duration::from_secs(30);
        conf.before_send(|_| None);
        conf
    }
    fn path(&self) -> std::path::PathBuf {
        std::fs::read_dir(&self.0)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("state.json")
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.path()).unwrap()).unwrap()
    }
    fn replace(&self, value: &Value) {
        std::fs::write(self.path(), serde_json::to_vec(value).unwrap()).unwrap();
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
fn defaults_getters_capture_and_manual_boundaries() {
    let conf = config();
    assert_eq!(conf.session_mode, SessionMode::Automatic);
    assert_eq!(conf.session_persistence, SessionPersistence::Memory);
    let (client, events) = observed(conf);
    assert!(!client.is_session_active());
    let first = client.get_session_id().unwrap();
    assert_eq!(first.get_version_num(), 7);
    assert_eq!(client.get_session_id(), Some(first));
    client.start_session();
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), Some(first));
    client.capture("first");
    client.screen("screen");
    client.reset_session();
    assert!(client.is_session_active());
    let next = client.get_session_id().unwrap();
    assert_ne!(first, next);
    client.capture("next");
    let seen = events.lock().unwrap();
    assert_eq!(seen[0].properties()["$session_id"], first.to_string());
    assert_eq!(seen[1].properties()["$session_id"], first.to_string());
    assert_eq!(seen[2].properties()["$session_id"], next.to_string());
    assert_eq!(seen.len(), 3);
}

#[test]
fn manual_mode_is_sessionless_until_start_and_ends_until_restarted() {
    let mut conf = config();
    conf.session_mode = SessionMode::Manual;
    let (client, events) = observed(conf);
    client.capture("sessionless");
    client.session_activity();
    client.set_app_in_background(true);
    client.set_app_in_background(false);
    assert_eq!(client.get_session_id(), None);
    client.start_session();
    let id = client.get_session_id().unwrap();
    client.capture("active");
    client.end_session();
    client.capture("ended");
    assert_eq!(client.get_session_id(), None);
    client.reset_session();
    assert_ne!(client.get_session_id(), Some(id));
    client.reset();
    assert_eq!(client.get_session_id(), None);
    let seen = events.lock().unwrap();
    assert!(!seen[0].properties().contains_key("$session_id"));
    assert_eq!(seen[1].properties()["$session_id"], id.to_string());
    assert!(!seen[2].properties().contains_key("$session_id"));
}

#[test]
fn consent_disabled_closed_invalid_and_recursive_capture_do_not_create() {
    let mut conf = config();
    conf.opt_out = true;
    let (client, _) = observed(conf);
    client.start_session();
    client.reset_session();
    client.session_activity();
    assert_eq!(client.get_session_id(), None);
    assert_eq!(client.capture("blocked"), CaptureOutcome::OptedOut);
    client.opt_in();
    assert!(!client.is_session_active());
    assert_eq!(client.capture(" "), CaptureOutcome::Invalid);
    client.start_session();
    assert!(client.is_session_active());
    let original = client.get_session_id();
    client.opt_out();
    client.reset_session();
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), original);
    client.end_session();
    assert!(!client.is_session_active());
    client.shutdown_blocking(None);
    client.start_session();
    assert_eq!(client.get_session_id(), None);
    let mut conf = config();
    conf.disabled = true;
    let client = Client::init_blocking(conf);
    client.start_session();
    client.reset_session();
    client.session_activity();
    assert_eq!(client.get_session_id(), None);
    assert!(!client.is_session_active());

    let slot = Arc::new(Mutex::new(Weak::<Client>::new()));
    let hook_slot = slot.clone();
    let mut conf = config();
    conf.before_send(move |event| {
        let client = hook_slot.lock().unwrap().upgrade().unwrap();
        client.end_session();
        assert_eq!(client.capture("recursive"), CaptureOutcome::Reentrant);
        assert!(!client.is_session_active());
        Some(event)
    });
    let client = Arc::new(Client::init_blocking(conf));
    *slot.lock().unwrap() = Arc::downgrade(&client);
    client.capture("outer");
}

#[test]
fn background_state_survives_reset_and_dropped_passive_helpers_do_not_commit() {
    let (client, events) = observed(config());
    client.group(("company", "a"));
    client.identify("person");
    assert!(!client.is_session_active());
    client.set_app_in_background(true);
    client.capture("background");
    assert_eq!(client.get_session_id(), None);
    client.reset();
    client.capture("still background");
    assert!(!client.is_session_active());
    client.set_app_in_background(false);
    assert!(client.is_session_active());
    let events = events.lock().unwrap();
    assert!(events
        .iter()
        .take(2)
        .all(|event| event.properties().contains_key("$session_id")));
    assert!(events
        .iter()
        .skip(2)
        .all(|event| !event.properties().contains_key("$session_id")));
}

#[test]
fn canonical_event_registered_and_platform_session_precedence() {
    let mut conf = config();
    conf.platform_context
        .insert("$session_id".into(), json!("platform"));
    let (client, events) = observed(conf);
    let managed = client.get_session_id().unwrap();
    client.capture("platform");
    client.register(HashMap::from([("$session_id".into(), json!("registered"))]));
    client.capture("registered");
    let mut event = Capture::new("event");
    event
        .properties
        .insert("$session_id".into(), json!("event"));
    client.capture(event);
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), Some(managed));
    let seen = events.lock().unwrap();
    for (index, value) in ["platform", "registered", "event"].iter().enumerate() {
        assert_eq!(seen[index].properties()["$session_id"], *value);
    }
}

#[test]
fn persistent_session_continues_but_memory_mode_clears_disk_session() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    let id = client.get_session_id().unwrap();
    client.capture("touch");
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    assert_eq!(directory.state()["version"], 1);
    assert_eq!(directory.state()["state"]["session"]["id"], id.to_string());
    let client = Client::init_blocking(directory.config());
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), Some(id));
    close_before_reopen(client);
    let mut conf = directory.config();
    conf.session_persistence = SessionPersistence::Memory;
    let client = Client::init_blocking(conf);
    assert!(!client.is_session_active());
    assert_ne!(client.get_session_id(), Some(id));
    client.register(HashMap::from([("plan".into(), json!("pro"))]));
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    assert_eq!(directory.state()["state"]["session"], Value::Null);
    let client = Client::init_blocking(directory.config());
    assert!(!client.is_session_active());
    assert_ne!(client.get_session_id(), Some(id));
}

#[test]
fn persistent_choice_does_not_override_memory_backend_and_clients_are_independent() {
    let mut conf = config();
    conf.session_persistence = SessionPersistence::Persistent;
    let client = Client::init_blocking(conf);
    let first = client.get_session_id();
    let second = Client::init_blocking(config());
    assert_ne!(first, second.get_session_id());
    assert_eq!(
        client.flush_blocking().state,
        PersistenceOutcome::MemoryOnly
    );
}

#[test]
fn reset_clears_persisted_session_and_retains_manual_policy() {
    let directory = Directory::new();
    let mut conf = directory.config();
    conf.session_mode = SessionMode::Manual;
    let client = Client::init_blocking(conf);
    client.start_session();
    assert!(client.is_session_active());
    client.reset();
    assert_eq!(client.get_session_id(), None);
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    assert_eq!(directory.state()["state"]["session"], Value::Null);
}

#[test]
fn invalid_optional_session_cache_is_repaired_without_discarding_identity() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    let identity = client.get_distinct_id();
    client.session_activity();
    assert_eq!(client.flush_blocking().state, PersistenceOutcome::Persisted);
    close_before_reopen(client);
    let valid = directory.state();
    assert_eq!(valid["version"], 1);
    for invalid in [
        json!("bad"),
        json!({"id":"not-a-uuid","started_ms":1,"activity_ms":2}),
        json!({"id":Uuid::now_v7(),"started_ms":3,"activity_ms":2}),
    ] {
        let mut value = valid.clone();
        value["state"]["session"] = invalid;
        directory.replace(&value);
        let client = Client::init_blocking(directory.config());
        assert_eq!(client.get_distinct_id(), identity);
        assert!(!client.is_disabled());
        assert!(!client.is_session_active());
        assert!(client.get_session_id().is_some());
        assert_eq!(
            close_before_reopen(client).state,
            PersistenceOutcome::Persisted
        );
        assert!(directory.state()["state"]["session"].is_object());
    }
}

#[test]
fn expired_or_future_wall_timing_is_not_restored_but_identity_survives() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    client.identify("person");
    client.start_session();
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    let original = directory.state();
    for (started, activity) in [(1u64, 1u64), (u64::MAX, u64::MAX)] {
        let mut value = original.clone();
        value["state"]["session"]["started_ms"] = json!(started);
        value["state"]["session"]["activity_ms"] = json!(activity);
        directory.replace(&value);
        let client = Client::init_blocking(directory.config());
        assert_eq!(client.get_distinct_id(), "person");
        assert!(!client.is_session_active());
        assert_eq!(
            close_before_reopen(client).state,
            PersistenceOutcome::Persisted
        );
        assert_eq!(directory.state()["state"]["session"], Value::Null);
    }
}

#[test]
fn session_state_write_failure_preserves_live_session_and_retries() {
    let directory = Directory::new();
    let client = Client::init_blocking(directory.config());
    client.flush_blocking();
    let path = directory.path();
    let temp = path.with_file_name("state.json.tmp");
    std::fs::create_dir(&temp).unwrap();
    let id = client.get_session_id().unwrap();
    assert_eq!(
        client.flush_blocking().state,
        PersistenceOutcome::WriteFailed
    );
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), Some(id));
    client.reset_session();
    assert!(client.is_session_active());
    let next = client.get_session_id();
    std::fs::remove_dir(temp).unwrap();
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    let client = Client::init_blocking(directory.config());
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), next);
}

#[test]
fn queued_wire_and_hook_snapshot_keep_old_session_across_reset() {
    let server = MockServer::start();
    let mut conf = config();
    conf.host = server.base_url();
    let slot = Arc::new(Mutex::new(Weak::<Client>::new()));
    let hook_slot = slot.clone();
    conf.before_send(move |event| {
        if event.event_name() == "old" {
            hook_slot.lock().unwrap().upgrade().unwrap().reset();
        }
        Some(event)
    });
    let client = Arc::new(Client::init_blocking(conf));
    *slot.lock().unwrap() = Arc::downgrade(&client);
    let old_id = client.get_session_id().unwrap();
    let old_person = client.get_distinct_id();
    let old = server.mock(|when, then| {
        when.method(POST)
            .path("/i/v1/analytics/events")
            .body_includes(old_id.to_string())
            .body_includes(old_person);
        then.status(200);
    });
    assert!(matches!(
        client.capture("old"),
        CaptureOutcome::Accepted { .. }
    ));
    assert!(!client.is_session_active());
    client.flush_blocking();
    old.assert_calls(1);
    assert_ne!(client.get_session_id(), Some(old_id));
}

#[test]
fn capture_racing_reset_keeps_coherent_pre_hook_identity_and_session() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let mut conf = config();
    let seen = Arc::new(Mutex::new(None));
    let hook_seen = seen.clone();
    conf.before_send(move |event| {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        *hook_seen.lock().unwrap() = Some(event);
        None
    });
    let client = Arc::new(Client::init_blocking(conf));
    let id = client.get_session_id().unwrap();
    let person = client.get_distinct_id();
    let other = client.clone();
    let caller = std::thread::spawn(move || other.capture("old"));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.reset();
    let next = client.get_session_id().unwrap();
    release_tx.send(()).unwrap();
    caller.join().unwrap();
    assert_ne!(next, id);
    let seen = seen.lock().unwrap();
    let event = seen.as_ref().unwrap();
    assert_eq!(event.distinct_id(), person);
    assert_eq!(event.properties()["$session_id"], id.to_string());
}

#[test]
fn recovery_sends_queued_events_with_their_original_session() {
    let directory = Directory::new();
    let server = MockServer::start();
    let mut reject = server.mock(|when, then| {
        when.method(POST);
        then.status(503).header("Retry-After", "3600");
    });
    let configure = || {
        let mut conf = config();
        conf.host = server.base_url();
        conf.persistence = Persistence::Directory(directory.0.clone());
        // Keep the shutdown budget shorter than the clamped 30 s retry wait so
        // shutdown stops without resending the 503 batch, while still leaving
        // enough headroom for a loaded runner to release storage before reopen.
        conf.shutdown_timeout = Duration::from_secs(15);
        conf
    };
    let client = Client::init_blocking(configure());
    client.flush_blocking();
    let old = client.get_session_id().unwrap();
    assert!(matches!(
        client.capture("retained"),
        CaptureOutcome::Accepted { .. }
    ));
    client.flush_blocking();
    assert!(reject.calls() >= 1);
    client.reset();
    client.session_activity();
    assert!(client.is_session_active());
    assert_ne!(client.get_session_id(), Some(old));
    assert_eq!(
        close_before_reopen(client).state,
        PersistenceOutcome::Persisted
    );
    reject.delete();
    let accept = server.mock(|when, then| {
        when.method(POST)
            .path("/i/v1/analytics/events")
            .body_includes(old.to_string())
            .body_includes("retained");
        then.status(200);
    });
    let mut conf = configure();
    conf.before_send(|_| panic!("recovery must not rerun hooks"));
    let client = Client::init_blocking(conf);
    client.flush_blocking();
    assert!(!client.is_session_active());
    accept.assert_calls(1);
    assert_eq!(
        client.shutdown_blocking(None).delivery,
        DeliveryOutcome::Stopped
    );
}

#[test]
fn hook_can_replace_or_remove_wire_session_without_changing_manager() {
    let server = MockServer::start();
    let mut conf = config();
    conf.host = server.base_url();
    conf.before_send(|mut event| {
        if event.event_name() == "replace" {
            event.insert_prop("$session_id", "hook-session").unwrap();
        } else {
            event.remove_prop("$session_id");
        }
        Some(event)
    });
    let client = Client::init_blocking(conf);
    let id = client.get_session_id();
    let wire = server.mock(|when, then| {
        when.method(POST)
            .path("/i/v1/analytics/events")
            .body_includes("hook-session")
            .body_excludes(id.unwrap().to_string());
        then.status(200);
    });
    client.capture("replace");
    client.capture("remove");
    client.flush_blocking();
    wire.assert_calls(1);
    assert!(client.is_session_active());
    assert_eq!(client.get_session_id(), id);
}

#[cfg(feature = "async-client")]
#[test]
fn async_initialization_and_drains_share_session_persistence_without_runtime() {
    futures::executor::block_on(async {
        let directory = Directory::new();
        let client = Client::init(directory.config()).await;
        let id = client.get_session_id();
        assert_eq!(client.flush().await.state, PersistenceOutcome::Persisted);
        close_before_reopen_async(client).await;
        let client = Client::init(directory.config()).await;
        assert_eq!(client.get_session_id(), id);
        assert_eq!(
            client.shutdown(None).await.delivery,
            DeliveryOutcome::Stopped
        );
    });
}

fn wire_session(event: &Event) -> String {
    event.properties()["$session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Runs `call` while the first capture of the process waits in its hook, then
/// returns the session IDs of that capture and of the next one.
fn session_call_during_first_capture(call: impl FnOnce(&Client)) -> (String, String) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let mut conf = config();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = seen.clone();
    conf.before_send(move |event| {
        if event.event_name() == "first" {
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        hook_seen.lock().unwrap().push(event);
        None
    });
    let client = Arc::new(Client::init_blocking(conf));
    let other = client.clone();
    let caller = std::thread::spawn(move || other.capture("first"));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    call(&client);
    release_tx.send(()).unwrap();
    assert_eq!(caller.join().unwrap(), CaptureOutcome::Dropped);
    client.capture("second");
    let seen = seen.lock().unwrap();
    (wire_session(&seen[0]), wire_session(&seen[1]))
}

#[test]
fn getter_during_the_capture_that_creates_a_session_keeps_one_session() {
    let (first, second) = session_call_during_first_capture(|client| {
        client.get_session_id();
    });
    assert_eq!(first, second);
}

#[test]
fn activity_during_the_capture_that_creates_a_session_keeps_one_session() {
    let (first, second) = session_call_during_first_capture(Client::session_activity);
    assert_eq!(first, second);
}

#[test]
fn start_during_the_capture_that_creates_a_session_keeps_one_session() {
    let (first, second) = session_call_during_first_capture(Client::start_session);
    assert_eq!(first, second);
}

#[test]
fn hook_reading_the_session_on_the_first_capture_sees_the_events_session() {
    let slot = Arc::new(Mutex::new(Weak::<Client>::new()));
    let hook_slot = slot.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = seen.clone();
    let mut conf = config();
    conf.before_send(move |event| {
        let current = hook_slot
            .lock()
            .unwrap()
            .upgrade()
            .unwrap()
            .get_session_id();
        hook_seen.lock().unwrap().push((event, current));
        None
    });
    let client = Arc::new(Client::init_blocking(conf));
    *slot.lock().unwrap() = Arc::downgrade(&client);
    client.capture("first");
    client.capture("second");
    let seen = seen.lock().unwrap();
    let first = wire_session(&seen[0].0);
    assert_eq!(seen[0].1.map(|id| id.to_string()), Some(first.clone()));
    assert_eq!(wire_session(&seen[1].0), first);
}
