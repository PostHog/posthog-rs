---
cargo/posthog: minor
---

Add the opt-in `stateful` application client and `session-replay` screenshot replay feature (also re-exported by `posthog-rs`):

- Persistent anonymous identity, capture and screen events, native `before_send` hooks, and persistent delivery.
- User identification (`identify`, `alias`, `set_person_properties`, `create_person_profile`, `reset`), person-profile controls, persistent opt-in/opt-out consent, registered properties, and groups.
- Automatic and manual session tracking with optional persistence across restarts.
- Cached and persisted feature flags with bootstrap, preload/reload, targeting properties, change listeners, and automatic `$feature/<key>` and `$active_feature_flags` enrichment on captured events.
- Asynchronous remote configuration loading with `PostHogError::RemoteConfig` diagnostics and `hasFeatureFlags` startup gating.
- Optional manual screenshot replay (`session-replay` feature) with pooled BGRA frames, background JPEG encoding, `before_send` filtering, remote recording quota/policy gating, `PostHogError::Replay` diagnostics, and bounded memory-only delivery.
