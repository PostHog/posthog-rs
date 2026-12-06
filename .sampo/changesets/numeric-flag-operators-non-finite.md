---
cargo/posthog: patch
---

Fix local feature flag evaluation for `gt`, `gte`, `lt` and `lte`: a property value that is not a finite number, such as `"abc"`, `"inf"` or `"NaN"`, no longer matches. Before, it matched by string comparison or as infinity.
