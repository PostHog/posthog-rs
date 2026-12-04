use super::*;
use crate::client::event_store::StorageDirectory;
use crate::client::stateful::storage::FileStateStore;
use crate::client::transport::SystemClock;
use crate::client::PostHogError;
use chrono::{DateTime, Utc};
use std::sync::{mpsc, Weak};

#[test]
fn memory_close_clears_report_tracking_when_contended_mutation_releases_state() {
    use crate::client::stateful::{Client, Config, Persistence, PersistenceOutcome};
    let server = httpmock::MockServer::start();
    server.mock(|_, then| {
        then.status(200)
            .json_body(serde_json::json!({"results":{}}));
    });
    let mut config = Config::new("phc_test");
    config.persistence = Persistence::Memory;
    config.host = server.base_url();
    config.preload_feature_flags = false;
    config.bootstrap_feature_flags = Some(std::collections::HashMap::from([(
        "a".into(),
        crate::FlagValue::Boolean(true),
    )]));
    let client = Arc::new(Client::init_blocking(config));
    let _ = client.feature_flag("a").get();
    let mut expected = client
        .state
        .as_ref()
        .unwrap()
        .snapshot()
        .flag_load
        .reports
        .as_ref()
        .clone();
    let before = expected.clone();
    expected.clear();
    assert_ne!(before, expected);
    let (entered, waiting) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let other = client.clone();
    let mutation = thread::spawn(move || {
        other
            .state
            .as_ref()
            .unwrap()
            .mutate(|state| {
                entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
                state.person_properties = Some([1; 20]);
            })
            .unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    assert_eq!(
        client.shutdown_blocking(Some(Duration::ZERO)).state,
        PersistenceOutcome::MemoryOnly
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    release.send(()).unwrap();
    mutation.join().unwrap();
    // Inspect the raw mutex: reading through StateWriter must not be needed
    // to complete the deferred cleanup.
    let state = client
        .state
        .as_ref()
        .unwrap()
        .shared
        .state
        .try_lock()
        .unwrap();
    assert_eq!(*state.snapshot.flag_load.reports, expected);
    assert!(state.closing.is_some());
}

#[test]
fn shared_access_validates_candidates_without_owning_writer_lifetime() {
    let path = std::env::temp_dir().join(format!("posthog-state-access-{}", uuid::Uuid::now_v7()));
    let store = FileStateStore::open(StorageDirectory::open(&path).unwrap())
        .unwrap()
        .store;
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Persistent {
            store: Box::new(store),
            restored: false,
        },
        options(),
        Vec::new(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let access = writer.access();
    assert_eq!(
        access.mutate(|state| state.distinct_id.clear()),
        Err(UpdateError::Invalid)
    );
    assert_eq!(writer.snapshot().distinct_id, "initial");
    access
        .mutate(|state| state.distinct_id = "updated".into())
        .unwrap();
    assert_eq!(
        writer.wait_blocking(writer.checkpoint()),
        DrainOutcome::Persisted
    );
    drop(writer);
    assert_eq!(
        access.mutate(|state| state.distinct_id = "late".into()),
        Err(UpdateError::Closed)
    );
    // Dropping the writer requests closure without joining, so the worker
    // releases the lease asynchronously. Shared access must not extend it.
    let contended = fs2::lock_contended_error();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let lease = loop {
        match StorageDirectory::open(&path) {
            Ok(lease) => break lease,
            Err(error)
                if (error.kind() == io::ErrorKind::WouldBlock
                    || (contended.raw_os_error().is_some()
                        && error.raw_os_error() == contended.raw_os_error()))
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!(
                "shared access must not own the store or its lease: {:?}",
                error
            ),
        }
    };
    drop(lease);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn flag_http_uses_shared_worker_without_blocking_state_mutation_or_admission() {
    use crate::client::transport::{flags::Task, Admission, TransportHandle};
    use crate::client::ClientOptionsBuilder;
    use serde_json::json;
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("bounded flag fixture accept: {}", error),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            assert!(header.len() < 8192);
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let header = String::from_utf8(header).unwrap();
        let length: usize = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        stream.read_exact(&mut vec![0; length]).unwrap();
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let body = b"{\"flags\":{}}";
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
    });
    let settings = ClientOptionsBuilder::default()
        .api_key("phc_test".into())
        .host(host)
        .feature_flags_request_timeout_seconds(10u64)
        .feature_flags_request_max_retries(0u32)
        .flush_at(100usize)
        .flush_interval_ms(60_000u64)
        .shutdown_timeout_ms(0u64)
        .build()
        .unwrap();
    let transport = TransportHandle::spawn_stateful(settings, None, 4096).unwrap();
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Memory,
        options(),
        Vec::new(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let access = writer.access();
    let (complete_tx, complete_rx) = mpsc::channel();
    assert!(transport.schedule_flags(Task::new(
        &json!({"distinct_id":"initial"}),
        move |result| {
            assert!(result.is_ok());
            // A completion uses the original validated lock, not a new state owner.
            let result = access.mutate(|state| state.distinct_id.clone());
            complete_tx.send(result).unwrap();
        }
    )));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let updated = writer.mutate(|state| state.distinct_id = "while-http-blocked".into());
    let mut event =
        crate::capture_event::CaptureEvent::from_event(&crate::Event::new("ordinary", "person"));
    event.event = "while-http-blocked".into();
    let admitted = transport.enqueue_prepared(event);
    release_tx.send(()).unwrap();
    let observed = complete_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    transport.close_blocking();
    server.join().unwrap();
    assert!(updated.is_ok());
    assert_eq!(admitted, Admission::Accepted);
    assert_eq!(observed.unwrap().1, "while-http-blocked");
}

struct ManualClock(Mutex<Instant>);

impl ManualClock {
    fn new() -> Self {
        Self(Mutex::new(Instant::now()))
    }
    fn advance(&self, elapsed: Duration) {
        *self.0.lock().unwrap() += elapsed;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

struct WriteCall {
    snapshot: Snapshot,
    thread: ThreadId,
    reply: mpsc::Sender<io::Result<()>>,
}

impl WriteCall {
    fn finish(self, result: io::Result<()>) {
        self.reply.send(result).unwrap();
    }
}

struct ControlledStore(mpsc::Sender<WriteCall>);

impl StateStore for ControlledStore {
    fn save(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        let (reply, completion) = mpsc::channel();
        self.0
            .send(WriteCall {
                snapshot: snapshot.clone(),
                thread: thread::current().id(),
                reply,
            })
            .map_err(|_| io::Error::other("test controller disconnected"))?;
        completion
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("test write interrupted")))
    }
}

fn options() -> WriterOptions {
    WriterOptions {
        shutdown_timeout: Duration::ZERO,
        ..WriterOptions::default()
    }
}

fn controlled(
    hooks: Vec<OnErrorHook>,
) -> (
    Arc<StateWriter>,
    mpsc::Receiver<WriteCall>,
    Arc<ManualClock>,
) {
    controlled_with_options(hooks, options())
}

fn controlled_with_options(
    hooks: Vec<OnErrorHook>,
    settings: WriterOptions,
) -> (
    Arc<StateWriter>,
    mpsc::Receiver<WriteCall>,
    Arc<ManualClock>,
) {
    let (tx, rx) = mpsc::channel();
    let clock = Arc::new(ManualClock::new());
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Persistent {
            store: Box::new(ControlledStore(tx)),
            restored: true,
        },
        settings,
        hooks,
        clock.clone(),
    )
    .unwrap();
    (Arc::new(writer), rx, clock)
}

fn call(rx: &mpsc::Receiver<WriteCall>) -> WriteCall {
    rx.recv_timeout(Duration::from_secs(5))
        .expect("worker should reach the controlled store")
}

/// Wake a due write without waiting for the backend, whose completion this
/// test controls. Locking state prevents losing the wake before the worker waits.
fn wake_writer(writer: &StateWriter) {
    let _state = writer.shared.lock();
    writer.shared.changed.notify_all();
}

fn replace(writer: &StateWriter, id: &str) -> u64 {
    writer
        .update(|state| *state = Snapshot::anonymous(id.into()))
        .unwrap()
}

#[test]
fn blocked_io_does_not_delay_reads_or_updates_and_only_latest_pending_state_is_written() {
    let (writer, calls, _clock) = controlled(vec![]);
    replace(&writer, "first");
    writer.checkpoint();
    let first = call(&calls);
    assert_ne!(first.thread, thread::current().id());
    assert_eq!(first.snapshot.anonymous_id, "first");
    let producer = writer.clone();
    let (tx, rx) = mpsc::channel();
    let producer_thread = thread::spawn(move || {
        for index in 0..1000 {
            replace(&producer, &format!("next-{index}"));
        }
        tx.send((
            producer.snapshot().anonymous_id.clone(),
            producer.checkpoint(),
        ))
        .unwrap();
    });
    let immediate = rx.recv_timeout(Duration::from_secs(5));
    // Release the store even if the assertion fails, so a regression cannot
    // strand the test's writer destructor behind the controlled I/O.
    first.finish(Ok(()));
    let (id, revision) = immediate.expect("memory operations must not await the store");
    producer_thread.join().unwrap();
    assert_eq!(id, "next-999");
    assert_eq!(revision, 1002);
    let latest = call(&calls);
    assert_eq!(latest.snapshot.anonymous_id, "next-999");
    assert_eq!(latest.thread, writer.worker_id.unwrap());
    latest.finish(Ok(()));
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Persisted);
    writer.tick();
    assert!(calls.try_recv().is_err());
}

#[test]
fn waking_an_in_flight_write_does_not_wait_for_test_owned_completion() {
    let (writer, calls, _) = controlled(vec![]);
    replace(&writer, "pending");
    writer.checkpoint();
    let pending = call(&calls);
    let producer = writer.clone();
    let (tx, rx) = mpsc::channel();
    let wake = thread::spawn(move || {
        wake_writer(&producer);
        tx.send(()).unwrap();
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    pending.finish(Ok(()));
    wake.join().unwrap();
    assert!(
        result.is_ok(),
        "scheduler wake must not wait for test-owned I/O"
    );
}

#[test]
fn continuous_updates_do_not_postpone_the_first_coalescing_deadline() {
    let (writer, calls, clock) = controlled(vec![]);
    let deadline = clock.now() + Duration::from_millis(250);
    replace(&writer, "first");
    for index in 0..4 {
        clock.advance(Duration::from_millis(50));
        replace(&writer, &format!("latest-{index}"));
        writer.tick();
        let state = writer.shared.lock();
        assert_eq!(state.due, Some(deadline));
        assert!(state.in_flight.is_none());
    }
    assert!(calls.try_recv().is_err());
    clock.advance(Duration::from_millis(50));
    wake_writer(&writer);
    let latest = call(&calls);
    assert_eq!(latest.snapshot.anonymous_id, "latest-3");
    latest.finish(Ok(()));
    let revision = writer.checkpoint();
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Persisted);
}

#[test]
fn captured_revision_barrier_does_not_chase_later_updates() {
    let (writer, calls, _clock) = controlled(vec![]);
    replace(&writer, "before-barrier");
    let before = writer.checkpoint();
    let pending = call(&calls);
    let after = replace(&writer, "after-barrier");
    assert!(after > before);
    pending.finish(Ok(()));
    assert_eq!(writer.wait_blocking(before), DrainOutcome::Persisted);
    writer.tick();
    assert_eq!(writer.snapshot().anonymous_id, "after-barrier");
    assert_eq!(writer.shared.lock().persisted, before);
    assert!(calls.try_recv().is_err());
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::TimedOut);
}

#[test]
fn failed_writes_keep_dirty_memory_and_retry_latest_state_without_bypassing_cooldown() {
    let (errors_tx, errors_rx) = mpsc::channel();
    let (writer, calls, clock) = controlled(vec![OnErrorHook::new(move |failure| {
        if let PostHogError::Storage(error) = failure {
            errors_tx
                .send((error.operation(), thread::current().id()))
                .unwrap();
        }
    })]);
    replace(&writer, "first");
    let revision = writer.checkpoint();
    call(&calls).finish(Err(io::Error::other("test write failure")));
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::WriteFailed);
    assert_eq!(
        errors_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        (StorageOperation::Write, writer.worker_id.unwrap())
    );
    assert_eq!(writer.snapshot().anonymous_id, "first");
    let due = clock.now() + Duration::from_millis(100);
    let latest = replace(&writer, "latest");
    assert_eq!(writer.checkpoint(), latest);
    clock.advance(Duration::from_millis(99));
    writer.tick();
    {
        let state = writer.shared.lock();
        assert_eq!(state.persisted, 1);
        assert_eq!(state.due, Some(due));
        assert!(state.in_flight.is_none());
    }
    clock.advance(Duration::from_millis(1));
    wake_writer(&writer);
    let retry = call(&calls);
    assert_eq!(retry.snapshot.anonymous_id, "latest");
    retry.finish(Err(io::Error::other("second test failure")));
    assert_eq!(writer.wait_blocking(latest), DrainOutcome::WriteFailed);
    errors_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        writer.shared.lock().due,
        Some(clock.now() + Duration::from_millis(200))
    );
    clock.advance(Duration::from_millis(200));
    wake_writer(&writer);
    call(&calls).finish(Ok(()));
    writer.tick();
    assert_eq!(writer.wait_blocking(latest), DrainOutcome::Persisted);
    let state = writer.shared.lock();
    assert_eq!(state.failures, 0);
    assert!(state.failure.is_none());
    assert!(state.due.is_none());
}

