---
cargo/posthog: patch
---

Accept naive ISO 8601 datetime strings without a timezone (such as `"2024-06-15T10:30:00"`, `"2024-06-15 10:30:00"`, variants with fractional seconds, and variants without seconds such as `"2024-06-15T10:30"`) as UTC in local feature flag evaluation for `is_date_before` and `is_date_after`.
