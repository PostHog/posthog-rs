#!/usr/bin/env bash
# Prepares the working tree for an MSRV check of the `posthog` library.
#
# The optional `laravel` feature depends on `laravel-rust`, which needs Rust
# 1.99 and resolves `zeroize` to a release that Cargo 1.78 can't parse. Cargo
# reads every optional dependency's lockfile entries, even with the feature
# off, so this removes the feature and pins the shared dependencies back to
# versions that Rust 1.78 builds. Run it in CI only: it rewrites Cargo.toml
# and Cargo.lock.
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

sed -i.bak \
    -e '/^# Needs Rust 1\.99; see the `laravel` feature\. The feature follows Laravel Rust.s$/d' \
    -e '/^# beta, so a minor release of `posthog` may move it to a new Laravel Rust version\.$/d' \
    -e '/^laravel-rust = /d' \
    -e '/^laravel = \[/d' \
    -e '/^laravel-opentelemetry = \[/d' \
    -e '/^# `PostHogFake`, for an application.s tests\. Enable it in `\[dev-dependencies\]`\.$/d' \
    -e '/^laravel-testing = \[/d' \
    -e '/^opentelemetry = /d' \
    Cargo.toml
sed -i.bak -e '/^laravel = \["posthog\/laravel"\]$/d' -e '/^laravel-opentelemetry = \["posthog\/laravel-opentelemetry"\]$/d' -e '/^laravel-testing = \["posthog\/laravel-testing"\]$/d' crates/posthog-rs/Cargo.toml
rm -f Cargo.toml.bak crates/posthog-rs/Cargo.toml.bak

if grep -n 'laravel\|opentelemetry' Cargo.toml crates/posthog-rs/Cargo.toml; then
    echo "error: Cargo.toml still mentions laravel; update scripts/msrv-lockfile.sh" >&2
    exit 1
fi

cargo update --workspace --quiet
cargo update --quiet --package zeroize --precise 1.8.2
# `posthog` allows sha1 0.11, whose dependencies need a newer Cargo than 1.78.
sha1_version="$(grep -A1 '^name = "sha1"$' Cargo.lock | sed -n 's/^version = "\(0\.11\.[^"]*\)"$/\1/p')"
if [[ -n "$sha1_version" ]]; then
    cargo update --quiet --package "sha1@$sha1_version" --precise 0.10.7
fi
