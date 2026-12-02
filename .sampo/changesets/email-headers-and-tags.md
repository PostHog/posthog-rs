---
cargo/posthog: minor
---

`CodeEmail::header` and `CodeEmail::tag` add email headers and tags to a send from code. A header goes on the email itself, such as `X-Entity-Ref-ID`. A tag comes back as `$email_tags` on the email's events, so you can break them down by it. PostHog checks the names and values and refuses a send with `invalid_header` or `invalid_tag`. A `TemplateEmail` takes neither.
