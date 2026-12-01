---
cargo/posthog: patch
---

A `/flags` response with `quotaLimited` now parses. The flags service sends it as the list of resources whose quota is spent, such as `["feature_flags"]`, but posthog-rs expected `true` or `false`, so `evaluate_flags` returned `Error::Serialization` for any quota-limited response. The flags are now reported as quota limited only when the list contains `feature_flags`, and `$feature_flag_called` events report `quota_limited`. A list naming only other resources, such as `["recordings"]`, no longer stops flags from being read.
