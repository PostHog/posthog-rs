---
cargo/posthog-rs-ffi: minor
---

`posthog_evaluate_flags` accepts a `device_id` field in `options_json`, for flags that bucket on a device ID. Without it, a non-empty `$device_id` person property is used.
