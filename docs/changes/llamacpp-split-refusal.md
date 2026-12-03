# Status: Explain llama.cpp placement sizing before checkpoint work — 2026-12-02 (branch `fix/llamacpp-split-refusal`)

Planned for 0.2.1; this change is not part of 0.2.0.

Issue #337 changes refusal timing and guidance, not sizing, placement or memory charges (SPEC T14, T44; ADR 0029 §9; ADR 0031 §§2, 4). A new built-in llama.cpp deployment with a placement setting and none of `engine_config.memory.request`, `engine_config.memory.kv_cache` or `resources` is refused early. Any numeric GPU-layer count needs a budget; zero is CPU-only. Any one of the budget declarations passes the offline placement check, and previously accepted revisions remain readable and launchable.

On unified memory, declared GPU and RAM figures charge the shared pool. On a discrete card, budgeted CPU placement remains accepted with a note: the built-in bound reserves the whole model on the card and CPU-part host memory counts only through `resources.ram`. If the existing whole-model bound fails, `llamacpp_split_memory_unsupported` offers both remedies: raise the GPU budget so it holds the whole model, or use a custom engine with measured GPU and RAM resources for a real split. For a new deployment with a declared budget on a discrete card, refusal comes after the first checkpoint measurement, not before hashing or during offline validation. The stored diagnostic keeps the closed capacity code leading, so start retains exit 4; the split explanation and both remedies remain in the message. A request that alone exceeds the card limit keeps its original capacity diagnostic. The [engine guide](../guide/engines.md#cpu-offloaded-weights-and-cache), flags guide and ADR 0029 describe the same rule. The [custom-engine example](../guide/engines.md#example-llamacpp-cpu-offload) keeps its exact tested manifest and deployment, including separate 7 GiB GPU / 12 GiB RAM declarations for a 17 GiB checkpoint. Verification of this rework is pending.

The web maps the typed server refusal to a llama.cpp-specific reason and both recovery actions, while preserving the exact diagnostic in details. Vocabulary completeness coverage includes the new code; regressions cover the no-budget check and whole-model sizing messages. For a deployment with a placement setting, a web preview with only aggregate checkpoint bytes reports an unknown fit, not a selected-GGUF sizing refusal. The existing custom-example regression remains unchanged.

Exact loaded-model sizing facts are not collected before hashing by this change.

CPU and Fake-engine tests are not qualification. This change does not qualify CPU/GPU offload or a custom-engine recipe; native GPU evidence is still required for any such claim.

# Release note: Fixes

- **llama.cpp placement sizing reports the right remedies.** Without a declared memory budget, numeric GPU-layer counts and weight/cache placement options are refused before checkpoint work (exit 2). With a budget on a discrete card, a whole-model bound failure is reported after first measurement: raise the GPU budget so it holds the whole model, or use a custom engine with measured GPU and RAM resources for a real split. Stored capacity diagnostics retain exit 4 at start. Budgeted configurations keep their existing accounting and sizing rules, and stored deployments remain readable.
