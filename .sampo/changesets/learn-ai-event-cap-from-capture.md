---
cargo/posthog: minor
---

The AI event limit now follows the project's cap. The SDK reads the `PostHog-Max-Event-Bytes` header and the `limit` on `ai_event_too_big` verdicts, and the new `capture_ai_max_event_bytes` option lowers the limit, or sets the starting value for processes that exit before PostHog replies. An AI event over the limit, or refused for its size, is sent once without its content properties instead of being dropped; the resend spends no retry. `EventResult` gains `limit` and `size`.
