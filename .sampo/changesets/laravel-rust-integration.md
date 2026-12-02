---
cargo/posthog: minor
---

Add a Laravel Rust integration behind the optional `laravel` feature. `posthog::laravel::PostHogServiceProvider` configures a shared client from `POSTHOG_*` variables, runs each request inside a `RequestContext` with its tracing headers and request metadata, captures the failures Laravel reports as `$exception` events, and flushes queued events on shutdown. `IdentifyUser` makes the logged-in user the distinct ID. The feature needs Rust 1.99, as Laravel Rust does.
