# ADR 0029 — llama.cpp (`llama-server`) as the fourth engine

**Status:** Accepted (owner decision 2026-10-09: restart-only, single model, for v1).
Sections 2 to 12 are the recommended defaults adopted with that decision; each
records the alternatives considered. Nothing is implemented yet.
**Amends:** `SPEC.md` §1 (R01, supported engines) and §9.4 (later backends), and
ADR 0018 §1 (a bare-binary installation: detection, version check, fingerprint).
SPEC §20 gains T42 (llama.cpp conformance) with the first tests (plan slice L1).
**Related:** ADR 0008 (installations and fingerprints), ADR 0012 (deep parking and its
protections), ADR 0014 (§3 reserved settings, §5 memory request, §6 extra arguments,
§7 checkpoint identity, §8 sensitive options, A1, A6, A7, A18), ADR 0017 (version
skew), ADR 0018 (registration), ADR 0019 (discrete GPUs), ADR 0023 (TensorFold, the
landing shape this follows), ADR 0024 (parsers by model family), ADR 0028 (multi-node
groups). Design: `docs/specs/2026-10-09-llamacpp-engine-design.md`. Plan:
`docs/plans/2026-10-09-llamacpp-engine.md`.

## Context

llama.cpp (MIT) serves GGUF checkpoints through `llama-server`, a single C++ binary
built with CMake, with an OpenAI-compatible API. It moved to semantic releases:
v0.6.0 was published on 2026-10-05 (tag `v0.6.0`, commit `d812350`; ggml v0.26.0).
Home users run it by hand on discrete GPUs and on GB10-class unified-memory machines.

What the v0.6.0 sources say (read at the tag; a CPU build of the tag was used only to
read `--help` and `--version`; nothing ran on a GPU):

- `GET /health` answers 503 `Loading model` until the model is loaded, then 200
  `{"status":"ok"}`, and needs no API key.
- The only unload is `--sleep-idle-seconds` (off by default), an engine-local idle
  timer: the model and KV leave memory after N idle seconds and the next task reloads
  them (a failed reload aborts the process). `/health`, `/props`, `/models` and
  `/metrics` neither wake it nor reset the timer; `/slots` wakes it. A single-model
  server has no on-demand sleep or wake. Router mode (`llama-server` started without a
  model) can unload a model on request, by running each model as a child server.
- Unset options are filled from `/etc/llama.cpp/config.ini`, then
  `$XDG_CONFIG_HOME/llama.cpp/config.ini` (default `~/.config/llama.cpp`), then
  `LLAMA_ARG_*` environment variables (and `LLAMA_API_KEY`), before the command line.
- The parser takes exact names only (no abbreviation), replaces `_` with `-` in `--`
  options, refuses `--name=value`, and keeps the last of a repeated option with a
  warning. Every option has a `--` long form; several have more than one.
- `-c` is the KV pool of all slots together: without a unified KV cache each of the
  `-np` slots gets `-c / -np` tokens, rounded up to 256. Left unset, `-c` is the
  model's training context, `-np` is `auto` (4 slots, unified KV), `--fit` (on by
  default) shrinks unset settings to the free device memory, `-ngl` is `auto`, and
  `--cache-ram` keeps up to 8192 MiB of idle prompt caches in host RAM.
- `--metrics` is off by default; `/slots` is on; the web UI is on; CORS allows any
  origin with credentials.
- Chat responses carry `usage` (with `prompt_tokens_details.cached_tokens`) and a
  `timings` object (`prompt_ms`, `predicted_per_second`, `cache_n`, ...); a stream
  with `stream_options.include_usage` ends with an empty-`choices` usage chunk that
  also carries `timings`.
- `cache_salt` is not read.
- A Linux build links `libllama`, `libggml*`, `libmtmd`, `libllama-common` and
  `libllama-server-impl` as shared libraries through its RUNPATH. `--version` prints
  `version: 0.6.0 (build N, commit H)` on standard error; a build configured without
  `-DLLAMA_BUILD_IS_DEV=OFF` reports `0.6.0-dev`, and N counts the commits in the
  clone (a shallow clone reports 1).

## Decision

### 1. Scope: one model, restart-only

`llamacpp` joins `vllm`, `sglang` and `tensorfold` in every closed engine set. A
deployment runs one `llama-server` process serving one GGUF model. Its residency is
`restart_only`; `deep` or `host_backed` fails resolution with `capability_missing`.
Parking is the restart-only release and waking is a fresh launch of the same pinned
effective contract (§10). Multi-rank groups (ADR 0028) are out of scope.

*Alternatives:* hold llama.cpp until it can deep-park (nothing to adopt upstream
today, see the outlook); adopt router mode for its on-demand unload (rejected in §7).
SPEC §9.4 lets a later backend begin with an approved restart-only profile, and ADR
0023 shows the shape.

### 2. Registration: a bare binary

The installation is a `llama-server` executable, not a Python environment.

- **Detect** finds an executable regular file named `llama-server` in `PATH`
  entries, the build directories `~/llama.cpp/build/bin` and
  `~/llama.cpp/build*/bin`, `/opt/*/bin`, `/usr/local/bin` and every `--path`, with
  ADR 0018 §1's bounds; it follows no symlink out of the root and executes nothing.
  It reads the version from a sibling `libllama.so.<major>.<minor>.<patch>` file name
  when there is one (a shared build), and otherwise lists the version as unknown
  until `add`.
- **Add** takes the binary, a directory holding it, or (since 2026-12-10) the install
  prefix above its `bin` when that prefix is not a Python environment, resolves it
  lexically, and runs
  the bounded version check (ADR 0018 §1: 60 s, 4 KiB, cleared environment, own
  process group) reading **standard error**, where `llama-server --version` writes.
  It parses `version: <v> (build <n>, commit <h>)`. The profile's
  `build_fingerprint` is `<v>+<h>` (for example `0.6.0+d812350`); the build number is
  not part of it, since it counts the commits in the clone.
- **Fingerprint** (ADR 0008): the installation digest is the canonical manifest over
  the binary and every `lib*.so*` regular file in its directory, and in `<prefix>/lib`
  when the binary is `<prefix>/bin/llama-server` (the CMake install layout). That
  covers llama.cpp's own libraries, the backends a `GGML_BACKEND_DL` build loads from
  its directory, and CUDA runtime libraries unpacked beside a prebuilt binary. System
  libraries outside the installation are not covered, as for the other engines. A
  digest of the binary alone would miss a rebuilt `libggml-cuda`.
