---
cargo/posthog: minor
---

`posthog::mcp` records the optional capabilities each request declares. Every MCP event of a request, except a failed call's `$exception`, carries `$mcp_client_capabilities`, the sorted tokens of the keys under `_meta["io.modelcontextprotocol/clientCapabilities"]`, such as `["elicitation", "elicitation.form", "sampling"]`, or `[]` when the request declared none. A request without the key carries no property. Servers on the manual API pass the request's `_meta` to `ToolCallRequest::meta`.
