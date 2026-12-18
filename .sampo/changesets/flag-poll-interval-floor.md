---
cargo/posthog: minor
---

Local evaluation now polls flag definitions no more often than every 5 seconds: a shorter `poll_interval_seconds` or `LocalEvaluationConfig::poll_interval` is raised to 5 seconds with a warning. `0` disables automatic polling. Definitions still load at startup and on `reload_feature_flags`. With polling disabled, the client logs a warning that definitions refresh only through `reload_feature_flags`. If the startup load fails, flag reads retry it with a backoff that starts at 5 seconds, doubles after each failure, and stops at 60 seconds, until a load succeeds. In the blocking client, the read that retries waits for it, up to the `feature_flags_request_timeout_seconds` timeout (3 seconds by default).

**Breaking changes:**

- `poll_interval_seconds(0)`, or a zero `LocalEvaluationConfig::poll_interval`, used to fetch definitions continuously in the blocking client and panic in the async client. It now disables automatic polling. To keep polling, set at least 5 seconds.
- An interval between 1 and 4 seconds used to poll at that rate. It now polls every 5 seconds and logs a warning.
