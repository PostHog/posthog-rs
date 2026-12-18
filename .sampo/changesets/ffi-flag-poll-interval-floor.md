---
cargo/posthog-rs-ffi: minor
---

`posthog_options_set_poll_interval_seconds` follows the new posthog rules. Local evaluation now polls flag definitions no more often than every 5 seconds. `0` disables automatic polling; definitions still load at startup and on `posthog_reload_feature_flags`, and the client logs a warning that they refresh only through reload. If the startup load fails, flag reads retry it with a backoff that starts at 5 seconds, doubles after each failure, and stops at 60 seconds, until a load succeeds. The read that retries waits for it, up to the `posthog_options_set_feature_flags_request_timeout_seconds` timeout (3 seconds by default). The header docs describe these rules.

The new `posthog_set_log_callback` sends SDK log messages at a chosen `PostHogLogLevel` and above (such as `POSTHOG_LOG_LEVEL_WARN`) to a C callback, so C and C++ apps can see warnings like a raised or disabled poll interval. It is process-wide and can be installed once.

**Breaking changes:**

- `posthog_options_set_poll_interval_seconds(options, 0)` used to fetch definitions continuously. It now disables automatic polling. To keep polling, set at least 5 seconds.
- An interval between 1 and 4 seconds used to poll at that rate. It now polls every 5 seconds and logs a warning.
