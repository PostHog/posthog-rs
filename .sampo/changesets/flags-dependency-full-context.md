---
cargo/posthog: patch
---

Local evaluation now evaluates a flag dependency with the caller's person properties, cohorts and the dependency's own dependencies, as the local evaluator spec and the flags service do. Before, it evaluated the dependency without them, so a flag depending on a flag that reads a person property, a cohort or another flag couldn't be resolved locally. It fell back to `/flags`, or stayed unresolved with `only_evaluate_locally`. Flags on a dependency cycle report `unsupported_definition`, and a flag that only depends on one reports `unresolved_dependency`.
