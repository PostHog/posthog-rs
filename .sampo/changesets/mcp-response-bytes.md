---
cargo/posthog: minor
---

MCP analytics: `$mcp_tool_call` now carries `$mcp_response_bytes`, the size of the tool's result. It is the UTF-8 bytes of `content` and `structuredContent` as JSON, before redaction and truncation. With `capture_responses(false)` the size is still sent, rounded up to the next multiple of 1,024 bytes. Remove the property in the MCP `before_send` hook to leave it out.
