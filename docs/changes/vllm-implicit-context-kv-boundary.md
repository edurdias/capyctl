# Status: Align implicit vLLM context sizing with the usable KV-cache boundary — 2026-12-05 (branch `fix/vllm-implicit-context-kv-boundary`)

Fixes #406. On CapyCTL 0.2.2, an unchanged Qwen3-4B / vLLM 0.34.0 recipe on an
A40 with a 4 GiB KV allocation was launched with an implicit maximum context of
29,104 tokens (`VLLM_RESERVED_BLOCKS = 1`, 1,819 of 1,820 raw 16-token blocks).
vLLM exited before Ready because its usable allocation was 3.99 GiB and
supported at most 29,056 tokens (1,816 usable blocks, 4 blocks below the raw
grant).

`VLLM_RESERVED_BLOCKS` in `crates/capyctl-config/src/context_fit.rs` is raised
from `1` to `4` so implicit vLLM context fitting and declared-context boundary
warnings account for both vLLM's null block and engine-side usable-allocation
rounding. Unit tests in `crates/capyctl-config/src/context_fit/tests.rs` cover
the 29,104 vs 29,056 / 4 GiB boundary, declared-context warnings at 29,104 and
29,056, non-default block sizes, and small-grant fallback; adapter, CLI, and
store context-fit tests were updated for the new reserved-block margin.

CPU and Fake-engine tests are not qualification. Live qualification of the
unchanged Qwen3-4B / vLLM 0.34.0 recipe on a discrete GPU (and on GB10) is
still required.

# Release note: Fixes

- **Implicit vLLM context sizing respects the usable KV-cache boundary.**
  When a vLLM deployment leaves `engine_config.context_length` unset, CapyCTL
  now reserves four KV blocks (instead of one) for vLLM's null block and
  usable-allocation rounding so the derived `--max-model-len` fits within what
  vLLM 0.34.0 can allocate at startup (for example, 29,056 tokens instead of
  29,104 for Qwen3-4B with a 4 GiB KV cache).
