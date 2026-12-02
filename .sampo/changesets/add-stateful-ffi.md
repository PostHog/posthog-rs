---
cargo/posthog-rs-ffi: minor
---

Add stateful client and session replay C bindings (`posthog_stateful_*` and `posthog_string_copy`) to `posthog-rs-ffi` and `include/posthog.h`, supporting persistent identity, consent, sessions, feature flags, callbacks (`before_send`, `on_feature_flags`, `on_error`), and BGRA8888 viewport session replay capture.
