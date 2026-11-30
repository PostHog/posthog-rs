---
cargo/posthog: patch
---

`evaluate_flags` now returns the snapshot when the `/flags` fallback fails and local evaluation left flags unresolved, so `unresolved_flags()` can be read. Before, it returned the request error and the reasons were lost. It still returns the error when local evaluation produced no value and left no flag unresolved. Reading an unresolved flag from that snapshot reports `errors_while_computing_flags` and `local_evaluation_inconclusive` in `$feature_flag_called`.
