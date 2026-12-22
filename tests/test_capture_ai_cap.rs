//! The AI event cap the SDK learns from capture: the `PostHog-Max-Event-Bytes`
//! header, the `limit` on a too-big verdict, the `capture_ai_max_event_bytes`
//! option, and the strip-and-resend of an AI event refused for size. Each case
//! runs through the inline (`capture_ai_immediate`) and the queued
//! (`capture_ai` + `flush`) lane, for both client flavors.

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use httpmock::prelude::*;
use posthog::{CaptureSummary, ClientOptionsBuilder, Event, EventStatus, PostHogError};
use serde_json::json;
use uuid::Uuid;

const AI_PATH: &str = "/i/v1/ai/events";
const HEADER: &str = "PostHog-Max-Event-Bytes";
const INPUT: &str = "\"$ai_input\"";
const MB: usize = 1_000_000;

fn options(base_url: String) -> ClientOptionsBuilder {
    let mut builder = ClientOptionsBuilder::default();
    builder
        .api_key("phc_test_token".to_string())
        .host(base_url)
        .max_capture_attempts(1u32)
        .flush_interval_ms(60_000u64)
        .shutdown_timeout_ms(5_000u64);
    builder
}

fn body(req: &HttpMockRequest) -> String {
    String::from_utf8_lossy(req.body_ref()).into_owned()
}

fn probe(marker: &str) -> Event {
    let mut event = Event::new("$ai_span", "user-1");
    event.insert_prop("marker", marker).unwrap();
    event
}

/// An AI event whose `$ai_input` is `input_bytes` characters, so its
/// `properties` are a little larger than that.
fn content_event(uuid: Uuid, input_bytes: usize) -> Event {
    let mut event = Event::new("$ai_generation", "user-1");
    event.set_uuid(uuid);
    event.insert_prop("$ai_model", "gpt").unwrap();
    event
        .insert_prop("$ai_input", "x".repeat(input_bytes))
        .unwrap();
    event
}

fn is_probe(body: &str) -> bool {
    body.contains("\"marker\":")
}

/// Answers the probe `marker` with `status`, `header` (when set) and an empty
/// verdict map.
fn probe_mock<'a>(
    server: &'a MockServer,
    marker: &str,
    status: u16,
    header: Option<&str>,
) -> httpmock::Mock<'a> {
    let needle = format!("\"marker\":\"{marker}\"");
    let header = header.map(str::to_string);
    server.mock(move |when, then| {
        when.method(POST)
            .path(AI_PATH)
            .is_true(move |req| body(req).contains(&needle));
        let then = then.status(status).json_body(json!({ "results": {} }));
        if let Some(value) = header {
            then.header(HEADER, value);
        }
    })
}

/// Accepts every non-probe request whose body carries `$ai_input` (`whole`) or
/// does not. A body without it must say why.
fn sink_mock<'a>(server: &'a MockServer, whole: bool) -> httpmock::Mock<'a> {
    server.mock(move |when, then| {
        when.method(POST).path(AI_PATH).is_true(move |req| {
            let body = body(req);
            if is_probe(&body) {
                return false;
            }
            if whole {
                return body.contains(INPUT);
            }
            !body.contains(INPUT)
                && body.contains("\"$ai_content_removal_reason\":\"event_too_large\"")
                && body.contains("\"$ai_event_bytes_before_removal\":")
        });
        then.status(200).json_body(json!({ "results": {} }));
    })
}

fn too_big_verdict(uuid: Uuid, limit: u64, size: u64) -> serde_json::Value {
    json!({ "results": { uuid.to_string(): {
        "result": "drop", "details": "ai_event_too_big", "limit": limit, "size": size
    } } })
}

/// Answers every non-probe request that does (`whole`) or does not carry
/// `$ai_input` with `status` and `response`.
fn verdict_mock<'a>(
    server: &'a MockServer,
    whole: bool,
    status: u16,
    response: serde_json::Value,
) -> httpmock::Mock<'a> {
    server.mock(move |when, then| {
        when.method(POST)
            .path(AI_PATH)
            .is_true(move |req| !is_probe(&body(req)) && body(req).contains(INPUT) == whole);
        then.status(status).json_body(response);
    })
}

