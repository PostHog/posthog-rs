# PostHog Rust

[![Crates.io](https://img.shields.io/crates/v/posthog.svg)](https://crates.io/crates/posthog)
[![Documentation](https://docs.rs/posthog/badge.svg)](https://docs.rs/posthog)

The official Rust SDK for [PostHog](https://posthog.com), published as [`posthog`](https://crates.io/crates/posthog) starting with 1.0. The [`posthog-rs`](https://crates.io/crates/posthog-rs) package remains available as a compatibility crate that re-exports `posthog`. See the main [PostHog docs](https://posthog.com/docs) for more information.

Upgrading from a 0.x release? Read the [1.0 migration guide](docs/migration-0.x-to-1.0.md).

SDK usage examples and code snippets live in the official documentation so they stay up to date.

## Documentation

- [Rust library docs](https://posthog.com/docs/libraries/rust)
- Stateful application client (`stateful` feature): local anonymous identity, identify, alias and reset, opt-in/opt-out consent, registered properties and groups, sessions (automatic or manual, optionally persisted), feature flags (cached and persisted reads, bootstrap, preload/reload, listeners, person and group targeting), capture/screen, native hooks and persistent delivery.

## Stateful remote configuration

The `stateful` client loads remote configuration once, asynchronously, at
initialization, without delaying readiness. For PostHog Cloud hosts, the request
goes to `https://us-assets.i.posthog.com` (US) or `https://eu-assets.i.posthog.com`
(EU), and for custom or reverse-proxy hosts it uses the configured `host`; apps
behind an egress allowlist need to allow the matching assets host. Settings use
the configured persistence scope and survive identity changes and reset. A failed
load keeps the last saved settings; `Persistence::Memory` keeps them in memory
only.

Startup feature flags load after remote configuration. A successful
`hasFeatureFlags: false` response skips preload and clears stale server flags while
preserving bootstrap values. Missing or unavailable settings fall back to loading
flags. `Config::preload_feature_flags = false` suppresses startup flag loading, not
remote configuration. Explicit and targeting-triggered flag refreshes remain available.
Remote configuration failures are reported through `Config::on_error` as
`PostHogError::RemoteConfig`. A response nested too deeply to save is rejected as
invalid, and the last saved settings stay in use.

## Stateful storage, sessions and shutdown

Disk storage is scoped by project token and instance name, independently of the
ingestion host. Each namespace has one live owner; share an `Arc<Client>` or use
different instance names for independent identities. The device ID survives
identity reset. Malformed current-format core state falls back to configured
identity/consent and can be replaced by a normal save; future-version and
inaccessible state is not overwritten. Invalid optional caches are discarded
without discarding valid identity.

Event persistence continues while HTTP is blocked. Queued events, on disk or in
memory with `Persistence::Memory`, are limited by `Config::max_queue_size` and by
internal byte limits; when the queue is full, the oldest events are dropped to keep
the newest. Local acceptance does not guarantee disk persistence or ingestion:
with a persistent event store, a failed background disk write reports through
`Config::on_error` and drops that event.

Ordinary session activity commits only after local event admission. Hook drops,
validation/size rejection and passive getters do not refresh idle time. Identity
and session attribution is frozen before hooks; hooks can still edit wire fields.
Session idle and maximum-age limits use wall-clock time, as the other stateful
PostHog SDKs do, so time spent suspended counts toward them.

Stateful shutdown selects one deadline for SDK-controlled waiting; concurrent or
later calls cannot extend it. Dropping the client does not wait for delivery: it
waits up to about 1 s for pending local state writes, then ends the deadline at
once. `DeliveryOutcome::Stopped` means actual
delivery-worker completion, while `TimedOut` means unfinished work at expiry.
State persistence has its own outcome. Already-started storage, HTTP, encoding or
callback work owns its resources until completion, potentially indefinitely if it
never returns. Storage work retains its namespace lease while access is possible;
request-only work does not. Arbitrary destructors of application objects captured
by callbacks may block outside the SDK-controlled waiting bound.

Configuration/flags requests run independently from event persistence and upload.
A delivery flush is not a request-completion barrier. Requested reloads coalesce;
a targeting change made with `reload: Some(false)` does not fetch. Complete flag
responses replace the cache with successful records; partial responses merge
successes and retain prior records. Accepted exposure reports deduplicate by key
and typed value until an identity change, reset or shutdown, including across
reloads and targeting updates.

## Screenshot replay

The optional `session-replay` feature adds manual screenshot recording to the
stateful client. Hosts supply already-masked, downscaled BGRA pixels; Rust owns
encoding, attribution, bounded admission and memory-only delivery.
See [manual screenshot replay](docs/session-replay.md).

## Request context

With the optional `tower` feature, `tower::PostHogLayer` reads
`X-PostHog-Distinct-Id` and `X-PostHog-Session-Id` for Tower and Axum services.
Header values are trimmed, stripped of control characters, and limited to 1000
characters. Missing or invalid values are omitted. No session ID is generated.
To stop reading the headers, use `PostHogLayer::new().capture_tracing_headers(false)`.
The layer still adds request metadata and any `RequestContext` your middleware placed.

```rust
use axum::{routing::get, Router};
use posthog::{tower::PostHogLayer, RequestContext};

let posthog = std::sync::Arc::new(posthog::client("phc_project_key").await);
let app: Router = Router::new()
    .route("/work", get(move || {
        let posthog = posthog.clone();
        async move {
            let context = RequestContext::current().unwrap_or_default();
            posthog.capture(context.event("work_completed"));
            "ok"
        }
    }))
    .layer(PostHogLayer::new());
```

In an application handler, pass `context.event("work_completed")` to
`client.capture(...)`. It uses the context identity or the existing personless
capture behavior when no identity exists. Existing events keep their explicit
identity and properties. The context adds defaults, including `$session_id`,
`$request_method`, and `$request_path`. Query strings are not captured.
`RequestContext::option` adds a capture option to every event in the context,
unless the event sets that option itself. A context `process_person_profile`
does not set `process_person_profile` on identify-style events (`$identify`,
`$create_alias`, `$merge_dangerously`, `$groupidentify`, `$set` and
`$set_once`, including the events `alias` and `group_identify` send) whose
distinct ID the SDK did not generate. Those default to `true` unless the event
sets the option.

Tracing headers are client-controlled analytics context. Never use them for
authentication, authorization, or account lookup. Place an application-owned
`RequestContext` in the request extensions before the PostHog layer runs to give
that identity priority. After authentication in a handler, clone the current
context, set `.distinct_id(authenticated_id)`, and run the remaining work with
`.scope(async { ... }).await`.

`RequestContext::current()` returns a snapshot inside a Tokio task scope.
Captures, batches, immediate captures, and exceptions take their defaults
before background delivery. `client.evaluate_flags_with_context(&context,
options)` uses the context identity. An absent identity returns an empty flag
result without a network request. Flag access events retain the context from
evaluation, including when the result is read after the request ends.

MCP analytics (the `mcp` feature) applies the context to every MCP event over
HTTP, although `rmcp` runs each request handler in a task of its own. It reads
the `RequestContext` that `PostHogLayer` or your middleware placed in the
request extensions. A context scoped around the code that sends the event takes
priority. The MCP identity from the `identify` callback stays the distinct ID
and wins over the context identity. An anonymous request keeps its MCP session
ID as the distinct ID and the `process_person_profile: false` option. Context
properties and options fill only keys the event leaves unset, before the MCP
`before_send` hook runs. Options from `McpOptionsBuilder::event_options` and
`ToolCallRequest::event_option` win over context options, and the call's own
option wins over the callback's.

Each MCP event of a request, but not its `$exception`, carries the optional
capabilities the request declared in `_meta` as `$mcp_client_capabilities`, a
sorted array of tokens such as `["elicitation", "elicitation.form"]`. The
manual API reads them from the `_meta` passed to `ToolCallRequest::meta`. See
"Client capabilities" in the `posthog::mcp` docs.

When a tool asks the user for input, MCP analytics sends `$mcp_input_required`
with the question, and the answering call records only what the user chose. See
"Tools that ask for more input" in the `posthog::mcp` docs.

Spawned tasks and streaming response bodies do not inherit context. Pass a
context clone and use `.scope(...)` explicitly for work that must retain it.
Request completion, errors, panics, and cancellation remove the scoped context.
The middleware preserves application responses and errors and does not capture
exceptions automatically.

Without Tower or an async client, construct `RequestContext` directly and use
`context.event(...)`, `context.apply_to_event(&mut event)`,
`context.exception_options(options)` with `client.capture_exception_with(...)`,
or `client.evaluate_flags_with_context(&context, options)`. The exception helper
requires `error-tracking`. Explicit event and exception values keep priority.
Blocking applications use these explicit helpers; they have no ambient scope.

This integration adds analytics context to events. It does not add attributes
to application-owned tracing or OpenTelemetry spans or install a trace provider.

## Laravel Rust

The optional `laravel` feature integrates with [Laravel Rust](https://laravel.com/rust)
0.x from 0.1.4, which is in beta. It needs Rust 1.99 or later, as Laravel Rust does;
the rest of the SDK keeps its own minimum. The `laravel-opentelemetry` feature adds
trace IDs to exceptions too.

The `laravel` and `laravel-opentelemetry` features follow Laravel Rust's beta: their
API is made of Laravel Rust types, so a minor release of `posthog` may change them, or
drop older Laravel Rust releases, without a major release.

Cargo resolves `posthog`'s Laravel Rust to the newest 0.x release, so it picks up a
new Laravel Rust minor without a `posthog` release, as long as that minor stays
compatible. An application on an older 0.x, such as 0.1, can then end up with two
copies of Laravel and fail to build with errors such as
`PostHogServiceProvider: ServiceProvider` not satisfied. Upgrade the application to
the newest Laravel Rust 0.x where you can: newer releases carry fixes that older ones
lack, such as 0.2.0's limits on JSON key and validation error sizes. Until you can
upgrade, pin `posthog`'s copy to the application's release. Name the copy by the
newer minor in `Cargo.lock`, 0.7 in this example:

```bash
cargo update -p laravel-rust@0.7 --precise 0.1.6
```

```toml
[dependencies]
posthog = { version = "1", features = ["laravel"] }
```

Register the service provider in `src/app.rs`, and add `IdentifyUser` with your
user type to the middleware groups whose routes know the logged-in user:

```rust,ignore
use posthog::laravel::{IdentifyUser, PostHogServiceProvider};

Application::configure()
    .with_providers(|providers| {
        providers.add(PostHogServiceProvider::new());
    })
    .with_middleware(|middleware, _| {
        middleware.web(|web| {
            web.append(IdentifyUser::<User>::new());
        });
    })
```

Run `posthog:doctor` to check the configuration without a network request, and
`posthog:test --send` to send one test event.

### Configuration

The provider reads these variables into `PostHogConfig`, which `with_config` may
change through `config.section_mut::<PostHogConfig>()`:

| Variable | Default | Effect |
| --- | --- | --- |
| `POSTHOG_PROJECT_TOKEN` | none | The project token. Without one, the client is disabled. |
| `POSTHOG_HOST` | US Cloud | The ingestion host. |
| `POSTHOG_ENABLED` | `true` | `false` disables the client. |
| `POSTHOG_TRACING_HEADERS` | `true` | Whether to read `X-PostHog-Distinct-Id` and `X-PostHog-Session-Id`. |
| `POSTHOG_COOKIE_FALLBACK` | `false` | Whether to read the posthog-js cookie when a request has neither tracing header. |
| `POSTHOG_SESSION_IDLE_TIMEOUT` | `1800` | Seconds a cookie session may be idle, clamped to 60 through 36000. |
| `POSTHOG_CAPTURE_IP` | `true` | Whether to add the request's `$ip`. See the note below. |
| `POSTHOG_CAPTURE_EXCEPTIONS` | `true` | Whether to capture the failures Laravel reports. |
| `POSTHOG_CAPTURE_REQUESTS` | `false` | Whether to capture a `laravel_request` event per matched request. |
| `POSTHOG_CAPTURE_JOBS` | `false` | Whether to capture a `laravel_job` event per finished queued job. |

### Request context

The provider registers one `posthog::Client`, which handlers, jobs, and services
take as `Inject<posthog::Client>`. It adds its middleware before the other
global middleware, so every request runs inside a `RequestContext`, as
`PostHogLayer` does. The context has:

- the identity and session of the tracing headers, which are analytics context and
  never proof of who the user is;
- `$request_method`, and, for routes in the `web` and `api` groups,
  `$request_path` set to the matched route's pattern, such as `/users/{user}`, so
  paths don't carry IDs or tokens; other requests have no `$request_path`;
- `$ip`, from Laravel's `request.ip()`, which follows the application's trusted
  proxies, and `$user_agent` and `$raw_user_agent`;
- the groups that `PostHogServiceProvider::new().with_groups(|request| ...)` returns.

Global middleware run before the session starts, so the logged-in user is known only
to route middleware: `IdentifyUser` makes that user's `auth_id` the distinct ID
for the rest of the request, in place of the header. A guest keeps the header
identity, or the personless default without one.

```rust,ignore
use posthog::{Client, RequestContext};

async fn checkout(posthog: Inject<Client>) -> &'static str {
    let context = RequestContext::current().unwrap_or_default();
    posthog.capture(context.event("checkout completed"));
    "ok"
}
```

`POSTHOG_CAPTURE_IP=false` only stops the SDK from sending the visitor's address.
PostHog still records the address its ingestion request came from, which is your
server's. To keep no IP addresses, turn on **Discard client IP data** in the
project's IP data capture settings. IP addresses can be personal data.

With `POSTHOG_COOKIE_FALLBACK=true`, a request with neither tracing header takes its
identity and live session from the project's posthog-js cookie, `ph_<token>_posthog`.
The fallback skips a visitor whose `__ph_opt_in_out_<token>` consent cookie is
no-like, ignores sessions idle longer than the timeout or older than 24 hours, and
sends an anonymous visitor's events with `process_person_profile: false`. Events
for another distinct ID, such as the logged-in user's, aren't personless. It's off
by default because the server can't see an opt-out that posthog-js keeps in local
storage.

The middleware also keeps the context in Laravel's hidden context, which Laravel
copies into queued jobs, `laravel::task::spawn`, `laravel::task::background`,
and the producers of `Streamed::channel` bodies. Those run in a task of their
own, so start their work with `posthog::laravel::with_context` to use the
context of the request that dispatched them. Laravel stores the hidden context in
queued jobs' payloads, so it leaves out the visitor's `$ip`, `$user_agent`, and
`$raw_user_agent`, as the PHP integration does:

```rust,ignore
#[job]
impl ShipOrder {
    async fn handle(self, posthog: Inject<posthog::Client>) -> laravel::Result<()> {
        posthog::laravel::with_context(async {
            let context = posthog::RequestContext::current().unwrap_or_default();
            posthog.capture(context.event("order shipped"));
        })
        .await;
        Ok(())
    }
}
```

### Exceptions

Laravel reports failures, the errors and panics with a `5xx` status, and passes
them to its reporters. The provider registers one that captures each failure as
an `$exception` event with the request context and `$exception_source` set to
`laravel.reportable`, as the PHP integration does. Laravel's error handler still logs and renders the
failure, and errors with a client status, such as a `404`, aren't captured.
The event's type is the error's original type. The reporter runs after the
failing code has returned, so an error's stack is the frame where it was
converted into a `laravel::Error`. A panic keeps its full stack: once the
application boots, the provider installs a panic hook that records each panic's
stack before Laravel catches it, and the event's mechanism is `panic`. With the
SDK's own `capture_panics`, a panic is captured once. Errors that `with_errors` ignores with
`dont_report` aren't captured either. Failures reported outside the application,
such as in a task spawned without Laravel's context, are only logged by Laravel.
A failing `laravel::task::background` task or queued job uses the context of the
request that started it.

A failure that escapes a request's code, so Laravel renders it as the `5xx`
response, is unhandled, as the PHP and Python integrations report a failure
that reaches the framework's handler: its mechanism is `middleware`, or `panic`
for a panic, with `handled: false`. A failure the code reports with
`laravel::report` and carries on from is handled, with mechanism `generic`, even
when the handler then returns a `5xx` response of its own.

A queued job that fails for good on a worker is captured once, from Laravel's
`JobFailed` event, with the context of the request that dispatched it, mechanism
`task`, `handled: false`, and `$exception_source` set to `laravel.queue_job`. A
job on the `sync` connection runs inline, so its error reaches the handler that
dispatched it.

With the `laravel-opentelemetry` feature and Laravel's `opentelemetry` feature
exporting traces, exceptions carry the `$trace_id` and `$span_id` of the span
active when the failure was reported.

### Feature flags

With `FEATURE_STORE=posthog`, Laravel's `#[flag]` features read PostHog's feature
flags for each scope, with the ID in the scope's key as the distinct ID, as the
PHP integration's Pennant driver does: a user's `auth_id`, or `42` for a
`ScopeKey::new("Team", 42)`. Each scope is evaluated on its own, but a team and a
user with the same ID are the same PostHog person, so give non-user scopes IDs no
user has, such as `team-42`. The request's groups from `with_groups` are sent with
the flags of the request's own identity, for group-targeted flags. A boolean flag
is the feature's `bool`, and a multivariate flag's variant is a JSON string, which
a rich value such as an enum decodes. A flag that PostHog doesn't return, and every
guest or application-wide feature, falls back to its `#[flag]` function, and
nothing is stored. When PostHog can't evaluate a scope's flags, such as during an
outage, the store logs a warning and the `#[flag]` functions decide, so the request
doesn't fail. Flags that only PostHog defines are available through
`user.features().find(name)`. PostHog's flags are read-only here: activating,
forgetting, or purging a feature logs a warning and changes nothing.

### Server events

`POSTHOG_CAPTURE_REQUESTS` and `POSTHOG_CAPTURE_JOBS` turn on the server events of
the PHP integration, with the same names and properties:

| Event | Properties |
| --- | --- |
| `laravel_request` | `route` (the matched pattern), `method`, `status_code`, `duration_ms` |
| `laravel_job` | `name`, `outcome` (`success` or `failed`), `attempts`, `duration_ms` |

Only routes matched in the `web` and `api` groups are captured, and their
`distinct_id` is the logged-in user's when `IdentifyUser` runs. There are no auth
events: Laravel Rust dispatches login and logout events only from 0.4, and the
integration also supports older releases. On 0.4 or later, listen for
`laravel::auth::events::LoggedIn` and `LoggedOut` to capture your own.

### Delivery

The client sends queued events every 5 seconds or once 100 are queued, as the
SDK does by default, and retries a failed batch once its backoff or `Retry-After`
allows. The provider flushes them when the server or a queue worker stops, after
the requests or jobs in progress finish.
Console commands don't run ticks or carry a request's context, so a command that
captures events should scope a `RequestContext` itself and call
`posthog.flush().await` before it returns.

### Testing

`PostHogFake` records the events an application captures instead of sending them.
It's behind the `laravel-testing` feature, so enable it for tests only:

```toml
[dependencies]
posthog = { version = "1", features = ["laravel"] }

[dev-dependencies]
posthog = { version = "1", features = ["laravel", "laravel-testing"] }
```

Cargo's version 2 feature resolver, the default from edition 2021, keeps
dev-dependency features out of normal builds, so release builds don't include
the fake.


```rust,ignore
use posthog::laravel::{PostHogFake, PostHogServiceProvider};

let posthog = PostHogFake::new();
let app = Application::configure()
    .for_testing(env!("CARGO_MANIFEST_DIR"))
    .with_providers(|providers| {
        providers.add(PostHogServiceProvider::new());
    })
    .with_services({
        let posthog = posthog.clone();
        move |app| posthog.install(app)
    })
    .create();

app.get("/checkout").await.assert_ok();
posthog.assert_captured("checkout completed");
```

The fake records every capture, including AI and immediate captures, with the
request context applied and groups in `$groups`, as it would be sent.

## Transactional email

`client.emails()` sends one email per call from your backend, from an email
template made transactional in PostHog or from content your code rendered. It
needs `secret_key` set to a project secret API key (`phs_...`) with the
`transactional_email:write` scope, which the "Send transactional email" preset
in your project settings gives. Keys made with `hog_flow:write` still work.
Requests go to your region's app host, derived from a
PostHog Cloud `host`. Set `app_host` when `host` is a reverse proxy: the proxy
must not receive the secret key.

```rust
use posthog::{ClientOptionsBuilder, CodeEmail, EmailAttachment, TemplateEmail};
use serde_json::json;

let options = ClientOptionsBuilder::default()
    .api_key("phc_project_key".to_string())
    .secret_key("phs_project_secret_key")
    .host("https://eu.i.posthog.com")
    .build()?;
let posthog = posthog::client(options).await;

// A template made in PostHog, by its ID.
let sent = posthog
    .emails()
    .send(
        TemplateEmail::new("jane@example.com", "0190f6d2-7c1e-7b3a-9f5e-1c2d3e4f5a6b")
            .template_data(json!({ "name": "Jane" }))
            .distinct_id("user_123")
            .idempotency_key("welcome:user_123"),
    )
    .await?;

// Content your code rendered, named by a key. For a React email, render it
// to HTML in your app first.
posthog
    .emails()
    .send(
        CodeEmail::new("jane@example.com", "password-reset", "Reset your password")
            .html(rendered_html)
            .cc("security@example.com")
            .attachment(EmailAttachment::new("report.pdf", report_pdf))
            .distinct_id("user_123"),
    )
    .await?;

// What happened to the first email.
let status = posthog.emails().get(&sent.id).await?;
```

A result means PostHog queued the email, not that it was delivered. Pass
`distinct_id` so the email's events go to your user. Every attempt of a send
carries the same idempotency key, so the client's retries never send twice;
pass an `idempotency_key` that names the email when your own job runner
retries too, and set `max_retries(0)` on the send. A failed send returns an
`EmailError`: branch on `code()`, such as `quota_limited`, or on `kind()`.

A code send is sensitive, unless a saved template with the same key isn't.
PostHog keeps a sensitive email's links unchanged, leaves its subject off
engagement events and keeps its content out of logs. Call
`.sensitive(false)` on an email with no login link, reset token or code, and
PostHog counts its clicks too. `.tracking()` sets what PostHog tracks, whatever
the email's sensitivity.

Email sent from code is transactional only. `CodeEmail::category` is
deprecated: a send that sets it fails with an `invalid_form` error for the
field `category` and sends nothing. Send marketing email through a PostHog
workflow, where opt-outs apply.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for local setup and test instructions.

## Releasing

See [RELEASING.md](RELEASING.md).

## Application HTTP context

With the `async-client` feature, use `PostHogReqwestClient` to pass the current request's
analytics IDs to selected application hosts. This is separate from event ingestion.

```rust
use posthog::{PostHogReqwestClient, RequestContext};

async fn example() -> Result<(), reqwest::Error> {
    let http = PostHogReqwestClient::new(
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)),
        ["api.example.com"],
    )?;
    let request = http.client().post("https://api.example.com/work")
        .body("application payload").build()?;
    let response = RequestContext::new().distinct_id("person").session_id("session")
        .scope(http.execute(request)).await?;
    Ok(())
}
```

Build requests with `http.client()`, then send them with `http.execute(request)`.
Calling reqwest's `send` directly does not add context. The helper reads context when
the execute future runs, so each request uses the active IDs. A spawned task needs
an explicit `RequestContext::scope` with the context it must carry.

Host entries match exactly after trimming and case normalization. Use hostnames only,
without schemes, ports, paths, or wildcards. The helper replaces stale PostHog headers
on matched requests, omits missing or invalid IDs, and leaves other requests unchanged.
It does not create IDs. Do not set PostHog tracing headers as reqwest client default
headers: those application-owned defaults can apply to any host.

This opt-in client **disables automatic redirects**, including same-host redirects.
It returns the original redirect response. This prevents analytics IDs from following
a redirect to another host. If the application follows a redirect, build a new request
for the destination and pass it to `execute` to check the host again. Use a separate
client for automatic redirects. Other builder settings and request fields are retained.
The helper returns normal HTTP responses and reqwest errors to the caller.

This integration supports asynchronous reqwest 0.13 requests. It does not install a
global client, change an existing application client, or add OpenTelemetry span support.
