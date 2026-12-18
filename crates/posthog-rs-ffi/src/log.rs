//! Forwards SDK log events to a C callback, so C and C++ callers can see SDK
//! warnings without a Rust `tracing` subscriber.

use std::cell::Cell;
use std::ffi::{c_char, c_void};
use std::fmt::{self, Write as _};
use std::panic::{catch_unwind, AssertUnwindSafe};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};

use crate::{ffi_call, FfiError, PostHogStatus};

/// Severity of an SDK log message.
#[repr(i32)]
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PostHogLogLevel {
    POSTHOG_LOG_LEVEL_TRACE = 0,
    POSTHOG_LOG_LEVEL_DEBUG = 1,
    POSTHOG_LOG_LEVEL_INFO = 2,
    POSTHOG_LOG_LEVEL_WARN = 3,
    POSTHOG_LOG_LEVEL_ERROR = 4,
}

impl PostHogLogLevel {
    fn from_i32(value: i32) -> Option<Self> {
        [
            Self::POSTHOG_LOG_LEVEL_TRACE,
            Self::POSTHOG_LOG_LEVEL_DEBUG,
            Self::POSTHOG_LOG_LEVEL_INFO,
            Self::POSTHOG_LOG_LEVEL_WARN,
            Self::POSTHOG_LOG_LEVEL_ERROR,
        ]
        .into_iter()
        .find(|level| *level as i32 == value)
    }

    fn from_tracing(level: &Level) -> Self {
        match *level {
            Level::TRACE => Self::POSTHOG_LOG_LEVEL_TRACE,
            Level::DEBUG => Self::POSTHOG_LOG_LEVEL_DEBUG,
            Level::INFO => Self::POSTHOG_LOG_LEVEL_INFO,
            Level::WARN => Self::POSTHOG_LOG_LEVEL_WARN,
            Level::ERROR => Self::POSTHOG_LOG_LEVEL_ERROR,
        }
    }

    fn to_tracing(self) -> Level {
        match self {
            Self::POSTHOG_LOG_LEVEL_TRACE => Level::TRACE,
            Self::POSTHOG_LOG_LEVEL_DEBUG => Level::DEBUG,
            Self::POSTHOG_LOG_LEVEL_INFO => Level::INFO,
            Self::POSTHOG_LOG_LEVEL_WARN => Level::WARN,
            Self::POSTHOG_LOG_LEVEL_ERROR => Level::ERROR,
        }
    }
}

/// Receives an SDK log message. `message` is NUL-terminated UTF-8 and valid
/// only during the call; copy it to keep it. May run on any thread, including
/// SDK background threads, and on several threads at once. The SDK can be
/// holding internal locks when it logs, so don't call PostHog functions from
/// the callback, and return quickly.
pub type PostHogLogCallback = Option<
    unsafe extern "C" fn(level: PostHogLogLevel, message: *const c_char, user_data: *mut c_void),
>;

type LogFn =
    unsafe extern "C" fn(level: PostHogLogLevel, message: *const c_char, user_data: *mut c_void);

/// A `tracing` subscriber that formats each SDK event at or above
/// `min_level` and passes it to the C callback.
struct CallbackSubscriber {
    callback: LogFn,
    /// The caller's pointer, stored as an integer so the subscriber is `Send + Sync`.
    user_data: usize,
    min_level: Level,
}

