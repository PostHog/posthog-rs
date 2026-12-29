# posthog-rs-ffi

## 0.5.1 — 2026-12-23

### Patch changes

- Updated dependencies: posthog@1.23.1

## 0.5.0 — 2026-12-22

### Minor changes

- [94bedce](https://github.com/posthog/posthog-rs/commit/94bedceecf757db346c28a78dfe58842a28fd77a) Add `posthog_stateful_detach_callbacks` to `posthog-rs-ffi` and `include/posthog.h` to detach stateful client callbacks and wait for any in-flight callbacks to finish. — Thanks @dustinbyrne!

### Patch changes

- Updated dependencies: posthog@1.23.0

## 0.4.0 — 2026-12-18

### Minor changes

- [2592bd4](https://github.com/posthog/posthog-rs/commit/2592bd43c63f662d387131225635d0422699aad7) `posthog_options_set_poll_interval_seconds` follows the new posthog rules. Local evaluation now polls flag definitions no more often than every 5 seconds. `0` disables automatic polling; definitions still load at startup and on `posthog_reload_feature_flags`, and the client logs a warning that they refresh only through reload. If the startup load fails, flag reads retry it with a backoff that starts at 5 seconds, doubles after each failure, and stops at 60 seconds, until a load succeeds. The read that retries waits for it, up to the `posthog_options_set_feature_flags_request_timeout_seconds` timeout (3 seconds by default). The header docs describe these rules.
  
  The new `posthog_set_log_callback` sends SDK log messages at a chosen `PostHogLogLevel` and above (such as `POSTHOG_LOG_LEVEL_WARN`) to a C callback, so C and C++ apps can see warnings like a raised or disabled poll interval. It is process-wide and can be installed once.
  
  **Breaking changes:**
  
  - `posthog_options_set_poll_interval_seconds(options, 0)` used to fetch definitions continuously. It now disables automatic polling. To keep polling, set at least 5 seconds.
  - An interval between 1 and 4 seconds used to poll at that rate. It now polls every 5 seconds and logs a warning. — Thanks @marandaneto!

### Patch changes

- Updated dependencies: posthog@1.22.0

## 0.3.0 — 2026-12-16

### Minor changes

- [64f32fb](https://github.com/posthog/posthog-rs/commit/64f32fb98530747894198b4d6cc9c926c099807c) Add stateful client and session replay C bindings (`posthog_stateful_*` and `posthog_string_copy`) to `posthog-rs-ffi` and `include/posthog.h`, supporting persistent identity, consent, sessions, feature flags, callbacks (`before_send`, `on_feature_flags`, `on_error`), and BGRA8888 viewport session replay capture. — Thanks @dustinbyrne!

### Patch changes

- Updated dependencies: posthog@1.21.3

## 0.2.18 — 2026-12-16

### Patch changes

- Updated dependencies: posthog@1.21.2

## 0.2.17 — 2026-12-14

### Patch changes

- Updated dependencies: posthog@1.21.1

## 0.2.16 — 2026-12-14

### Patch changes

- Updated dependencies: posthog@1.21.0

## 0.2.15 — 2026-12-10

### Patch changes

- [e981596](https://github.com/posthog/posthog-rs/commit/e9815966973fbf431ac7fc53555e399f35f36aec) Rebuild the C bindings with serde_json 1.0.157 and url 2.5.9, which include security fixes, and with zstd 1.6.0. — Thanks @marandaneto!
- Updated dependencies: posthog@1.20.2

## 0.2.14 — 2026-12-10

### Patch changes

- Updated dependencies: posthog@1.20.1

## 0.2.13 — 2026-12-09

### Patch changes

- Updated dependencies: posthog@1.20.0

## 0.2.12 — 2026-12-08

### Patch changes

- Updated dependencies: posthog@1.19.0

## 0.2.11 — 2026-12-07

### Patch changes

- Updated dependencies: posthog@1.18.0

## 0.2.10 — 2026-12-04

### Patch changes

- Updated dependencies: posthog@1.17.0

## 0.2.9 — 2026-12-04

### Patch changes

- Updated dependencies: posthog@1.16.0

## 0.2.8 — 2026-12-03

### Patch changes

- Updated dependencies: posthog@1.15.2

## 0.2.7 — 2026-12-02

### Patch changes

- Updated dependencies: posthog@1.15.1

## 0.2.6 — 2026-12-02

### Patch changes

- Updated dependencies: posthog@1.15.0

## 0.2.5 — 2026-12-02

### Patch changes

- Updated dependencies: posthog@1.14.0

## 0.2.4 — 2026-12-02

### Patch changes

- Updated dependencies: posthog@1.13.0

## 0.2.3 — 2026-12-01

### Patch changes

- Updated dependencies: posthog@1.12.0

## 0.2.2 — 2026-12-01

### Patch changes

- Updated dependencies: posthog@1.11.0

## 0.2.1 — 2026-12-01

### Patch changes

- Updated dependencies: posthog@1.10.1

## 0.2.0 — 2026-12-01

### Minor changes

- [26bac7b](https://github.com/posthog/posthog-rs/commit/26bac7b4c14e948e3a182d8b044e08e50194425e) `posthog_evaluate_flags` accepts a `device_id` field in `options_json`, for flags that bucket on a device ID. Without it, a non-empty `$device_id` person property is used. — Thanks @marandaneto!

### Patch changes

- Updated dependencies: posthog@1.10.0

## 0.1.9 — 2026-11-30

### Patch changes

- Updated dependencies: posthog@1.9.1

## 0.1.8 — 2026-11-30

### Patch changes

- Updated dependencies: posthog@1.9.0

## 0.1.7 — 2026-11-30

### Patch changes

- Updated dependencies: posthog@1.8.1

## 0.1.6 — 2026-11-30

### Patch changes

- Updated dependencies: posthog@1.8.0

## 0.1.5 — 2026-11-26

### Patch changes

- Updated dependencies: posthog@1.7.1

## 0.1.4 — 2026-11-26

### Patch changes

- Updated dependencies: posthog@1.7.0

## 0.1.3 — 2026-11-25

### Patch changes

- Updated dependencies: posthog@1.6.0

## 0.1.2 — 2026-11-25

### Patch changes

- Updated dependencies: posthog@1.5.0

## 0.1.1 — 2026-11-24

### Patch changes

- Updated dependencies: posthog@1.4.0

## 0.1.0 — 2026-11-20

### Minor changes

- [6003a15](https://github.com/posthog/posthog-rs/commit/6003a1518d73e51c589ad320acb6b5718eb9f806) Add C bindings for C and C++ applications. Each `posthog-rs-ffi` release attaches prebuilt archives for Linux, macOS and Windows to its GitHub Release, with the shared and static libraries, the `posthog.h` header and C and C++ examples. The bindings wrap the blocking client and report events with `$lib` set to `posthog-rs-ffi` and `$lib_version` set to the `posthog-rs-ffi` version. — Thanks @marandaneto!

### Patch changes

- Updated dependencies: posthog@1.3.0

