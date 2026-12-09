# Status: SGLang 1.0.0 source audit and launch compatibility — 2026-12-09 (branch `audit/sglang-1.0.0`)

Audited upstream SGLang `v1.0.0` (`168f85b3`) against CapyCTL's launch boundary,
parser auto-selection, park observation, startup guards, option/environment
policy and LMCache sleep-preservation check (ADR 0018 amendment A7, ADR 0017 §2,
ADR 0024, ADR 0034, SPEC §8.2, T14/T21/T22/T45), keeping the change
self-contained and schema-free for backport to `release/0.2`.

- **Removed `--tool-call-parser qwen25` (#51074):** updated Qwen3 and Qwen3.5
  JSON tool-call auto-selection in `crates/capyctl-config/src/parsers.rs` from
  `qwen25` to `qwen` (`qwen` aliases `Qwen25Detector` from SGLang 0.5.20
  onward, while 1.0.0 rejects `qwen25` in both CLI parsing and
  `ServerArgs.resolve_once()`).
- **Removed `enable_dp_attention` in park observation (#51074):** updated
  `runtime/sglang_saver_residency.py` (`topology`) and
  `runtime/sglang_scheduler_observer.py` (`_topology`) to accept
  `attn_dp_size == 1` when `enable_dp_attention` is absent and fail closed if
  neither attention-DP field is declared (and check `kda_dwdp_size is None`
  when declared). Updated `dp_attention` in
  `crates/capyctl-agent/src/native_execution.rs` to also recognize
  `attn_dp_size > 1` and `--attn-dp-size` / `--attention-data-parallel-size`.
- **New 1.0.0 option and environment policy:** pinned
  `allow_local_media_files=False` (SGLang 1.0.0 enables local filesystem /
  `file://` client media reads by default) and `kda_dwdp_size=None` in
  `runtime/sglang_server_args.py` (`_RESERVED_VERSIONED`), reserved
  `--allow-local-media-files`, `--no-allow-local-media-files` and
  `--kda-dwdp-size` in `crates/capyctl-config/src/engine_policy.rs`, classified
  `--allowed-media-domains` as `ListenerOrEgress` in both Rust and Python
  (matching vLLM), added `--engram-config` and `--moe-ascend-ops-config` to
  `SGLANG_SHAPED`, and added `SGLANG_ADMIN_API_KEY` to `OWNED_NAMES` in
  `crates/capyctl-config/src/engine_env.rs` and the preimport refusal in
  `runtime/sglang_startup_guards.py`. Verified that admin route auth
  (`auth_levels.json`), control response shapes, `SGLANG_RUST_SERVER=0`,
  capability probe shapes and tracing imports remain compatible.
- **LMCache fixtures and tests:** added verbatim `sglang-1.0.0` LMCache
  fixtures (`memory.py`, `registry.py`, `lmcache_unified_radix_cache.py`) and
  regression tests in `crates/capyctl-agent/tests/lmcache_install.rs`, plus
  Rust and Python tests covering parser selection, 1.0.0 option/env policy,
  `ServerArgs` pinning, startup guards and park observation topology.
- **v020 live harness support:** added checksum-pinned `sglang==1.0.0` PyPI
  `cp312` (`x86_64`/`aarch64`) wheel metadata and `sglang_wheel()` in
  `scripts/live/v020/release_pins.py`, admitted SGLang `1.0.0` with LMCache
  `0.5.8` and `0.6.0rc1`, added `P3-sglang100`, `P3-decisions-sglang100`,
  `SGLANG_100` aliases and `LMCACHE_SGLANG_100` preserving-arm selection, fixed
  a `/proc/<pid>` `ESRCH` (`ProcessLookupError`) race in
  `scripts/live/matrix/signal_owned.py` hit during JIT kernel compilation, and
  added `scripts/live/v020` unit tests.
- **Initial discrete-GPU live qualification (RTX 4090 Laptop GPU, 16 GiB VRAM,
  `Qwen3-4B-Instruct`, `~/sglang-1.0.0-venv` without LMCache):**
  - `P3-sglang100` (`v020.py --only P3-sglang100 run`) **passed**: registered
    `1.0.0` (`capabilities_missing: []`), resolved `allow_local_media_files=False`,
    `kda_dwdp_size=None`, `attn_dp_size=1`, `enable_dp_attention=False` and
    auto-selected Qwen3 tool-call parser `qwen` (`model_family`), startup peak
    `14.33 GiB` GPU / `2.10 GiB` system, collected and SSE chat HTTP 200, live
    `attn_dp_size == 1` saver observation (`outcome: observed`), deep park to
    `1.53 GiB` GPU residue (`~12.80 GiB` freed) with retained PIDs, `3.55 s`
    deep wake with passing completion canary (`mismatch_operation_id: null`,
    journal `restored`) and post-wake HTTP 200 chat, verified stop and clean
    `/dev/shm`.
  - Additional live checks on `host_backed` startup (`11,522 MiB` GPU awake)
    verified structured `qwen` tool calling (`get_weather`, HTTP 200),
    prefix-cache reuse (`cached_tokens: 606 / 613`), `SGLANG_RUST_SERVER=0` on
    the spawned scheduler, `SGLANG_PLUGINS=capyctl-loads-no-plugins` on the
    parent process, and absence of `SGLANG_ADMIN_API_KEY` from process
    environments.
- **Docs:** added ADR 0018 amendment A7, recorded the laptop `~/sglang-1.0.0-venv`
  approval in `AGENTS.md`, and updated
  [engine-flags.md](../guide/engine-flags.md),
  [engines.md](../guide/engines.md),
  [install-engines.md](../guide/install-engines.md) and
  [parking.md](../guide/parking.md).

CPU and Fake-engine tests are not qualification. `VERIFIED` stays SGLang
0.5.20–0.5.22; SGLang 1.0.0 remains `CUSTOM yes` pending the remaining live
qualification checklist in ADR 0018 amendment A7 (repeated multi-cycle
`host_backed` and `deep` park/wake with retried release/resume (#51398),
unauthenticated route refusal and live `file://` media refusal assertions, W8
gauges and OTLP tracing OT1–OT11, embeddings EM1–EM9, decision
`P3-decisions-sglang100`, LMCache `LMCACHE_SGLANG_100` rows, and unified-memory
`aarch64` qualification).

# Release note: Engines

- **SGLang 1.0.0 launch compatibility and policy audit.** CapyCTL now launches
  and observes SGLang 1.0.0 after upstream removed `--tool-call-parser qwen25`
  (switching Qwen3/Qwen3.5 auto-selection to `qwen`, supported from 0.5.20
  onward) and `enable_dp_attention` (checking `attn_dp_size == 1` in park
  observation), pins `allow_local_media_files=False` and `kda_dwdp_size=None`,
  owns `SGLANG_ADMIN_API_KEY`, gates `--allowed-media-domains`,
  `--engram-config` and `--moe-ascend-ops-config` behind explicit host
  approval, and verifies SGLang 1.0.0's LMCache sleep-preservation shape.
  SGLang 1.0.0 remains `CUSTOM yes` pending live qualification.
