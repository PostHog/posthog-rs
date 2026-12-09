---
cargo/posthog: patch
---

Accept any Laravel Rust 0.x release from 0.1.4 in the `laravel` feature, so `posthog` picks up a new Laravel Rust minor without a new release, as long as that minor stays compatible. Cargo picks the newest 0.x for `posthog`, so an application on an older 0.x, such as 0.1, should upgrade to the newest 0.x, or until then pin `posthog`'s copy to its own release by naming the newer minor in `Cargo.lock`, such as `cargo update -p laravel-rust@0.3 --precise 0.1.6`.