- **Verified set:** `(llamacpp, "0.6.0")` once the live rows pass (§3). A build counts
  as 0.6.0 when it reports `0.6.0`, or `0.6.0-dev` with the tag's commit `d812350`
  (a build of the tag configured without `-DLLAMA_BUILD_IS_DEV=OFF`). Anything else
  lists as `custom` (ADR 0017).
- **Deep park:** llama.cpp has no deep-park capability, so the profile is written
  `security.deep_park: disabled` and `--deep-park enabled` is refused
  `capability_missing`. Nothing compiles at run time, so there is no toolchain check.
- **Hidden configuration:** `add` refuses an installation on a machine that has
  `/etc/llama.cpp/config.ini` (`engine_unsupported`, naming the file and saying it
  would set options CapyCTL cannot see), and every launch checks again (§6).
- **The role's own engine:** `local_engine.llamacpp`, `--llamacpp-bin`,
  `CAPYCTL_LLAMACPP_BIN`, with the shared precedence; the profile is `local`, or
  `local-llamacpp` beside another engine. The default `engine add` profile name is
  `llamacpp`.

*Alternatives:* a digest over the binary plus its build info (misses the shared
libraries, and the build info is self-reported); requiring a static build
(`-DBUILD_SHARED_LIBS=OFF`), which would refuse llama.cpp's default build; executing
`llama-server` during detection (ADR 0018 forbids it).

### 3. Qualification order

Live qualification runs first on a maintainer's discrete-GPU machine, with a v0.6.0
build in the home directory (AGENTS.md allows engine builds there, with no driver,
CUDA or system-package change). A build on a lab host follows only after the owner
approves it, and is then added to the AGENTS.md list of approved engine environments.
The discrete-GPU rows qualify function; a GB10 row qualifies unified-memory sizing.
Until a row passes on a host class, that class runs llama.cpp unqualified and the
engines guide says so. CPU and Fake-engine tests are not qualification.

*Alternatives:* build on a lab host first (needs an approval that is not yet given and
risks the shared hosts for a first contact); qualify on one host class only (GB10's
memory behavior differs from a discrete GPU's). The binary may be a source build of
the tag or llama.cpp's prebuilt Ubuntu CUDA 13.4 build of the same commit (nightly
`b11429`, x86-64 and arm64): it needs no compiler, and on a lab host it needs the same
approval. The live rows record which one ran.

### 4. Listener and key

The engine listens on `127.0.0.1` at its private port and has no engine key, as
TensorFold. CapyCTL owns authentication at its ingress, and the routed path is the
only network path to the engine. `--api-key` and `--api-key-file` are reserved and the
closed environment never carries `LLAMA_API_KEY`. CapyCTL renders
`--cors-origins localhost` and `--no-cors-credentials`, so a web page in a browser on
the same machine cannot read the engine's answers (llama.cpp's default echoes any
origin with credentials), and `--no-webui`.

*Alternatives:* a per-launch `--api-key` (defense in depth, but every route except
`/health` would then need the key, including the `/metrics` and `/slots` reads the
host makes, and no deep-park control path requires the ADR 0012 key guard). This is
revisited with any park facility, when the ADR 0012 protections become mandatory.

### 5. Context, slots and memory settings CapyCTL renders

`context_length` is required: it is each request's window. `max_concurrent_requests`
is the slot count, 4 when undeclared (`LLAMACPP_DEFAULT_PARALLEL`, llama-server's own
automatic count). CapyCTL renders

```
-c <pad256(context_length) × slots> -np <slots> --no-kv-unified
```

so each slot gets exactly the declared window (llama.cpp rounds it up to a multiple of
256) and the whole KV cache is allocated at start. A `context_length` above the GGUF's
`<arch>.context_length` is refused at resolution: llama.cpp caps each slot at the
training context while still allocating the larger cache. CapyCTL also renders
`-ngl <n>` (`engine_config.llamacpp.n_gpu_layers`, an integer or `all`, default
`all`), `-ctk <t> -ctv <t>` (`kv_cache_dtype`, one of llama.cpp's cache types `f32`,
`f16`, `bf16`, `q8_0`, `q4_0`, `q4_1`, `iq4_nl`, `q5_0`, `q5_1`, default `f16`),
`--fit off`, `--cache-ram 0` (SPEC §12: no engine-owned host cache until designed),
`--no-context-shift`, `--metrics`, `--slots` and `--offline`. The common fields
llama.cpp has no flag for (`dtype`, `quantization`, `cuda_graphs`,
`trust_remote_code`, `language_model_only`) are refused on a llama.cpp profile;
quantization is in the GGUF file.

*Alternatives:* `-c <context_length>` alone (what a hand-written command usually
does: each of N slots would get 1/N of the window); a unified pool of
`context_length` shared by all slots (smaller, but concurrent long requests compete
for it and an admitted request can fail when it fills, with context shift off); a
unified pool of `context_length × slots` capped per slot by `--kv-unified-per-slot`
(same memory as the chosen layout, more prefix sharing; a candidate once a live row
compares the two). For the default slot count: 1 (least memory, no concurrency), 8
(TensorFold's; here every slot's cache is allocated at start, so 8 doubles the KV of
4), `auto` (it also switches the KV layout).

### 6. Reserved, sensitive and ordinary options

Reserved options are refused in `extra_args` and host-fixed arguments at deploy time
and again when the command is rendered. The check compares exact names after
replacing `_` with `-`, as llama.cpp's parser does, and covers every long alias and
negative form (for example `--gpu-layers` and `--n-gpu-layers`, `--ui` and `--webui`,
`--slots` and `--no-slots`). Short options are already refused in extra and
host-fixed arguments (ADR 0014 §6), and for llama.cpp so is a `--name=value`
spelling, which llama.cpp itself rejects.

- **Reserved, rendered by CapyCTL:** `--host`, `--port`, `--model`, `--alias`,
  `--ctx-size`, `--parallel`, `--kv-unified`/`--no-kv-unified`,
  `--kv-unified-per-slot`, `--gpu-layers` (all spellings), `--cache-type-k`,
  `--cache-type-v`, `--fit`, `--fit-target`, `--fit-ctx`, `--cache-ram`,
  `--context-shift`/`--no-context-shift`, `--metrics`, `--slots`/`--no-slots`,
  `--offline`, the web UI switches, `--cors-origins`, `--cors-methods`,
  `--cors-headers`, `--cors-credentials`/`--no-cors-credentials`, `--mmproj`.
