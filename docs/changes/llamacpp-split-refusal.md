# Status: Refuse unsupported llama.cpp split layouts early — 2026-12-02 (branch `fix/llamacpp-split-refusal`)

Issue #337's scope is an early refusal, not a sizing, placement or memory-charge change (SPEC T14, T44; ADR 0029 §9; ADR 0031 §§2, 4). Explicit CPU weight/cache placement in a built-in llama.cpp deployment or its engine profile now reports `llamacpp_split_memory_unsupported` in `invalid_config` details before checkpoint work or engine start. The message names the setting and explains that built-in whole-model GPU accounting cannot account separately for the system-RAM part. Positive numeric GPU-layer counts remain ambiguous before metadata: they warn rather than trigger this refusal, and a later whole-model sizing failure includes the custom-engine remedy.

The [engine guide](../guide/engines.md#cpu-offloaded-weights-and-cache) distinguishes these cases and gives an [exact custom-engine manifest and split-resource deployment](../guide/engines.md#example-llamacpp-cpu-offload). A regression test parses those fenced examples and resolves the existing custom-engine path with a 17 GiB checkpoint and separate 7 GiB GPU / 12 GiB system budgets. The web vocabulary retains the established `invalid_config` envelope and preserves the typed diagnostic and remedy in details; its focused vocabulary tests passed (105 tests). The focused documentation include/synchronization check passed, and an in-memory site conversion preserved the split example and remedy link.

CPU and Fake-engine tests are not qualification. This change does not qualify CPU/GPU offload or a custom-engine recipe; native GPU evidence is still required for any such claim.

# Release note: Fixes

- **llama.cpp CPU offload fails early with an actionable explanation.** Explicit CPU weight or KV-cache placement is refused by the built-in integration before checkpoint work, rather than later suggesting a larger GPU allocation. Register `llama-server` with `capyctl engine add --custom` and declare measured `gpu` and `ram` resources for a split model. Positive numeric GPU-layer counts warn about a possible split without being refused solely for that count.
