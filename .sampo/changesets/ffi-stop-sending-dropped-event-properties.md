---
cargo/posthog-rs-ffi: patch
---

Events no longer include properties PostHog does not store. `posthog_event_set_flags` and the stateful client no longer add `$active_feature_flags`, and `$feature_flag_called` no longer includes `$feature_flag_payload` or `$feature_flag_bootstrapped_payload`. `$feature/<key>` is unchanged, payload reads still return payloads, and a value you set under one of these names is still sent.