#[test]
fn a_failed_write_does_not_fail_a_newer_pending_revision() {
    let (writer, calls, clock) = controlled(Vec::new());
    let older = replace(&writer, "older");
    writer.checkpoint();
    let blocked = call(&calls);
    assert_eq!(blocked.snapshot.anonymous_id, "older");
    let newer = replace(&writer, "newer");
    blocked.finish(Err(io::Error::other("test write failure")));
    assert_eq!(writer.wait_blocking(older), DrainOutcome::WriteFailed);
    // The failure covers only the attempted revision: the newer one has not
    // reached the backend yet and is still pending.
    assert_eq!(writer.shared.lock().outcome(newer), None);
    let due = writer.shared.lock().due.unwrap();
    clock.advance(due.saturating_duration_since(clock.now()));
    wake_writer(&writer);
    let retry = call(&calls);
    assert_eq!(retry.snapshot.anonymous_id, "newer");
    retry.finish(Ok(()));
    assert_eq!(writer.wait_blocking(newer), DrainOutcome::Persisted);
}

#[test]
fn shutdown_respects_retry_cooldown_and_a_fixed_deadline() {
    let (writer, calls, clock) = controlled_with_options(
        vec![],
        WriterOptions {
            shutdown_timeout: Duration::from_millis(250),
            ..options()
        },
    );
    let revision = replace(&writer, "pending");
    writer.checkpoint();
    call(&calls).finish(Err(io::Error::other("first failure")));
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::WriteFailed);
    let deadline = clock.now() + Duration::from_millis(250);
    writer.request_close();
    clock.advance(Duration::from_millis(99));
    writer.request_close();
    writer.tick();
    {
        let state = writer.shared.lock();
        assert_eq!(state.closing, Some(deadline));
        assert!(state.in_flight.is_none());
    }
    clock.advance(Duration::from_millis(1));
    wake_writer(&writer);
    call(&calls).finish(Err(io::Error::other("second failure")));
    writer.tick();
    assert_eq!(
        writer.shared.lock().due,
        Some(clock.now() + Duration::from_millis(200))
    );
    clock.advance(Duration::from_millis(150));
    writer.tick();
    assert_eq!(writer.join_blocking(), DrainOutcome::WriteFailed);
    assert!(calls.recv_timeout(Duration::from_secs(5)).is_err());
}

