# Contributing

Thanks for your interest in improving the PostHog Rust SDK.

## Commit signing

This repo requires all commits to be signed. To configure commit signing, see the [PostHog handbook](https://posthog.com/handbook/engineering/security#commit-signing). Set `commit.gpgsign` to `true` in your git config so that every commit is signed, not only the ones you sign by hand.

## Prerequisites

- Rust `1.78.0` or newer for the SDK library (see `Cargo.toml`). Development and test dependencies may require newer Rust.

The optional `laravel` feature needs Rust 1.99, because Laravel Rust does. Its dependencies share the lockfile, and Cargo 1.78 can't read some of the versions they need, so CI runs `scripts/msrv-lockfile.sh` before each check on an older Rust. The script removes the feature from `Cargo.toml` and pins those dependencies back. It rewrites `Cargo.toml` and `Cargo.lock`, so run it locally only to reproduce an MSRV check, and restore both files afterward. If a dependency update breaks an MSRV check, pin the dependency back in the script.

CI checks the minimum with both async and blocking clients using the checked-in lockfile after `scripts/msrv-lockfile.sh` prepares it. Customers resolve their own lockfile, so dependency ranges still allow customers on newer Rust to use newer releases. When updating the lockfile, keep the library's dependency graph compatible with Rust 1.78 and rerun both MSRV checks; dependency metadata alone can understate the required compiler version.

## Development commands

From the repository root:

```bash
cargo build --verbose
cargo test --verbose
cargo test --verbose --features e2e-test,tls --no-default-features
cargo fmt -- --check
cargo clippy -- -D warnings
scripts/check-public-api.sh
```

The `e2e-test` tests send real events to PostHog. They skip unless `POSTHOG_RS_E2E_TEST_API_KEY` is set, so CI only compiles them. To run them, copy `.env.example` to `.env` and set a project API key.

`crates/posthog-rs-ffi` (the C bindings) is a workspace member so Sampo can release it, but it builds only without `posthog`'s `async-client` feature. A workspace-wide build turns that feature on, so use `--workspace --exclude posthog-rs-ffi` and build the bindings with `-p posthog-rs-ffi`. See [its README](crates/posthog-rs-ffi/README.md#development).

`check-public-api.sh` compares the public API in your working tree with the checked-in `api/public-api.txt` snapshot. If an API change is intentional, run `scripts/check-public-api.sh --update` and review the snapshot diff. It requires:

```bash
cargo install cargo-public-api --version 0.52.0 --locked
rustup toolchain install nightly-2026-11-30 --profile minimal
```

## Running examples

See [examples/README.md](examples/README.md) for the available example programs and the environment variables they use.

## Public API changes

Public API is hard to change once it ships, so agree on it before writing the implementation. Our [SDK guidelines](https://posthog.com/handbook/engineering/sdks/guidelines) explain how we design it.

This section is for external contributors. PostHog maintainers (members of the PostHog GitHub org) agree on API shape in the PR itself, so they don't need a separate issue.

- **Before you start:** if you need something the SDK doesn't support and it would add or change a public option, method, or type, open an issue describing your use case. Wait for a maintainer to agree on the API shape there before you implement it. Context is more useful to us than code at this stage.
- **Already specified?** If a published [sdk-spec](https://github.com/PostHog/sdk-specs) defines the API, that's the agreement, so you don't need an issue.
- **Already have a PR open?** Don't stop or rewrite it. Call out the public API change at the top of the PR description, and link or open an issue so we can discuss the shape there.
- Check first whether an existing option or hook, such as `before_send`, already covers the use case. We avoid offering two ways to do the same thing.
- If a reviewer suggests a different API on your PR, confirm it with them before re-implementing. Treat it as a question, not an instruction.

A diff in `api/public-api.txt` (see "Development commands" above) means your change touches public API.

## Pull requests

Please make sure the relevant build, test, formatting, and clippy checks pass before opening a PR.
