---
cargo/posthog: minor
---

MCP analytics groups sessions by the conversation ids that Claude (`com.anthropic/session`), Cursor (`gen_ai.conversation.id`) and other `openai-mcp/` clients (`openai/session`) send in a tool call's `_meta`. These clients still get the `conversation_id` handle when they send no id. A request with an `openai-mcp/` User-Agent no longer reads Codex's `sessionId`, even when its client name is `codex-mcp-client`.
