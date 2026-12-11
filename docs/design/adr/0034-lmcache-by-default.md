# ADR 0034 — LMCache by default: deep parking, pool sizing and `restart_only`

**Status:** Accepted (2026-10-27), for 0.2.0 (retargeted from 0.1.9 on 2026-10-27, after
0.1.9 shipped with ADR 0035 only). Proposed 2026-10-24; the owner answered every open
question on 2026-10-27, and the answers are recorded below ("Owner decisions of
2026-10-27"). Two answers differ from the recommendations: `host_backed` on a discrete GPU
is qualified in 0.2.0 (§2, §3, owner decision 7), and the model types beyond `qwen3` are
the most-used open-weight dense chat model types on OpenRouter that fit the hosts (§2,
owner decision 9). The owner's rule of the same day on certified combinations changes what
`lmcache: required` does outside the qualified table (§3a, §6). Implemented on
2026-10-28 (branch `feat/lmcache-default`, store schema v61 after integration with main), with the texts of §8; the
live rows LC12–LC18 have not run, so `QUALIFIED_PARKING` and the LC16/LC18 results that
move `restart_only` to engine-driven transfer are still empty, and the model list of §2 is
compiled and awaits the owner.
**Amends (with the implementation):** ADR 0033 §1 (the launch-time check reads the
transfer-mode and eviction options), §3 (the server's argument vector), §4 (the rendered
connector), §6 (the pool size), §7 (parking residencies and the qualified table;
`lmcache: required` outside the table runs uncertified instead of being refused), §9
(reasons), §14 (codes and reasons) and its Verification (T45 and live rows LC12–LC18);
ADR 0035 §1a and §9 (`lmcache: required` runs uncertified at N > 1 and no longer narrows
`topology: auto` to N = 1); `SPEC.md` §7.4 (the pool's default size), §9.1 and §9.2
(which parks keep LMCache), §15.1 (`lmcache_pool: auto`), §20 (T45, LC12–LC18).
**Related:** ADR 0010 (park tiers), ADR 0012 (deep parking and its protections), ADR 0014
§5 (the context fit), ADR 0019 (memory domains), ADR 0025 and its amendment of
2026-10-23 (standalone's settable `host_kv_limit`), ADR 0028 (groups and their pickled
peer listeners), ADR 0033 (LMCache, amendments A1–A15), ADR 0035 (accepted, shipped in
0.1.9: one model across several GPUs on one host), ADR 0036 (embeddings).

## Context

### Where 0.1.8 leaves LMCache

ADR 0033 made LMCache the default for every deployment that can use it, and decided that
parking wins: a deployment whose residency resolves `deep` (or `host_backed` on a
discrete GPU) uses LMCache only on an engine version, model type and GPU combination in
the released table `QUALIFIED_PARKING`, and elsewhere keeps its residency with LMCache
off (`park_unqualified`). The table is empty in 0.1.8
(`crates/capyctl-config/src/lmcache.rs`, `QUALIFIED_PARKING = &[]`): LC4 was never run
with deep park. On a GB10, where every deployment parks deep by default, LMCache is
therefore on only for `restart_only` deployments: those that declare it, decision
deployments (which run without LMCache on SGLang anyway, A10), and machines with deep
parking turned off. "LMCache by default" is, in practice, "LMCache for `restart_only`".

Three findings since then shape this ADR:

- **The benchmark** (`target/live/lmcache-bench/README.md`, host A, GB10, Qwen3-4B,
  0.1.7 release binaries). With the prompt pushed out of the engine's own cache, LMCache
  brings back a 32k-token prompt in 0.35 s instead of 7.85 s on vLLM 0.32.0 (pool
  20 GiB), and 16k in 0.18 s instead of 2.85 s (vLLM) and 2.76 s (SGLang 0.5.22). After a
  park, `restart_only` with LMCache answers the first 32k request in 0.37 s (vLLM) and
  0.60 s (SGLang) once the engine is up, but the restart takes 63–70 s (vLLM) and
  93–99 s (SGLang), against 7.7–8.8 s and 47.8–54.6 s for the default deep park without
  LMCache. Counting the wake, the request after a park is slower with LMCache: 64.6 s
  against 16.5 s on vLLM at 32k, 94.8 s against 60.3 s on SGLang.
- **Held KV** (`target/live/held-kv-growth/evidence.md`, ADR 0033 A13 and A15). The
  server maps the engine's KV cache through CUDA IPC and keeps a stopped engine's KV
  mapped; on SGLang 0.5.22 every restart-park added 5,328 MiB to the server until a wake
  was refused for memory at the tenth or fifteenth cycle. 0.1.8 bounds it (#200, A15): a
  second park while an earlier engine's KV is held stops the instance and its server
  instead. Measured with the bound (`target/live/held-kv-bound/evidence.md`): on SGLang
  every second park is a stop (6 of 12 cycles), and the request after a stop is a cold
  start without the cache (`cached_tokens` 3, start 100.6–114.7 s); on vLLM 4 of 12
  cycles stopped, every time the request after the wake stored no new KV.
- **The pool** (`target/live/lmcache-bench/README.md`, "Why the 12 GiB pool only partly
  holds a 32k prompt"). LMCache 0.5.6 evicts when its pool reaches 80 % and then drops
  20 % of what it holds, so about 64 % of the pool is what is sure to survive. Qwen3-4B
  holds 144 KiB of KV per token (2 × 36 layers × 8 KV heads × 128 × 2 bytes), so the
  default 4 GiB pool keeps about 18,600 tokens (4 GiB × 0.64 / 144 KiB), less than one
  32k context. A 12 GiB pool returned 17,152–28,160 of a 32k prompt after 40k tokens of
  other prompts; 20 GiB returned all of it.

### What a deep park does to the engine and the connector

From the code CapyCTL runs:

- **vLLM** (`crates/capyctl-adapters/src/vllm/residency.rs`). A deep launch starts with
  `--enable-sleep-mode` (rendered only for parking residencies,
  `crates/capyctl-adapters/src/vllm/frozen.rs`). The park is `POST /sleep?level=2`, which
  discards weights and KV; the wake is `POST /wake_up?tags=weights`, a
  `collective_rpc reload_weights`, then `POST /wake_up?tags=kv_cache` and
  `POST /reset_prefix_cache`. Sleep mode allocates the weights and the KV cache through
  vLLM's `CuMemAllocator`: the CUDA virtual memory API, `cuMemCreate` and `cuMemMap`.
  Sleep calls `unmap_and_release` on every allocation (`cuMemUnmap`, `cuMemRelease`); the
  wake calls `create_and_map`, which makes a **new** physical allocation and maps it at
  the same virtual address
  ([cumem.py](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/device_allocator/cumem.py),
  [cumem_allocator.cpp](https://github.com/vllm-project/vllm/blob/v0.32.0/csrc/cumem_allocator.cpp)).
  `cuMemCreate` asks for an exportable handle only on a device that reports fabric
  handle support, and falls back to a POSIX file descriptor only when the fabric
  request fails; on other devices the allocation has no exportable handle. CapyCTL's
  `/reset_prefix_cache` passes no `reset_external`, so vLLM leaves the connector's cache
  alone (`reset_external` defaults to false,
  [cache api_router.py](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/entrypoints/serve/dev/cache/api_router.py)).
- **SGLang** (`crates/capyctl-adapters/src/sglang/http.rs`). A deep launch runs with the
  memory saver; the park is `/release_memory_occupation` with the tags `kv_cache` and
  `weights` (`kv_cache` alone for a resident-weights park, ADR 0014 A17); the wake is
  `/resume_memory_occupation`, `/update_weights_from_disk` with `flush_cache: true`, then
  `/flush_cache`. The memory saver backs the tagged regions with the same virtual memory
  API: a pause is `cuMemUnmap` and `cuMemRelease`, a resume a new `cuMemCreate` at the
  same address ([torch_memory_saver](https://github.com/fzyzcjy/torch_memory_saver),
  `csrc/core.cpp`, `csrc/utils.h`). The LMCache radix cache's `reset` drops its pending
  stores and flows
  ([lmcache_unified_radix_cache.py](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py));
  clearing LMCache's own store is a separate call CapyCTL never makes.
- **The LMCache server.** By default the server pulls and pushes KV itself
  (`lmcache_driven` transfer): at start the connector registers the engine's KV tensors,
  and the server maps them through CUDA IPC. The default wrapper rides PyTorch's storage
  IPC (`cudaIpcGetMemHandle`), whose own error text says: "CUDA IPC memory handles only
  support cudaMalloc-style allocations. Memory created through the CUDA VMM API cannot be
  shared this way -- common sources are ... vLLM's sleep mode (CuMemAllocator)"
  ([ipc_wrapper.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/v1/platform/devices/cuda/ipc_wrapper.py)).
  A third wrapper (`lmcache.mp.use_vmm_api`) shares virtual-memory allocations, but only
  exportable ones, and "an imported mapping keeps the physical memory alive after the
  exporter releases it" (same file). Neither vLLM 0.32.0 nor SGLang 0.5.22 unregisters
  LMCache's mapping before a sleep or registers it again after a wake (ADR 0033 context;
  no sleep or wake hook in
  [lmcache_mp_connector.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/integration/vllm/lmcache_mp_connector.py)).
  The upstream issue on sleep states the consequence: "engine_driven is the only
  transport compatible with vLLM sleep mode (lmcache_driven's CUDA-IPC handles are
  invalid on cumem/VMM allocations)"
  ([LMCache issue #4071](https://github.com/LMCache/LMCache/issues/4071), closed
  2026-10-24 by [PR #4410](https://github.com/LMCache/LMCache/pull/4410)).

Put together, for today's rendering with a parking residency [INFERENCE: not run; LC12
checks it]:

1. With the default wrapper, registering a sleep-mode or memory-saver KV cache fails, so
   the engine fails to start with the connector and ADR 0033 §8 relaunches it without
   LMCache (`engine_start_failed`, sticky for the revision on that profile).
2. Had registration succeeded (the virtual-memory wrapper on an exportable allocation),
   the server's mapping would keep the "released" KV alive through the park, so a deep
   park would free no KV memory: A15's held KV again, on every park. After the wake the
   engine's KV lives in new physical memory while the server's mapping points at the old
   one, so a hit would write KV the engine never reads and a store would copy stale
   memory: wrong answers at the next hit.

### Engine-driven transfer

LMCache 0.5.6 has a second transfer mode: in `engine_driven` mode the engine's worker
copies the KV of each stored or loaded chunk to or from host memory itself and sends it to
the server (PREPARE/COMMIT), and the server never maps the engine's GPU memory
([vllm_multi_process_adapter.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/integration/vllm/vllm_multi_process_adapter.py),
`mp_transfer_mode`;
[engine_driven_transfer.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/v1/multiprocess/modules/engine_driven_transfer.py)).
It is chosen on both sides:

- the server, `--supported-transfer-mode engine_driven` (default `lmcache_driven`;
  `auto` enables both) ([multiprocess config.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/v1/multiprocess/config.py));
- vLLM, `lmcache.mp.mp_transfer_mode: engine_driven` in `kv_connector_extra_config`;
  SGLang, the same key in the LMCache configuration file's `extra_config` mapping
  ([unified_lmcache_mp_connector.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/integration/sglang/unified_lmcache_mp_connector.py),
  `get_extra_config_value("lmcache.mp.mp_transfer_mode")`).

Because nothing outside the engine maps its KV, a sleep that releases the KV releases it,
and a wake's new allocation is what the next copy reads. It is the mode the upstream
issue names as the one compatible with sleep. Its costs:

- **Speed.** Each store and load is a copy through host memory rather than the server's
  zero-copy pull. Without a shared-memory segment (`--shm-name`, empty by default, and
  CapyCTL passes none, A2), 0.5.6 pickles the chunks over the request socket.
  In 0.5.7, `InlineTransferStrategy` instead validates a typed tensor envelope,
  including group-major layouts, before writing the reserved objects
  ([0.5.7 server_transfer.py](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/multiprocess/modules/server_transfer.py)).
  Neither source inspection nor the older benchmark measures 0.5.7's transfer cost;
  LC16 must measure the selected engine/torch/LMCache combination.
- **Local reach.** The request port remains loopback-only and unauthenticated
  (ADR 0033 §3). In 0.5.6, `PickleTransferStrategy.commit_store` calls
  `pickle.loads(cpu_data)`; the shared-memory strategy also falls back to that path for
  non-empty payloads. A local process reaching it can therefore run code as the role's
  service user [INFERENCE: from the handler, not exercised]. In 0.5.7, the inline
  strategy and shared-memory fallback use the typed envelope, not pickle; that specific
  unpickling risk no longer describes this path. This is not authentication or a
  general security qualification: local processes can still read, store or clear KV.
- **Hybrid models.** The 0.5.6 engine-driven contexts refuse hybrid KV cache groups
  (sliding-window, recurrent or indexer layers beside full attention). The 0.5.7 release
  contains grouped engine-driven transfer
  ([engine_driven_transfer.py](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/multiprocess/modules/engine_driven_transfer.py)).
  This removes that source-level limitation, not the requirement to qualify each
  engine/model/GPU/residency combination before adding a table row.

### LMCache 0.5.7 dependency and isolation audit (2026-11-10)

[GitHub v0.5.7](https://github.com/LMCache/LMCache/releases/tag/v0.5.7)
is the release source; it is not published on PyPI as of this audit. Both 0.5.6 and
0.5.7 build their stock CUDA wheels against torch 2.13.0/CUDA 13.0
([0.5.7 pyproject.toml](https://github.com/LMCache/LMCache/blob/v0.5.7/pyproject.toml)).
Do not replace an engine's torch to fit that wheel. Build the GitHub tag separately
against each engine's already installed torch, without build isolation and with engine
dependency constraints: vLLM 0.33.0/torch 2.14.0 and SGLang 0.5.23/torch 2.14.1.
The build needs the matching CUDA toolkit and host C++ compiler; a release wheel's
existence is not proof of ABI compatibility with either engine.

The launch-time source check retains 0.5.6 support and accepts 0.5.7's
`ObjectKeyIdentity`-backed `ObjectKey.cache_salt` only when construction, replacement
and the getter preserve the salt. It also checks the salt passed through SGLang's
`IPCCacheServerKey.from_token_ids` factory and its return
([distributed/api.py](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/distributed/api.py),
[custom_types.py](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/multiprocess/custom_types.py)).
Versioned real-source fixtures exercise both releases and refusal when these hops
drop the salt (T45). These CPU checks are not live qualification and add no table rows.

### The pool, the context and `host_kv_limit`

The pool is a fixed 4 GiB per instance unless the deployment states `lmcache_pool` (ADR
0033 §6). It is charged in the system domain, counts against `host_kv_limit`, and stays
charged while the model is parked. Two consequences of a fixed size:

- **It ignores the model and the context.** 4 GiB holds about 18,600 tokens of Qwen3-4B
  after eviction, 10,500 of Qwen3-32B (256 KiB per token: 64 layers, 8 KV heads, head
  dimension 128), and does not depend on whether the deployment's context is 4k or 128k.
  CapyCTL already computes a model's KV bytes per token from its `config.json` for the
  context fit (ADR 0014 §5, `crates/capyctl-config/src/context_fit.rs`,
  `bytes_per_token`), counting sliding-window and hybrid layers as full attention, and
  falling back where the shape cannot be read (multi-head latent attention, an unknown KV
  dtype).
- **It can exceed the limit.** Standalone derives `host_kv_limit` as 10 % of the memory
  capacity it observes (`HOST_KV_FRACTION`, `crates/capyctl-cli/src/standalone_config.rs`,
  `resource_policy`, published again at every start), so the limit follows the machine,
  not the memory in use; 12.17 GiB on a 128 GB GB10. 0.1.8 made it settable on standalone
  (#193, ADR 0025 amendment of 2026-10-23), and a refusal names the limit to raise (#201).
  On a machine with less than 40 GiB of memory the derived limit is below 4 GiB, and a
  start whose pool does not fit the limit is refused at arm, `lmcache: auto` included
  (T45 test `the_pool_counts_against_host_kv_limit`): on such a machine every deployment
  of an engine with LMCache installed is refused until the operator raises the limit or
  turns LMCache off [INFERENCE: from the 10 % derivation and that test; not run on such
  a machine].

### `restart_only` under the held-KV bound

ADR 0033 §7 and the parking guide tell a deep-parking user who wants LMCache to declare
`residency: restart_only`. The measurements say what that costs, for the first 32k-token
request after a park (TTFT at the client, including the wake or start):

| Engine | Deep park, LMCache off | `restart_only`, LMCache, after a restart-park | `restart_only`, LMCache, after the bound's stop |
|---|---|---|---|
| vLLM 0.32.0 | 16.5 s (wake 8.6 s + 8.0 s prefill) | 64.6 s (restart 64.2 s + 0.37 s) | about 85–93 s (start 77.0–84.9 s + about 7.9 s cold prefill) [INFERENCE: sum of measured parts] |
| SGLang 0.5.22 | 60.3 s (wake 53.0 s + 7.2 s) | 94.8 s (restart 94.3 s + 0.60 s) | about 108–122 s (start 100.6–114.7 s + about 7.2 s) [INFERENCE: same] |

The restart costs 41–56 s more than a deep wake, and the cache saves at most 7.6 s on a
32k prompt; the saving would only match the restart's cost on prompts several times
longer than any context these deployments run [INFERENCE: prefill time grows at least
linearly with length]. The held-KV bound makes it worse: a model parked and woken
repeatedly alternates a warm restart and a cold start on SGLang, and on vLLM whenever the
request after a wake stores nothing. While parked, a restart-parked instance also holds
the pool, the server's overhead and the stopped engine's KV (5 GiB in these runs); a deep
park holds the pool and the overhead.

For a model that cannot park deep (decision deployments, a host with deep parking
disabled, gpt-oss and the other models of the parking guide's list), the comparison is
different: without LMCache such a model stops instead of parking, so a restart-park with
a warm cache is never slower than the stop it replaces, and costs only memory while
parked.

### Multi-GPU and embeddings

ADR 0035 (accepted, shipped in 0.1.9) runs one model across several GPUs of one host with
tensor parallelism; LMCache with several ranks connected to one private server has never
run. 0.1.9 resolves LMCache off for such a deployment with the reason
`multi_gpu_unqualified` and refuses `lmcache: required` on it
(`crates/capyctl-config/src/lmcache.rs` on `main`); ADR 0035 §9 leaves the rule and its
live row to this ADR. ADR 0036 adds `api: embeddings`, which resolves LMCache off with its
own reason (`embeddings_unsupported`).

## Decision

### 1. Parking residencies use engine-driven transfer

A launch whose residency resolves `deep` or `host_backed`, on a combination in the
qualified table (§3) or outside it under `lmcache: required` (§3a), runs LMCache with
engine-driven transfer:

- the server's argument vector (ADR 0033 §3, A2) gains `--supported-transfer-mode
  engine_driven`; never `auto`, so a server serves one mode only;
- vLLM's `kv_connector_extra_config` gains `"lmcache.mp.mp_transfer_mode":
  "engine_driven"`;
- SGLang's owner-only configuration file gains `extra_config` holding the same key,
  beside `mp_host` and `mp_port`;
- no `--shm-name`: inline request-socket transport (pickle on 0.5.6; a validated typed
  tensor envelope on 0.5.7), so no shared-memory segment to size, charge or clean up.
  LC16 measures it; if its cost fails LC16's bounds, a variant with a segment is measured
  before anything ships with one (and its segment is then charged and removed with the
  launch like A5's files).

Every other LMCache launch, `restart_only` included, moves to engine-driven transfer too
once two rows pass: LC16's bounds, and LC18, a restart-park row on LC14's protocol that
shows no held KV and no stops (owner decision 5). Until both pass, and for good if either
fails, a `restart_only` launch keeps `lmcache_driven` transfer with A13's charge and A15's
bound; once every launch is engine-driven, A13 and A15 stay as guards for any server that
maps engine memory. The launch-time check (ADR 0033 §1) also verifies, by shape, that the
server declares `--supported-transfer-mode` with `engine_driven`, that vLLM's adapter
reads `mp_transfer_mode` from its extra configuration and that SGLang's unified connector
reads `lmcache.mp.mp_transfer_mode`; a release without them fails `check_failed` for every
launch that would render engine-driven transfer (parking residencies, and every LMCache
launch once LC16 and LC18 pass).

The protections of deep parking (ADR 0012) are unchanged: the LMCache server is not an
engine control path, and the engine keeps its loopback listener, its per-launch key and
CapyCTL's key guard.

### 2. The qualification plan

Under `lmcache: auto`, LMCache reaches a parking deployment only through
`QUALIFIED_PARKING`, row by row, as ADR 0033 §7 says. 0.2.0 qualifies:

- **`deep` on host A (GB10)**, with the two approved environments
  `~/vllm-0.32.0-lmcache-venv` and `~/sglang-0.5.22-lmcache-venv` (LMCache 0.5.6).
  Qwen3-4B (`qwen3`) is the required model type; beside it, the most-used open-weight
  dense chat model types on OpenRouter that fit the hosts (owner decision 9).
- **`host_backed` on one discrete GPU** (owner decision 7): a vLLM 0.32.0 or SGLang 0.5.22
  environment with LMCache 0.5.6 on a maintainer's discrete-GPU machine (the RTX 4090
  laptop) or on a VM rented from Shadeform with the `shade` CLI (Live qualification gives
  the environment).

**The model list** (owner decision 9). When the implementation is built, the list is
compiled from OpenRouter's usage ranking of that date, and the date and the ranking are
recorded with it. It takes, in order of use, the open-weight chat model types that are
dense (no mixture of experts) and have full attention only (owner decision 8: no
sliding-window, recurrent or indexer layers), one checkpoint per `model_type` since the
table is keyed by type, whose checkpoint fits host A with the rows' 32,768-token context
and 5 GiB KV grant (for the `host_backed` rows, the discrete GPU) [INFERENCE: which types
pass these filters is not known until the list is compiled]. The list, with each type's
checkpoint, size, KV bytes per token and engines, is shown to the owner before the live
rows run, and the owner's corrections are recorded with it. Checkpoints not already on the
hosts are downloaded for the session.

Rows LC12–LC18 (Live qualification below) are run on a build whose table lists the
combination under test, as LC4 was meant to be.

**Pass criteria.** A combination (exact engine version, `model_type`, GPU product name,
residency) enters the released table when, on that combination:

For sleep-based parking, the installation must first preserve the external cache through
sleep (amendment of 2026-11-10 below). LC13–LC16, including the enrolled-host LC15 row,
cannot pass on an installation whose sleep clears LMCache. A typed refusal or an
`auto` fallback proves the compatibility guard only: it is not a passing hit, memory,
endurance or cost qualification and must not add a row to `QUALIFIED_PARKING`.

- **Correctness (LC13, LC14).** Every first request after a wake, at temperature 0, gives
  the answer a `lmcache: off` deployment of the same model and residency gives for the same prompt;
  LMCache's hit counter shows the prompt's whole 256-token chunks coming back (for a
  32,0xx-token prompt, 32,000 tokens), so the answer comes from the cache; a salt stored
  before the park hits only under the same salt after the wake; a park armed right after
  a long request (the store possibly still in flight) still answers correctly after the
  wake. No `wake_mismatch` and no `wake_uncertain` attributable to LMCache in 15 cycles.
- **Memory (LC13, LC14).** The parked footprint (system `MemAvailable` on unified
  memory; on the discrete GPU, the device's used memory and the system's `MemAvailable`)
  is within 1 GiB of the same deployment's `lmcache: off` park on the same machine plus
  the pool and the server's measured overhead: the park releases the engine's KV. The
  server's GPU figure never exceeds its figure after the first start by more than 256 MiB
  across 15 cycles; no `lmcache_server_stopped` and no held KV is ever charged; the charge
  covers every reading.
- **Time (LC13, LC16).** The wake is within 10 % of the `lmcache: off` wake on the same
  machine (on host A, vLLM 7.7–8.8 s and SGLang 47.8–54.6 s in the benchmark; on the
  discrete GPU, off's wake measured in the same session); a cold prompt's TTFT is within
  10 % of LMCache off; the first 32k request after a wake reaches its first token in at
  most a quarter of LMCache off's post-wake TTFT on the same machine (on host A, 7.96 s on
  vLLM and 7.22 s on SGLang).
- **Hosts (LC15).** Once per engine version on host A, and once on the discrete machine
  for its engine, the same park, wake and hit through the server on a control host with
  the machine enrolled (A14 found that path broken for restart-parks). Since the table
  does not distinguish standalone from enrolled hosts, a failure on host A blocks every
  row of that engine version, and a failure on the discrete machine blocks its
  `host_backed` rows.

**When a combination fails:**

- It stays out of the table. Under `lmcache: auto` its deployments keep parking with
  LMCache off (`park_unqualified`), as in 0.1.8; under `lmcache: required` they run
  LMCache as an uncertified setup (§3a), and status names the recorded failure.
- A wrong answer (correctness) on any model type keeps every row of that engine version
  out, not only the failing model type, and is recorded with its prompts and both
  answers in this ADR's amendment and the change file; a draft upstream issue is kept
  with the evidence, not filed.
- A failure of memory or time alone keeps the row out and is recorded the same way; the
  owner may accept a time-only failure explicitly for a later release.
- An engine that does not start with the connector (LC12 for today's rendering, or LC13
  on a model type the transport refuses) is the expected ADR 0033 §8 path and is recorded;
  it qualifies nothing.
- If engine-driven transfer fails on both engines, 0.2.0 ships no table rows and
  "LMCache by default" stays as in 0.1.8; the pool sizing (§4) still applies to
  `restart_only` deployments.

### 3. The table

Rows are written as ADR 0033 A12 reads them: the registered engine version (`0.32.0`,
`0.5.22`), the checkpoint's `model_type` (`qwen3`), the GPU's product name as `nvidia-smi`
reports it (`NVIDIA GB10`), and the residency (`deep`; `host_backed` for the discrete
GPU's rows). The discrete GPU qualified in 0.2.0 is the laptop's (`NVIDIA GeForce RTX
4090 Laptop GPU`) or, if the laptop is not enough, the rented VM's, under the product name
`nvidia-smi` reports there, for the engine installed there (owner decision 7); every other
discrete GPU product, and the other engine on that machine, stays outside the table.
A hybrid model type is not added while the approved LMCache lacks multi-group
engine-driven transfer (owner decision 8); under `lmcache: auto` it stays
`park_unqualified`, so no start fails on it.

### 3a. Outside the table: uncertified, never refused (owner rule of 2026-10-27)

The table is the certified set: the guide and `engine list` advertise its rows as
certified. A combination outside it is never refused for being outside it:

- Under `lmcache: auto`, the default, a parking deployment outside the table keeps its
  residency with LMCache off (`park_unqualified`), as ADR 0033 §7 decided: parking still
  wins by default.
- Under `lmcache: required` it runs LMCache with the rendering a certified row gets
  (engine-driven transfer, §1), as an uncertified setup. `deploy` warns; `status
  deployment` shows `LMCache on (uncertified: <engine version> / <model type> / <GPU> /
  <residency> is not in the qualified table)`, and names a failure recorded for that
  combination (§2); JSON gains `certified: false`; the event `lmcache_uncertified` records
  it once per launch. 0.1.8's refusal `lmcache_unavailable:park_unqualified` is removed.
- A start that then fails (a hybrid model type the transport refuses, for instance) takes
  ADR 0033 §8's path for `required`: the launch fails
  `lmcache_unavailable:engine_start_failed` and nothing is left running. That is a failed
  start, not a refusal for being uncertified.
- Reasons that say LMCache cannot or must not run keep refusing `required`: the host's or
  the deployment's `retention: zero`, a host with `lmcache: off` (`host_off`), a group
  (`group_unsupported`), the deployment's own `--kv-transfer-config`, an engine without the
  connector (`engine_unsupported`, `engine_version_unsupported`), a missing or older
  LMCache (`not_installed`, `not_registered`, `version_unsupported`), a failed check and the
  launch-time failures. They describe the installation or a safety setting, not
  certification.

### 4. Pool size from the model and its context

`lmcache_pool` takes `auto` (the new default) or a size as today. With `auto`, the pool
of a launch is

```
target = max(4 GiB, ceil_GiB(N × C × B / U))
pool   = min(target, cap)
```

- **B**, the KV bytes per token: the context fit's `bytes_per_token` for the checkpoint
  (and its draft model, as the fit counts it), so the same conservative figure the engine
  is sized with.
- **C**, the launch's context: `engine_config.context_length` when stated, else the
  fitted context (ADR 0014 §5). The fit is a function of the checkpoint's configuration
  and the deployment's KV grant, so the store computes the same number the host renders.
- **N**, the full contexts the pool holds after eviction: 1 (owner decision 2).
- **U**, the share of the pool sure to survive an eviction: 0.64, the trigger watermark
  0.8 times what an eviction keeps (1 − 0.2). CapyCTL now renders
  `--eviction-trigger-watermark 0.8 --eviction-ratio 0.2`, LMCache 0.5.6's defaults
  ([distributed config.py](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/v1/distributed/config.py)),
  so a later 0.5.x that changes them does not change what the formula assumes; the
  launch-time check verifies both options.
- **cap**: the placed host's system-domain `host_kv_limit`, less the host-KV bytes the
  deployment's own resources declare, rounded down to a whole GiB, and at least 1 GiB. A
  host that declares no `host_kv_limit` caps the pool at the floor, 4 GiB, as today: the
  pool grows past it only against a stated bound.
- **Unknown B or C** (a shape the fit cannot read, or a remote checkpoint its host has
  not sized yet): the pool is 4 GiB, as today, and status says why.

Examples (GB10 standalone, cap 12 GiB from the derived 12.17 GiB):

| Model, context | One context | Target | Pool | Tokens kept after eviction |
|---|---|---|---|---|
| Qwen3-4B, 8,192 | 1.1 GiB | 4 GiB (floor) | 4 GiB | about 18,600 |
| Qwen3-4B, 32,768 | 4.5 GiB | 8 GiB | 8 GiB | about 37,300 |
| Qwen3-4B, 65,536 | 9 GiB | 15 GiB | 12 GiB, warning | about 55,900 |
| Qwen3-32B, 32,768 | 8 GiB | 13 GiB | 12 GiB, warning | about 31,500 |

**The warning.** When the pool keeps fewer tokens than one full context (pool × U < C × B),
`deploy`, `status deployment` and `inspect deployment --effective-config` say so, with
both numbers and the remedy: "the LMCache pool (12 GiB) keeps about 55,900 tokens after
eviction; one full context of 65,536 tokens needs 15 GiB: raise host_kv_limit or set
lmcache_pool". The event `lmcache_pool_short` records it once per launch. It is a warning;
the deployment runs.

**Room at admission** (owner decision 3). With `auto` and `lmcache: auto`, when the host-KV
room left on the host cannot hold the pool, the pool shrinks to the room left in whole
GiB, at least 1 GiB, with the warning; with less than 1 GiB left the launch runs without
LMCache, reason `host_kv_room`. A stated `lmcache_pool` or `lmcache: required` keeps
today's behaviour: the start waits or is refused with #201's message. The pool a launch
got is recorded with the launch, and a later launch computes it again.

**Status** gains the basis: `LMCache   on: pool 8 GiB (auto: one 32,768-token context of
Qwen3 at 144 KiB per token), used 1.3 GiB, ...`; JSON gains `pool_source` (`auto`,
`stated`, `default`), `pool_tokens` and `warning`.

A stated `lmcache_pool` is used as given (whole GiB, at least 1 GiB), and is still
refused beside `lmcache: off`.

### 5. `restart_only` is no longer the way to get LMCache

The guide and ADR 0033 §7 stop telling a deep-parking deployment to declare
`restart_only` for LMCache (owner decision 6): by the measurements above, a deep park
without LMCache answers the first request after a park sooner than a restart with it, and
the held-KV bound turns many restart-parks into cold stops. The parking guide says
instead: a model that can park deep should; it gets LMCache once its combination is
qualified; `restart_only` is for models that cannot park deep, and for them LMCache keeps
a warm cache across the restart.

The behaviour does not change: a `restart_only` deployment, declared or resolved, keeps
LMCache as in 0.1.8, with A13's charge and A15's bound, until LC16 and LC18 move every
LMCache launch to engine-driven transfer (§1, owner decision 5). Status for a deep
deployment off with `park_unqualified` no longer suggests `restart_only`.

### 6. Several GPUs on one host

A deployment that runs one model across several GPUs of one host (ADR 0035,
`tensor_parallel` above 1) keeps 0.1.9's behaviour under `lmcache: auto`: it runs without
LMCache, reason `multi_gpu_unqualified`, until an LC row qualifies it; no 0.2.0 row does.
Under `lmcache: required` it is no longer refused `lmcache_unavailable:multi_gpu_unqualified`:
it runs LMCache, its ranks connected to the instance's one server, as an uncertified setup
(§3a, owner rule of 2026-10-27) [INFERENCE: never run], and `topology: auto` no longer
narrows to N = 1 for `lmcache: required` (ADR 0035 §1a). A deployment with a `topology`
keeps `group_unsupported`.

### 7. Codes and reasons

Added to ADR 0033 §14: the reason `host_kv_room` (`multi_gpu_unqualified` shipped in
0.1.9; `embeddings_unsupported` is ADR 0036's); the events `lmcache_pool_short` and
`lmcache_uncertified`; `invalid_config` for an `lmcache_pool` that is neither `auto` nor a
valid size. Removed: the refusals `lmcache_unavailable:park_unqualified` and
`lmcache_unavailable:multi_gpu_unqualified` (§3a, §6); both reasons stay, for
`lmcache: auto`.

### 8. Texts that change with the implementation

- **SPEC §7.4**, the LMCache sentence: "its pool (by default sized to hold one full
  context of the deployment's model after LMCache's eviction, at least 4 GiB and at most
  the host's `host_kv_limit`)".
- **SPEC §7.4**, if LC16 and LC18 pass: every LMCache server uses engine-driven transfer.
- **SPEC §9.1 and §9.2**: "A parking residency uses LMCache with engine-driven transfer:
  by default only on a certified (qualified) combination, and under `lmcache: required`
  on any other as an uncertified setup."
- **SPEC §15.1**: `lmcache_pool: auto | <size>`. **SPEC §20**: T45 and LC12–LC18.
- **`docs/guide/parking.md`**, "Parking with LMCache": the `deep` bullet names the
  certified combinations and drops "To have LMCache, declare `residency: restart_only`"
  (owner decision 6); the `host_backed` bullet names the certified discrete GPU; both say
  that `lmcache: required` outside the table runs uncertified; the `restart_only` bullet
  says it is for models that cannot park deep.
- **`docs/guide/engines.md`**, LMCache: the qualified table, marked certified, the
  transfer modes, the "Local reach" paragraph extended with 0.5.6's pickle risk and
  0.5.7's typed envelope, plus the host's `lmcache: off` remedy (owner decision 1),
  and "Long prompts" rewritten around the automatic pool and the warning.
- **`docs/operations/configuration.md`** and **`docs/guide/deploy.md`**: `lmcache_pool:
  auto`, and standalone's `host_kv_limit` as 10 % of the memory observed at start, and
  settable (owner decision 4). **`docs/guide/errors.md`**: the new reason and event, and
  the two refusals removed.

## Consequences

- Default deployments on GB10 (deep park), and `host_backed` deployments on the certified
  discrete GPU, get LMCache for each qualified combination: a prompt evicted from the
  engine's cache, or the conversation that was running when the model parked, comes back
  from host RAM, without the restart that `restart_only` costs.
- A deep park keeps the pool and the server's overhead charged, as every LMCache park
  does; it never holds engine KV, since the server maps none.
- The LMCache request port is still unauthenticated loopback. On 0.5.6, engine-driven
  transfer allows local code execution through pickle [INFERENCE: source inspection,
  not exercised]; 0.5.7 uses the validated typed tensor envelope instead. Local KV
  access remains possible on both. The host's `lmcache: off` and `retention: zero`,
  and the deployment's `lmcache: off`, remain the remedies (owner decision 1).
- Pools grow with the model and the context: a Qwen3-4B deployment with a 32k context
  holds 8 GiB instead of 4 GiB, parked or not. The cap keeps any one pool within the
  host-KV limit, and admission shrinks or drops an automatic pool rather than refusing an
  `auto` deployment, so a small machine no longer refuses every deployment for LMCache's
  sake.
- Two transfer modes exist side by side (engine-driven for parks, LMCache-driven for
  restarts) until LC16 and LC18 pass; then every LMCache launch is engine-driven and no
  server holds engine KV. If either fails, the two modes stay (owner decision 5).
- The table is per GPU product: GB10 for `deep`, and the one discrete GPU product
  qualified for `host_backed`. Other discrete GPUs, model types outside the list, hybrid
  types and later engine versions are outside it: LMCache off (`park_unqualified`) under
  `lmcache: auto`, an uncertified run under `lmcache: required`. No deployment is refused
  for being outside the table.
- CPU and Fake-engine tests are not qualification; only LC12–LC18 add table rows.

## Alternatives considered

- **Keep `lmcache_driven` for parks with the virtual-memory wrapper
  (`lmcache.mp.use_vmm_api`).** Rejected: vLLM's allocations are exportable only on
  fabric-capable devices, the server's imported mapping keeps released KV alive (no KV
  freed by a park), and the mapping is stale after the wake's new allocation; nothing in
  vLLM 0.32.0 or SGLang 0.5.22 re-registers it.
- **Unregister and re-register the connector around a park from CapyCTL.** Not
  available: the connector lives in the engine's workers, and neither engine exposes a
  call to do it; it would need upstream changes.
- **`--supported-transfer-mode auto` on every server.** Rejected: it enables an unused
  transfer surface (including the pickle path on 0.5.6); each server serves one mode only.
- **Run every LMCache launch engine-driven now.** Adopted only conditionally (owner
  decision 5): every launch moves once LC16 and LC18 pass, since its cost and its
  behaviour across restart-parks are unmeasured.
- **Switch unqualified deep deployments to `restart_only`.** Rejected again (ADR 0033
  alternatives): the measurements above show it slower.
- **Pool from the engine's KV grant** (hold everything the engine had cached). Rejected
  as the default: on GB10 the grant can be tens of GiB, far beyond what one conversation
  needs; a stated `lmcache_pool` covers it.
- **A per-deployment `lmcache_contexts: N`.** Not adopted: a stated `lmcache_pool`
  already covers a deployment that wants more (owner decision 2).
- **Refuse or wait for an `auto` deployment whose pool does not fit**, as 0.1.8 does.
  Rejected for `auto` (owner decision 3): it turns a cache into a reason not to run.
- **Raise standalone's derived `host_kv_limit` to 20 % on unified memory.** Rejected
  (owner decision 4): parked pools would crowd out models, and the limit is settable.
- **Keep refusing `lmcache: required` outside the table** (`park_unqualified` in 0.1.8,
  `multi_gpu_unqualified` in 0.1.9 and in this ADR as proposed). Rejected by the owner
  rule of 2026-10-27: an uncertified combination runs as such, and is never refused for
  being uncertified (§3a).
- **Leave `host_backed` unqualified in 0.2.0** (the proposal's recommendation).
  Overruled by owner decision 7.
- **Qwen3-4B only, or the dense types already on host A** (the proposal's options for
  question 9). Replaced by owner decision 9: the most-used open-weight dense chat model
  types on OpenRouter that fit the hosts.

## Implementation plan (target 0.2.0)

Each slice lands with CPU tests tagged T45 (and T14, T25 where they apply); none is
qualification.

1. **Transfer mode.** Render `--supported-transfer-mode engine_driven` and
   `--eviction-trigger-watermark 0.8 --eviction-ratio 0.2` in the server's argument
   vector (the latter for every launch), `lmcache.mp.mp_transfer_mode` in vLLM's
   connector and SGLang's file for parking residencies, and the same for every LMCache
   launch behind one switch, turned on in the release only if LC16 and LC18 pass (owner
   decision 5); extend the launch-time check; tests on the exact argument vectors and on a
   check that fails each missing piece.
2. **Pool sizing.** A pure function for B and C shared by the store and the host; the
   remote host reports B and the fitted context with its checkpoint sizing (a schema
   step, as A12 did for `model_type`); `lmcache_pool: auto`; the cap, the shrink and
   `host_kv_room`; the warning, `lmcache_pool_short`, status and JSON; tests on the
   table of examples above and on a host whose limit is below 4 GiB.
3. **Uncertified runs** (§3a, §6). `lmcache: required` outside the table, and at N > 1,
   runs LMCache with the certified rendering, marked uncertified in `deploy`, status,
   JSON (`certified: false`) and the `lmcache_uncertified` event; the refusals
   `lmcache_unavailable:park_unqualified` and `:multi_gpu_unqualified` are removed, and
   so is ADR 0035 §1a's narrowing to N = 1 for `lmcache: required`; tests that such a
   launch renders as a listed one and is marked, and that `lmcache: auto` still resolves
   off with both reasons.
4. **The model list** (owner decision 9). Compile it from OpenRouter's usage ranking of
   the day (§2), show it to the owner before the live rows, record the owner's
   corrections, and download the checkpoints not already on the hosts.
5. **Live rows**: LC12–LC18 on host A, and LC13–LC16 with `host_backed` on the discrete
   machine, with a build that lists the combinations under test; the passing rows go into
   `QUALIFIED_PARKING`, the results into an amendment of this ADR and the change file.
6. **Documentation** (§8).

## Live qualification

Host A (GB10) for `deep`, standalone unless stated, with `~/vllm-0.32.0-lmcache-venv` and
`~/sglang-0.5.22-lmcache-venv` (LMCache 0.5.6), Qwen3-4B (and, for LC13 and LC14, each
type of the model list, §2), `context_length: 32768`, `memory.kv_cache: 5GiB`, prompts and
method as the benchmark's (8k, 16k and 32k tokens, temperature 0, five repeats). "Off" is
the same deployment with `lmcache: off`.

| Row | What it shows |
|---|---|
| LC12 | Today's transfer under deep park, per engine: a build whose table lists the combination and that renders `lmcache_driven`. Expected: the engine fails to register its sleep-mode (vLLM) or memory-saver (SGLang) KV and is relaunched without LMCache (`engine_start_failed`, the log line recorded). If it starts instead: park, read the server's GPU figure and `MemAvailable`, wake, and compare the first hit's answer with off. Also reads, without changing anything, whether the GB10 reports fabric handle support. Qualifies nothing; it settles the Context's inference. |
| LC13 | Deep park with engine-driven transfer, per engine and per model type of the list: the server's argument vector and listener check as rendered; a 32k prompt, then park; the parked footprint against off's; wake time against off's; the same prompt after the wake hits from LMCache (hit tokens, `external_prefix_cache_hits` on vLLM) with off's answer; salts A, B and none across a park (only A hits A); a park armed right after a 32k request, then a hit with the right answer; the server's GPU figure and resident set at each step. Once per engine, with the combination left out of the build's table: under `lmcache: auto` the deployment parks with LMCache off (`park_unqualified`), and under `lmcache: required` it runs LMCache, shown uncertified, and is not refused (§3a). |
| LC14 | Endurance: 15 deep park and wake cycles per engine and per model type of the list, alternating the same prompt and a new one, one request each; every answer equals off's; the server's GPU figure stays within 256 MiB of its first reading; no held KV, no `lmcache_server_stopped`, no `lmcache_charge_raised` beyond a measurement; the charge covers every reading. |
| LC15 | Enrolled host, per engine: the server on the control host and host A enrolled; LC13's park, wake and hit with Qwen3-4B; the wake canary passes (A14). |
| LC16 | Cost, per engine, with Qwen3-4B: TTFT for cold, evicted and after-park requests at 8k, 16k and 32k with engine-driven transfer, against off and against the benchmark's `lmcache_driven` figures; the engine's and the server's resident memory while transferring. If the bounds of §2 fail, the same rows with a `--shm-name` segment, its size recorded. |
| LC17 | Pool sizing: an `auto` deployment shows its pool and basis (8 GiB for Qwen3-4B at 32k, 4 GiB at 8k); its 8 GiB pool returns a whole 32k prompt after a park with one other 4k prompt sent before the park; a deployment whose one context needs a pool above 12 GiB (Qwen3-4B at 65,536 tokens where the checkpoint allows it, or a larger dense model at 32k) shows the warning and a 12 GiB pool under the derived 12.17 GiB limit, and with `host_kv_limit` raised to 24 GiB gets its full pool and no warning; a second `auto` deployment with 3 GiB of room left starts with a 3 GiB pool and the warning, and with no room runs without LMCache (`host_kv_room`); a stated `lmcache_pool` is used as stated; the server answers `/status` within the start bound with a 15 GiB pool. |
| LC18 | Restart-park with engine-driven transfer, per engine, Qwen3-4B (owner decision 5): LC14's protocol on `restart_only`, on a build that renders engine-driven transfer for it: 15 restart-park and start cycles alternating the same prompt and a new one; every answer equals off's; the request after each start hits from LMCache; the server's GPU figure stays within 256 MiB of its first reading, no held KV is charged, and A15's bound never stops the instance. A pass, with LC16's bounds, moves every LMCache launch to engine-driven transfer. |

**The discrete GPU** (owner decision 7). LC13–LC16 run again with `residency:
host_backed` on one discrete-GPU machine: the maintainer's RTX 4090 laptop, or a VM
rented from Shadeform with the `shade` CLI and shut down as soon as the rows finish, so it
costs nothing idle. The owner approved one environment there, vLLM 0.32.0 or SGLang
0.5.22, with LMCache 0.5.6, installed fresh as host A's were (approved versions only); the
machine is a live host for that session only. The rows use Qwen3-4B and each listed type
that fits the machine (below), the same prompts and method, and the same deployment with
`lmcache: off` on the same machine as "off"; LC15 there enrolls the machine to a control
host. The table rows name the GPU product `nvidia-smi` reports there and the engine that
ran.

*The laptop* (observed 2026-10-27 with `nvidia-smi` and `free`): an NVIDIA GeForce RTX
4090 Laptop GPU with 16,376 MiB of GPU memory, and 61 GiB of system RAM. Standalone
derives its `host_kv_limit` as about 6.1 GiB (10 % of 61 GiB), so the pool cap is 6 GiB,
below the 8 GiB pool one 32k context of Qwen3-4B needs; the limit is raised to 8 GiB for
the session and the value recorded. Which listed types fit, with the rows' 5 GiB KV
grant and 32,768-token context:

- **Qwen3-4B (`qwen3`) fits:** about 7.5 GiB of BF16 weights (4.0 billion parameters ×
  2 bytes) plus the 5 GiB grant is about 12.5 GiB, leaving about 3.5 GiB of the
  16,376 MiB for the engine's own allocations [INFERENCE: arithmetic, not run]. In
  `host_backed` the parked weights go to host RAM, which 61 GiB holds.
- **Another listed type fits only with a BF16 checkpoint of about 4 billion parameters or
  fewer** (at most about 9 GiB of weights beside the grant and the engine's allocations).
  A type whose checkpoints start at 7 or 8 billion parameters (14–15 GiB in BF16) does not
  fit beside the grant [INFERENCE: arithmetic, not run]. The compiled list marks each type
  as fitting the laptop or not by this rule, before the owner sees it.

*The Shadeform VM*: its shape is not specified. It is chosen when rented, only if the
laptop is not enough (for the listed types that do not fit it), and its GPU product,
memory and RAM are recorded with the rows.

## Owner decisions of 2026-10-27

The proposal of 2026-10-24 asked nine questions; the owner answered all of them. The
decision sections above already read as decided.

1. **The pickle path:** (a), as recommended for the then-current 0.5.6. Engine-driven
   transfer's pickle path was accepted for parking deployments, documented beside
   ADR 0033's "Local reach" with the host's `lmcache: off` remedy. The proposed upstream
   non-pickle format is present in 0.5.7 as a typed tensor envelope; the release-specific
   transfer and local-reach descriptions above supersede that implementation detail.
2. **The automatic pool:** (a), as recommended: one full context after eviction, at least
   4 GiB (§4).
3. **A pool that does not fit the room left:** (b), as recommended: it shrinks to the room
   (whole GiB, at least 1 GiB) with the warning, and with less than 1 GiB the launch runs
   without LMCache (`host_kv_room`) (§4).
4. **Standalone's `host_kv_limit`:** (a), as recommended: kept at 10 %. The owner asked
   whether the limit is dynamic: it is derived from the memory standalone observes on the
   machine at every start, so it differs per machine, and it is settable (#193); it does
   not follow memory in use (Context, §8).
5. **Transfer mode for `restart_only`:** (b), as recommended: engine-driven for every
   LMCache launch if LC16's bounds pass and a restart-park row, LC18, shows no held KV and
   no stops; otherwise `restart_only` keeps `lmcache_driven` (§1, LC18).
6. **The `restart_only` advice:** (b), as recommended: dropped; the behaviour stays (§5).
7. **`host_backed` on a discrete GPU (changed from the recommendation):** (a), qualified in
   0.2.0. The owner approves a vLLM 0.32.0 or SGLang 0.5.22 environment on a maintainer's
   discrete-GPU machine (the RTX 4090 laptop) or on a VM rented from Shadeform with the
   `shade` CLI. LC13–LC16 run there with `host_backed` (§2, §3, Live qualification).
8. **Hybrid model types:** (a), as recommended: dense full-attention types only in 0.2.0
   (§2, §3).
9. **Model types beyond `qwen3` (a new option):** qualify the most-used open-weight dense
   chat model types on OpenRouter that fit the hosts; the list is compiled when the
   implementation is built and shown to the owner before the live rows (§2, LC13, LC14).

**Owner rule of 2026-10-27.** Certified engine, version and checkpoint combinations are
advertised as certified; anything else runs as an uncertified custom setup and is never
refused for being uncertified. Safety refusals (reserved options, loopback-only controls,
malformed requests) are unaffected. Here it turns the qualified table into the certified
set: `lmcache: required` on a combination outside it, or on a model across several GPUs,
runs uncertified instead of being refused (§3a, §6, §7); `lmcache: auto` keeps LMCache off
there, and the refusals that describe the installation or a safety setting stay.

## Amendment A1 of 2026-11-10: sleep may clear the external cache

LC15 on the rented discrete GPU, vLLM 0.33.0 with LMCache 0.5.7, used the intended
`host_backed` rendering: engine-driven transfer on both sides, loopback-only listeners,
and the same owned server throughout the wakes. Its 32k prompt was stored, but every
post-sleep lookup missed. The engine log reports 5 GiB of KV discarded at sleep; the
server's GPU reading stays at 416 MiB. The recorded 5 GiB `held_kv_bytes` was a CapyCTL
accounting defect, not an IPC mapping: engine-driven launches must reserve zero held
engine KV. LMCache-driven restart-parks retain A13's reserve and A15's guards.

The installed vLLM 0.33.0 `v1/engine/core.py:993–1008` calls
`pause_scheduler(clear_cache=True)` for sleep levels 1 and 2. Its
`_finish_pause` and `_reset_caches` (`:932–953`) reset the external connector by default.
The downloaded vLLM 0.32.0 wheel has the same chain (`:898–919`, `:959–974`), so this
is not a 0.33.0-only version restriction. LMCache's
[`LMCacheMPConnector.reset_cache`](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/integration/vllm/lmcache_mp_connector.py)
calls its scheduler adapter's
[`reset_cache`](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/integration/vllm/vllm_multi_process_adapter.py),
which sends `CLEAR` to each server. The
[`management.clear`](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/multiprocess/modules/management.py)
handler clears the storage manager, with no client or model namespace. The corresponding
0.5.6 sources have the same behavior.

Neither engine's inspected sleep route exposes a preserve-external-cache argument:
level 0 releases no GPU memory, and `release_kv_cache_memory` also resets the connector.
LMCache 0.5.6 and 0.5.7 expose no server option to ignore `CLEAR`. Their custom server
module extension is not a built-in preservation mode; CapyCTL does not override upstream
cache-reset semantics with Python patches.

The launch-time shape check therefore rejects this known sleep-reset chain for vLLM
sleep-based parking with `sleep_clears_cache`. `lmcache: required` refuses
`lmcache_unavailable:sleep_clears_cache`; `auto` keeps the requested parking residency
and reports LMCache off with that reason and its explanation in status and events.
Restart-only parking is unaffected: it stops the engine rather than calling sleep.
The October checks in the status runbook
("An enrolled host wakes a model parked with LMCache" and the held-KV bound check) used
`restart_only`, LMCache-driven transfer and engine restarts. Their hits do not establish
external-cache retention across sleep.

LC13–LC16 still require real hits and the original memory and cost bounds on a
compatible installation; LC15 additionally requires the enrolled-host wake canary.
The observed parked system footprint also exceeded its bound by 677 MB: clearing the
cache or fixing its accounting is not evidence that this memory bound now passes.
The engine's parked RSS was 17,097,093,120 bytes with LMCache, against 14,768,627,712
without it, while its parked GPU figure was identical (620 MiB). The selected async
engine-driven transfer implementation returns pinned CPU staging tensors to a
[`_staging_pool`](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/multiprocess/transfer_context/async_engine_driven.py)
instead of freeing them after a transfer. This is consistent with the extra host RSS,
not evidence of retained GPU KV. No live retest establishes a reduced host footprint.
No sleep-based vLLM row is qualified by this investigation. CPU and Fake-engine tests
are not qualification.

## Amendment A2 of 2026-11-11: preserve the external store where supported

Owner decision, item 4 option A: sleep-based parking must keep LMCache's
external store when the installed engine supports it. This supersedes the
blanket limitation above, not its evidence or the qualification requirements.
CapyCTL reads the installed source at launch; a version string alone never
establishes preservation.

- **vLLM:** the preserving shape introduced in
  [PR #57810](https://github.com/vllm-project/vllm/pull/57810), merged
  2026-11-08 and included in `0.34.0rc1`, accepts `reset_connector` as a
  [sleep query parameter](https://github.com/vllm-project/vllm/blob/v0.34.0rc1/vllm/entrypoints/serve/dev/sleep/api_router.py#L22-L39),
  threads it through the
  [engine's pause and reset](https://github.com/vllm-project/vllm/blob/v0.34.0rc1/vllm/v1/engine/core.py#L1016-L1139),
  and [skips the connector reset when false](https://github.com/vllm-project/vllm/blob/v0.34.0rc1/vllm/v1/core/sched/scheduler.py#L3323-L3359).
  Pending connector stores are drained before GPU KV is discarded. Only a
  launch with active LMCache and this recognized source shape sends
  `POST /sleep?level=N&reset_connector=false`; this is not a JSON body.
  Other sleep calls are unchanged. vLLM 0.32 and 0.33 retain
  `sleep_clears_cache`: `required` refuses
  `lmcache_unavailable:sleep_clears_cache`, and `auto` leaves LMCache off.
- **SGLang:** the
  [0.5.23 LMCache radix reset](https://github.com/sgl-project/sglang/blob/v0.5.23/python/sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py#L386-L424)
  ends sessions without clearing the connector's store, including the
  [release/resume path](https://github.com/sgl-project/sglang/blob/v0.5.23/python/sglang/srt/managers/scheduler_components/weight_updater.py#L333-L420).
  An installation with this recognized non-clearing shape is not disabled
  or refused as `sleep_clears_cache`; an unrecognized or clearing shape
  keeps the guard. No Python patch changes either engine's reset semantics.

The [upstream weight invariant](https://github.com/vllm-project/vllm/blob/v0.34.0rc1/docs/features/sleep_mode.md#L159-L168)
is mandatory: weights must remain unchanged across park and wake, or salts
must distinguish weight versions. CapyCTL enforces the former under ADR 0014
§7: the local `CheckpointGate::verified_wake` in
`crates/capyctl-controller/src/checkpoint_digests.rs` runs before `Restore`,
including adopted local LMCache sleep-parking runtimes through
`crates/capyctl-controller/src/coordinator/local_adoption.rs`;
the enrolled host's `checkpoint_unchanged` in
`crates/capyctl-agent/src/native_execution/residency.rs` verifies the launch's
recorded digest before any restore or weight reload call. A supplied new
digest cannot replace the recorded one. `verify_checkpoint` in
`crates/capyctl-agent/src/native_execution.rs` verifies the checkpoint against
that digest; `launch_and_wake_refuse_a_checkpoint_that_is_not_the_recorded_one`
covers a changed checkpoint and a mismatched supplied digest. No new salt
scheme or weaker wake check is introduced.

The loopback-only controls, per-launch key and key guard (ADR 0012) remain
mandatory. `QUALIFIED_PARKING` is unchanged: recognizing upstream behavior
is not certification. `required` may run a preserving installation as an
uncertified setup; `auto` still observes the qualified-table policy.
LC13–LC16 must run the full original correctness, store-race, memory and
latency protocols on vLLM 0.34.0rc1 and SGLang 0.5.23 with LMCache 0.5.7.
The vLLM 0.33 row remains a guard check, never qualification.
CPU and Fake-engine tests are not qualification.

## Amendment A3 of 2026-11-10: prompt enrolled-host refusal

I retain the LC15 required-LMCache failure: private-ingress provisioning rejected
a typed admission refusal as an authentication failure, disconnected the enrolled
session, and left the start waiting for a 555.85-second harness timeout. The
provision result now accepts the closed LMCache refusal categories already
defined by the protocol, alongside the closed host-policy categories (SPEC §13).
Unknown or free-form refusals remain denied. A valid refusal settles the start
promptly without provisioning ingress or replacing the authenticated session.
T45/T34 TLS-session and coordinator regressions cover the boundary and terminal
operation reason; CPU tests are not qualification. The live LC15 refusal and
post-refusal session-continuity checks remain owed.

## Amendment A4 of 2026-12-01: LMCache 0.5.8 source audit

This is a source audit, not a live result. CPU and Fake-engine tests are not
qualification. No verified or certified row is added. The compared release tags
are [0.5.6](https://github.com/LMCache/LMCache/tree/v0.5.6)
(`3e11e10812b448142c6cdb177a3058652bd826fa`),
[0.5.7](https://github.com/LMCache/LMCache/tree/v0.5.7)
(`95656e5c3ae8bf8991bc558b92b2512701fa828c`) and
[0.5.8](https://github.com/LMCache/LMCache/tree/v0.5.8)
(`651617efcd556edf27387b646997869a2805fad2`). Source was read as data;
no upstream package was installed, imported or executed.

### Rendered envelope and configuration deltas

The typed CapyCTL configuration remains `lmcache`, `lmcache_pool` and the
host's retention, telemetry and memory policy. It is not an upstream configuration
passthrough. The following owned upstream fields are unchanged in all three tags:

| Surface | Owned keys and values |
|---|---|
| Server command | `server`; `--host`, `--port`, `--transport zmq`, `--http-host`, `--http-port`; loopback-only request and HTTP listeners |
| DRAM pool | `--l1-size-gb`, `--no-l1-use-lazy`, `--eviction-policy LRU`, `--eviction-trigger-watermark 0.8`, `--eviction-ratio 0.2` |
| Parking transfer | `--supported-transfer-mode engine_driven`; no `auto`, no `--shm-name`; restart-only retains the default LMCache-driven arm |
| vLLM connector | `kv_connector: LMCacheMPConnector`, `kv_connector_module_path: lmcache.integration.vllm.lmcache_mp_connector`, `kv_role: kv_both`, `kv_connector_extra_config` containing `lmcache.mp.host`, `lmcache.mp.port`, `lmcache.mp.autostart: false`; parking adds `lmcache.mp.mp_transfer_mode: engine_driven` |
| SGLang connector | `--enable-lmcache`, private `--lmcache-config-file` with `mp_host`, `mp_port`; parking adds `extra_config.lmcache.mp.mp_transfer_mode: engine_driven` |
| Usage reporting | `LMCACHE_TRACK_USAGE=false` in server and connector-bearing engine; `DO_NOT_TRACK=1` additionally follows host `engine_telemetry: off` |

The server and storage parser comparisons are
[MP configuration](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/multiprocess/config.py),
[storage configuration](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/distributed/config.py),
and [observability](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/mp_observability/config.py).
Every added, removed or renamed key in those MP-facing configuration classes is
listed below. Unrendered keys stay unavailable: the fixed server argument vector,
the closed engine configuration files, and the reserved `LMCACHE_*` environment
prefix prevent enabling them through CapyCTL.

| Change from 0.5.6 to 0.5.7 | Disposition in 0.5.8 |
|---|---|
| `MPServerConfig.enable` / `--enable` removed | No plugin-module selection is rendered; `server_modules` remains unrendered |
| `api_key_files` added | No upstream authentication key files rendered; loopback controls and CapyCTL's key guard remain mandatory |
| `grpc_server_mode` / `--grpc-server-mode` added, default `sync` | Becomes `auto` in 0.5.8; irrelevant to the rendered ZMQ transport, which does not select a gRPC server |
| `kv_load_policy` / `--kv-load-policy` added, default `DEFAULT` | Unchanged; no override |
| `L1MemoryManagerConfig.devdax_size_in_bytes` removed; `devdax_offset_in_bytes` / `--l1-devdax-offset-gb` added | No Device-DAX backend rendered |
| `mlock` / `--l1-mlock` added, false | No override |
| `StorageManagerConfig.prefetch_max_in_flight` removed; `prefetch_inflight_watermark` / `--l2-prefetch-inflight-watermark` added, 0.5 | No L2 backend rendered |
| `StorageManagerConfig.write_policy` added, `default` | No override |
| `L2AdapterConfigBase.affinity_tag` removed | No L2 configuration rendered |
| `ObservabilityConfig.token_trace_enabled` / `--enable-token-trace` added, false | Never enabled; prompt-token traces remain off |
| `MPClientConfig.mp_host`, `mp_port`, `extra_config` introduced as a separate client-only envelope | Same fields and loader behavior in 0.5.8; source moves from `v1/multiprocess/client_config.py` to `v1/client/client_config.py` |
| `MPServerAutostartConfig.transport` added, `zmq` | Autostart is false; CapyCTL owns the server |

| Change from 0.5.7 to 0.5.8 | Disposition |
|---|---|
| `enable_dedup_content` renamed `enable_dedup_content_fingerprint`; CLI adds `--enable-dedup-content-fingerprint` | Old CLI name and read-only property remain deprecated aliases; false, unrendered |
| `enable_dedup_content_kv` / `--enable-dedup-content-kv` added, false | Blend-only; unrendered |
| `rocm_host_event_wait` / `--rocm-host-event-wait` added, false | ROCm-only workaround; unrendered |
| `separate_object_groups` / `--separate-object-groups` default changes false to true | Groups now split by cross-chunk retention semantics; no override or expanded model qualification |
| `P2PConfig.rpc_port` / `--p2p-rpc-port` added, 0 | No P2P listener configured |
| `enable_write` / `--enable-p2p-write`, `store_timeout` / `--p2p-store-timeout`, `write_l1_usage_threshold` / `--p2p-write-l1-usage-threshold` added, false / 30 seconds / 0.7 | No P2P writes configured |
| `DevDaxL1ManagerConfig.shared` added | Nested `orchestrator`, `region_id`, `client_id`, `rpc_timeout_seconds` (5); requires `noop` eviction; no shared Device-DAX configured |
| New `SHADOW` L1 type | Keys `type`, `tag`, `segment`, `read_ttl_seconds`, `write_ttl_seconds`; no owned memory, cannot be first; no shadow tier configured |
| Prefetch `retain` becomes a deprecated alias of `default`; `default` keeps loaded keys in L1 | No L2 configured; pool sizing and eviction margins are unchanged |
| vLLM `ExtraConfigDefault.hash_algorithm` removed | Not rendered; the server owns hashing |

The optional backends were read, not enabled. Their additional 0.5.8 configuration
keys are `Hf3fsL2AdapterConfig.shard_dirs` (false);
`ValkeyL2AdapterConfig.transport` (`tcp`, with new `rdma` and `blob-tcp` choices),
`rdma_provider` (`efa-direct`) and `rdma_interface` (optional, normalized to
`rdma_interfaces`); and `P2PL2AdapterConfig.write_enabled`,
`store_timeout_s`, `write_l1_usage_threshold` (false, 10 seconds, 0.7).
Aerospike's empty `namespace` / `set_name` now fall through to their existing
environment defaults; RESP `host` / `port` may come from their existing environment
variables. Filesystem, raw-block, GDS, Device-DAX, network, peer and remote L2 tiers
remain outside CapyCTL's RAM-only envelope. The in-process tree and its
`lmcache_controller` console script were removed into a separate upstream package;
CapyCTL does not use that tree, its legacy configuration keys or its connector.

Environment reads were compared across the package, including names held in
constants. From 0.5.6 to 0.5.7 the additions are `LMCACHE_MP_HOST`,
`LMCACHE_MP_PORT`, `LMCACHE_EXTRA_CONFIG` (client overrides),
`LMCACHE_API_KEY`, `LMCACHE_API_KEY_FILE` (request authentication),
`GRPC_PYTHON_CENSUS_EXPORT_BATCH_INTERVAL_SECS` (gRPC metrics),
`LMCACHE_JUDGE_API_KEY` (quality tooling), and `NEURON_RT_NUM_CORES`,
`NEURON_RT_VISIBLE_CORES` (Neuron detection). None is passed by CapyCTL.
From 0.5.7 to 0.5.8 the sole added environment read is
`LMCACHE_ROCM_HOST_EVENT_WAIT` (also accepts true-like values); the removed reads
are `LMCACHE_FORCE_SKIP_SAVE`, `LMCACHE_GPU_STAGING_BUFFER_BYTES`,
`LMCACHE_OFFLOAD_RPC_PORT`, `MOONCAKE_CONFIG_PATH`, `MOONCAKE_STORAGE_ROOT_DIR`
and `PROMETHEUS_MULTIPROC_DIR`, with the removed in-process functionality.
`LMCACHE_CONFIG_FILE` remains supported by the MP client loader. No new override
escapes the reserved prefix or the allowlisted child environment.

### Identity, salt and source recognition

0.5.8 retains 0.5.7's immutable `ObjectKeyIdentity`, flat construction and
replacement semantics, and `ObjectKey.cache_salt` getter. It adds immutable,
sorted `lmcache.tag.*` request matching dimensions, separate from the salt;
CapyCTL does not supply them. Both `ipc_key_to_object_keys` and the grouped
`ipc_key_to_grouped_object_keys` copy the IPC salt into every `ObjectKey`.
The canonical `IPCCacheServerKey` and its salt-preserving `from_token_ids`
factory move to
[`v1/common/custom_types.py`](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/common/custom_types.py);
the old `v1/multiprocess/custom_types.py` retains only `BlockAllocationRecord`.
The checker follows the server's canonical import and validates that source,
not the compatibility stub. The relocated 0.5.8 shape requires both conversions
to be present and preserve the salt. A missing canonical file, a dropped factory salt,
a broken identity getter or constructor, or a dropped grouped salt fails closed.

The [vLLM MP connector](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/integration/vllm/lmcache_mp_connector.py)
and [metadata](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/integration/vllm/lmcache_mp_metadata.py)
still take `request.cache_salt`. SGLang's
[unified connector](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/integration/sglang/unified_lmcache_mp_connector.py)
still passes `operation.cache_salt` through `from_token_ids`.
`build_cache_salt` still returns the supplied salt without an extra key, or a
SHA-256 of salt, NUL separator and extra key when one is present; this is not a
new 0.5.8 salt path. Salt length and forbidden-character invariants are unchanged.
The version gate remains the 0.5.6 security floor within 0.5.x, with explicit
0.5.8 tests; registration still records the exact version and package digest.
No drift or sleep guard is bypassed. Tagged-source fixtures cover 0.5.8 with both
engines and transfer modes, canonical-file refusal and salt-loss mutations.

### Sleep, storage lifetime and telemetry

0.5.8 does not rescue vLLM 0.33.0 sleep. Its scheduler adapter's `reset_cache`
still sends a non-forced `CLEAR` to each server, which clears idle external
objects; preserving locked in-flight objects is not preserving the cache.
`deep` and `host_backed` remain refused as `sleep_clears_cache`, while
`restart_only` does not call sleep. Stable
[vLLM 0.34.0](https://github.com/vllm-project/vllm/blob/v0.34.0/vllm/v1/engine/core.py)
retains the recognized query-to-scheduler `reset_connector=false` chain and
pending-store drain. SGLang 0.5.23 retains its recognized release/reset path:
complete stores and loads, end sessions and reset local flow state, without
calling `clear`. The 0.5.8 connector's `end_all_sessions` sends session-end RPCs,
not `CLEAR`. Thus neither preserving arm changes. The unchanged-weight wake
invariant, key guard, loopback checks and uncertified-table policy still apply.

No named L1 transfer pool is rendered. The eager CUDA DRAM pool remains an
anonymous pinned allocation in this mode. Optional named pools use
`lmcache_l1_pool_`. CPU KV IPC names are **not new in 0.5.8**: the tagged
[`0.5.6`](https://github.com/LMCache/LMCache/blob/v0.5.6/lmcache/v1/platform/devices/cpu/shm.py),
[`0.5.7`](https://github.com/LMCache/LMCache/blob/v0.5.7/lmcache/v1/platform/devices/cpu/shm.py)
and [`0.5.8`](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/platform/devices/cpu/shm.py)
CPU wrappers all construct `/lmcache_kv_<pid>_<counter>` using the creator's
PID and a per-process counter starting at zero. These appear as
`/dev/shm/lmcache_kv_<pid>_<counter>`, not `cuda.shm` or `torch_` names.
Finalizers unmap/unlink them; the POSIX helpers also register `atexit`
cleanup. A killed process cannot run those handlers. The helpers create
segments with mode 0600; 0.5.8 relocates them from `v1/multiprocess/posix_shm.py`
to [`v1/platform/posix_shm.py`](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/platform/posix_shm.py).

0.5.8 introduces an FD channel for LMCache-driven transfer:
[`v1/platform/fd_channel.py`](https://github.com/LMCache/LMCache/blob/v0.5.8/lmcache/v1/platform/fd_channel.py).
Its `/dev/shm/lmcache_fd_<request-port>.sock` is mode 0666 and has no peer
authentication. A connection delivers one FD through `SCM_RIGHTS` with a
16-byte export ID; the reply is an acknowledgement, not a returned FD.
Registrations claim delivered FDs by export ID. This deliver-only channel
does not itself establish a capability to read cached KV. Export IDs are
lookup keys, not authenticated identities: a sender knowing an ID can replace
its pending FD (closing the previous one). Open connections consume sockets
and threads, and unclaimed deliveries consume FDs and table entries until
disconnect or shutdown, providing local denial-of-service surfaces. Normal
close unlinks the socket; a forced stop can leave it behind. On machines with
untrusted local users, disable LMCache-driven mode or, preferably, LMCache
entirely; engine-driven mode avoids this channel but does not authenticate
LMCache's loopback APIs. No upstream runtime hardening is implemented here.

Cleanup requires ownership proof, not a matching prefix. A CPU segment must
be a regular file with the exact `lmcache_kv_<pid>_<counter>` form, owned by
the launch UID, and its PID must be a recorded process-group member verified
gone before removal. An FD socket must be a socket owned by that UID at the
exact path derived from the instance's allocated LMCache **request** port,
with no alive process owning it. Missing or ambiguous ownership/liveness
evidence leaves the artifact untouched. Never delete by pattern alone, follow
a symlink, or delete another instance's resources. Stop qualification must
inspect both artifact types after normal and forced stops.
The request-port association is retained in the launching role's memory across
process-tools instances. If that role restarts and loses the association,
socket cleanup fails closed rather than inferring ownership from its name.
No disk KV, trace file, Device-DAX region or L2 storage is selected by the command.
The private SGLang YAML and engine/server logs remain CapyCTL-owned files.

0.5.8 keeps the typed MessagePack tensor envelope introduced in 0.5.7, including
shape, dtype, tensor-count and byte-length checks; helpers move to
`v1/client/transfer_context/tensor_wire.py`. Unlike 0.5.6's inline pickle path,
this path does not unpickle arbitrary tensor payloads. This is not authentication
or a safe multi-user boundary: a local caller can still read or clear KV and
choose any salt. Disable LMCache on an untrusted multi-user machine.

Usage reporting still honors exact `LMCACHE_TRACK_USAGE=false` and true-like
`DO_NOT_TRACK`; URL and interval overrides are unchanged. CapyCTL always disables
LMCache usage reporting in both processes. Local Prometheus `/metrics` is distinct
from reporting; OTel tracing, token traces and binary operation traces are not
enabled. `LMCACHE_REQUEST_TELEMETRY_TYPE` still defaults to `noop`; no endpoint
override is inherited. Existing status, cache-capacity and metrics observations
remain subject to live evidence; new matching tags and grouped rank accounting
do not establish hit correctness.

The consumed HTTP routes remain `GET /status` and `GET /metrics`; the former's
implementation is unchanged. The consumed OTel instruments retain their names:
`lmcache_mp.l1_memory_usage_bytes`, `lmcache_mp.l1_usage_ratio`,
`lmcache_mp.inflight_load_memory_usage_bytes`, `lmcache_mp.l2_usage_bytes`,
`lmcache_mp.l1_allocation_failure`, `lmcache_mp.lookup_requested` and
`lmcache_mp.lookup_hit`. CapyCTL continues to accept the Prometheus-normalized
names and known unit suffixes, summing labels without retaining them.
`POST /metrics/reset` remains a compatibility no-op; qualification must compare
counter deltas, not assume that endpoint reset cumulative instruments.
The pinned CPU `_staging_pool` remains in `v1/client/async_engine_driven.py`:
0.5.8 is not evidence that the earlier parked-host-RSS failure is fixed.

### Dependency and installation conclusion

The [published package metadata](https://pypi.org/pypi/lmcache/0.5.8/json)
requires Python `>=3.10,<3.15` and confirms the dependency bounds below.
The CUDA build profile is unchanged from 0.5.7: `BUILD_WITH_CUDA` selects it,
`LMCACHE_CUDA_MAJOR` chooses 12 or 13 (default 13), `ENABLE_CXX11_ABI` selects
the C++ ABI, and `MAX_JOBS`, `NVCC_THREADS` and `TORCH_CUDA_ARCH_LIST` control
compilation. Match the installed torch ABI and GPU architecture; these are
build-time controls, never inherited serving overrides. No new CUDA build
environment variable is introduced by 0.5.8. Its optional MUSA, ROCm and SYCL
profile changes do not make those engines or devices qualified here.

[0.5.8 requirements](https://github.com/LMCache/LMCache/blob/v0.5.8/requirements/common.txt)
retain **`opentelemetry-api >=1.20.0, <=1.40.0`**,
`opentelemetry-sdk >=1.20.0`, `opentelemetry-exporter-otlp >=1.20.0`,
`opentelemetry-exporter-prometheus >=0.50b0, <=0.61b0`, and
`prometheus_client >=0.18.0, <=0.24.1`. These are also 0.5.7's bounds.
They conflict with vLLM 0.34.0's `opentelemetry-api >=1.45.1` requirement:
a normal resolver cannot install that pair. Owner decision 2026-12-01:
qualify vLLM 0.34.0 without LMCache, and pair LMCache 0.5.8 only with
vLLM 0.33.0 and SGLang 0.5.23. The historical test-only dependency
exception is not approved for these release targets. Do not downgrade
vLLM's dependencies or relax LMCache's metadata.

The [0.5.8 build declaration](https://github.com/LMCache/LMCache/blob/v0.5.8/pyproject.toml)
pins **torch 2.14.0**, as does the inspected 0.5.7 tag; this corrects the
2.13.0 statement in the earlier audit above. The 0.5.6 tag pins 2.13.0.
Runtime `torch` remains unpinned, which does not promise C++ ABI compatibility.
Stock CUDA wheels target CUDA 13.0 and C++11 ABI. Build separately against each
engine's installed torch (vLLM 0.33.0: 2.14.0; SGLang 0.5.23: 2.14.1), never
replace the engine's torch to suit a wheel. A source build without isolation needs
the matching CUDA toolkit and host C++ compiler,
`ninja`, `packaging >=24.2`, `setuptools >=77.0.3,<81.0.0`,
`setuptools_scm >=8`, `grpcio==1.78.0`, `grpcio-tools==1.78.0` and `wheel`.
Runtime also declares `grpcio>=1.78.0`, Linux `grpcio-observability==1.78.0`,
`protobuf>=6.31.1,<7`, and numpy <=2.2.6 below Python 3.14 (uncapped above).
No build or installation was performed by this audit.

### Evidence still owed for 0.5.8

- **LC13:** per engine and allowed model type, real 32k store, sleep/wake hit and
  identical answer versus off; A/B/no-salt isolation; park-during-store race;
  actual rendered preserving query or SGLang release path, unchanged checkpoint,
  zero engine-driven held KV, listener and server identity checks, original
  parked-memory and wake-time bounds. Verify `auto` without a table row reports
  `park_unqualified` while `required` runs a preserving installation uncertified.
  vLLM 0.33.0 is a prompt guard-refusal row, not a cache-preserving qualification row.
- **LC14:** all 15 original alternating-prompt cycles, correct hits and answers,
  stable GPU and resident memory, no held KV or unexplained charge increases,
  and no leaked owned shared memory or FD sockets after stop, restart and forced
  termination; another instance's resources survive cleanup.
- **LC15:** enrolled-host LC13 park/wake/hit and wake canary, plus prompt
  required-LMCache refusal and authenticated-session continuity for the refused
  vLLM 0.33.0 combination.
- **LC16:** cold, evicted and after-park TTFT at 8k/16k/32k versus off and the
  earlier LMCache-driven baseline, both process footprints and all original
  cost bounds; only if those fail, measure the explicitly sized SHM variant.
- **LC17:** the original 8 GiB/32k and 4 GiB/8k derived pools, whole-context
  retention with the intervening 4k prompt, 12 GiB cap and warning, raised
  24 GiB host limit, 3 GiB remainder and no-room fallback, stated pool unchanged,
  capacity/status agreement and correct eviction watermark/ratio behavior; a
  15 GiB eager pool must answer `/status` within the start bound.

The unchanged bounds are explicit: whole 256-token chunks hit after wake; no
LMCache-attributable `wake_mismatch` or `wake_uncertain` in 15 cycles; parked
footprint within 1 GiB of off plus pool and measured server overhead; server GPU
growth at most 256 MiB; every reading covered by the charge; wake and cold TTFT
within 10% of off; first 32k post-wake TTFT at most one quarter of off.

Run preserving LC13–LC16 and LC17 with LMCache 0.5.8 on SGLang 0.5.23,
on unified-memory and discrete `host_backed` machines, LC15 with enrollment.
vLLM 0.33.0 retains its complete destructive-sleep guard/refusal protocol.
The preserving vLLM arms remain blocked, not passed or substituted: 0.33.0
clears the cache and 0.34.0 has incompatible dependencies. Qualify vLLM
0.34.0 separately without LMCache. Record exact LMCache/engine/torch/build
and dependency fingerprints. LC18 remains separately required before the
restart-only transfer cutover; no audit or CPU test changes that gate.

## Amendment A5 of 2026-12-08: LMCache 0.6.0rc1 source audit

This is a source audit, not a live result. CPU and Fake-engine tests are not
qualification. No verified or certified row is added. The compared release tags
are [0.5.8](https://github.com/LMCache/LMCache/tree/v0.5.8)
(`651617efcd556edf27387b646997869a2805fad2`) and
[0.6.0rc1](https://github.com/LMCache/LMCache/tree/v0.6.0rc1)
(`521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e`, owner-approved 2026-12-08 for
admitting `0.6.x` including `0.6.0rc1`). Source was read as data; no upstream
package was installed, imported or executed.

### OpenTelemetry dependency fix and wheel ABI

0.6.0rc1 removes the `opentelemetry-api <= 1.40.0` cap from
`requirements/common.txt`: it now declares `opentelemetry-api >= 1.20.0`,
`opentelemetry-sdk >= 1.20.0`, `opentelemetry-exporter-otlp >= 1.20.0`, and
`opentelemetry-exporter-prometheus >= 0.50b0`. Every runtime dependency
intersects cleanly with both vLLM 0.34.0 and vLLM 0.35.0 (`torch == 2.14.0`,
`transformers >= 5.16.1, < 5.26.0`, `huggingface_hub >= 2.0.0`,
`prometheus_client >= 0.18.0, <= 0.24.1`, `protobuf >= 6.33.5, < 7`,
`numpy <= 2.2.6` below Python 3.14 matching `numba == 0.65.0`'s `< 2.5`,
`setuptools >= 78.1.1, < 81.0.0`, and `pyzmq >= 25.0.0`).

PyPI and GitHub Releases publish `x86_64` and `aarch64` wheels for Python
3.10–3.14 built against `torch == 2.14.0` on CUDA 13.0 (`cu130`). That matches
vLLM 0.34.0 (`cu130`) directly; for vLLM 0.35.0 (whose default wheels moved to
CUDA 13.2, `cu132`, same `torch == 2.14.0` and CUDA 13 major ABI), confirm
native ops live or build LMCache from source with `--no-build-isolation`
against vLLM's installed `torch` if any ABI mismatch appears. Never replace
the engine's `torch` to fit a wheel.

### Configuration, security, salt and cleanup deltas

- **CLI & config:** `lmcache/v1/distributed/config.py`,
  `lmcache/v1/mp_observability/config.py`, and `ExtraConfigDefault` in
  `lmcache/integration/vllm/vllm_multi_process_adapter.py` have no added or
  removed fields. `lmcache/v1/multiprocess/config.py` adds `--http-access-log`
  and `--http-log-level` (passed to uvicorn in `http_server.py`) and removes
  `--rocm-host-event-wait`. CapyCTL's closed engine config files remain
  unchanged. (Corrected by Amendment A6: `--transport` now offers `grpc`
  alone, so the server argument vector does change.)
- **HTTP server:** `http_server.py` adds `ReconfigureInstanceMiddleware`
  (`lmcache/v1/multiprocess/http_reconfigure.py`), scoped strictly to
  `/reconfigure/*` for worker-incarnation checking. Loopback-only binding,
  `/healthcheck`, `/metrics` (`lmcache_mp_event_bus_dropped_events`), and
  `usage_context.py` (`LMCACHE_TRACK_USAGE=false`, `DO_NOT_TRACK=1`) are
  unchanged.
- **Salt & connectors:** `v1/common/custom_types.py` (`IPCCacheServerKey`),
  `v1/distributed/api.py` (`ObjectKeyIdentity`, `ObjectKey`,
  `ipc_key_to_object_keys`, `ipc_key_to_grouped_object_keys`), vLLM's
  `LMCacheMPConnector` / `LMCacheMPRequestMetadata` / `ExtraConfigDefault`, and
  SGLang's `UnifiedLMCacheMPConnector` retain every shape CapyCTL checks.
- **Cleanup surfaces:** `lmcache/v1/platform/fd_channel.py`
  (`lmcache_fd_<port>.sock`) and `lmcache/v1/platform/devices/cpu/shm.py`
  (`lmcache_kv_<pid>_<n>`) keep the exact socket and CPU SHM naming cleaned by
  `crates/capyctl-launchers/src/launch_shm.rs`.

### Version gate and remaining live evidence

`lmcache_version_supported` in `crates/capyctl-config/src/lmcache.rs` now
admits `0.5.6+` (`0.5.x`) and `0.6.x` (including `0.6.0rc1`, parsed as
`(0, 6, 0)`), while continuing to refuse releases below `0.5.6` and untested
minor lines (`0.7.x`, `1.x`). Tagged `lmcache-0.6.0rc1` fixtures cover both
vLLM 0.35.0 and SGLang 0.5.23 across `LmcacheDriven` (`restart_only`) and
`EngineDriven` (`deep` / `host_backed`) modes, plus salt-loss mutations.

The preserving vLLM 0.34.0 / 0.35.0 + LMCache 0.6.0rc1 arms are now
dependency-unblocked for live qualification (`lmcache: auto` enables
`restart_only` and reports `park_unqualified` for parking until live LC13–LC17
rows qualify a tuple; `lmcache: required` runs uncertified with parking on the
recognized preserving sleep chain). All live evidence listed in Amendment A4
(LC13–LC18) remains owed before any certified row is added.

## Amendment A6 of 2026-12-09: LMCache 0.6.x speaks gRPC; first live rows

Amendment A5 admitted LMCache 0.6.x from a source audit that missed one
change: 0.6.0rc1's `lmcache/v1/multiprocess/config.py` declares `--transport`
with the single choice `grpc`. CapyCTL rendered `--transport zmq` for every
server, so every 0.6.x launch failed at server start with
`lmcache_unavailable:server_start_failed` (found live on 2026-12-09; CapyCTL
0.3.0 has this fault). A5's statement that the fixed server argument vector
is unchanged is wrong for `--transport`.

### What changes

- **Transport by release line.** `server_transport` in
  `crates/capyctl-config/src/lmcache.rs` gives `zmq` for 0.5.x (the rendered
  bytes are unchanged) and `grpc` for 0.6.x. The server plan carries it from
  the registered LMCache version; a version with no transport is never
  started.
- **Checked before launch.** The source-shape check, which runs when engines
  are listed and at launch admission (`engine add` only measures and records
  the profile), requires the installed `--transport` choices to contain the
  transport CapyCTL will render, so an installation it cannot start is
  refused before its server starts. It also refuses an installed LMCache
  whose line differs from the registered one (0.5.x against 0.6.x in either
  direction), whatever the drift policy: the installed connector would not
  speak the rendered transport.
  The check reads the declaration statically, from the file's tokens: the
  one `add_argument` call that names the flag and its literal `choices`. It
  does not evaluate the code, so a declaration it cannot show runs reads as
  undeclared and fails closed (#464): one nested under `if`, `try`, `with`
  or a loop, or one that is not a whole statement of its function body.
  More than one declaration, or choices that are not plain literals, also
  read as undeclared. It guards against a release CapyCTL cannot start, not
  against an edited installation.
- **Legacy IPC stated for vLLM.** A 0.6.x connector reports that it exports
  the KV cache by file descriptor unless `lmcache.mp.use_vmm_api` is stated
  false, and vLLM 0.35.0 then requires its extensible KV cache, which it
  refuses beside an explicit KV size (`kv_cache_memory_bytes`). When a launch
  states explicit KV bytes, CapyCTL adds `"lmcache.mp.use_vmm_api": false` to
  the gRPC line's connector configuration. A fraction-only launch states no
  KV bytes and keeps LMCache's default, so vLLM's extensible KV cache stays
  available; that path has no live row.
- **Listeners (0.6.0rc1 source).** With CapyCTL's arguments the server opens
  the gRPC request port and the HTTP port, both on `127.0.0.1` only. It
  starts no separate metrics listener, no coordinator or peer listener, and
  registers no gRPC reflection. As with ZMQ, the request port is
  unauthenticated on loopback. 0.6.x adds `--api-key-file`, which CapyCTL
  does not use; whether to use it is an open owner decision.

### Live rows on 2026-12-09

One discrete-GPU machine (NVIDIA GeForce RTX 4090 Laptop GPU, 16 GiB, 64 GiB
RAM), vLLM 0.35.0 with LMCache 0.6.0rc1, Qwen3-4B, `host_backed`, on a build
of this change. Owner decision 2026-12-09: the rows ran with a KV grant below
the 5 GiB of §2, because the 8.0 GB checkpoint, 5 GiB of KV, the 1.25 GiB
CUDA allowance and LMCache's 512 MiB device allowance need 15.0 GiB of a card
whose limit is 14.7 GiB. The grant was 4,800 MiB; vLLM needs 4.5 GiB for one
32,768-token context. The host also stated its system limits
(`managed_limit` 41 GiB, `free_reserve` 8 GiB, `parked_limit` 28 GiB,
`host_kv_limit` 16 GiB), since the derived ones refuse this start and this
park (see below).

LC13 ran to its verdict and **failed**:

- Correct: every answer matched the LMCache-off reference; each of five
  wakes hit all 32,000 tokens of the stored prompt; a salted prompt did not
  hit another salt's entry; wake took 2.13 s against 2.11 s without LMCache.
- Failed, time: first token after a wake with a 32,000-token hit took
  33.6 s, against 7.7 s without LMCache (4.35 times; the bound is 0.25
  times). The first park of the LMCache deployment took 28 s, against 3 s.
- Failed, memory: the server's resident memory reached 9.31 GiB against a
  charge of 9.25 GiB (pool and overhead), and the parked engine held
  13.6 GiB at its first park and 19.8 GiB by its fifth, against 11.5 GiB
  without LMCache, beyond the row's bound.

The combination is recorded in `RECORDED_FAILURES`. `QUALIFIED_PARKING`
stays empty. LC14, LC15 and LC16 were not run to a verdict. No SGLang arm,
no `deep` row on unified memory and no `restart_only` row (LC18) has run on
0.6.x. CPU and Fake-engine tests are not qualification.

### Found on the way, not changed here

- An unmeasured first start that reserves its whole host cannot be admitted
  with LMCache on: the LMCache charge is added on top of the whole managed
  limit.
- The derived `parked_limit` (a quarter of host memory) cannot hold one
  `host_backed` 8 GB checkpoint with the default pool on a 64 GiB host, and
  the refusal (`resource category limit exceeded`) names no domain, need or
  limit.
- A card-limit refusal does not say that LMCache's device allowance is part
  of the need.
- A deployment whose KV grant cannot hold one context of its
  `context_length` is accepted and fails in the engine.
