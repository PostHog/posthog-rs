---
cargo/posthog-rs-ffi: minor
---

Add `posthog_stateful_detach_callbacks` to `posthog-rs-ffi` and `include/posthog.h` so C and C++ hosts can block until all in-flight stateful client callbacks have exited before unloading a plugin or module without weakening `posthog_stateful_shutdown`'s timeout guarantee.
