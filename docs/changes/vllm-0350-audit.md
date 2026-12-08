# Status: vLLM 0.35.0 source audit and launch compatibility — 2026-12-08 (branch `audit/vllm-0.35.0`)

Audited upstream vLLM `v0.35.0` (`4cc0dd4c`) against CapyCTL's launch boundary,
guard middleware, option policy and LMCache sleep-preservation check (ADR 0018
amendment A6, ADR 0017 §2, ADR 0034, SPEC §8.2, T14/T21/T22/T45), keeping the
change self-contained and schema-free for backport to `release/0.2`.

- **Removed `--log-config-file` (#67679):** moved `log_config_file` from
  unconditional `RESERVED` to `RESERVED_IF_DEFINED` in `runtime/vllm_entry.py`
  while requiring at least one of `log_config_file` or `logging_config` in both
  `vllm_entry.check_reserved` and `engine_capabilities.vllm_core`, so vLLM
  0.35.0 launches and passes `core` probes while builds missing every logging
  surface still fail closed. `--log-config-file` stays reserved at deploy time.
- **`--enable-scale-out` default under `VLLM_SERVER_DEV_MODE` (#66478):**
  `vllm_entry.py` now appends the installed parser's negative switch
  (`--disable-scale-out` or `--no-enable-scale-out`) to the reserved block and
  fails closed if `enable_scale_out` resolves `True`, keeping scale-out routes
  off on parking launches that set `VLLM_SERVER_DEV_MODE=1`. As defense in
  depth, `runtime/capyctl_vllm_guard.py` requires the admin key on
  `/inference/v1/abort_requests`.
- **New 0.35.0 option policy:** reserved `--tokens-only`,
  `--mm-tensor-refs-config` (S3 multimodal tensor fetches) and
  `--mm-shm-cache-buffer-name` (cross-process `/dev/shm` naming) in both Rust
  (`VLLM_RESERVED_FLAGS`) and Python (`RESERVED_IF_PRESENT`); classified
  `--ec-events-config` (ZMQ encoder-cache event publisher) as
  `ListenerOrEgress` requiring explicit named host approval in both Rust
  (`VLLM_SENSITIVE`, `VLLM_SHAPED`) and Python (`extra_args_policy.py`),
  matching `--kv-events-config`. Kept ordinary 0.35.0 scheduling, LoRA,
  tokenizer-cap and object-size flags available.
- **LMCache sleep-preservation check:** updated `vllm_preserves_lmcache` in
  `crates/capyctl-agent/src/lmcache_install.rs` to recognize vLLM 0.35.0's
  `reset_mm_cache` argument on `EngineCore._finish_pause`,
  `EngineCore._reset_caches` and `EngineCoreProc.pause_scheduler` alongside the
  0.34.0 two-argument chain, backed by verbatim `vllm-0.35.0` fixtures. vLLM
  0.35.0 still requires `opentelemetry-api >= 1.45.1`, which remains
  incompatible with LMCache 0.5.8's `<= 1.40.0` cap.
- **Docs and tests:** added ADR 0018 amendment A6, updated the engine guides
  (including CUDA 13.2.1 default wheels and Python 3.11–3.14 wheel support),
  and added Python and Rust regression tests covering 0.35.0 parsing, capability
  probes, guard separation, option policy and sleep-chain shape checks.

CPU and Fake-engine tests are not qualification. `VERIFIED` stays vLLM
0.29.0–0.32.0; vLLM 0.35.0 remains `CUSTOM yes` pending the live qualification
checklist in ADR 0018 amendments A5 and A6 (native startup, routed chat, key
and scale-out enforcement, CUDA 13.2 runtime checks, deep park/wake with
extensible KV release/recommit, renderer-worker memory footprint, W8/per-request
metrics, telemetry opt-outs, and embeddings/decision checks).

# Release note: Engines

- **vLLM 0.35.0 launch compatibility and policy audit.** CapyCTL now launches
  vLLM 0.35.0 after upstream removed `--log-config-file`, explicitly disables
  `--enable-scale-out` when parking launches set `VLLM_SERVER_DEV_MODE=1`,
  requires the admin key on `/inference/v1/abort_requests`, reserves
  `--tokens-only`, `--mm-tensor-refs-config` and `--mm-shm-cache-buffer-name`,
  gates `--ec-events-config` behind explicit host approval, and recognizes
  0.35.0's updated sleep-preservation chain. vLLM 0.35.0 remains `CUSTOM yes`
  pending live qualification and stays without LMCache because of the upstream
  OpenTelemetry version conflict.