fn capture_failures() -> (
    Arc<AtomicUsize>,
    impl Fn(&PostHogError<'_>) + Send + Sync + 'static,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let hook = move |failure: &PostHogError<'_>| {
        if let PostHogError::Capture(_) = failure {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    };
    (calls, hook)
}

#[derive(Clone, Copy, Debug)]
enum Lane {
    Inline,
    Queued,
}

const LANES: [Lane; 2] = [Lane::Inline, Lane::Queued];

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Warnings logged by any thread of this test binary, from the first call on.
fn logged_warnings() -> String {
    static LOG: OnceLock<LogBuffer> = OnceLock::new();
    let log = LOG.get_or_init(|| {
        let log = LogBuffer::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        log
    });
    String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned()
}

macro_rules! ai_cap_tests {
    ($test:meta, $($asyncness:ident)?) => {
        #[$test]
        $($asyncness)? fn header_raises_the_limit() {
            for lane in LANES {
                let server = MockServer::start();
                let _learn = probe_mock(&server, "learn", 200, Some("13000000"));
                let whole = sink_mock(&server, true);
                let client = run!(client(&mut options(server.base_url())));
                run!(send(&client, probe("learn"), lane)).unwrap();
                run!(send(&client, content_event(Uuid::now_v7(), 12_500_000), lane)).unwrap();
                whole.assert_calls(1);
            }
        }

        #[$test]
        $($asyncness)? fn header_lowers_the_limit() {
            for lane in LANES {
                let server = MockServer::start();
                let _learn = probe_mock(&server, "learn", 200, Some("5000000"));
                let stripped = sink_mock(&server, false);
                let client = run!(client(&mut options(server.base_url())));
                run!(send(&client, probe("learn"), lane)).unwrap();
                run!(send(&client, content_event(Uuid::now_v7(), 6 * MB), lane)).unwrap();
                stripped.assert_calls(1);
            }
        }

        #[$test]
        $($asyncness)? fn header_on_an_error_status_updates_the_cap_and_the_error_is_handled_as_before() {
            for status in [400, 402, 503] {
                for lane in LANES {
                    let server = MockServer::start();
                    let _learn = probe_mock(&server, "learn", status, Some("5000000"));
                    let stripped = sink_mock(&server, false);
                    let (failures, hook) = capture_failures();
                    let mut builder = options(server.base_url());
                    builder.on_error(hook);
                    let client = run!(client(&mut builder));
                    let outcome = run!(send(&client, probe("learn"), lane));
                    match lane {
                        Lane::Inline => assert!(outcome.is_err(), "{}", status),
                        Lane::Queued => assert_eq!(failures.load(Ordering::SeqCst), 1, "{status}"),
                    }
                    run!(send(&client, content_event(Uuid::now_v7(), 6 * MB), lane)).ok();
                    stripped.assert_calls(1);
                }
            }
        }

        #[$test]
        $($asyncness)? fn a_malformed_header_leaves_the_learned_cap_unchanged() {
            for value in ["", "12MB", "-1", "0", "999999", "48000001", "1e7"] {
                for lane in LANES {
                    let server = MockServer::start();
                    let _learn = probe_mock(&server, "learn", 200, Some("13000000"));
                    let _bad = probe_mock(&server, "bad", 200, Some(value));
                    let whole = sink_mock(&server, true);
                    let client = run!(client(&mut options(server.base_url())));
                    run!(send(&client, probe("learn"), lane)).unwrap();
                    run!(send(&client, probe("bad"), lane)).unwrap();
                    run!(send(&client, content_event(Uuid::now_v7(), 12_500_000), lane)).unwrap();
                    whole.assert_calls(1);
                }
            }
        }

        #[$test]
        $($asyncness)? fn a_missing_header_keeps_the_last_learned_value() {
            for lane in LANES {
                let server = MockServer::start();
                let _learn = probe_mock(&server, "learn", 200, Some("13000000"));
                let _plain = probe_mock(&server, "plain", 200, None);
                let whole = sink_mock(&server, true);
                let client = run!(client(&mut options(server.base_url())));
                run!(send(&client, probe("learn"), lane)).unwrap();
                run!(send(&client, probe("plain"), lane)).unwrap();
                run!(send(&client, content_event(Uuid::now_v7(), 12_500_000), lane)).unwrap();
                whole.assert_calls(1);
            }
        }

        #[$test]
        $($asyncness)? fn an_option_below_the_learned_cap_wins() {
            for lane in LANES {
                let server = MockServer::start();
                let _learn = probe_mock(&server, "learn", 200, Some("12000000"));
                let stripped = sink_mock(&server, false);
                let mut builder = options(server.base_url());
                builder.capture_ai_max_event_bytes(2_000_000u64);
                let client = run!(client(&mut builder));
                run!(send(&client, content_event(Uuid::now_v7(), 3 * MB), lane)).unwrap();
                run!(send(&client, probe("learn"), lane)).unwrap();
                run!(send(&client, content_event(Uuid::now_v7(), 3 * MB), lane)).unwrap();
                stripped.assert_calls(2);
            }
        }

        #[$test]
        $($asyncness)? fn an_option_above_the_cap_is_a_hint_until_capture_reports_one() {
            logged_warnings();
            for (lane, option) in [(Lane::Inline, 30_000_000u64), (Lane::Queued, 31_000_000)] {
                let server = MockServer::start();
                let _learn = probe_mock(&server, "learn", 200, Some("12000000"));
                let _again = probe_mock(&server, "again", 200, Some("11000000"));
                let whole = sink_mock(&server, true);
                let stripped = sink_mock(&server, false);
                let mut builder = options(server.base_url());
                builder.capture_ai_max_event_bytes(option);
                let client = run!(client(&mut builder));
                run!(send(&client, content_event(Uuid::now_v7(), 20 * MB), lane)).unwrap();
                whole.assert_calls(1);
                run!(send(&client, probe("learn"), lane)).unwrap();
                run!(send(&client, content_event(Uuid::now_v7(), 13 * MB), lane)).unwrap();
                stripped.assert_calls(1);
                run!(send(&client, probe("again"), lane)).unwrap();

                let warnings: Vec<String> = logged_warnings()
                    .lines()
                    .filter(|line| line.contains(&option.to_string()))
                    .map(str::to_string)
                    .collect();
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(warnings[0].contains("12000000"), "{:?}", warnings);
            }
        }

        #[$test]
        $($asyncness)? fn a_queued_event_is_sized_against_a_cap_learned_after_it_was_queued() {
            let server = MockServer::start();
            let _learn = probe_mock(&server, "learn", 200, Some("2000000"));
            let whole = sink_mock(&server, true);
            let stripped = sink_mock(&server, false);
            let client = run!(client(&mut options(server.base_url())));
            // Below the 5 MiB batch target, so only the flush sends it.
            client.capture_ai(content_event(Uuid::now_v7(), 3 * MB));
            run!(client.capture_ai_immediate(probe("learn"))).unwrap();
            run!(client.flush());
            whole.assert_calls(0);
            stripped.assert_calls(1);
        }

        #[$test]
        $($asyncness)? fn a_size_refusal_resends_the_event_once_without_its_content() {
            for lane in LANES {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let refused = verdict_mock(&server, true, 200, too_big_verdict(uuid, 5_000_000, 6_000_100));
                let resent = server.mock(|when, then| {
                    when.method(POST).path(AI_PATH).is_true(move |req| {
                        let body = body(req);
                        !is_probe(&body)
                            && !body.contains(INPUT)
                            && body.contains(&uuid.to_string())
                            && body.contains("\"$ai_content_removal_reason\":\"event_too_large\"")
                            && body.contains("\"$ai_event_bytes_before_removal\":")
                    });
                    then.status(200).json_body(json!({ "results": { uuid.to_string(): { "result": "ok" } } }));
                });
                let (failures, hook) = capture_failures();
                let mut builder = options(server.base_url());
                builder.on_error(hook);
                let client = run!(client(&mut builder));
                let outcome = run!(send(&client, content_event(uuid, 6 * MB), lane)).unwrap();
                refused.assert_calls(1);
                resent.assert_calls(1);
                if let Some(summary) = outcome {
                    assert_eq!(summary.event_results()[&uuid].result, EventStatus::Ok);
                    assert!(summary.all_persisted());
                }
                assert_eq!(failures.load(Ordering::SeqCst), 0);

                let stripped = sink_mock(&server, false);
                run!(send(&client, content_event(Uuid::now_v7(), 6 * MB), lane)).unwrap();
                stripped.assert_calls(1);
                refused.assert_calls(1);
            }
        }

        #[$test]
        $($asyncness)? fn a_stripped_resend_refused_again_is_reported_dropped() {
            for lane in LANES {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let refused = verdict_mock(&server, true, 200, too_big_verdict(uuid, 5_000_000, 6_000_100));
                let refused_again = verdict_mock(&server, false, 200, too_big_verdict(uuid, 5_000_000, 100));
                let (failures, hook) = capture_failures();
                let mut builder = options(server.base_url());
                builder.on_error(hook);
                let client = run!(client(&mut builder));
                let outcome = run!(send(&client, content_event(uuid, 6 * MB), lane)).unwrap();
                refused.assert_calls(1);
                refused_again.assert_calls(1);
                match outcome {
                    Some(summary) => {
                        assert_eq!(summary.event_results()[&uuid].result, EventStatus::Drop);
                        assert_eq!(summary.not_persisted(), 1);
                    }
                    None => assert_eq!(failures.load(Ordering::SeqCst), 1),
                }
            }
        }

        #[$test]
        $($asyncness)? fn a_verdict_limit_below_the_floor_is_not_learned() {
            for lane in LANES {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let refused = verdict_mock(&server, true, 200, too_big_verdict(uuid, 999_999, 6_000_100));
                let resent = sink_mock(&server, false);
                let client = run!(client(&mut options(server.base_url())));
                run!(send(&client, content_event(uuid, 6 * MB), lane)).unwrap();
                refused.assert_calls(1);
                resent.assert_calls(1);

                // The 12,000,000 byte start is unchanged, so the next event is
                // sent whole again, not stripped locally.
                run!(send(&client, content_event(Uuid::now_v7(), 6 * MB), lane)).ok();
                refused.assert_calls(2);
            }
        }

        #[$test]
        $($asyncness)? fn a_size_refusal_for_an_event_without_content_is_reported_dropped() {
            for lane in LANES {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let refused = server.mock(|when, then| {
                    when.method(POST).path(AI_PATH);
                    then.status(200).json_body(too_big_verdict(uuid, 5_000_000, 6_000_100));
                });
                let client = run!(client(&mut options(server.base_url())));
                let mut event = Event::new("$ai_span", "user-1");
                event.set_uuid(uuid);
                let outcome = run!(send(&client, event, lane)).unwrap();
                refused.assert_calls(1);
                if let Some(summary) = outcome {
                    assert_eq!(summary.event_results()[&uuid].result, EventStatus::Drop);
                }
            }
        }

        #[$test]
        $($asyncness)? fn a_413_for_a_single_event_resends_it_without_its_content() {
            for lane in LANES {
                let server = MockServer::start();
                let refused = verdict_mock(&server, true, 413, json!({}));
                let resent = sink_mock(&server, false);
                let (failures, hook) = capture_failures();
                let mut builder = options(server.base_url());
                builder.on_error(hook);
                let client = run!(client(&mut builder));
                run!(send(&client, content_event(Uuid::now_v7(), MB), lane)).unwrap();
                refused.assert_calls(1);
                resent.assert_calls(1);
                assert_eq!(failures.load(Ordering::SeqCst), 0);
            }
        }

        #[$test]
        $($asyncness)? fn a_refused_event_still_over_the_limit_without_content_is_not_uploaded_again() {
            for lane in LANES {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let refused = server.mock(|when, then| {
                    when.method(POST).path(AI_PATH);
                    then.status(200).json_body(too_big_verdict(uuid, 1_000_000, 3_000_000));
                });
                let client = run!(client(&mut options(server.base_url())));
                let mut event = content_event(uuid, MB);
                event.insert_prop("blob", "x".repeat(2 * MB)).unwrap();
                let outcome = run!(send(&client, event, lane)).unwrap();
                refused.assert_calls(1);
                if let Some(summary) = outcome {
                    assert_eq!(summary.event_results()[&uuid].result, EventStatus::Drop);
                }
            }
        }

        #[$test]
        $($asyncness)? fn a_stripped_resend_is_sent_on_shutdown_next_to_a_retry_verdict() {
            let server = MockServer::start();
            let (refused, retried) = (Uuid::now_v7(), Uuid::now_v7());
            let first = verdict_mock(
                &server,
                true,
                200,
                json!({ "results": {
                    refused.to_string(): { "result": "drop", "details": "ai_event_too_big", "limit": 5_000_000 },
                    retried.to_string(): { "result": "retry" }
                } }),
            );
            let resent = sink_mock(&server, false);
            let mut builder = options(server.base_url());
            builder.max_capture_attempts(3u32);
            let client = run!(client(&mut builder));
            client.capture_ai_batch(vec![
                content_event(refused, MB),
                content_event(retried, MB),
            ]);
            run!(client.shutdown());
            first.assert_calls(1);
            resent.assert_calls(1);
        }

        #[$test]
        $($asyncness)? fn a_size_resend_spends_no_retry() {
            let server = MockServer::start();
            let uuid = Uuid::now_v7();
            let refused = verdict_mock(&server, true, 200, too_big_verdict(uuid, 5_000_000, 6_000_100));
            let stripped = |attempt: &'static str, response: serde_json::Value| {
                server.mock(move |when, then| {
                    when.method(POST)
                        .path(AI_PATH)
                        .header("PostHog-Attempt", attempt)
                        .is_true(|req| !body(req).contains(INPUT));
                    then.status(200).json_body(response);
                })
            };
            let retried = stripped("2", json!({ "results": { uuid.to_string(): { "result": "retry" } } }));
            let delivered = stripped("3", json!({ "results": { uuid.to_string(): { "result": "ok" } } }));
            let mut builder = options(server.base_url());
            builder.max_capture_attempts(2u32);
            let client = run!(client(&mut builder));
            let summary = run!(send(&client, content_event(uuid, 6 * MB), Lane::Inline)).unwrap().unwrap();
            refused.assert_calls(1);
            retried.assert_calls(1);
            delivered.assert_calls(1);
            assert_eq!(summary.event_results()[&uuid].result, EventStatus::Ok);
        }

        #[$test]
        $($asyncness)? fn an_event_still_over_the_limit_without_content_is_dropped_with_its_size_and_no_removal_logged() {
            logged_warnings();
            let server = MockServer::start();
            let mut builder = options(server.base_url());
            builder.capture_ai_max_event_bytes(1_000u64);
            let client = run!(client(&mut builder));
            let (with_input, plain) = (Uuid::now_v7(), Uuid::now_v7());
            let mut event = Event::new("$ai_generation_still_too_big", "user-1");
            event.set_uuid(with_input);
            event.insert_prop("$ai_input", "a").unwrap();
            event.insert_prop("blob", "x".repeat(2_000)).unwrap();
            let mut control = Event::new("$ai_generation_still_too_big", "user-1");
            control.set_uuid(plain);
            control.insert_prop("blob", "x".repeat(2_000)).unwrap();

            let summary = run!(client.capture_ai_batch_immediate(vec![event, control])).unwrap();
            let size = |uuid: Uuid| summary.event_results()[&uuid].size.unwrap();
            assert_eq!(size(with_input), size(plain) + ",\"$ai_input\":\"a\"".len() as u64);
            let warnings = logged_warnings();
            assert!(
                !warnings.lines().any(|line| line.contains("$ai_generation_still_too_big") && line.contains("removed the content")),
                "{}",
                warnings
            );
        }

        #[$test]
        $($asyncness)? fn the_removal_warning_names_the_event_and_its_sizes_before_and_after() {
            logged_warnings();
            let server = MockServer::start();
            let stripped = sink_mock(&server, false);
            let mut builder = options(server.base_url());
            builder.capture_ai_max_event_bytes(1_000u64);
            let client = run!(client(&mut builder));
            let mut event = Event::new("$ai_generation_warn_sizes", "user-1");
            event.insert_prop("$ai_input", "x".repeat(2_000)).unwrap();
            run!(client.capture_ai_immediate(event)).unwrap();
            stripped.assert_calls(1);

            let warnings = logged_warnings();
            let line = warnings
                .lines()
                .find(|line| line.contains("$ai_generation_warn_sizes") && line.contains("removed the content"))
                .unwrap_or_else(|| panic!("{}", warnings));
            let bytes = |after: &str| -> u64 {
                let rest = &line[line.find(after).unwrap() + after.len()..];
                rest[..rest.find(' ').unwrap()].parse().unwrap()
            };
            assert!(bytes("were ") > 2_000, "{}", line);
            assert!(bytes("are ") < 1_000, "{}", line);
        }

        #[$test]
        $($asyncness)? fn a_duplicate_copy_is_not_resent_for_a_first_copy_that_cannot_be() {
            let still_over = {
                let mut properties = json!({ "$ai_input": "a" });
                properties["blob"] = json!("x".repeat(MB));
                properties
            };
            for (case, first_copy) in [("no content", json!({ "blob": "x".repeat(1_000) })), ("still over", still_over)] {
                let server = MockServer::start();
                let uuid = Uuid::now_v7();
                let first = server.mock(|when, then| {
                    when.method(POST).path(AI_PATH).is_true(|req| body(req).contains("\"blob\""));
                    then.status(200).json_body(json!({ "results": { uuid.to_string(): {
                        "result": "drop", "details": "ai_event_too_big",
                        "limit": 1_000_000, "size": 2_000_010, "duplicates_dropped": 1
                    } } }));
                });
                let resent = server.mock(|when, then| {
                    when.method(POST).path(AI_PATH).is_true(|req| !body(req).contains("\"blob\""));
                    then.status(200).json_body(json!({ "results": { uuid.to_string(): { "result": "ok" } } }));
                });
                let client = run!(client(&mut options(server.base_url())));
                let mut copy1 = Event::new("$ai_generation", "user-1");
                copy1.set_uuid(uuid);
                for (key, value) in first_copy.as_object().unwrap() {
                    copy1.insert_prop(key, value.clone()).unwrap();
                }
                let mut copy2 = Event::new("$ai_generation", "user-1");
                copy2.set_uuid(uuid);
                copy2.insert_prop("$ai_input", "secret prompt").unwrap();

                let summary = run!(client.capture_ai_batch_immediate(vec![copy1, copy2])).unwrap();
                first.assert_calls(1);
                resent.assert_calls(0);
                assert_eq!(summary.not_persisted(), 2, "{case}");
                assert_eq!(summary.event_results()[&uuid].result, EventStatus::Drop, "{case}");
            }
        }

        #[$test]
        $($asyncness)? fn a_413_for_several_events_is_still_a_terminal_error() {
            let server = MockServer::start();
            let refused = server.mock(|when, then| {
                when.method(POST).path(AI_PATH);
                then.status(413).json_body(json!({}));
            });
            let client = run!(client(&mut options(server.base_url())));
            let events = vec![
                content_event(Uuid::now_v7(), MB),
                content_event(Uuid::now_v7(), MB),
            ];
            assert!(run!(client.capture_ai_batch_immediate(events)).is_err());
            refused.assert_calls(1);
        }
    };
}

