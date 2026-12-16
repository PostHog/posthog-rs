---
cargo/posthog-rs-ffi: minor
---

`posthog_options_set_poll_interval_seconds` follows the new posthog rules. `0` disables automatic polling of local evaluation flag definitions, which still load at startup and on reload. An interval from 1 to 4 seconds is raised to 5 seconds with a warning. The header docs describe these rules.

**Breaking change:** `posthog_options_set_poll_interval_seconds(options, 0)` used to fetch definitions continuously and now disables automatic polling. Set at least 5 seconds to keep polling.
