---
cargo/posthog: patch
---

Deprecate `CodeEmail::category`. Code-sent emails are staying strictly transactional, and the server feature flag for categories on code sends is off. The SDK never sends the category to PostHog: a send that sets it fails before any request with an `invalid_form` validation error for the field `category` and sends nothing. Send marketing email through a PostHog workflow, where opt-outs apply. Sends without a category work as before. A crate that denies deprecation warnings, such as with `#![deny(deprecated)]`, fails to build while it still calls `category`: drop the call from transactional sends, and move marketing sends to a PostHog workflow.
