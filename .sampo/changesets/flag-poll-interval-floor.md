---
cargo/posthog: minor
---

Local evaluation now polls flag definitions no more often than every 5 seconds: a shorter `poll_interval_seconds` or `LocalEvaluationConfig::poll_interval` is raised to 5 seconds with a warning. `0` disables automatic polling. Definitions still load at startup and on `reload_feature_flags`.

**Breaking changes:**

- `poll_interval_seconds(0)`, or a zero `LocalEvaluationConfig::poll_interval`, used to fetch definitions continuously in the blocking client and panic in the async client. It now disables automatic polling. To keep polling, set at least 5 seconds.
- An interval between 1 and 4 seconds used to poll at that rate. It now polls every 5 seconds and logs a warning.
