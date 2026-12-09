# Status: Set omp compat.thinkingFormat to openai and harden live harness check — 2026-12-09 (branch `fix/omp-thinking-format-and-harness-check`)

Caught live during 0.3.0 harness qualification against `vllm 0.35.0` (`qwen3-4b-vllm`):

- **`capyctl omp` (`omp/19.4.5`):** For any Qwen-named model on a local OpenAI-compatible endpoint, `omp 19.4.5` defaults `compat.thinkingFormat` to `"qwen"` and emits top-level `preserve_thinking: true` (DashScope's non-OpenAI field), which CapyCTL's chat transport refuses with `400 request field 'preserve_thinking' is not accepted`. `capyctl omp` now writes `compat.thinkingFormat: "openai"` alongside `compat.supportsStore: false` (a transport setting, not inferred from model names, consistent with ADR 0052), and `edited()` detects explicit user changes to `thinkingFormat` while allowing older registrations without it to upgrade cleanly.
- **`scripts/live/harness/check.py`:** Include `"$schema": "https://opencode.ai/config.json"` in the OpenCode fixture so `opencode models other --pure` does not rewrite `opencode.json` before `capyctl opencode` runs, and set `umask 022` / `0600` on isolated fixture files so callers with `umask 0002` do not trigger `harness_storage_unsafe`.
- **Tests:** Updated `configure_refresh_and_remove` and added `omp_thinking_format_conflict_and_unmanaged_compat_preservation` in `crates/capyctl-cli/tests/harness_setup.rs`; `scripts/ci-local.sh --deep` passes.
- CPU and Fake-engine tests are not qualification; live `omp` and `opencode` checks through a real engine are required before claiming them.

# Release note: Fixes

- **`capyctl omp` now pins `compat.thinkingFormat: "openai"`.** Prevents `omp` from emitting non-OpenAI top-level `preserve_thinking` fields for Qwen-named local models, which CapyCTL's chat endpoint refuses.
