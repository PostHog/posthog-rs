---
cargo/posthog: minor
---

Accept Laravel Rust 0.2 and 0.3 in the `laravel` feature, alongside 0.1 from 0.1.4, so applications on 0.2 or 0.3 no longer fail to build with two copies of Laravel. Cargo picks 0.3 for `posthog`, so an application on an older release, such as 0.1, should upgrade to 0.3, or until then pin `posthog`'s copy to its own release with `cargo update -p laravel-rust@0.3.0 --precise 0.1.6`.
