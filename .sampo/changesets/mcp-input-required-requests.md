---
cargo/posthog: minor
---

`posthog::mcp` records what an `input_required` round asks and what the user chose. `$mcp_input_required` now carries `$mcp_input_requests`, the round's requests without credentials, pre-filled form values, or the personal data in each message, and `$mcp_parameters`. The request that answers a round carries `$mcp_input_responses`, which keeps only each answer's `action`, such as `accept`, and never what the user typed. Servers on the manual API pass a retry's answers to the new `ToolCallRequest::input_responses`.
