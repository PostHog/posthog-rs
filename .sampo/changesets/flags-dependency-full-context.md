---
cargo/posthog: patch
---

Local evaluation now evaluates a flag dependency with the caller's person properties, cohorts and the dependency's own dependencies, as the local evaluator spec and the flags service do. Before, it evaluated the dependency without them, so a flag depending on a flag that reads a person property, a cohort or another flag couldn't be resolved locally. It fell back to `/flags`, or stayed unresolved with `only_evaluate_locally`. As in the flags service, a flag on a dependency cycle isn't evaluated locally and reports `unsupported_definition`. A flag that depends on a cycle reports `unresolved_dependency`.
