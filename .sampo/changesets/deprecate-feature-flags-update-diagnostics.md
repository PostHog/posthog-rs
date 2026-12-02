---
cargo/posthog: patch
---

Deprecate `FeatureFlagsUpdate::error`, `FeatureFlagsUpdate::invalid_payloads`, and `FeatureFlagLoadError` in the `stateful` feature. Use `FeatureFlagsUpdate::errors_loading` to detect feature flag load errors (including partial results and malformed payloads), and `Config::on_error` for transport and payload error diagnostics. These items remain public and populated on 1.x for backwards compatibility. A crate that denies deprecation warnings (such as with `#![deny(deprecated)]`) fails to build while it still references these items; switch to `errors_loading` and `Config::on_error` instead.
