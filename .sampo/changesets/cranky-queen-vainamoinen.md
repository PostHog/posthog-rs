---
cargo/posthog: patch
---

Stop turning on reqwest's `gzip` feature. Cargo unifies features, so it changed every reqwest client in an app, which broke clients that rely on `Content-Length`. The SDK now requests and decodes gzip responses itself, so its own traffic is unchanged. Apps that relied on posthog for gzip in their own reqwest clients, or call `ClientBuilder::gzip(bool)`, need to enable `reqwest/gzip` themselves.
