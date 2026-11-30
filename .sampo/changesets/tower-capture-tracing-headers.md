---
cargo/posthog: minor
---

`PostHogLayer::capture_tracing_headers(false)` stops the Tower layer from reading the `X-PostHog-Distinct-Id` and `X-PostHog-Session-Id` headers. It defaults to `true`, so nothing changes unless you set it. With it off, the layer still adds `$request_method`, `$request_path` and any `RequestContext` your middleware placed in the request extensions. `PostHogLayer` is no longer a unit struct, so build it with `PostHogLayer::new()` or `PostHogLayer::default()`.
