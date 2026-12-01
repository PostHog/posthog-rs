---
cargo/posthog: patch
---

`$feature_flag_called` events in minimal mode now preserve `$referring_domain`, `utm_*`, and ad click-ID properties (`gclid`, `fbclid`, `msclkid`, etc.) on both the stateless and stateful clients.
