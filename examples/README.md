# PostHog Rust SDK Examples

This directory contains example applications demonstrating how to use the PostHog Rust SDK, including feature flags, local evaluation, configuration, and manual error tracking.

## Stateful application client

Set `POSTHOG_PROJECT_TOKEN` and optionally `POSTHOG_HOST` and
`POSTHOG_DATA_DIR` (a persistence root override), then run:

```bash
cargo run --features stateful --example stateful
# Identify a user (identity persists between runs; use a fresh POSTHOG_DATA_DIR to run anonymously again):
POSTHOG_DISTINCT_ID=user-123 cargo run --features stateful --example stateful
# Without the async client feature:
cargo run --no-default-features --features stateful,tls --example stateful
```

This blocking example uses automatic local persistence, anonymous or identified
identity, registered context, explicit capture/screen, a native privacy hook, and
separate drain reports. It opts into persistent sessions so repeated invocations
in the same scope can share an unexpired session; the SDK default keeps sessions
in memory. Optionally set `POSTHOG_GROUP_KEY` to associate an organization
(enabling person processing). Identity persists between runs. Call `client.reset()`
before identifying a different user in the same storage scope.
Set `POSTHOG_OPT_OUT=true` or `false` to explicitly change consent; leaving it unset
preserves the stored choice. Opt-out suppresses new analytics, not delivery of
previously admitted events or flag loading.

The example observes flag-load notifications, sets explicit person targeting, and
requests a refresh after identity/group changes. `POSTHOG_FLAG_KEY` optionally reads
a cached flag and payload. Every read reports access (a missing flag as `flag_missing`) unless consent disallows it or `send_event(false)` is set;
`None` means unavailable, not disabled. Initialization and successful drains do not
promise remote flag success. The listener reports load errors and is explicitly
unsubscribed before shutdown. Notifications can run on the caller or independent
configuration/flags request worker. Delivery flush does not wait for those requests.

## Synthetic screenshot replay

```bash
POSTHOG_HOST=http://localhost:9999 POSTHOG_PROJECT_TOKEN=phc_MOCK \
  cargo run --features session-replay --example stateful_replay
```

Point this at the SDK mock server. It sends already-masked synthetic BGRA pixels,
checks remote permission, runs the native hook after encoding, and drains both
screenshots and ordinary analytics. `REPLAY_WIDTH`, `REPLAY_HEIGHT` and
`REPLAY_FRAMES` configure the synthetic workload; `REPLAY_DROP=true` demonstrates
hook filtering. It does not capture a real screen or validate renderer privacy.

## Running the Examples

### 1. Feature Flags Example

Basic examples of all feature flag operations:

```bash
# With a real PostHog API key
export POSTHOG_API_TOKEN=phc_your_key
cargo run --example feature_flags --features async-client

# Without API key (runs in demo mode)
cargo run --example feature_flags --features async-client
```

Shows:
- Boolean feature flag checks
- A/B test variants (multivariate flags)
- Property-based targeting
- Batch flag evaluation
- Feature flag payloads

### 2. Local Evaluation Example

Demonstrates local flag evaluation for high-performance use cases:

```bash
export POSTHOG_API_TOKEN=phc_your_project_key
export POSTHOG_PERSONAL_API_TOKEN=phx_your_personal_key
cargo run --example local_evaluation --features async-client
```

Shows:
- Performance comparison (API vs local evaluation)
- Setting up local evaluation with polling
- Batch flag evaluation

Get a personal API key at: https://app.posthog.com/me/settings

### 3. Advanced Configuration Example

Shows different ways to configure the SDK:

```bash
cargo run --example advanced_config --features async-client
```

Shows:
- Basic client setup (US region)
- EU region configuration (GDPR compliance)
- Self-hosted instance configuration
- Production settings with timeouts and geoip configuration
- High-performance local evaluation setup
- Observability with `on_error` (terminal capture/flags/poller failures)

### 4. Error Tracking Example

Demonstrates manual error tracking capture:

```bash
export POSTHOG_API_KEY=phc_your_project_key
cargo run --example error_tracking
```

Shows:
- Capturing a Rust error as a PostHog Error Tracking event
- Attaching a distinct ID
- Adding custom exception properties

### 5. Custom HTTP Clients

```bash
export POSTHOG_API_TOKEN=phc_your_project_key
cargo run --example custom_http_clients
# Blocking SDK:
cargo run --example custom_http_clients --no-default-features
```

Use `ClientOptionsBuilder::http_client(reqwest::Client)` for async immediate
capture, remote flags, and local-evaluation polling. Use
`blocking_http_client(reqwest::blocking::Client)` for the blocking SDK and
background capture in **both** SDK modes. The async setter is only available
with `async-client`. Either option can be omitted; that path keeps SDK-created
clients and existing defaults.

Supplied clients retain their connection pools, TLS configuration, proxies, and
other client settings. Pass clones to share pools with your application. Use a
compatible version of the SDK's reqwest dependency (currently `0.13`); other HTTP
libraries and incompatible reqwest versions are not accepted.

