---
cargo/posthog: minor
---

`posthog::mcp` records what a tool asks the user and what they choose. `$mcp_input_required` now carries `$mcp_input_requests`, the questions without credentials, pre-filled form values, or the personal data in each message, and `$mcp_parameters`. A request that is not a question, such as sampling, keeps only its `method`. The call that answers carries `$mcp_input_responses`, which keeps only `accept`, `decline` or `cancel`, never what the user typed. Servers on the manual API pass a retry's answers to the new `ToolCallRequest::input_responses`. A result labeled `input_required` passed to `StartedToolCall::complete` logs one warning and sends no tool call.