- **Reserved, never rendered:** `--api-key`, `--api-key-file`,
  `--sleep-idle-seconds`, `--models-dir`, `--models-preset`, `--models-max`,
  `--models-autoload`/`--no-models-autoload`, `--rpc`, `--slot-save-path`,
  `--cache-idle-slots`, `--props`, `--reuse-port`, `--path`, `--api-prefix`,
  `--ssl-key-file`, `--ssl-cert-file`, `--log-file`, `--log-prompts-dir`, the
  verbosity options (request logging stays off, SPEC §13.3), the model sources
  `--hf-repo`, `--hf-file`, `--hf-token`, `--model-url`, `--docker-repo`,
  `--mmproj-url`, `--spec-draft-hf` and the `--*-default` presets (CapyCTL
  materializes checkpoints, ADR 0008), the built-in agent surface `--tools`,
  `--tools-runtime`, `--agent`, `--mcp-servers-config`, `--mcp-servers-json`,
  `--ui-mcp-proxy`, the device choice `--device`, `--split-mode`, `--tensor-split`,
  `--main-gpu`, `--spec-draft-device`, `--mmproj-device` (one GPU per model, chosen
  by CapyCTL, ADR 0019), `--embedding`, `--rerank` and `--pooling` (v1 serves chat),
  and the options that print and exit (`--help`, `--version`, `--list-devices`,
  `--cache-list`, `--completion-bash`).
- **Sensitive, host approval by name (ADR 0014 §8):** paths `--model-draft` (also
  spelled `--spec-draft-model`),
  `--lora`, `--lora-scaled`, `--control-vector`, `--control-vector-scaled`,
  `--chat-template-file`, `--grammar-file`, `--json-schema-file`,
  `--lookup-cache-static`, `--lookup-cache-dynamic`, `--media-path`, with values
  inside `security.approved_paths`; code `--video-ffmpeg-dir`.
- **Ordinary:** everything else, including `--spec-type`, `--load-mode`,
  `--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn`,
  `--no-kv-offload`, `--flash-attn`, `--reasoning-format`, `--reasoning`,
  `--chat-template` and batch sizes. Ordinary placement arguments still require
  a declared budget under §9; their option class does not bypass sizing.

The hidden inputs are closed too. The launch environment is closed (SPEC §13.3) and
points `XDG_CONFIG_HOME` and `LLAMA_CACHE` at empty CapyCTL-owned directories
(`<state>/engines/llamacpp/{config,cache}`, mode 0700), so no user-level
`config.ini` applies. A profile or deployment environment may not name a variable
llama-server reads in place of a reserved option, its listener, its device or its
directories, even when `approved_env` lists it (every `getenv` of the v0.6.0 tag
read): `LLAMA_ARG_*`; `LLAMA_SERVER_*` (router-child mode and slot debugging);
`AIP_*` (`AIP_MODE=PREDICTION` with `AIP_HTTP_PORT` replaces the port);
`LLAMA_API_KEY`, `MTMD_BACKEND_DEVICE` and `HF_TOKEN` (the aliases of `--api-key`,
`--mmproj-device` and `--hf-token`); the ggml variables that pick or multiply
backend devices, load another backend or move device allocations into host memory
(`GGML_CUDA_DEVICES`, `GGML_CUDA_ENABLE_UNIFIED_MEMORY`, `GGML_VK_VISIBLE_DEVICES`,
`GGML_VK_PREFER_HOST_MEMORY`, `GGML_VK_ALLOW_SYSMEM_FALLBACK`, `GGML_METAL_DEVICES`,
`GGML_OPENCL_PLATFORM`, `GGML_OPENCL_DEVICE`, `GGML_HEXAGON_DEVICES`,
`ONEAPI_DEVICE_SELECTOR`, `GGML_BACKEND_PATH`); and `LLAMA_CACHE`,
`XDG_CONFIG_HOME` and `HOME`. The launch environment drops them again. A launch on a
host where `/etc/llama.cpp/config.ini` exists is refused before anything starts, with
the closed reason `engine_config_file`.

*Alternatives:* TensorFold's prefix rule (llama.cpp does not abbreviate, so it would
flag ordinary options such as `--cache-reuse` beside a reserved `--cache-ram`);
overriding a system `config.ini` by rendering every option (impossible for
`--api-key` or `--tools`, which have no negative form); listing `--tools` and
`--agent` as sensitive (they give the model the host's files; no approval path in
v1); leaving `--fit` ordinary because it only adjusts unset values (a later
heuristic change could still move a granted reservation).

### 7. Router mode unused

CapyCTL is the router. Each deployment instance is one single-model `llama-server`;
CapyCTL always renders `--model`, so llama-server never starts in router mode, and
the router-mode options are reserved (§6). The router's routes (`/models/load`,
`/models/unload`, `/models/sse`) are never used.

*Alternatives:* adopting router mode for its on-demand `/models/unload`, the only
explicit unload in v0.6.0. Rejected: it is a second controller that spawns its own
children, keeps its own model set and idle policy, and loads models on demand, which
SPEC §1.2 forbids ("one lifecycle owner").

### 8. Speculative decoding

Speculative decoding is configured with extra arguments. `--spec-type` and its tuning
options are operator-owned, including the weight-free `ngram-*` types and `draft-mtp`
(MTP heads in the checkpoint), except that explicit deployment `speculation: off`
renders `--spec-type none` and refuses conflicting arguments (ADR 0042 §2).
A draft model is `--model-draft`, a path option the
host approves by name, inside `security.approved_paths`, checked lexically at deploy
time and through symlinks before launch, never fetched and never digested (the
TensorFold drafter rule, ADR 0023 §5). Its GGUF size, every shard of a split set
named by its first shard, counts with the checkpoint's weights (ADR 0014 A6),
whether the host-fixed or the extra arguments name it; a draft that cannot be
counted (outside the approved paths, a shard missing) is refused, never left out.

*Alternatives:* reserving speculative decoding for v1 (loses llama.cpp's main
throughput lever on GB10, MTP for Qwen4Exp); a typed field (one more schema block for
options llama.cpp already validates).

### 9. Sizing from the GGUF header

A llama.cpp deployment may state `resources` (the short form, ADR 0023 amendment of
2026-10-04, or phases) or let CapyCTL derive the request (ADR 0014 §5) from the GGUF
header. CapyCTL reads the header only (magic, version, metadata), never tensor data,
of the GGUF it renders: the single `.gguf` in the checkpoint that is not an `mmproj`
file, the first shard of a single `-00001-of-0000N.gguf` set, or the file named by
`engine_config.llamacpp.gguf_file` (required when the checkpoint holds more than one
candidate, a relative path inside it). `engine_config.llamacpp.mmproj_file` names a
multimodal projector the same way and renders `--mmproj`.

