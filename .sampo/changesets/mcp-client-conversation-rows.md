---
cargo/posthog: minor
---

MCP analytics groups sessions by the conversation ids that Claude (`com.anthropic/session`), Cursor (`gen_ai.conversation.id`) and other `openai-mcp/` clients (`openai/session`) send in a tool call's `_meta`. These clients still get the `conversation_id` handle when they send no id. Their calls that carry an id move to a new `$session_id` on upgrade and no longer set `$mcp_conversation_id`. A request with an `openai-mcp/` User-Agent now reads only `openai/session`, so it no longer reads Codex's `sessionId` or VS Code's `vscode.conversationId` when its client name is `codex-mcp-client` or `Visual Studio Code`.
