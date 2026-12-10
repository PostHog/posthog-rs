---
cargo/posthog-rs-ffi: patch
---

Rebuild the C bindings with serde_json 1.0.157 and url 2.5.9, which fix RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659, and RUSTSEC-2026-0592, and with zstd 1.6.0.
