---
cargo/posthog: minor
---

Local feature flag evaluation supports flags that bucket on a device ID. Pass it with the new `EvaluateFlagsOptions::device_id`; without one, a non-empty `$device_id` person property is used. A device-bucketed flag's person conditions hash the device ID for rollout and variant selection, and so do flag dependencies, while group conditions keep hashing the group key. Without a device ID, every person condition whose filters match is inconclusive, whatever its rollout or variants, so the flag falls back to `/flags` unless a group condition decides it. An explicit `device_id` is also sent to `/flags`.