#[test]
fn shutdown_does_not_start_a_newer_write_after_its_deadline() {
    let (writer, calls, clock) = controlled_with_options(
        vec![],
        WriterOptions {
            shutdown_timeout: Duration::from_millis(100),
            ..options()
        },
    );
    replace(&writer, "in-flight");
    writer.checkpoint();
    let pending = call(&calls);
    replace(&writer, "newer");
    writer.request_close();
    clock.advance(Duration::from_millis(101));
    pending.finish(Ok(()));
    assert_eq!(writer.join_blocking(), DrainOutcome::TimedOut);
    assert_eq!(writer.snapshot().anonymous_id, "newer");
    assert!(calls.recv_timeout(Duration::from_secs(5)).is_err());
}

#[test]
fn no_op_and_invalid_mutations_do_not_change_memory_or_revision() {
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Memory,
        options(),
        vec![],
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(writer.update(|_| {}), Ok(1));
    assert_eq!(
        writer.update(|state| state.anonymous_id.clear()),
        Err(UpdateError::Invalid)
    );
    assert_eq!(*writer.snapshot(), Snapshot::anonymous("initial".into()));
    assert_eq!(writer.checkpoint(), 1);
    assert_eq!(writer.wait_blocking(1), DrainOutcome::MemoryOnly);
    writer.request_close();
    assert!(writer.is_closed());
    assert_eq!(
        writer.update(|_| panic!("closed mutation must not run")),
        Err(UpdateError::Closed)
    );
    assert_eq!(writer.join_blocking(), DrainOutcome::MemoryOnly);
}

