---
cargo/posthog: patch
---

Remove the `dirs` dependency from the `stateful` feature; `Persistence::Automatic` now resolves the local application data directory via standard OS conventions (`$HOME`/passwd and XDG on Unix, `%LOCALAPPDATA%`/`%USERPROFILE%` on Windows).