#[cfg(feature = "async-client")]
mod async_client {
    use super::*;

    macro_rules! run {
        ($e:expr) => {
            $e.await
        };
    }

    async fn client(builder: &mut ClientOptionsBuilder) -> posthog::Client {
        posthog::client(builder.build().unwrap()).await
    }

    async fn send(
        client: &posthog::Client,
        event: Event,
        lane: Lane,
    ) -> Result<Option<CaptureSummary>, posthog::Error> {
        match lane {
            Lane::Inline => client.capture_ai_immediate(event).await.map(Some),
            Lane::Queued => {
                client.capture_ai(event);
                client.flush().await;
                Ok(None)
            }
        }
    }

    ai_cap_tests!(tokio::test, async);
}

#[cfg(not(feature = "async-client"))]
mod blocking {
    use super::*;

    macro_rules! run {
        ($e:expr) => {
            $e
        };
    }

    fn client(builder: &mut ClientOptionsBuilder) -> posthog::Client {
        posthog::client(builder.build().unwrap())
    }

    fn send(
        client: &posthog::Client,
        event: Event,
        lane: Lane,
    ) -> Result<Option<CaptureSummary>, posthog::Error> {
        match lane {
            Lane::Inline => client.capture_ai_immediate(event).map(Some),
            Lane::Queued => {
                client.capture_ai(event);
                client.flush();
                Ok(None)
            }
        }
    }

    ai_cap_tests!(test,);
}
