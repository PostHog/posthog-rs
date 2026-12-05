---
cargo/posthog: patch
---

The `laravel` feature now accepts any Laravel Rust 0.x release from 0.1.4, including 0.2, instead of only 0.1. Applications on Laravel Rust 0.2 no longer fail to build with two copies of Laravel. An application on an older 0.x than the newest can pin `posthog`'s copy with `cargo update -p laravel-rust@<newest> --precise <its version>`.
