---
cargo/posthog: minor
---

Local evaluation now polls flag definitions no more often than every 5 seconds: a shorter `poll_interval_seconds` or `LocalEvaluationConfig::poll_interval` is raised to 5 seconds with a warning. `0` disables automatic polling; definitions still load at startup and on `reload_feature_flags`.
