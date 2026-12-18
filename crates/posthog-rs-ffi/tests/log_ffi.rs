//! `posthog_set_log_callback` installs a process-wide callback, so these tests
//! live in their own test binary and share one installation.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Mutex, Once};

use httpmock::prelude::*;
use posthog_ffi::*;
use serde_json::json;

static LOGS: Mutex<Vec<(PostHogLogLevel, String)>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();
const USER_DATA: usize = 0x5eed;

unsafe extern "C" fn record_log(
    level: PostHogLogLevel,
    message: *const c_char,
    user_data: *mut c_void,
) {
    assert_eq!(user_data as usize, USER_DATA);
    let message = CStr::from_ptr(message).to_string_lossy().into_owned();
    LOGS.lock().unwrap().push((level, message));
}

fn install_log_callback() {
    INSTALL.call_once(|| unsafe {
        assert_eq!(
            posthog_set_log_callback(
                Some(record_log),
                USER_DATA as *mut c_void,
                PostHogLogLevel::POSTHOG_LOG_LEVEL_WARN as i32,
            ),
            PostHogStatus::POSTHOG_STATUS_OK
        );
    });
}

fn c(value: &str) -> CString {
    CString::new(value).unwrap()
}

fn logs_containing(text: &str) -> Vec<(PostHogLogLevel, String)> {
    LOGS.lock()
        .unwrap()
        .iter()
        .filter(|(_, message)| message.contains(text))
        .cloned()
        .collect()
}

unsafe fn local_evaluation_client(server: &MockServer, poll_interval_seconds: u64) {
    let options = posthog_options_new(c("phc_test").as_ptr());
    posthog_options_set_host(options, c(&server.base_url()).as_ptr());
    posthog_options_set_secret_key(options, c("phs_test").as_ptr());
    posthog_options_set_enable_local_evaluation(options, true);
    posthog_options_set_poll_interval_seconds(options, poll_interval_seconds);
    let client = posthog_client_new(options);
    posthog_options_free(options);
    assert!(!client.is_null());
    posthog_client_free(client);
}

fn definitions_server() -> MockServer {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path("/flags/definitions/");
        then.status(200)
            .json_body(json!({"flags": [], "group_type_mapping": {}, "cohorts": {}}));
    });
    server
}

#[test]
fn a_raised_poll_interval_warning_reaches_the_log_callback() {
    install_log_callback();
    let server = definitions_server();

    unsafe { local_evaluation_client(&server, 1) };

    let warnings = logs_containing("poll interval is below the minimum");
    assert!(!warnings.is_empty(), "{:?}", LOGS.lock().unwrap());
    let (level, message) = &warnings[0];
    assert_eq!(*level, PostHogLogLevel::POSTHOG_LOG_LEVEL_WARN);
    assert!(message.contains("minimum_secs=5"), "{message}");
}

#[test]
fn the_polling_disabled_warning_reaches_the_log_callback() {
    install_log_callback();
    let server = definitions_server();

    unsafe { local_evaluation_client(&server, 0) };

    let warnings = logs_containing("Automatic flag definition polling is disabled");
    assert!(!warnings.is_empty(), "{:?}", LOGS.lock().unwrap());
    assert_eq!(warnings[0].0, PostHogLogLevel::POSTHOG_LOG_LEVEL_WARN);
}

#[test]
fn messages_below_the_minimum_level_are_not_forwarded() {
    install_log_callback();
    let server = definitions_server();

    unsafe { local_evaluation_client(&server, 30) };

    assert!(LOGS
        .lock()
        .unwrap()
        .iter()
        .all(|(level, _)| *level >= PostHogLogLevel::POSTHOG_LOG_LEVEL_WARN));
}

#[test]
fn a_second_log_callback_is_rejected() {
    install_log_callback();
    unsafe {
        assert_eq!(
            posthog_set_log_callback(
                Some(record_log),
                USER_DATA as *mut c_void,
                PostHogLogLevel::POSTHOG_LOG_LEVEL_WARN as i32,
            ),
            PostHogStatus::POSTHOG_STATUS_INVALID_ARGUMENT
        );
        assert!(!posthog_last_error().is_null());
    }
}

#[test]
fn invalid_log_callback_arguments_are_rejected() {
    unsafe {
        assert_eq!(
            posthog_set_log_callback(None, std::ptr::null_mut(), 3),
            PostHogStatus::POSTHOG_STATUS_NULL_ARGUMENT
        );
        assert_eq!(
            posthog_set_log_callback(Some(record_log), std::ptr::null_mut(), 7),
            PostHogStatus::POSTHOG_STATUS_INVALID_ARGUMENT
        );
    }
}
