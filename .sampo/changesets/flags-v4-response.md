---
cargo/posthog: minor
---

Feature flags are now requested with `/flags?v=4`. Flag values, payloads and events stay the same, and servers without v4 keep working. A flag record that can't be read now reads as disabled and no longer fails the whole response. For flags in the new rules format, `$feature_flag_reason` shows the v4 reason text.
