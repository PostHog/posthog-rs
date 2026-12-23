---
cargo/posthog: patch
---

MCP analytics now adds a minted conversation handle as a `conversation_id` key to a tool result that is exactly one text block holding a JSON object without its own `conversation_id`, rather than appending a second text block. Clients that read only one text block, such as Gemini, now see the tool's output on the first call of a conversation. The rest of the text stays byte for byte. Any other result still gets the handle as a text block of its own.