- Weights: the rendered GGUF (all shards), the projector and the draft model (A6).
- KV: `slots × pad256(context_length) × Σ_layers head_count_kv × (key_length ×
  bytes(K) + value_length × bytes(V))`, from `<arch>.block_count`,
  `<arch>.attention.head_count_kv` (a number or one per layer),
  `<arch>.attention.key_length` and `.value_length` (else `embedding_length /
  head_count`), with the cache types' block sizes (`q8_0` is 34 bytes per 32
  values).
- Margin: a placeholder until live rows measure peak minus weights minus KV (the
  ADR 0014 §5 / A18 / ADR 0019 §3 family rules), then recomputed from the rows.

The derivation is refused, and the deployment must state
`engine_config.memory.request`, `engine_config.memory.kv_cache` or `resources`,
when the header shows sliding-window, recurrent (`ssm.*`), hybrid
(`full_attention_interval`) or MLA (`attention.kv_lora_rank`) attention, when
`--spec-type draft-mtp` is passed (its MTP context's cache is not yet measured), and
when the arguments change weight or KV placement (`n_gpu_layers` other than `all`,
`--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn`, `--no-kv-offload`,
an `mlock` load mode).

Amendment of 2026-12-02 (issue #337): for new built-in deployments, a placement
setting and none of those three budgets is an early
`llamacpp_split_memory_unsupported` refusal, before checkpoint hashing or download.
The message names the setting from deployment or fixed profile arguments and
offers both remedies: declare a budget, or use a custom engine for a real
CPU/GPU split on a discrete card. Every numeric `n_gpu_layers` requires a budget,
even if the count might cover all layers; zero means CPU-only, not a split, and
still claims a device. The listed placement arguments block derivation even if
their value or the model would move nothing. Short options and `--name=value`
remain refused by the existing argument checks (§6).

Any one of the three budget declarations passes this offline placement check;
it does not bypass existing host or checkpoint bounds. Unified memory accepts
these settings with the same shared-pool accounting as before: short-form
`resources.gpu` and `resources.ram` charge their sum. On a device domain, the
declared GPU and system allocations charge their separate domains, but the
built-in GPU bound still reserves room for the whole model. Budgeted CPU placement
is accepted with a note that host memory for the CPU part counts only through
`resources.ram`, not `engine_config.memory.*` alone. CPU-only layer count zero
follows the same rules. When that existing whole-model bound fails with a placement
setting, report `llamacpp_split_memory_unsupported` with both remedies:
raise the GPU budget so it holds the whole model, or use a custom engine
with measured GPU and RAM resources for a real split. For a new deployment
with a declared budget on a discrete card, this refusal comes after the
first checkpoint measurement, not before hashing or at offline validation.
With a placement setting, whole-checkpoint totals are not the selected GGUF
load size: the web preview reports an unknown fit rather than promoting
such aggregate bytes to a typed whole-model sizing refusal.
This changes neither sizing nor charges nor placement. Accepted revisions
retain their accepted rules and remain readable and launchable.

With `--fit off` llama-server allocates the whole cache its context and slots
fix, so where the header makes that cache calculable (full attention, no cache
layers off the GPU) a declared `memory.kv_cache`, `memory.request` or `resources`
that leaves less for it is refused; other layouts keep the declared estimate.
Checkpoint identity stays ADR 0014 §7's digest over the whole directory; the draft
model lies outside it, so every host, the embedded one included, compares the
weights and GGUF facts it re-measures before a launch with the revision's.
Undeclared `timeouts.initialize` follows ADR 0014 A1 and A7 until live rows measure
llama.cpp's start.

*Alternatives:* `resources` always required (TensorFold's rule; llama.cpp's cache
is fully allocated at start and derivable for common models); llama.cpp's own
`llama-fit-params` estimator (runs engine code during resolution and reads free
device memory); Σ of every file in the checkpoint (GGUF repositories often hold
several quantizations).

### 10. Readiness, drain, park and wake

Ready is `/health` 200, then `/v1/models` listing the served name, then `/props`
reporting `total_slots` equal to the rendered slot count and `endpoint_metrics` and
`endpoint_slots` true, and `/v1/models` `meta.n_ctx` equal to the rendered slot
window capped at the training context; a difference is `effective_args_mismatch`
(SPEC §8.2: reserved values verified after the engine's parser). Then the bounded chat
probe, where a non-empty `content` or `reasoning_content` is an answer.

The release before a stop signal reads `/metrics`: `llamacpp:requests_processing` and
`llamacpp:requests_deferred` both 0 is idle. An engine whose group is gone, that does
not listen or that answers 503 is signalled at once; one whose `/metrics` does not
answer is signalled when the bound ends (30 s or the command's remaining time); one
still busy at the bound is not signalled and the cleanup is uncertain (ADR 0023 §6).
Then SIGTERM to the owned group (llama-server shuts down on the first SIGTERM),
verified exit, then release. `capyctl park deployment` is refused as unsupported.
After a client hangs up, the same two gauges at 0 report engine quiescence (SPEC §10):
llama-server cancels the task when its connection closes. CapyCTL never forwards
client headers, so `X-Conversation-Id`, which makes a stream survive a disconnect,
never reaches the engine.

### 11. Requests and metrics

Routing selects the deployment and the forwarded request carries the served name.
Responses pass through unchanged, `timings` included. A request with `cache_salt` is
refused `cache_salt_unsupported` (llama-server ignores it, as TensorFold does).

Per-request figures (`capyctl.metrics`, SPEC §17): `prefill_ms` from
`timings.prompt_ms`, `decode_tokens_per_second` from `timings.predicted_per_second`
(positive only), `cached_tokens` from `usage.prompt_tokens_details.cached_tokens`,
the completion count from `usage` or else `timings.predicted_n`. llama.cpp reports
no time to first token and no queue time (`prompt_ms` excludes the wait for a slot),
so `ttft_ms` is the router's and `queue_ms` is absent.

Load reports: running is `llamacpp:requests_processing` and waiting
`llamacpp:requests_deferred`. llama.cpp exports no KV usage ratio, so the host
derives one from `/slots`: the tokens held by processing slots over the sum of the
slots' `n_ctx`. llama.cpp exports no latency histograms (its `*_tokens_seconds`
gauges are throughputs averaged between two scrapes, and each scrape resets them),
so no latency series is forwarded.

### 12. Tool calls and reasoning

llama-server parses tool calls and reasoning from the GGUF's chat template (`--jinja`
is on by default): a handful of templates have dedicated parsers and every other one
gets a parser generated from the template. There are no parser names, so
`engine_config.llamacpp` has no `tool_call_parser` or `reasoning_parser`, and ADR
0024's family detection and its status sources do not apply, as for TensorFold.
`--reasoning-format`, `--reasoning`, `--reasoning-budget`, `--chat-template` and
`--chat-template-kwargs` are ordinary extra arguments.

*Alternatives:* family detection from GGUF `general.architecture` (nothing to pass
the result to); typed fields for the reasoning options (more schema for options the
engine validates).

## Deep-park outlook

A `deep` tier for llama.cpp needs, upstream, an explicit single-model sleep and wake:
a request that unloads the model and KV and answers only once the memory is free, a
wake that reloads and answers once the model serves (and fails without aborting the
process), both behind the API key, with `/props` `is_sleeping` as the state. With
that, the ADR 0012 protections apply (loopback listener, per-launch key, key guard,
no control path through ingress), `--sleep-idle-seconds` stays reserved because the
idle policy is CapyCTL's (SPEC §6.5), and readiness must read `is_sleeping`, since
`/health` answers 200 while asleep. Wake reloads from disk, so it re-verifies the
checkpoint (ADR 0014 §7). We will file that request upstream later and write the
deep-park ADR only once such an API exists in a release.

## Consequences

- A fourth engine kind in every closed set, a bare-binary installation path beside the
  dist-info one, and a GGUF header reader in `capyctl-config`.
- The version check learns to read standard error for one engine.
- llama.cpp deployments allocate their whole KV cache at start: memory grows with
  `max_concurrent_requests`, and the status shows the slot count and its source.
- A machine-wide `/etc/llama.cpp/config.ini` blocks llama.cpp on that machine until
  removed.
- Out of scope: deep and host-backed residency, router mode, multi-rank and `--rpc`,
  embeddings and reranking deployments, and backends other than CUDA (Vulkan, Metal,
  ROCm and the rest run unqualified if they register).

## Verification

CPU and Fake-engine tests tagged T42 (with T14, T17, T37 and T40 where they apply)
cover registration, rendering, reserved options, sizing, readiness, the idle gate,
park refusal and the metrics mapping. They are not qualification. Live rows LC1–LC6
(plan slice L6) on a maintainer's discrete-GPU machine qualify it, and a GB10 row
after the owner approves a lab-host build.

## Amendment A1 of 2026-10-25: a layer split across GPUs of one host (ADR 0035)

Owner decision 5 of 2026-10-25 ([ADR 0035](0035-multi-gpu-one-host.md) §4).

**§6.** With `topology: {tensor_parallel: N}` CapyCTL renders `--split-mode layer`,
`--tensor-split` with one proportion per chosen GPU from the per-GPU grants (equal, since the
GPUs are identical) and `--main-gpu 0`, the device list in `CUDA_VISIBLE_DEVICES`, and
`NCCL_SOCKET_IFNAME=lo` in the launch environment, so a build that links NCCL stays on
loopback. `--split-mode row` and `tensor`, and `--device`, stay reserved and are never
rendered. A single-GPU launch renders none of them, as before. llama.cpp stays
`restart_only`.

## Amendment A2 of 2026-12-01: v1.0.0 and v1.1.0 source audit

Owner decision for 0.2.0: target the newest stable release, v1.1.0, and audit
the intervening major release. This compares the actual release commits:

| Release | Tag commit |
|---|---|
| v0.9.0 | `cd959bae99ff4bed22bef2604f45241c09bbb8c8` |
| v1.0.0 | `b1b770d90d94cad9e9ea5b993bdbc383a522fb28` |
| v1.1.0 | `171527522610996f5f0acf12334e185156ca8f44` |

The tags were read as source data only: no upstream installation, import,
build or server run. The comparisons cover `common/arg.cpp`, `common/common.h`,
the environment reads and CUDA CMake definitions, and `tools/server`'s
listener, HTTP middleware, queues, context, task/result and decision code.
Source references below are to
[v1.0.0](https://github.com/ggml-org/llama.cpp/tree/v1.0.0) and
[v1.1.0](https://github.com/ggml-org/llama.cpp/tree/v1.1.0), against
[v0.9.0](https://github.com/ggml-org/llama.cpp/tree/v0.9.0).
CPU and Fake-engine tests are not qualification. No audited version is added
to a verified or certified table (ADR 0018 §1).

### Registration and version comparisons

`RELEASE_COMMITS` recognizes both new tag commits. A build's stderr version
line remains `version: <version> (build <number>, commit <hash>)`, and its
fingerprint remains `<version>+<hash>`; a matching `<version>-dev` tag build
normalizes to that release for registration, not to an arbitrary later dev
build. The build count is still clone-dependent and excluded.

The shared `EngineVersion` parser handles numeric major/minor/patch and
hyphenated semantic prerelease suffixes, so `1.0.0`, `1.1.0` and their
`-dev` fingerprints parse, compare and display correctly in decision minimum
checks and embeddings certification. Prereleases remain prereleases for
comparisons; recognizing a tag is not evidence of certification. Regression
tests cover the major boundary, ordering within 1.x, displayed fingerprints,
known-tag normalization, decision resolution and uncertified embeddings.
The minimum for decisions remains 0.7.0; embeddings do not reject a version.

### Every server-option change

The source inventories under `crates/capyctl-config/tests/fixtures/` record
every server long spelling and negative alias for all three releases.
They apply `common_arg`'s server/common inclusion and exclusion rules, not
the options of another example program. The new help-source fixture retains
the actual argument definitions, help strings and environment mappings;
it is not a fabricated `--help` transcript.

| First release | Option | Decision and reason |
|---|---|---|
| 1.0.0 | `--ple`, `--shard` | Reserved, never rendered. These aliases append comma-separated GGUF shards anywhere on disk, outside the checkpoint identity and measured weights (§9). They may not replace CapyCTL's shard discovery, even in host-fixed arguments. |
| 1.0.0 | `--moe-cache-cpu-share` | Ordinary. A fraction from 0 to 1 selects CPU computation of misses in an already configured MoE cache; default 0. It does not itself enable offloading or allocate a cache. Offloaded weights still require declared resource accounting. |
| 1.0.0 | `--allow-unauthenticated-tools` | Reserved, never rendered. No bypass of authentication for built-in tools, MCP servers or the proxy. Those surfaces remain reserved. |
| 1.0.0 | `--media-allow-private-urls` | Reserved, never rendered. Preserve the new default refusal of HTTP media fetches into private/local networks. `--offline` controls model downloads, not arbitrary request-media fetches. |
| 1.0.0 | `--tts-lang` | Ordinary. Newly exposed to the server as well as the TTS example; its misleading `FNAME` help hint still takes a language string, not a file. No new CapyCTL audio API is implied. |
| 1.0.0 | `--tts-voice` | Ordinary. Newly exposed server voice selector; no file or listener override. |
| 1.0.0 | `--defrag-thold` | Removed upstream, not renamed. Formerly a deprecated no-op. CapyCTL's ordinary pass-through policy is unchanged; 1.x rejects the obsolete option, so remove it on upgrade. |
| 1.1.0 | `--ui-mcp-proxy-allow-private-urls` | Reserved, never rendered. It would let anyone reaching the proxy reach private services. The proxy itself remains off/reserved. |
| 1.1.0 | `--ui-agent` | Reserved, never rendered. It enables browser-side Llama Chat agent features even without server tools; CapyCTL serves neither that UI nor an agent. |

There are no other added, removed or renamed server options in these two
comparisons. `--tts-speaker-text` is new in 1.1.0 but belongs only to the TTS
example, as does `--tts-speaker-file`: neither is a server option.
`--moe-cache-mib` already existed in 0.9.0.

Additional changes to existing options:

- **`--cache-type-k`/`--cache-type-v`:** 1.0.0 accepts `f8_e4m3`. The typed
  `kv_cache_dtype` accepts that exact name; `ggml.c` defines block size 1 and
  one byte per value, used in the GGUF-derived KV estimate. The default
  remains `f16`. Upstream rejects unsupported architectures and invalid
  checkpoint cache scales (`src/llama-context.cpp`); an audit is not a
  qualification of an FP8 model/backend combination. Other cache types
  and their sizing are unchanged.
- **`--cors-origins localhost`:** 1.0.0 replaces “any localhost origin”
  reflection with its same-origin guard. The implementation compares the
  Origin authority with the request Host, including its port; it does not
  separately compare the scheme. Disallowed origins are actively rejected
  with 403, not merely deprived of response headers. Loopback Host checks
  also resist DNS rebinding; `Sec-Fetch-Site` guards non-navigation requests.
  CapyCTL's fixed `localhost` and disabled credentials remain appropriate.
- **`--ui-mcp-proxy`:** 1.0.0 refuses private proxy targets and includes the
  proxy in the automatic localhost-CORS default. In 1.1.0 the new explicit
  private-URL bypass exists but remains reserved. Both positive/negative
  aliases remain reserved.
- **`--ui`/`--webui`:** 1.1.0 names the built-in app Llama Chat; the default
  remains on upstream and explicitly off in CapyCTL. Disabled UI still
  serves service-worker removal code: `/sw.js` before, plus
  `/service-worker.js` in 1.1.0. These are not inference routes.
- **`--spec-type`:** 1.1.0 adds `draft-dflash2` and `draft-lilicorr` to the
  existing `none`, `draft-simple`, `draft-eagle3`, `draft-mtp`,
  `draft-dflash`, `draft-dspark`, `ngram-simple`, `ngram-map-k`,
  `ngram-map-k4v`, `ngram-mod`, `ngram-cache` values. It stays ordinary when
  speculation is omitted. ADR 0042's explicit `speculation: off` still
  renders exactly one `--spec-type none` and refuses every enabling value,
  comma-separated combination and draft-model alias. Draft paths retain
  approval, containment and weight accounting; remote draft sources and
  draft devices remain reserved. A `draft-*` context still needs declared
  memory rather than an unmeasured derived cache.
- **`--ignore-eos`:** 1.1.0 rejects it together with a grammar or JSON
  schema; neither option's ordinary/approved classification changes.
- **`--tensor-split`:** 1.1.0 fixes its bounds check to permit exactly the
  device maximum rather than rejecting equality. It remains CapyCTL-owned,
  rendered only for the already supported layer split.

### Ownership, retention and defaults

The existing reservations remain in force: listener/port and API prefix;
API keys and key files; main model, projector and every remote model source;
router/multi-model presets, limits and child modes; tunnels `--connect` and
`--connect-code`; device and RPC selection; context, parallel slots and KV
layout; self-sizing, host-cache size, metrics and slot endpoints; engine
sleep; UI/CORS; logs and request-prompt logging. An underscore spelling,
alias, negative form, host-fixed argument or final-vector injection cannot
escape a reservation. Short and equals spellings remain refused.

**Persistence correction:** `--lookup-cache-dynamic` was previously an
approved path. `common/speculative.cpp` saves the dynamic n-gram cache,
including generated request state, when its speculative object is destroyed
(1.1.0 lines 2800–2811). It is now reserved at every boundary, under every
retention setting: path approval cannot supply SPEC §12's missing per-writer
quota, namespace, ownership and retention contract. The read-only
`--lookup-cache-static` remains path-approved. `--slot-save-path` remains
reserved, so slot save/restore and their disk checkpoints stay disabled.
The completion example's `--prompt-cache`, `--prompt-cache-all` and
`--prompt-cache-ro` are not server options.

`--cache-ram 0` disables the extra RAM prompt-cache object and idle-slot
publication, **not** ordinary slot prompt/KV retention. Prefix reuse and
model-dependent in-memory context checkpoints can remain active. Zero
retention does not claim to erase an engine's GPU prefix/KV cache (SPEC §12);
stopping the owned process remains its memory-release boundary. Request
logs, slot files and the dynamic on-disk cache are not permitted ways to
retain request state.

The 0.9.0 → 1.0.0 → 1.1.0 source defaults did **not** change for context
(`0`, model training context), automatic parallelism (four slots with a
unified cache), cache reuse (0), prompt caching (on), RAM cache (8192 MiB),
reasoning format (`deepseek`), reasoning enablement (`auto`), reasoning
budget (-1), Jinja (on), assistant prefill (on), idle sleep (-1, disabled),
UI (on), CORS origins (`*`) or credentials (on). CapyCTL already pins its
context, slot layout/count, f16 cache, disabled fit/host cache/context shift,
UI and CORS, so no implicit major-version context/parallel resize is adopted.

An unchanged launch can nevertheless behave differently: 1.0.0 rejects
cross-origin requests and private-address request-media URLs; 1.1.0 changes
template reasoning-effort handling and adds standalone progress SSE, UI
metadata and service-worker removal routes. With `reasoning_effort: none`,
1.1.0 forwards `none` to templates that advertise it while still disabling
thinking; unsupported advertised efforts now fail rather than being
forwarded unchecked (`server-common.cpp:1642–1665`). Actual prompts and
tool/reasoning output remain model/template-dependent, not proved by an
unchanged flag. The 1.0.0 sleep/request-lifetime race fix does not enable
sleep in CapyCTL; the engine stays restart-only.

### HTTP, metrics and API compatibility

`/health` and `/v1/health` retain 503
`{"error":{"message":"Loading model","type":"unavailable_error","code":503}}`
while loading and 200 `{"status":"ok"}` after load. Health is public, is not
a capacity signal and also reports ok during engine sleep; the owned sleep
option remains refused. In 1.x CORS rejection precedes the loading gate.
Readiness still requires the served alias in `/v1/models`, slot context
`meta.n_ctx` capped at `meta.n_ctx_train`, `/props.total_slots` matching the
rendered slot count, both endpoint switches true, and the API-specific probe.
`GET /props` does not need `--props`; that option enables mutation by POST.
Version 1.1.0 adds `/props.ui_agent`, not a new readiness condition.
`/v1/models` has no single-model `ready`, `loaded` or sleeping flag.
Version 1.1.0's standalone `/models/sse` loading/progress endpoint is not
used or exposed by CapyCTL; explicit load/unload remains router-only.

All Prometheus names and types are unchanged, under `llamacpp:`:

- Counters: `prompt_tokens_total`, `prompt_tokens_cached_total`,
  `prompt_seconds_total`, `tokens_predicted_total`,
  `tokens_predicted_seconds_total`, `n_decode_total`, `n_tokens_max`,
  `spec_decode_num_draft_tokens_total`,
  `spec_decode_num_accepted_tokens_total`, `spec_decode_num_drafts_total`.
- Gauges: `prompt_tokens_seconds`, `predicted_tokens_seconds`,
  `requests_processing`, `requests_deferred`, `n_busy_slots_per_decode`.
- Conditional counter:
  `spec_decode_num_accepted_tokens_per_pos_total{position="…"}`.

`n_tokens_max` really is exported as a counter. Throughput buckets reset on
scrape, and no latency histogram is added. The two work gauges remain the
idle/cancellation gate; missing gauges mean unknown work, never zero.
Responses retain `Process-Start-Time-Unix` and
`text/plain; version=0.0.4`. Native timings, OpenAI usage and cached-token
fields keep their names, including the optional final streaming usage chunk.

Embedding routes (`/embedding`, `/embeddings`, `/v1/embeddings`) and rerank
aliases (`/rerank`, `/reranking`, `/v1/rerank`, `/v1/reranking`) remain.
CapyCTL alone renders `--embeddings` for `api: embeddings`, with its existing
batch/pooling checks; reranking switches remain reserved and no reranking
deployment is introduced. Public/private media handling changes as above.
`/v1/systemone` still uses the decision head and returns `answers` and
`usage.input_tokens`/`output_tokens: 0`. Version 1.1.0 packs nonspoken
LFM3-D1 questions and aggregates their results/token counts; spoken
instructions now require LFM3-D1-Omni and actual audio input support.
The fixed text decision probe and ordinary choice contract remain applicable;
MiniCPM OCR's two-image contract remains unsupported.

### Source fixtures and live rows still owed

Argument inventories/help definitions, health-ready/loading literal bodies,
and the actual model/props/metrics constructors are checked in as source
fixtures. They are **not** live captures. Full successful `/props`,
`/v1/models`, `/slots`, `/metrics`, decision and embedding bodies, generated
answers, timestamps, build identities, numeric samples and timings depend
on the actual model/backend/run and are owed from the live rows; no
invented full body or zero metric sample stands in for them.

For **each of v1.0.0 and v1.1.0, separately on aarch64 CUDA unified memory
and x86_64 CUDA discrete memory**, the recorded rows must show:

1. Tag commit, version stderr, fingerprint and binary/shared-library
   digests; architecture, GPU, CUDA/compiler and exact build switches;
   registered `CUSTOM yes`, no system config, closed environment and
   loopback-only listener on the assigned port.
2. Actual loading→ready health bodies, full model/props/slot captures,
   exact served alias, per-slot context, parallel count, cache dtype,
   metrics/slots enabled, UI/agent off and the API-specific bounded probe.
3. Chat, streaming final usage/timings, concurrent slots and repeated
   prefixes; reasoning/tool parsing with the model's actual template;
   rejected cross-origin/private-media requests and a successful normal
   CapyCTL-routed request with its real headers.
4. The fixed ordinary-choice decision probe and concurrent multi-question
   answers, plus fixed embeddings and the post-restart vector canary on
   suitable dedicated models. Reranking remains refused, not qualified.
5. Metrics before/during/after work, both work gauges idle only when work
   stops, cached-token/throughput accounting and scrape resets; cancellation
   on disconnect, bounded drain, verified stop and release, then successful
   restart/wake with the same effective contract.
6. Measured load/running/peak/after-stop device and host memory against the
   context/slot/cache/weight reservation, native CUDA offload and release,
   no model download/router/tunnel/second listener, and no request-derived
   disk files under zero retention. FP8 needs its own model/backend row
   before any FP8 qualification claim; source sizing is not such a row.

These rows must retain immutable evidence and exact build/model pins.
Neither this source audit nor passing CPU/Fake-engine tests satisfies them.

### Environment audit and hidden-input corrections

The source-only decision fixture `llama-server-1.x-env.json` records 128
entries in 23 provenance groups: every added native input, removed/renamed
read, changed behavior and relevant unchanged ownership gap. T42 checks
each refused/approved classification; profile/deployment checks and the
last launch filter cover the new boundary-changing names. Ordinary
environment tuning still requires host approval, never ambient inheritance.

| Boundary | Added/changed inputs | Decision |
|---|---|---|
| 0.9 → 1.0 | `LLAMA_ARG_MOE_CACHE_CPU_SHARE`, `LLAMA_ARG_SHARD`, `LLAMA_ARG_ALLOW_UNAUTHENTICATED_TOOLS`, `LLAMA_ARG_MEDIA_ALLOW_PRIVATE_URLS` | Refused by the existing `LLAMA_ARG_` family, including negative aliases where defined. |
| 0.9 → 1.0 | `LLAMA_SERVER_DEBUG_PROXY_ALLOW_PRIVATE` | Refused by `LLAMA_SERVER_`; removed in 1.1 in favor of the reserved explicit proxy option. |
| 0.9 → 1.0 | `LLAMA_MOE_CACHE_TRACE` | Newly refused: opens/truncates a file for per-slot selected-expert traces (`src/llama-moe-cache.cpp:493–500`), including under zero retention. |
| 0.9 → 1.0 | `GGML_HEXAGON_LIBHTP_DIR`, `GGML_SYCL_BMG_VRAM_CHECK` | Newly refused: a backend-library search path and a switch disabling the device-memory guard. |
| 0.9 → 1.0 | `GGML_CUDA_POOL_DEBUG`, `GGML_SYCL_MMID_SCHED`, `GGML_VK_FORCE_XE_FA` | Host-approved diagnostics/scheduling/kernel tuning, not request dumps, listener changes or physical-device selection. |
| 1.0 → 1.1 | `LLAMA_ARG_UI_MCP_PROXY_ALLOW_PRIVATE_URLS`, `LLAMA_ARG_UI_AGENT` | Refused by `LLAMA_ARG_`. |
| 1.0 → 1.1 | `LLAMA_MOE_RANDOM_ROUTING`, `LLAMA_MOE_AMAX_SKIP` | Newly refused: benchmark-only invalid-output expert routing and a precision/rescaling bypass. |
| 1.0 → 1.1 | SYCL, Hexagon, Vulkan and OpenCL kernel/layout additions, all named in the fixture | Ordinary only with host approval. No claim of qualification for these non-CUDA backends. Vulkan `GGML_VK_KEEPALIVE` periodically writes a GPU buffer, not a disk file or engine sleep policy. |
| 1.0 → 1.1 | The `GGML_OPENVINO_` registry, including new `NPU/GPU/CPU_CONFIG`, dump paths, on-demand KV and cache-bank inputs | Refused by family. Plugin overrides can redirect devices/fallback, memory and logging; a name approval is not a supported OpenVINO resource/retention integration. |

OpenCL's 1.0 additions are `GGML_OPENCL_K_FLOOR_256`,
`GGML_OPENCL_FA_DECOMPOSE`, `GGML_OPENCL_FA_KQ_P8`,
`GGML_OPENCL_FA_KQV_DIRECT`, `GGML_OPENCL_FA_DECOMPOSE_MB`,
`GGML_OPENCL_Q8_0_MC`, `GGML_OPENCL_Q6_K_TILED_MC` and
`GGML_OPENCL_MOE_GEMV_MAX_TOK`. Its renamed suffixes are
`Q4K_MC3_DQ → Q4_K_MC3_DQ`, `Q4K_MC3_LDS → Q4_K_MC3_LDS`,
`Q40_MC3 → Q4_0_MC3`, `Q41_MC3 → Q4_1_MC3`, `Q4K_MC3 → Q4_K_MC3`,
`Q6K_MC3 → Q6_K_MC3`, `Q5K_MC3 → Q5_K_MC3`; old names have no compatibility
read. `GGML_OPENCL_MC3_PROBE` is removed. `F32_MC` and `Q5_K_MC3`
become numeric overrides/default-on when eligible. In 1.1,
`GGML_OPENCL_ADRENO_E17_QUIRKS` flips to default-off; all 16 new OpenCL
kernel/layout names are retained in the fixture. These do not affect the
CUDA-only helper, but are not silently mistaken for device/path settings.
OpenVINO removes `ENABLE_CACHE` and replaces `DISABLE_KV_SLICE` with
positive `KV_SLICE`; it now validates/caches typed settings, accepts GPU
device lists and applies plugin configuration last. None escapes the
new family reservation.

The audit also closes **existing**, not newly introduced, hidden inputs:
`HF_HUB_CACHE`, `HUGGINGFACE_HUB_CACHE`, `HF_HOME`, `XDG_CACHE_HOME`,
`MODEL_ENDPOINT`, `HF_ENDPOINT`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`,
`LLAMA_APP_CMD`, `GGML_HEXAGON_NDEV`, `GGML_DISABLE_VULKAN`,
`GGML_OPENCL_KERNEL_CACHE_DIR`, `LLAMA_TRACE`, `MTMD_DEBUG_EMBEDDINGS` and
`LLGUIDANCE_LOG_LEVEL`. They redirect cache/source/proxy/router/backend
policy or expose request diagnostics; embedding debug also writes a file.
Clearing ambient environment is insufficient if an approved deployment
variable can explicitly reintroduce one. The existing config/cache/home,
API-key, listener, device and backend-loader protections remain.
The actual router-child variable is `LLAMA_SERVER_CHILD_ROLE`, not
`CHILD_MODE`; the broad prefix already protected both spellings.

`LLAMA_ARG_DEFRAG_THOLD` is removed with its option, but the family remains
refused. `GGML_CUDA_PDL` and `GGML_CUDA_DISABLE_GRAPHS` merely move their
read sites and remain approved tuning. The request media-marker variable
remains approved tuning. Windows path-helper changes and the new
`ProgramW6432` NVML lookup are not Linux runtime inputs. The new
`VITE_PUBLIC_AGENTIC` is a UI bundle build input, not a native server
environment bypass; test-program and tuning-script variables likewise do
not become server runtime settings.

### CUDA build helper and library boundary

Both added helper cases check the release commit before building, just as
the 0.9.0 case does; the default tag is unchanged. All helper inputs remain
recognized in both tags: `GGML_CUDA=ON`, `LLAMA_BUILD_IS_DEV=OFF`,
`CMAKE_CUDA_COMPILER`, explicit `CMAKE_CUDA_ARCHITECTURES=121a-real`,
`CMAKE_BUILD_TYPE=Release`, and the `llama-server` target.
The explicit architecture bypasses auto-selection; toolkit support for
121a-real begins at CUDA 12.9. Version 1.1 adds 103-real to an automatic
architecture list, irrelevant to that explicit build. CUDA graphs and NCCL
remain enabled by upstream defaults, dynamic backend loading remains off,
and the 1.0 Flash Attention quantization list adds the FP8 cache pairing.

Shared Linux libraries remain the default, with build outputs in `bin`.
`libllama` and ggml SONAME majors change from 0 to 1; ggml versions are
0.29.0, 1.0.0 and **1.1.1**, independently of llama.cpp's 1.1.0.
CapyCTL's numeric library-version detection and fingerprint over all
adjacent/install-layout libraries do not assume major 0. Rebuilding or
mixing any of those libraries changes the installation digest.

The 1.1 UI build moves to `ui/apps/chat`; an unset UI asset version in a
shallow clone may resolve to `latest` rather than an exact nightly tag.
The source commit alone therefore does not make downloaded UI assets
reproducible. CapyCTL disables the UI at runtime, fingerprints the built
artifact, and requires the actual asset/build inputs and artifact digests
in live evidence. The helper does not install or qualify a toolkit, CUDA
kernel, model, driver or UI asset merely by recognizing its CMake flags.
