---
cargo/posthog: patch
---

Replace the `dirs` dependency in the `stateful` feature with an internal `std::env`-based OS local data directory lookup (`HOME`, `XDG_DATA_HOME`, `LOCALAPPDATA`, `USERPROFILE`), removing `dirs`, `dirs-sys`, `option-ext` (`MPL-2.0`), and `windows-sys 0.48` / `windows-targets 0.48.5` from the dependency tree. In stripped environments without standard home or app-data environment variables, `Persistence::Automatic` degrades to memory-only storage and reports a storage open error via `on_error`; pass `Persistence::Directory` to configure an explicit path.
