---
cargo/posthog: minor
---

Add `McpOptionsBuilder::capture_error_messages` (default `true`) to the `mcp` feature: with it off, `$mcp_error_message` and the `$exception` value read `Tool <name> returned an error`, and the error type is still sent.
