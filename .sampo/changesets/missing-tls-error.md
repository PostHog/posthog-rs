---
cargo/posthog: patch
---

A client built without the `tls` or `tls-no-provider` feature no longer drops events to an https host silently. Each request to that host now fails at once, without retrying, with an error naming the feature to enable: `capture_immediate` and the flags and remote config methods return it, background capture logs it or reports it through `on_error`, local evaluation polling logs it and reports it through `on_error`, and email requests fail with the `missing_tls` code. With the `stateful` feature and a disk store, the queue still keeps those events and retries them, so a later build with TLS can send them, and it reports the error once.
