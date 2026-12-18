# posthog-rs-ffi

C bindings for the [PostHog Rust SDK](../../README.md), for C and C++ applications.

The bindings wrap both the blocking server client (`posthog_*`) and the stateful client (`posthog_stateful_*`, including session replay):

- **Blocking client (`PostHogClient`):** Capture queues events and returns immediately while a background thread batches, retries, and sends them. Feature flag evaluation blocks the calling thread while it fetches flags, or evaluates them locally when local evaluation is enabled.
- **Stateful client (`PostHogStatefulClient`):** Manages persistent identity, consent, super-properties, groups, sessions, cached feature flags, callbacks (`before_send`, `on_feature_flags`, `on_error`), and BGRA8888 viewport session replay for desktop, CLI, and game engine applications.

Events report `$lib` as `posthog-rs-ffi` and `$lib_version` as the `posthog-rs-ffi` version (stateful clients can override this with `posthog_stateful_config_set_sdk_identity`).

## Download

Prebuilt archives are attached to each [`posthog-rs-ffi` release](https://github.com/PostHog/posthog-rs/releases?q=posthog-rs-ffi), tagged `posthog-rs-ffi-v<version>`. They cover Linux (x86_64 and arm64, glibc 2.28 or newer), macOS (Intel and Apple silicon, macOS 13 or newer) and Windows (x86_64, MSVC). Each archive is named `posthog-rs-ffi-<version>-<target>` and has a `.sha256` file next to it.

```
LICENSE
THIRD_PARTY_NOTICES.txt             third-party crate licenses and attribution
rust-notices/                       Rust standard-library copyright and licenses
include/posthog.h
lib/libposthog_ffi.so, .dylib or posthog_ffi.dll (+ posthog_ffi.dll.lib)   shared library
lib/libposthog_ffi.a or posthog_ffi.lib                                    static library
lib/native-static-libs.txt          system libraries the static library needs
lib/cmake/posthog-rs-ffi/           CMake package
lib/pkgconfig/                      pkg-config files (Linux and macOS)
examples/capture.c, capture.cpp
```

`posthog-rs-ffi` has its own version, independent of the `posthog` crate. Events report it as `$lib_version`.

## Linking

### CMake

Unpack the archive, point `CMAKE_PREFIX_PATH` at it, and link the imported target:

```cmake
find_package(posthog-rs-ffi 0.1 CONFIG REQUIRED)
target_link_libraries(app PRIVATE posthog-rs-ffi::posthog-rs-ffi)
```

```bash
cmake -S . -B build -DCMAKE_PREFIX_PATH=/path/to/posthog-rs-ffi-0.1.0-x86_64-unknown-linux-gnu
```

`posthog-rs-ffi::posthog-rs-ffi` is the shared library. Set `POSTHOG_RS_FFI_STATIC=ON` before `find_package` to link the static library, including the system libraries it needs, instead. You can also link `posthog-rs-ffi::shared` or `posthog-rs-ffi::static` directly.

Before 1.0, a minor version can change the API, so `find_package(posthog-rs-ffi 0.1)` accepts 0.1.x and rejects 0.2.

### pkg-config

On Linux and macOS, add the archive's `lib/pkgconfig` to `PKG_CONFIG_PATH`:

```bash
export PKG_CONFIG_PATH=/path/to/posthog-rs-ffi-0.1.0-x86_64-unknown-linux-gnu/lib/pkgconfig
cc app.c $(pkg-config --cflags --libs posthog-rs-ffi)          # shared
cc app.c $(pkg-config --cflags --libs posthog-rs-ffi-static)   # static
```

### By hand

To link the shared library on Linux or macOS:

```bash
cc app.c -Ipath/to/include -Lpath/to/lib -lposthog_ffi
```

On Windows, link the DLL's import library `posthog_ffi.dll.lib`, not `posthog_ffi.lib`, which is the static library:

```bat
cl app.c /Ipath\to\include path\to\lib\posthog_ffi.dll.lib
```

To link the static library, add the flags in `lib/native-static-libs.txt`, for example `-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc` on Linux.

### Shipping the shared library

The shared library has to be found at run time. Ship it with your app and point the loader at it:

- **Linux:** link with an rpath such as `-Wl,-rpath,'$ORIGIN'`, or install it in a system library directory.
- **macOS:** the library's install name is `@rpath/libposthog_ffi.dylib`, so link with an rpath such as `-Wl,-rpath,@executable_path`.
- **Windows:** put `posthog_ffi.dll` next to your executable or in a directory on `PATH`.

The static library avoids this, at the cost of a larger binary.

## Build from source

To build for another platform or toolchain, you need Rust 1.78 or newer. From the repository root:

```bash
cargo build --release -p posthog-rs-ffi
```

The libraries are written to the repository's `target/release` directory, and the header is checked in at `crates/posthog-rs-ffi/include/posthog.h`. To list the system libraries the static library needs:

```bash
cargo rustc --release -p posthog-rs-ffi --lib --crate-type staticlib -- --print native-static-libs
```

To build for another platform, pass `--target`, such as `cargo build --release -p posthog-rs-ffi --target x86_64-pc-windows-msvc`. `packaging/package.sh` builds the same archive the release ships, from a release build.

## Usage

```c
#include "posthog.h"

PostHogOptions *options = posthog_options_new("phc_project_api_key");
posthog_options_set_host(options, "https://eu.i.posthog.com");
posthog_options_set_is_server(options, false); // desktop and CLI apps
PostHogClient *client = posthog_client_new(options);
posthog_options_free(options);

PostHogEvent *event = posthog_event_new("file_exported", "user-123");
posthog_event_set_property_string(event, "format", "pdf");
posthog_event_set_property_int(event, "pages", 12);
posthog_event_set_property_json(event, "$set", "{\"plan\":\"pro\"}");
posthog_capture(client, event);
posthog_event_free(event);

PostHogFlags *flags = NULL;
// A failed request returns an error status and still writes a snapshot,
// which reads as defaults. Free it whatever the status.
posthog_evaluate_flags(client, "user-123", NULL, &flags);
bool enabled = false;
posthog_flags_is_enabled(flags, "new-export-dialog", &enabled);
posthog_flags_free(flags);

// Delivers queued events, then frees the client.
posthog_client_free(client);
```

See [`examples/capture.c`](examples/capture.c) for a complete C program. [`examples/capture.cpp`](examples/capture.cpp) is the same program in C++17. It wraps the handles in `std::unique_ptr` and turns error statuses into exceptions, a pattern you can copy into your app.

### Errors

Functions return a `PostHogStatus`, and constructors return `NULL` on error. `posthog_last_error()` describes the last error on the calling thread. The SDK never unwinds into your code. If it panics, the call returns `POSTHOG_STATUS_PANIC`, and it may have partly run.

### Logs

The SDK logs warnings, such as a flag poll interval raised to the 5-second minimum or automatic polling turned off with `0`. To see them, install a log callback once, before creating clients:

```c
static void on_posthog_log(PostHogLogLevel level, const char *message, void *user_data) {
    fprintf(stderr, "posthog [%d]: %s\n", (int)level, message);
}

posthog_set_log_callback(on_posthog_log, NULL, POSTHOG_LOG_LEVEL_WARN);
```

The callback is process-wide and receives messages at `min_level` and above. Only the first call installs it; later calls return `POSTHOG_STATUS_INVALID_ARGUMENT`, as does a call after another Rust library in the process has installed a global `tracing` subscriber. It may run on any thread, including several at once. `message` is valid only during the call. Don't call PostHog functions from the callback.

### Memory and threads

- **Handles:** free every handle from a `*_new` function with the matching `*_free` function.
- **Strings:** free every `char *` the SDK writes to an `_out` argument with `posthog_string_free`.
- **Inputs:** input strings are borrowed for the duration of the call and must be NUL-terminated UTF-8.
- **Sharing:** you can share a `PostHogClient`, `PostHogFlags`, or `PostHogStatefulClient` between threads. Use each `PostHogOptions`, `PostHogEvent`, `PostHogStatefulConfig`, and `PostHogReplayFrame` from one thread at a time, and do not free a `PostHogStatefulClient` while other threads are calling into it or from inside one of its callbacks.
- **Stateful ownership transfers:** `posthog_stateful_client_new` consumes the inner config (still free the outer handle with `posthog_stateful_config_free`), and `posthog_stateful_replay_submit_frame` always consumes and frees `frame` even on error (use `posthog_stateful_replay_frame_free` only to abandon an unsubmitted frame).
- **Stateful callback teardown:** `posthog_stateful_shutdown` prevents new stateful callback invocations without waiting for callbacks already in flight (preserving `shutdown_timeout_ms`). Call `posthog_stateful_detach_callbacks` when you must wait for this client's in-flight callbacks (`before_send`, `on_feature_flags`, `on_error`) to exit before unloading a plugin or module without freeing the client handle; `posthog_stateful_client_free` also waits before freeing. Do not call either from a thread an in-flight callback may block waiting on (such as a game or UI thread it marshals onto), or it will deadlock. The process-wide `posthog_set_log_callback` is unaffected and must remain valid for the life of the process.

### Feature flag options

`posthog_evaluate_flags` accepts an optional JSON object:

```json
{
  "groups": { "company": "acme" },
  "person_properties": { "plan": "pro" },
  "group_properties": { "company": { "size": 50 } },
  "only_evaluate_locally": false,
  "disable_geoip": true,
  "flag_keys": ["new-export-dialog"],
  "device_id": "device-1"
}
```

`device_id` is only needed for flags that bucket on a device ID. Without it, a non-empty `$device_id` person property is used.

Local evaluation is for servers you run. Set a project secret key (`phs_...`) with `posthog_options_set_secret_key` and call `posthog_options_set_enable_local_evaluation(options, true)`. With it enabled, `posthog_client_new` blocks while it fetches the first flag definitions, for up to `request_timeout_seconds`, so don't create the client on a UI thread.

Never put a secret key in an application you distribute, such as a desktop app or CLI. Anyone with the binary or its configuration can extract the key and read your flag definitions. Distributed apps should use only the project API key (`phc_...`), which evaluates flags remotely.

### Not covered

- **Error tracking:** the bindings don't capture C or C++ crashes. Send your own `$exception` events with `posthog_capture`, or use a crash reporter.
- **Delivery failures:** `POSTHOG_STATUS_OK` from `posthog_capture` means the call succeeded, not that the event was queued or delivered. The event is dropped without an error status when the client is shut down or the queue is full, and when PostHog rejects its batch or sending runs out of retries. Flag requests run while you wait, so their failures come back as `POSTHOG_STATUS_REQUEST`.
- **Not in the C API yet:** `before_send` and `on_error` hooks on the blocking `PostHogClient` (available on `PostHogStatefulClient`), AI events, and transactional email.

## Development

After changing a public function in `src/`, regenerate the header:

```bash
cargo install cbindgen --version 0.29.4 --locked
cbindgen --config cbindgen.toml --output include/posthog.h
```

CI fails if `include/posthog.h` doesn't match the source.

`posthog-rs-ffi` is a member of the repository's Cargo workspace. Build and test it with `-p posthog-rs-ffi` (or from `crates/posthog-rs-ffi`), not with `--workspace`: a workspace-wide build enables the SDK's `async-client` feature, and that replaces the blocking client the bindings wrap.
