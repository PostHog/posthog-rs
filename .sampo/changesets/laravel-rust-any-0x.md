---
cargo/posthog: minor
---

The `laravel` feature now accepts any Laravel Rust 0.x release from 0.1.4, including 0.2, instead of only 0.1. Applications on Laravel Rust 0.2 no longer fail to build with two copies of Laravel. Cargo picks the newest 0.x for `posthog`, so an application on an older 0.x, such as 0.1, should upgrade to the newest 0.x, or until then pin `posthog`'s copy to its own release with `cargo update -p laravel-rust@0.2.0 --precise 0.1.6`.
