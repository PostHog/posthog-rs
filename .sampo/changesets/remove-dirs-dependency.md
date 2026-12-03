---
cargo/posthog: patch
---

Remove the `dirs` dependency from the `stateful` feature; `Persistence::Automatic` now resolves the local application data directory from standard OS environment variables.
