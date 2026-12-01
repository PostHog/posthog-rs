---
cargo/posthog: patch
---

Local feature flag evaluation honors experiment holdouts, so it agrees with `/flags`. A held-out person, device or group resolves to `holdout-<id>` before the release conditions, and its payload is the one stored under that key. A feature enrollment decision still comes first. A holdout above 0% on a group flag without a group key, or on a device-bucketed person-level flag without a device ID, is inconclusive and falls back to `/flags`.
