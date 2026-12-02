---
cargo/posthog: minor
---

`CodeEmail::category` sends a code email in one of the project's message categories, by its key, such as `"newsletter"`. A marketing category skips recipients who opted out, fills `{{ unsubscribe_url }}` with the recipient's preferences link, and adds List-Unsubscribe headers.
