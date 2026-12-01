---
cargo/posthog: minor
---

`evaluate_flags` now returns the snapshot when the `/flags` fallback fails and local evaluation left flags unresolved, so `unresolved_flags()` can be read. The evaluate-flags spec requires this. Before, it returned the request error and the reasons were lost.

This changes behavior for callers that use local evaluation. When every requested flag that has a local definition is unresolved and `/flags` fails, `evaluate_flags` used to return `Err(Error::Connection)` or `Err(Error::Serialization)`. It now returns `Ok` with a snapshot that holds no values and lists those flags in `unresolved_flags()`. To still observe the failed request, register an `on_error` hook on `ClientOptionsBuilder`, which receives it as `PostHogError::FeatureFlags`. `evaluate_flags` still returns the error when local evaluation left no flag unresolved, for example when no requested flag has a local definition. Reading an unresolved flag from that snapshot reports `errors_while_computing_flags` and `local_evaluation_inconclusive` in `$feature_flag_called`.