#[test]
fn process_local_bookkeeping_updates_do_not_advance_persisted_revision() {
    let original = Snapshot::anonymous("initial".into());
    let writer = StateWriter::new(
        original.clone(),
        Backend::Memory,
        options(),
        vec![],
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(
        writer.update(|state| {
            state.generation = 1;
            state.person_properties = Some([3; 20]);
        }),
        Ok(1)
    );
    let current = writer.snapshot();
    assert!(current.same_persisted_state(&original));
    assert_eq!(current.generation, 1);
    assert_eq!(current.person_properties, Some([3; 20]));
    assert_eq!(writer.checkpoint(), 1);
    assert_eq!(writer.wait_blocking(1), DrainOutcome::MemoryOnly);
}

#[test]
fn concurrent_mutations_are_synchronously_visible_without_lost_updates() {
    let writer = Arc::new(
        StateWriter::new(
            Snapshot::anonymous("0".into()),
            Backend::Memory,
            options(),
            vec![],
            Arc::new(SystemClock),
        )
        .unwrap(),
    );
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let writer = writer.clone();
            thread::spawn(move || {
                for _ in 0..100 {
                    writer
                        .update(|state| {
                            let value: u64 = state.distinct_id.parse().unwrap();
                            state.distinct_id = (value + 1).to_string();
                        })
                        .unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(writer.snapshot().distinct_id, "800");
    assert_eq!(writer.checkpoint(), 801);
    assert!(writer.worker_id.is_none());
}

#[test]
fn unavailable_backend_is_distinct_from_intentional_memory_mode() {
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Unavailable,
        options(),
        vec![],
        Arc::new(SystemClock),
    )
    .unwrap();
    let revision = replace(&writer, "still-usable");
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Unavailable);
    assert_eq!(writer.snapshot().anonymous_id, "still-usable");
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::Unavailable);
}

#[test]
fn explicit_shutdown_deadline_is_shared_and_cannot_be_extended_by_later_close() {
    let (writer, calls, clock) = controlled(vec![]);
    replace(&writer, "dirty");
    writer.checkpoint();
    let pending = call(&calls);
    let deadline = clock.now() + Duration::from_secs(1);
    let selected = writer.deadline_handle();
    writer.request_close_before(deadline);
    assert_eq!(*selected.lock().unwrap(), Some(deadline));
    std::thread::scope(|scope| {
        scope.spawn(|| writer.request_close_before(deadline + Duration::from_secs(10)));
        scope.spawn(|| writer.request_close());
    });
    assert_eq!(*selected.lock().unwrap(), Some(deadline));
    clock.advance(Duration::from_secs(1));
    pending.finish(Err(io::Error::other("test failure")));
    assert_eq!(writer.join_blocking(), DrainOutcome::WriteFailed);
}

#[test]
fn a_shortened_deadline_stops_a_writer_closing_toward_a_later_one() {
    let (writer, calls, clock) = controlled(vec![]);
    let revision = replace(&writer, "pending");
    writer.checkpoint();
    call(&calls).finish(Err(io::Error::other("test failure")));
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::WriteFailed);
    writer.request_close_before(clock.now() + Duration::from_secs(60));
    writer.tick();
    // Dropping the client shortens the shared deadline, then wakes the writer.
    *writer.deadline_handle().lock().unwrap() = Some(clock.now());
    writer.request_close_before(clock.now());
    writer.tick();
    assert!(writer.shared.lock().stopped);
    assert!(calls.try_recv().is_err());
}