thread_local! {
    /// Set while the callback runs, so SDK calls made from inside it don't
    /// recurse into it.
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// Whether `target` is one of the SDK's crates or a module inside one, such as
/// `posthog` or `posthog::local_evaluation`, and not another crate whose name
/// merely starts with "posthog".
fn is_sdk_target(target: &str) -> bool {
    ["posthog", "posthog_ffi"].iter().any(|krate| {
        target == *krate
            || target
                .strip_prefix(krate)
                .is_some_and(|rest| rest.starts_with("::"))
    })
}

impl CallbackSubscriber {
    fn forwards(&self, metadata: &Metadata<'_>) -> bool {
        // `Level` orders more verbose levels as greater.
        *metadata.level() <= self.min_level && is_sdk_target(metadata.target())
    }
}

impl Subscriber for CallbackSubscriber {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.forwards(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.forwards(metadata)
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(self.min_level.into())
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let Ok(entered) = IN_CALLBACK.try_with(|flag| !flag.replace(true)) else {
            return;
        };
        if !entered {
            return;
        }
        // Never unwind out of logging, whatever the SDK or formatting does.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let mut message = MessageVisitor::default();
            event.record(&mut message);
            let text = crate::stateful::to_cstring_sanitized(&message.0);
            let level = PostHogLogLevel::from_tracing(event.metadata().level());
            unsafe { (self.callback)(level, text.as_ptr(), self.user_data as *mut c_void) };
        }));
        let _ = IN_CALLBACK.try_with(|flag| flag.set(false));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Formats an event as its message followed by `name=value` for each other field.
#[derive(Default)]
struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let fields = std::mem::take(&mut self.0);
            let _ = write!(self.0, "{value:?}");
            self.0.push_str(&fields);
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.insert_str(0, value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

/// Sends SDK log messages at `min_level` (a `PostHogLogLevel` value) and above
/// to `callback` for the rest of the process. `POSTHOG_LOG_LEVEL_WARN` shows
/// the SDK's warnings and errors, such as a raised or disabled flag poll
/// interval. `callback` gets `user_data` back, so `user_data` must stay valid
/// for the rest of the process.
///
/// Install it before creating clients, since messages logged earlier are lost.
/// Only the first successful call installs a callback; later calls return
/// `POSTHOG_STATUS_INVALID_ARGUMENT` and keep the first one. They also fail if
/// another Rust library in the process already installed a global `tracing`
/// subscriber. The callback must not unwind.
#[no_mangle]
pub unsafe extern "C" fn posthog_set_log_callback(
    callback: PostHogLogCallback,
    user_data: *mut c_void,
    min_level: i32,
) -> PostHogStatus {
    ffi_call(|| {
        let callback = callback.ok_or_else(|| FfiError::null("callback"))?;
        let min_level = PostHogLogLevel::from_i32(min_level).ok_or_else(|| {
            FfiError::new(
                PostHogStatus::POSTHOG_STATUS_INVALID_ARGUMENT,
                format!("invalid `min_level`: {min_level}"),
            )
        })?;
        let subscriber = CallbackSubscriber {
            callback,
            user_data: user_data as usize,
            min_level: min_level.to_tracing(),
        };
        tracing::subscriber::set_global_default(subscriber).map_err(|_| {
            FfiError::new(
                PostHogStatus::POSTHOG_STATUS_INVALID_ARGUMENT,
                "a log callback or global tracing subscriber is already installed",
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_levels_are_c_ints_in_severity_order() {
        assert_eq!(std::mem::size_of::<PostHogLogLevel>(), 4);
        for value in 0..=4 {
            let level = PostHogLogLevel::from_i32(value).unwrap();
            assert_eq!(level as i32, value);
            assert_eq!(PostHogLogLevel::from_tracing(&level.to_tracing()), level);
        }
        assert!(PostHogLogLevel::from_i32(5).is_none());
        assert!(PostHogLogLevel::from_i32(-1).is_none());
    }

    #[test]
    fn forwards_only_sdk_crates_and_their_modules() {
        for target in [
            "posthog",
            "posthog::local_evaluation",
            "posthog_ffi",
            "posthog_ffi::log",
        ] {
            assert!(is_sdk_target(target), "{target} should be forwarded");
        }
        for target in [
            "posthog_proxy",
            "posthog_proxy::auth",
            "posthogx",
            "my_app",
            "posthog_ffi_extra::x",
        ] {
            assert!(!is_sdk_target(target), "{target} should not be forwarded");
        }
    }
}
