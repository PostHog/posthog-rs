---
cargo/posthog: patch
---

Avoid deep-cloning registered properties, groups, and flag-targeting maps under the state mutex on every `posthog::stateful::Client::capture()` by sharing unchanged snapshot maps with copy-on-write `Arc`s.