#[test]
fn shutdown_from_error_hook_is_deferred_without_self_join_or_state_lock_deadlock() {
    let reference = Arc::new(Mutex::new(Weak::<StateWriter>::new()));
    let weak = reference.clone();
    let (tx, rx) = mpsc::channel();
    let (writer, calls, _clock) = controlled(vec![OnErrorHook::new(move |_| {
        let writer = weak.lock().unwrap().upgrade().unwrap();
        assert!(writer.on_worker_thread());
        assert_eq!(writer.snapshot().anonymous_id, "latest");
        writer.request_close();
        tx.send(writer.join_blocking()).unwrap();
    })]);
    *reference.lock().unwrap() = Arc::downgrade(&writer);
    replace(&writer, "latest");
    writer.checkpoint();
    call(&calls).finish(Err(io::Error::other("test write failure")));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        DrainOutcome::Deferred
    );
    assert_eq!(writer.join_blocking(), DrainOutcome::WriteFailed);
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::WriteFailed);
    assert_eq!(writer.update(|_| {}), Err(UpdateError::Closed));
}

#[test]
fn shutdown_does_not_interrupt_an_inflight_write_and_waits_for_backend_release() {
    let (writer, calls, _clock) = controlled(vec![]);
    let revision = replace(&writer, "in-flight");
    writer.checkpoint();
    let pending = call(&calls);
    writer.request_close();
    assert!(!writer.shared.lock().stopped);
    assert_eq!(writer.update(|_| {}), Err(UpdateError::Closed));
    pending.finish(Ok(()));
    assert_eq!(writer.join_blocking(), DrainOutcome::Persisted);
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Persisted);
    assert!(calls.recv_timeout(Duration::from_secs(5)).is_err());
}

#[test]
fn worker_panic_degrades_to_memory_and_wakes_waiters() {
    struct PanickingStore;
    impl StateStore for PanickingStore {
        fn save(&mut self, _: &Snapshot) -> io::Result<()> {
            panic!("test backend failure")
        }
    }
    let (tx, rx) = mpsc::channel();
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Persistent {
            store: Box::new(PanickingStore),
            restored: false,
        },
        options(),
        vec![OnErrorHook::new(move |failure| {
            if let PostHogError::Storage(error) = failure {
                tx.send(error.operation()).unwrap();
            }
        })],
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(
        writer.wait_blocking(writer.checkpoint()),
        DrainOutcome::Unavailable
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        StorageOperation::Write
    );
    assert_eq!(writer.snapshot().anonymous_id, "initial");
    let revision = replace(&writer, "after-failure");
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Unavailable);
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::Unavailable);
}