Only supply clients whose default headers and cookies are safe to send to PostHog.
Do not reuse clients carrying `Authorization`, API keys, or other credentials for
unrelated services. Reqwest does not expose those defaults for the SDK to inspect
or filter. Use a separate client with safe defaults when necessary.

The SDK applies both timeout options even with custom clients:

- `request_timeout_seconds` (default: 30 seconds) applies to immediate capture,
  background capture, and initial and periodic local-evaluation requests.
- `feature_flags_request_timeout_seconds` (default: 3 seconds) applies to remote
  `/flags` requests.

These options replace the client's request timeout, even if the client's timeout
is shorter. Other settings, such as connect timeouts, remain configured on the
client. Set the SDK options to customize PostHog request timeouts.

During background shutdown draining, each request is additionally capped at the
remaining shutdown deadline. An already-running request can still delay shutdown
until its SDK request timeout expires. SDK authentication, request headers,
batching, and retries remain in place; account for any additional retries
configured by your application.

Construct and finally drop application-owned blocking clients (including copies
held in options/builders) outside an async runtime, or in `spawn_blocking`. The
SDK releases its own blocking-client handles off the async runtime. Shutting down
the SDK does not invalidate client clones retained by the application.

Custom HTTP clients are separate from TLS crypto-provider selection with the
`tls` and `tls-no-provider` features; changing the provider does not change the
reqwest client types.

### 6. MCP Analytics

An MCP server over stdio, built on `rmcp`, whose tool calls are captured as `$mcp_*` events:

```bash
export POSTHOG_API_KEY=phc_your_project_key
cargo run --example mcp_server --features mcp
```

Point an MCP client at that command. Shows:
- Instrumenting an `rmcp` server in one call
- The `get_more_tools` virtual tool

### 7. Laravel Rust

A Laravel Rust application with `PostHogServiceProvider` and `IdentifyUser` registered. It needs Rust 1.99 or later:

```bash
cargo run --example laravel --features laravel -- key:generate --show
export APP_ENV=local APP_KEY=base64:...  # the generated key
export POSTHOG_PROJECT_TOKEN=phc_your_project_key
cargo run --example laravel --features laravel -- serve
```

Then, from another terminal:

```bash
# An event with the tracing headers' identity and session, and the request's method and path
curl -H "X-PostHog-Distinct-Id: visitor" -H "X-PostHog-Session-Id: session" http://127.0.0.1:8000/work
# A 500 and a panic, each captured as an $exception; a 404, which isn't
curl http://127.0.0.1:8000/fail; curl http://127.0.0.1:8000/panic; curl http://127.0.0.1:8000/missing
```

`GET /users/{user}` captures an event whose `$request_path` is the pattern `/users/{user}`, `GET /spawn` captures one from a spawned task in the request's context, and `GET /flag` reads the `new-checkout` flag from PostHog for the logged-in user when `FEATURE_STORE=posthog`.

`POST /login/{id}` logs in a user, whose ID then wins over the header on later requests with the same cookies. Set `POSTHOG_TRACING_HEADERS`, `POSTHOG_CAPTURE_EXCEPTIONS`, or `POSTHOG_ENABLED` to `false` to turn each part off. Stop the server with Ctrl-C to flush the queued events.

### 8. Transactional Email

Sends one email, then reads its status:

```bash
export POSTHOG_API_KEY=phc_your_project_key
export POSTHOG_SECRET_KEY=phs_your_project_secret_key  # with transactional_email:write
export EMAIL_TO=you@example.com
# Optional: a template made transactional in PostHog. Without it, the
# example sends HTML it rendered itself.
export POSTHOG_EMAIL_TEMPLATE_ID=your_template_uuid
cargo run --example send_email
```

Shows:
- Sending a template made in PostHog with `TemplateEmail`
- Sending content your code rendered with `CodeEmail`
- Reading the email's delivery status

## Key Concepts

### Feature Flag Types

1. **Boolean Flags**: Simple on/off toggles
   ```rust
   FlagValue::Boolean(true)  // enabled
   FlagValue::Boolean(false) // disabled
   ```

2. **Multivariate Flags**: Multiple variants for A/B/n testing
   ```rust
   FlagValue::String("control")
   FlagValue::String("variant-a")
   FlagValue::String("variant-b")
   ```

### Evaluation Methods

1. **Remote Evaluation**: Calls PostHog API for the latest flag values
2. **Local Evaluation**: Uses cached flag definitions for faster evaluation (requires personal API key)

### Properties

- **Person Properties**: User attributes (country, plan, age, etc.)
- **Group Properties**: Organization/team attributes for B2B apps

## Common Use Cases

1. **Feature Rollouts**: Gradually release features to users
2. **A/B Testing**: Test different variants to measure impact
3. **User Targeting**: Enable features for specific user segments
4. **Kill Switches**: Quickly disable problematic features
5. **Beta Programs**: Give early access to beta users
