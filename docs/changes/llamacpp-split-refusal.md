# Status: Explain llama.cpp placement sizing before checkpoint work — 2026-12-02 (branch `fix/llamacpp-split-refusal`)

Planned for 0.2.1; this change is not part of 0.2.0.

Issue #337 changes refusal timing and guidance, not sizing, placement or memory charges (SPEC T14, T44; ADR 0029 §9; ADR 0031 §§2, 4). A new built-in llama.cpp deployment with a placement setting and none of `engine_config.memory.request`, `engine_config.memory.kv_cache` or `resources` is refused early. Any numeric GPU-layer count needs a budget; zero is CPU-only. Any one of the budget declarations passes the offline placement check, and previously accepted revisions remain readable and launchable.

On unified memory, declared GPU and RAM figures charge the shared pool. On a discrete card, budgeted CPU placement remains accepted with a note: the built-in bound reserves the whole model on the card and CPU-part host memory counts only through `resources.ram`. If the existing whole-model bound fails, `llamacpp_split_memory_unsupported` points to a custom engine for a real split, rather than only suggesting a larger GPU allocation. With a declared budget, pre-hash refusal requires the exact loaded model size to be already known; unknown local files may still finish measurement before the corrected typed refusal. The [engine guide](../guide/engines.md#cpu-offloaded-weights-and-cache), flags guide and ADR 0029 describe the same rule and both remedies. The [custom-engine example](../guide/engines.md#example-llamacpp-cpu-offload) keeps its exact tested manifest and deployment, including separate 7 GiB GPU / 12 GiB RAM declarations for a 17 GiB checkpoint. Verification of this rework is pending.

The web maps the typed server refusal to a llama.cpp-specific reason and both recovery actions, while preserving the exact diagnostic in details. Vocabulary completeness coverage includes the new code; regressions use the actual no-budget check message and whole-model sizing message from configuration acceptance. A web preview with only aggregate checkpoint bytes reports an unknown fit, not a selected-GGUF sizing refusal. The existing custom-example regression remains unchanged.

Follow-up: collect exact loaded-model sizing facts before hashing unknown local checkpoints; this change does not add that preflight.

CPU and Fake-engine tests are not qualification. This change does not qualify CPU/GPU offload or a custom-engine recipe; native GPU evidence is still required for any such claim.

# Release note: Fixes

- **llama.cpp placement sizing fails earlier with the right remedies.** Without a declared memory budget, numeric GPU-layer counts and weight/cache placement options are refused before checkpoint work. Declare a budget for built-in sizing; for a real CPU/GPU split on a discrete card, use a custom engine with measured GPU and RAM resources. Budgeted configurations keep their existing accounting and sizing rules, and stored deployments remain readable.