#[test]
fn destructor_panic_cannot_leave_shutdown_waiters_asleep() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("test observer destructor")
        }
    }
    let guard = PanicOnDrop;
    let (writer, _calls, _clock) = controlled(vec![OnErrorHook::new(move |_| {
        let _ = &guard;
    })]);
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::Unavailable);
}

#[test]
fn new_and_updated_identity_survive_real_file_shutdown_and_restart() {
    let path = std::env::temp_dir().join(format!("posthog-state-writer-{}", uuid::Uuid::now_v7()));
    let opened = FileStateStore::open(StorageDirectory::open(&path).unwrap()).unwrap();
    assert!(opened.snapshot.is_none());
    let store = opened.store;
    let writer = StateWriter::new(
        Snapshot::anonymous("initial".into()),
        Backend::Persistent {
            store: Box::new(store),
            restored: false,
        },
        WriterOptions {
            shutdown_timeout: Duration::from_secs(5),
            ..options()
        },
        vec![],
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(
        writer.wait_blocking(writer.checkpoint()),
        DrainOutcome::Persisted
    );
    replace(&writer, "latest");
    writer.request_close();
    assert_eq!(writer.join_blocking(), DrainOutcome::Persisted);
    drop(writer);
    let loaded = FileStateStore::open(StorageDirectory::open(&path).unwrap())
        .unwrap()
        .snapshot;
    assert_eq!(loaded, Some(Snapshot::anonymous("latest".into())));
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(feature = "async-client")]
#[test]
fn async_drains_and_shutdown_need_no_owned_runtime_and_match_blocking_results() {
    use std::future::Future;
    use std::task::{Context, Poll};
    let (writer, calls, _clock) = controlled(vec![]);
    replace(&writer, "latest");
    let revision = writer.checkpoint();
    let pending = call(&calls);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut wait = Box::pin(writer.wait_async(revision));
    assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
    drop(wait); // Cancelled waiters do not cancel a state write or lose a later wake.
    pending.finish(Ok(()));
    assert_eq!(
        futures::executor::block_on(writer.wait_async(revision)),
        DrainOutcome::Persisted
    );
    assert_eq!(writer.wait_blocking(revision), DrainOutcome::Persisted);
    writer.request_close();
    assert_eq!(
        futures::executor::block_on(writer.join_async()),
        DrainOutcome::Persisted
    );
    assert_eq!(writer.join_blocking(), DrainOutcome::Persisted);
    fn assert_send(_: impl Send) {}
    assert_send(writer.wait_async(revision));
    assert_send(writer.join_async());
}

#[test]
fn person_admission_serializes_early_checks_and_commits_in_queue_order() {
    let writer = Arc::new(
        StateWriter::new(
            Snapshot::anonymous("anonymous".into()),
            Backend::Memory,
            options(),
            vec![],
            Arc::new(SystemClock),
        )
        .unwrap(),
    );
    let a = [1; 20];
    let b = [2; 20];
    writer.admit_person(0, "", Some(a), true, || true);
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let first_writer = writer.clone();
    let first_admitted = admitted.clone();
    let first = thread::spawn(move || {
        first_writer.admit_person(0, "", Some(b), true, || {
            first_admitted.lock().unwrap().push(b);
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            true
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Admission has happened, but its fingerprint has not yet been committed.
    // Even an early pre-hook check must not read the old fingerprint A here.
    assert!(matches!(
        writer.shared.state.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    let second_writer = writer.clone();
    let second_admitted = admitted.clone();
    let second = thread::spawn(move || {
        let (_, duplicate) = second_writer
            .mutate(|state| state.person_properties == Some(a))
            .unwrap();
        assert!(!duplicate);
        second_writer.admit_person(0, "", Some(a), true, || {
            second_admitted.lock().unwrap().push(a);
            true
        });
    });
    release_tx.send(()).unwrap();
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(*admitted.lock().unwrap(), [b, a]);
    assert_eq!(writer.snapshot().person_properties, Some(a));
    writer.admit_person(0, "", Some(b), true, || {
        admitted.lock().unwrap().push(b);
        true
    });
    writer.admit_person(0, "", Some(b), true, || panic!("serial duplicate admitted"));
    assert_eq!(*admitted.lock().unwrap(), [b, a, b]);
    assert_eq!(writer.snapshot().person_properties, Some(b));
}

#[test]
fn person_admission_commits_only_acceptance_in_its_generation_without_persistence_work() {
    let (writer, _calls, _clock) = controlled(vec![]);
    let revision = writer.checkpoint();
    #[cfg(feature = "async-client")]
    let progress = writer.shared.progress.subscribe();
    let a = [1; 20];
    let b = [2; 20];
    writer.admit_person(0, "", Some(a), true, || true);
    writer.admit_person(0, "", Some(b), true, || false);
    assert_eq!(writer.snapshot().person_properties, Some(a));
    #[cfg(feature = "async-client")]
    assert!(!progress.has_changed().unwrap());
    assert_eq!(writer.checkpoint(), revision);
    assert!(writer.shared.lock().due.is_none());
    // A transition event is not suppressible even if an overlapping update
    // has already committed the same properties in the new identity scope.
    let mut transitions = 0;
    writer.admit_person(0, "", Some(a), false, || {
        transitions += 1;
        true
    });
    assert_eq!(transitions, 1);
    writer
        .update(|state| {
            state.generation = 1;
            state.person_properties = Some(b);
        })
        .unwrap();
    let mut old_events = 0;
    writer.admit_person(0, "", Some(b), true, || {
        old_events += 1;
        true
    });
    writer.admit_person(0, "", Some(a), true, || {
        old_events += 1;
        true
    });
    assert_eq!(old_events, 2);
    assert_eq!(writer.snapshot().person_properties, Some(b));
    assert_eq!(writer.checkpoint(), revision);
}

#[test]
fn personless_and_stale_same_person_updates_clear_the_fingerprint() {
    let (writer, _calls, _clock) = controlled(vec![]);
    let id = writer.snapshot().distinct_id.clone();
    let a = [1; 20];
    writer.admit_person(0, &id, Some(a), true, || true);
    // A possibly personless update is always admitted and clears the hash.
    let mut personless = 0;
    for _ in 0..2 {
        writer.admit_person(0, &id, None, true, || {
            personless += 1;
            true
        });
    }
    assert_eq!(personless, 2);
    assert_eq!(writer.snapshot().person_properties, None);

    writer.admit_person(0, &id, Some(a), true, || true);
    writer.update(|state| state.generation = 1).unwrap();
    // Prepared before the generation changed, but for the same person.
    writer.admit_person(0, &id, Some([2; 20]), true, || true);
    assert_eq!(writer.snapshot().person_properties, None);
}

#[test]
fn shutdown_outcome_waits_for_a_reader_instead_of_reporting_timeout() {
    let (writer, _calls, _clock) = controlled(vec![]);
    writer.request_close_before(Instant::now() + Duration::from_secs(5));
    let end = Instant::now() + Duration::from_secs(5);
    while !writer.is_stopped() {
        assert!(Instant::now() < end, "state writer did not stop");
        thread::yield_now();
    }
    assert_eq!(writer.shutdown_outcome(), DrainOutcome::Persisted);
    let reader = writer.clone();
    let (held_tx, held_rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _state = reader.shared.state.lock().unwrap();
        held_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(50));
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let outcome = writer.shutdown_outcome();
    holder.join().unwrap();
    assert_eq!(outcome, DrainOutcome::Persisted);
}

#[test]
fn capture_admission_shares_unchanged_context_and_targeting_maps() {
    use super::super::{CaptureOutcome, Client, Config, Persistence};
    use std::collections::HashMap;
    let mut config = Config::new("phc_test");
    config.persistence = Persistence::Memory;
    config.preload_feature_flags = false;
    config.host = "http://127.0.0.1:1".into();
    let client = Client::init_blocking(config);
    client.register(HashMap::from([("plan".into(), serde_json::json!("pro"))]));
    client.group(("company", "acme"));
    client.set_person_properties_for_flags(
        HashMap::from([("tier".into(), serde_json::json!("enterprise"))]),
        false,
    );
    client.set_group_properties_for_flags(
        "company",
        HashMap::from([("seats".into(), serde_json::json!(50))]),
        false,
    );
    let before = client.state.as_ref().unwrap().snapshot();
    assert!(matches!(
        client.capture("clicked"),
        CaptureOutcome::Accepted { .. }
    ));
    let after_first = client.state.as_ref().unwrap().snapshot();
    assert!(matches!(
        client.capture("clicked-again"),
        CaptureOutcome::Accepted { .. }
    ));
    let after_second = client.state.as_ref().unwrap().snapshot();

    for after in [&after_first, &after_second] {
        assert!(Arc::ptr_eq(&before.registered, &after.registered));
        assert!(Arc::ptr_eq(&before.groups, &after.groups));
        assert!(Arc::ptr_eq(
            &before.flags.person_properties,
            &after.flags.person_properties
        ));
        assert!(Arc::ptr_eq(
            &before.flags.group_properties,
            &after.flags.group_properties
        ));
    }

    // Mutating one map copy-on-writes only that map and leaves earlier snapshots intact.
    client.register(HashMap::from([("plan".into(), serde_json::json!("scale"))]));
    let mutated = client.state.as_ref().unwrap().snapshot();
    assert!(!Arc::ptr_eq(&after_second.registered, &mutated.registered));
    assert_eq!(after_second.registered["plan"], "pro");
    assert_eq!(mutated.registered["plan"], "scale");
    assert!(Arc::ptr_eq(&after_second.groups, &mutated.groups));
    assert!(Arc::ptr_eq(
        &after_second.flags.person_properties,
        &mutated.flags.person_properties
    ));
    assert!(Arc::ptr_eq(
        &after_second.flags.group_properties,
        &mutated.flags.group_properties
    ));
    client.shutdown_blocking(Some(Duration::ZERO));
}

#[test]
fn noop_context_and_targeting_mutations_preserve_shared_maps() {
    use super::super::{Client, Config, Identify, Persistence};
    use std::collections::HashMap;
    let mut config = Config::new("phc_test");
    config.persistence = Persistence::Memory;
    config.preload_feature_flags = false;
    config.host = "http://127.0.0.1:1".into();
    let client = Client::init_blocking(config);
    client.register(HashMap::from([("plan".into(), serde_json::json!("pro"))]));
    client.group(("company", "acme"));
    client.group(("team", "sdk"));
    client.set_person_properties_for_flags(
        HashMap::from([("tier".into(), serde_json::json!("enterprise"))]),
        false,
    );
    client.set_group_properties_for_flags(
        "company",
        HashMap::from([("seats".into(), serde_json::json!(50))]),
        false,
    );

    // No-op context updates and missing-key removals keep every shared map intact.
    let before = client.state.as_ref().unwrap().snapshot();
    client.register(HashMap::new());
    client.unregister("missing");
    client.remove_group("missing");
    client.reset_group_properties_for_flags(Some("missing"), false);
    let after_noops = client.state.as_ref().unwrap().snapshot();
    assert!(Arc::ptr_eq(&before.registered, &after_noops.registered));
    assert!(Arc::ptr_eq(&before.groups, &after_noops.groups));
    assert!(Arc::ptr_eq(
        &before.flags.person_properties,
        &after_noops.flags.person_properties
    ));
    assert!(Arc::ptr_eq(
        &before.flags.group_properties,
        &after_noops.flags.group_properties
    ));

    // Removing a group with no flag-targeting entry clones only `groups`, not `group_properties`.
    client.remove_group("team");
    let after_group_remove = client.state.as_ref().unwrap().snapshot();
    assert!(!Arc::ptr_eq(
        &after_noops.groups,
        &after_group_remove.groups
    ));
    assert!(Arc::ptr_eq(
        &after_noops.flags.group_properties,
        &after_group_remove.flags.group_properties
    ));

    // `mirror_person` early-returns without cloning when properties are empty or untargetable.
    client.identify("user-1");
    let after_empty_identify = client.state.as_ref().unwrap().snapshot();
    assert!(Arc::ptr_eq(
        &after_group_remove.flags.person_properties,
        &after_empty_identify.flags.person_properties
    ));
    let mut over_deep = serde_json::Value::Null;
    for _ in 0..101 {
        over_deep = serde_json::json!([over_deep]);
    }
    let mut untargetable = Identify::new("user-2");
    untargetable.set.insert("nested".into(), over_deep);
    client.identify(untargetable);
    let after_untargetable_identify = client.state.as_ref().unwrap().snapshot();
    assert!(Arc::ptr_eq(
        &after_empty_identify.flags.person_properties,
        &after_untargetable_identify.flags.person_properties
    ));

    // Resetting already-empty targeting maps reuses the existing empty Arcs.
    client.reset_person_properties_for_flags(false);
    client.reset_group_properties_for_flags(None, false);
    let cleared = client.state.as_ref().unwrap().snapshot();
    assert!(cleared.flags.person_properties.is_empty());
    assert!(cleared.flags.group_properties.is_empty());
    client.reset_person_properties_for_flags(false);
    client.reset_group_properties_for_flags(None, false);
    let after_empty_resets = client.state.as_ref().unwrap().snapshot();
    assert!(Arc::ptr_eq(
        &cleared.flags.person_properties,
        &after_empty_resets.flags.person_properties
    ));
    assert!(Arc::ptr_eq(
        &cleared.flags.group_properties,
        &after_empty_resets.flags.group_properties
    ));
    client.shutdown_blocking(Some(Duration::ZERO));
}
