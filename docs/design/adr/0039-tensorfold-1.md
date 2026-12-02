# ADR 0039 — TensorFold native 1.x: the native binary beside the 0.6 line

**Status:** Accepted (2026-10-27). Target release 0.2.0 (retargeted from 0.1.9 on 2026-10-27, after 0.1.9 shipped with ADR 0035 only). Proposed 2026-10-25; the owner
answered every open question on 2026-10-27, and the answers are recorded below ("Owner
decisions of 2026-10-27"). Four answers differ from the recommendations: 1.0.0 and 1.1.5
are both certified and every other native version runs uncertified (§3), no checkpoint is
refused for being uncertified (§7), the compaction options are ordinary except under zero
data retention (§4), and the default profile name is `tensorfold` (§2). Implemented on
2026-10-28 (branch `feat/tensorfold-native`, no store migration), with the texts of §17;
the live rows TF1 to TF14 have not run, so neither 1.0.0 nor 1.1.5 is in the certified
set yet (each joins once its rows pass, §3) and the native line is not yet the documented
path for Nemotron 3.5 Lightning on a GB10 (owner decision 7).

**Amendment A1 (2026-11-30), Accepted:** the owner brings native 1.2.6
compatibility into 0.2.0 alongside the existing releases. The older
2026-11-10 amendment was Proposed, not Accepted. This decision accepts
compatibility work, not certification: no live row is marked passed and
the certified set is unchanged. CPU and Fake-engine tests are not
qualification; native live checks remain owed on x86_64 and aarch64.

The source audit at [v1.2.6](https://github.com/ashhart/TensorFold/tree/v1.2.6),
commit `6e9af930261a88bb28ac0bfb157ce8e57e9eea07`, found schema 1
capabilities retaining the required flags and memory cap with additional
discovery metadata. Upstream publishes x86_64 archives including sm_120
kernels and aarch64 archives. The root includes `lib/libtfgrammar.so` and
embedded CUDA kernels; no adjacent `share/` capture tree is required.
Reserve `--unix-socket` as listener ownership (§4), and refuse
`--prompt-cache-disk` and `--spill-gib` under zero retention (§16).
Parked metrics omit work gauges: missing work stays unknown, never zero
or idle (§11). The [release](https://github.com/ashhart/TensorFold/releases/tag/v1.2.6)
and [runtime requirements](https://github.com/ashhart/TensorFold/blob/v1.2.6/RUNTIME.md)
are installation evidence, not CapyCTL live qualification.

### Amendment A2 (2026-12-01): native 1.3.7 compatibility, not certification

**Accepted:** the owner's 2026-12-01 decision targets the compiled stable
release 1.3.7 for 0.2.0. This supersedes 1.2.6 as the current compatibility
target, not as live evidence. The certification tables and verified set do
not change. CPU and Fake-engine tests are not qualification.

#### Evidence and limits

Read the release notes for [1.3.0](https://github.com/ashhart/TensorFold/releases/tag/v1.3.0),
[1.3.1](https://github.com/ashhart/TensorFold/releases/tag/v1.3.1),
[1.3.2](https://github.com/ashhart/TensorFold/releases/tag/v1.3.2),
[1.3.3](https://github.com/ashhart/TensorFold/releases/tag/v1.3.3),
[1.3.4](https://github.com/ashhart/TensorFold/releases/tag/v1.3.4),
[1.3.5](https://github.com/ashhart/TensorFold/releases/tag/v1.3.5),
[1.3.6](https://github.com/ashhart/TensorFold/releases/tag/v1.3.6) and
[1.3.7](https://github.com/ashhart/TensorFold/releases/tag/v1.3.7).
Compared the published source at 1.2.6 (`6e9af930261a88bb28ac0bfb157ce8e57e9eea07`)
with [1.3.7](https://github.com/ashhart/TensorFold/tree/v1.3.7)
(`b336654937bfbee9035af9459f77c8d6fc8aebf1`): `zig/src/server/cli.zig`,
`cli_args.zig`, `cli_config.zig`, `connection_cli.zig`, `voice_cli.zig`,
`cli_capabilities.zig`, `status_routes.zig`, `metrics.zig`, `load_metrics.zig`,
`routes.zig`, `cancel_ids.zig`, `confidential.zig`, `request_log.zig`,
`zig/src/native/cuda_memory.zig`, the environment registry and its
[published inventory](https://github.com/ashhart/TensorFold/blob/v1.3.7/docs/environment-names.md),
[API](https://github.com/ashhart/TensorFold/blob/v1.3.7/docs/api.md) and
[runtime requirements](https://github.com/ashhart/TensorFold/blob/v1.3.7/packaging/RUNTIME.md).
These are source/interface claims, not observations of the release executable.
No engine archive was downloaded or executed, no package was installed, and
no engine environment was made.

No published 1.3.7 capabilities document was found in the tagged JSON/JSONL
files or release assets. `web/tensorfold_web/data/native-version.json` is
version metadata, not capabilities. Do not relabel 1.2.6's document or
manufacture `tensorfold-capabilities-1.3.7.json`: the real document is owed
from TF1/TF11. Archive contents, ELF dependencies, effective defaults,
schema output on each architecture, memory-cap enforcement, readiness,
cancellation latency and parked counters are owed from the binary's live
run. Source availability does not prove the compiled assets match it.

#### Command and configuration policy

The combined `serve` flag tables add fifteen names against 1.2.6; none is
removed or renamed. Exact matching and `--name=value` remain. Flat TOML
`--config` is explicit, not automatically read: keys are flag names without
`--`, `model` can replace the positional checkpoint, CLI values win, CLI
repeatable flags replace file lists, and relative paths start at the file.
CapyCTL reserves it rather than attempting to validate a second config.

| New option | CapyCTL decision |
|---|---|
| `--config` | Reserved: can select a different model, listeners, keys and persisted state. |
| `--listen-fd` | Reserved beside `--unix-socket`: the parent-supplied Unix listener is not CapyCTL's TCP listener. |
| `--cors-origin`, `--trusted-proxy` | Reserved beside `--allowed-host`/`--allowed-origin`; admission and proxy identity stay closed. Also reserve the existing `--allowed-controls` route policy. |
| `--pp` | Reserved beside `--tp`, `--rank`, `--master`, `--master-port`. Upstream accepts TP 1–64 subject to family and PP 1 only; CapyCTL still runs one GPU, no group. |
| `--confidential` | Reserved, not rendered for zero retention: upstream refuses all `TENSORFOLD_*` settings, including the memory cap and reserve CapyCTL must render. Its startup-only protection is not CapyCTL's retention contract. |
| `--manage-voices` | Ordinary under standard retention; refused `retention_zero:engine_disk` under zero, since reference audio and transcripts persist in the voice catalog. |
| `--request-voices` | Ordinary; inline speech input, not a persistence switch. |
| `--max-connections`, `--max-connections-per-address` | Ordinary bounded admission controls, not listener addresses. |
| `--log-json` | Ordinary: request start/end metadata on existing log lines, no bodies, headers or keys. |
| `--cache-salt-per-key`, `--tool-think-close`, `--vision-image-share` | Ordinary opt-in cache, reasoning and image-budget controls; CapyCTL's request salt refusal is unchanged. |
| `--execution-witness` | Ordinary opt-in diagnostic route on the same listener; not a substitute for CapyCTL's readiness or installation identity. |

Existing typed fields, the positional resolved model directory, the
`--drafter` refusal and the CapyCTL-owned listener/key/device flags stay as
in §4. `--chat-template` remains ordinary, not a second model selection;
its content and any extra in-memory cache must be included in the operator's
declared setup and memory. CapyCTL adds no arbitrary model or library path.
The archive's `lib/libtfgrammar.so` remains part of its fingerprint; source
loads the matching optional grammar runtime (xgrammar v0.2.8) at the first
structured request and refuses the request if unavailable.

For zero retention, add `--slide`, `--slide-graph` (folded-memory saves and
delta journals), `--fsr-route-trace` and `--manage-voices` to the existing
disk refusal list. `--prompt-cache-disk`, `--spill-gib`, `--record`,
`--learn*`, `--recall*` and compaction remain refused; no option is silently
dropped. Standard retention keeps these explicitly requested options ordinary.

The native closed environment additionally refuses, even with wildcard
approval, the request journal and reply-log variables, content-bearing
draft/learning traces, library/capture/model-path overrides and native rank
aliases. The policy table lists every name and reason. In particular
`TENSORFOLD_REQUEST_JOURNAL`, `TENSORFOLD_REQUEST_LOG_REPLIES`,
`TF_Q35_DFLASH_TRACE`, `TF_SLIDE_TRACE` and `TF_SLIDE_POCKET_DUMP` must never
restore request persistence; `TENSORFOLD_TOOL_ID_KEY_FILE` must not replace
the process's tool-id/cache identity. `TF_Q27_IDLE_RELEASE` is refused as
another engine idle policy. Non-path tuning such as `TF_CUDA_SCHED`,
`TENSORFOLD_PREFILL_SHARE` and `TENSORFOLD_PRIORITY_AGE_MS` remains explicitly
approvable. No arbitrary environment is inherited.

#### Readiness, metrics, cancellation and memory

Capabilities source still writes `schema: 1`, `engine: zig`; it adds
`kernels`, `kernel_sms` when known, `token_stream_versions: [1]`, and more
environment/family metadata. Registration still requires every rendered
flag, CUDA and `TENSORFOLD_CUDA_MEMORY_LIMIT_GB`; an incompatible schema or
missing required item is refused rather than guessed.

`/health` retains `status`, `model_ids`, `max_batch_size`, `warming` and
version/backend information; authenticated health is still bare and
draining/unavailable health remains 503. `/v1/models` gains input types,
`reasoning_optional` and a one-model route; these do not replace the served
name/probe checks. Work gauges retain `tensorfold:requests_running` and
`tensorfold:requests_waiting`; KV and timing families remain. Additive
`tensorfold:open_connections`, prompt-cache misses, wait reasons and refusal
counters are not idle evidence. A parked scrape omits work gauges:
`tensorfold:engine_parked 1` is not zero work, and absent gauges stay unknown.

Upstream now has `POST /v1/requests/{id}/cancel`, using its own response id,
plus Responses cancellation; it acknowledges a cancellation request, not
completed work. CapyCTL does not map its dispatch id to that id and does
not call these routes or treat their acknowledgement as settlement.
Disconnect still closes the connection, `cancel_work` remains `Uncertain`,
and only answered-request idle evidence or a verified stop settles charges
(ADR 0032). Slow readers can now pause rounds at 1,024 outstanding tokens
and cancel after 60 seconds without a read.

ADR 0025's Ready-allocation cap and reserve 2 remain mandatory, with the
same GiB/MiB rounding. Source keeps the limiting arithmetic, but now counts
recently cached checkpoint pages differently on unified Linux and supports
WSL-specific pool selection. Host cache allocations and CUDA context are
not a new CapyCTL memory domain; measure total process and pool usage in
TF2/TF12, including scratch, prompt cache and growth. No claim that all
new model families preallocate every full window is made.

An unchanged launch can change behavior: 1.3.0 adds no default journal;
1.3.1 only adds Hy4-flash on Metal; 1.3.2 changes Flash Next concurrent
prompt chunks to 3,072 and GLM dependent launches/expert-form selection;
1.3.3 shares long CUDA prompts (>32,768 remaining rows) with replies at
decode share 0.25, keeps Nemotron message-start states and coalesces
identical fills; 1.3.4 adds Flash Next background warm passes and unified
checkpoint-page admission; 1.3.5 steps Nemotron prompts between replies,
changes Qwen stop-set handling, enables Qwen dependent launches on sm_12x
and Flash Next fused readout; 1.3.6 expands formats and logging only when
requested; 1.3.7 fixes FP8 launch ordering, validates shard indexes,
changes draft-window memory pricing and reports cache-pressure holds.
Across the upgrade, default prompt-cache sizing can differ from the early
1.x full-window plan. New journals, reply logs, learning, traces, execution
witness and confidential mode remain opt-in. These are upstream statements,
not measured speed, token-equality or memory guarantees.

#### Release packaging and live evidence still owed

The 27 November release publishes `tensorfold-1.3.7-linux-aarch64.tar.gz`
(64,471,864 bytes, SHA-256
`9487e83d63cc5c12cf86994dffa72960ecdb2b3060516ac4926603a141f39ce3`)
and `tensorfold-1.3.7-linux-x86_64.tar.gz` (65,099,152 bytes, SHA-256
`3693872fadf625d9ef4527e48b13dd279448f6292ae97e06dcd8407a853469af`).
Each has a published `.tar.gz.sha256` and `.sha256.sig`; the checksum text
matches the release API's digest. This audit read the checksum text, not
the archive bytes, and did not verify signatures. Runtime docs specify
baseline CPU architectures, glibc 2.28 and embedded CUDA kernels; 1.3.7
adds sm_110/Thor with Qwen-only admission, not permission to run every
model on Thor. Keep the complete root, including `lib`, `VERSION`,
`SHA256SUMS` and any packaged captures. The guide verifies both archive
and root checksums before registration.

Run all rows below on **1.3.7**, recording the CapyCTL commit, architecture,
GPU, checkpoint revision, archive and installation digests, command and
closed environment names (never key values). The old table below remains
historical, not evidence for this version. No TF row is passed by this audit.

| Row | Required 1.3.7 evidence |
|---|---|
| TF1 | Detect from `VERSION` without execution; register the checksum-verified archive, confirm `--version` and save the actual `capabilities --json` with schema, required flags/env and families; native profile, no toolchain, explicit name collision beside 0.6.6, uncertified status and LMCache off. |
| TF2 | Exact rendered command, refused-connection loading, served name and eight admitted streams; cold/warm startup, startup model/stream/cache/scratch bytes, peak process/device and pool memory under eight full-window requests; prove the Ready cap and reserve 2 hold or report the mismatch. |
| TF3 | Collected and streamed chat, thinking on/off, greedy and sampled, reasoning/timing passthrough, CapyCTL salt refusal and drafted/plain token equality; one/eight-stream throughput versus the recorded baseline, not an inferred speedup. |
| TF4 | Refuse typed KV/draft/parking and native shapes with `multi_gpu_unsupported` and `group_shape_unsupported:tensorfold`; reserved config/socket/fd/proxy/PP/idle/confidential flags and forbidden env cannot bypass checks. Exercise cap-too-small refusal and compaction under standard/zero retention; use a genuinely unsupported family, since newer releases serve more families. |
| TF5 | Under eight active streams, wait for both work gauges to reach zero before signalling; leave answering busy work unsignalled at the bound; measure exit and memory release; parking remains refused. |
| TF6 | Four long requests, kill clients only after four running gauges, scrape every 100 ms, streamed and collected, three repeats; measure cancellation settlement; pre-output cancellation remains charged until verified stop and the 32-request safeguard restarts and serves again. |
| TF7 | Remote-host load reports and cancellation settlement: work/KV/timing families, per-request timings and forwarded histograms; open connections are not running work, and a parked/missing-gauge scrape stays unknown, never idle. |
| TF8 | Switch between non-coexisting deployments; 1.3.7 wakes by fresh launch within the Initialize bound and its completion-probe canary passes. |
| TF9 | The unchanged 0.6.6 profile still registers, starts, reads its own health contract, drains and stops; no native option/environment policy leaks into it. |
| TF10 | After probe and re-proof, only the owned loopback TCP listener exists; no Unix socket, inherited listener or peer listener is opened. |
| TF11 | Independently verify aarch64 and x86_64 archive/root checksums, version, grammar library and registration capabilities; retain published versus actual architecture/kernel/library evidence and coexistence with earlier profiles. |
| TF12 | Repeat exact-launch/readiness/startup-memory/request checks on each supported test architecture, compare 1.2.6 defaults with 1.3.7, test one/eight streams and effective-argument mismatch; idle unloading stays reserved. |
| TF13 | Drain-to-SIGTERM exit timing and 503 draining health; still-busy work is not signalled; unavailable or parked metrics cannot fabricate zero work. |
| TF14 | Repeat cancellation and remote-host protocols on 1.3.7; record measured stop times, pre-output uncertainty and load settlement. The new upstream cancel acknowledgement is not proof of completed work. |


**Amends (with the implementation):** `SPEC.md` §9.3 (a second TensorFold line), §10 (the
idle reading of a native TensorFold engine), §20 (T41); ADR 0023 §1 to §8 (each gains the
native line beside the Python one); ADR 0018 §1 (a third installation form: a release
archive holding one native binary); ADR 0025 (the cap on the native line); ADR 0028 §10
(the native line serves no group); ADR 0033 §10 (zero data retention refuses the native
line's compaction and disk-writing options).
**Related:** ADR 0008 (installations and fingerprints), ADR 0012 (deep parking and its
protections), ADR 0014 (A1, A7 and A23: start and wake bounds), ADR 0017 (version skew and
capability gating), ADR 0024 (parsers), ADR 0029 (llama.cpp, the bare-binary shape this
follows), ADR 0030 (decisions), ADR 0031 (custom engines and the listener check), ADR 0032
(cancelled-request settlement), ADR 0033 (LMCache), ADR 0035 (several GPUs on one host),
ADR 0036 (embeddings, proposed), ADR 0037 (trace context, proposed), ADR 0038 (TensorRT-LLM,
proposed).

## Context

Owner decisions of 2026-10-25 for CapyCTL 0.2.0: TensorFold 1.0.0, a native executable
written in Zig and not a pip upgrade, is installed at `~/tensorfold-1.0.0` on host A and is
to be qualified `restart_only` with Nemotron 3.5 Lightning 30B-A3B. TensorFold 0.6.x stays
supported. Owner decision 2026-10-27, question 1: TensorFold 1.1.5 is certified beside
1.0.0, and the owner approves installing it on host A (this ADR names the directory
`~/tensorfold-1.1.5`, the same layout as 1.0.0's). No lab host is reachable now, so this ADR
is a design from the engine's published source, its release archives and its checkpoint;
every claim about the running engine is marked as read or as inference, and the TF rows
below are the live check.

TensorFold 1.0.0 was published on 2026-10-07. It is no longer a Python package: a `pip
install` of the tag stops with directions to the binary, and the Python engine stays on
the 0.6 line (`setup.py:1-6`, `RELEASE-NOTES-1.0.0.md:43-45`). On CUDA it serves one
model family, Nemotron 3.5 Lightning on a GB10 (`README.md:33-54`). Newer native releases
exist (1.1.4 on 2026-10-24, 1.1.5 on 2026-10-25) and change parts of the interface this ADR
relies on (Evidence §9). This ADR covers the native 1.x line: 1.0.0 and 1.1.5 certified,
any other native version as an uncertified custom setup.

### What CapyCTL does for TensorFold 0.6.x today

| Concern | 0.6.x behaviour in CapyCTL | Where |
|---|---|---|
| Detection | `tensorfold-*.dist-info` in a Python environment; executes nothing | ADR 0023 §1, `crates/capyctl-agent/src/engines.rs:54-70` |
| Entry point and version | `<env>/bin/tensorfold`, `--version` | `crates/capyctl-agent/src/engines/resolve.rs:63`, `:343` |
| Registration checks | `ninja`, `nvcc`, `c++` on the closed launch PATH or `toolchain_missing` (exit 26); the Python capability probe (`core`, `deep_park`, `metrics`) | ADR 0023 §2, `crates/capyctl-agent/src/installation.rs:66-67`, `runtime_integrity.rs:59-60` |
| Launch | `serve <dir> --name --host 127.0.0.1 --port --no-update-check --backend cuda --snapshot-dir none --context <n> [--parallel <n>] [--kv-dtype] [--max-tokens] [--thinking/--no-thinking] [--drafter none]` | `crates/capyctl-adapters/src/tensorfold/args.rs:192-209`, `:278-335` |
| Environment | `TENSORFOLD_NO_UPDATE_CHECK=1`, `HF_HUB_OFFLINE=1`, `TRANSFORMERS_OFFLINE=1`, `TORCH_EXTENSIONS_DIR`, `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` (the declared Ready allocation), `TF_NCCL_LIB` for a group member, `DO_NOT_TRACK=1` | `args.rs:340-365`, `:401-419` |
| Reserved options | `--host --port --name --alias --backend --context --tp --rank --master --master-port --snapshot-dir --no-update-check --api-key --api-key-file --metrics-open`, checked with the abbreviation rule | `crates/capyctl-config/src/engine_policy.rs:239-255` |
| Readiness | `/health` `"ok": true`, the served name in `/v1/models`, then the chat probe | `crates/capyctl-adapters/src/tensorfold/adapter.rs:138-151` |
| Idle signal (drain, stop, cancelled requests) | `/health` `busy: false` and `requests_running: 0`; counters that disagree are busy; a `/health` without either field is unanswered | `tensorfold/http.rs:18-27`, `:85-98`, `adapter.rs:198-207` |
| Abort | the router closes the engine connection; `cancel_work` answers `Uncertain` | `adapter.rs:183-191`, ADR 0032 item 6 |
| Load reports | `tensorfold:requests_running`, `requests_waiting`, `kv_cache_usage_ratio` from `/metrics`, forced to at least one running request unless `/health` reads idle | `crates/capyctl-agent/src/load.rs:159-163`, `:482-494` |
| Memory | `resources` required; the declared Ready allocation is TensorFold's cap; streams' caches grow by use inside it | ADR 0023 §4, ADR 0025 |
| Start bound | 1800 s for a first kernel build; request deadline at least 1800 s | `crates/capyctl-config/src/effective/timeouts.rs:40`, `:216-217` |
| Release check | off on every launch (`--no-update-check`, `TENSORFOLD_NO_UPDATE_CHECK=1`) | `crates/capyctl-adapters/src/engine_telemetry.rs:24-26` |
| Parking | `restart_only`; `deep` and `host_backed` refused `capability_missing` | ADR 0023 §4, §6 |
| LMCache | off: `engine_unsupported`, "TensorFold has no LMCache integration" | ADR 0033 §2 |

### What was read

Read on 2026-10-25; no engine was run and no lab host was used.

- TensorFold [v1.0.0](https://github.com/ashhart/TensorFold/tree/v1.0.0), an annotated tag
  on commit `8b003018a090`. Paths below are under `zig/src/` at that commit unless they name
  a top-level file. Line references are to that commit.
- The release asset `tensorfold-1.0.0-linux-aarch64.tar.gz` (1,811,749 bytes, SHA-256
  `d33a249fa669558c5227f4977759b1fa9e0af407f7f05cae088333d6cc909b61`, matching the
  release's own `.sha256` file and its asset digest), unpacked in a cache directory of the
  maintainer's workstation and read only: `file`, `readelf -d`, `sha256sum -c SHA256SUMS`
  (all 51 lines pass). The aarch64 binary was not executed.
- The checkpoint
  [`TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit`](https://huggingface.co/TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit)
  at revision `d9d758fb83953437f7263256b0d96157e2a348b8`: the Hub's file list with sizes,
  `config.json` and the model card.
- For 1.1.5: [v1.1.5](https://github.com/ashhart/TensorFold/tree/v1.1.5), commit
  `84e0d56`, read on 2026-10-27: `zig/src/server/status_routes.zig`, `server/cli.zig`,
  `server/serve.zig`, `server/engines.zig`, `server/idle_unload.zig`,
  `server/idle_unload_policy.zig`, `server/metrics.zig`, `server/cli_capabilities.zig`,
  `native/cuda.zig`, `native/cuda_memory.zig`, `docs/api.md` and `CHANGELOG.md`. Paths in
  Evidence §9 are at that commit. The release's
  `tensorfold-1.1.5-linux-aarch64.tar.gz` (35,077,102 bytes, asset digest
  `sha256:982bda5878a843b59d96b52bd4b76f98e967a527cfc2f51466977b727b0dc618`) was listed
  from the release, not downloaded or unpacked.

## Evidence

### 1. Distribution and identity

- The Linux archive holds `bin/tensorfold-native` (3,177,672 bytes, an aarch64 ELF whose only
  `NEEDED` entries are `libc.so.6`, `libpthread.so.0` and `libdl.so.2`; `libcuda.so.1`
  comes from the driver at run time), an empty `lib/` "reserved for future adjacent runtime
  libraries", `share/tensorfold/cuda/sm121/aot.json` and 46 `cubins/*.cubin`, `VERSION`
  (`1.0.0`), `RUNTIME.md`, `SHA256SUMS` over every other file, and license notices. CUDA
  fatbins are embedded in the binary; Nemotron also needs the `aot.json` and `cubins`
  directory, found at `share/tensorfold/cuda/sm<capability>/` beside the binary unless
  `TENSORFOLD_CUDA_KERNELS` names another (`RUNTIME.md:9-14`,
  `native/cuda.zig:78-83`, `:330-334`). The kernel set is code the engine loads, so it is
  part of the installation's identity.
- `tensorfold-native --version` prints `tensorfold-native 1.0.0` on standard output and
  needs no model, driver or GPU (`server/main.zig:18-22`). `tensorfold-native
  capabilities --json` prints a document with `schema: 1`, `engine: "zig"`, the version,
  the chip, the backends, the families with their weight formats, every flag the binary
  serves with its allowed values, and the environment variables it honours
  (`server/main.zig:34-39`, `server/cli.zig:260-288`). Reading the chip opens the CUDA
  driver and asks the device's compute capability; it creates no context and answers
  `null` without a driver (`native/cuda.zig:24-35`).
- The runbook installs by archive plus checksum and says to keep `bin`, `lib` and `share`
  together (`RUNBOOK.md:59-88`). Upgrading is unpacking a new archive and restarting from
  it (`RUNBOOK.md:129-131`).

### 2. Command line

- `serve MODEL [flags]` parses one flag table (`server/cli.zig:30-92`). Names are matched
  **exactly**; `--name=value` is split at `=`; there is no abbreviation and no `_` to `-`
  folding (`server/cli.zig:136-139`, `:160-162`). 0.6's argparse accepted abbreviations,
  which is why ADR 0023 checks options with the prefix rule.
- A flag the native engine does not serve is refused at start with exit 2 and "`<flag>` is
  not served by the native engine yet; serve this command with --engine python"
  (`server/cli.zig:174-177`). Among them: `--drafter`, `--kv-dtype`, `--tp`, `--rank`,
  `--master`, `--master-port`, `--vision`, `--vision-urls`, `--lane-kernels`,
  `--precision`, `--prefill-fp8` (`server/cli.zig:39-43`, `:61-65`, `:81-88`). So
  CapyCTL's 0.6 command, which renders `--drafter none` unless drafts are named or turned
  off (`crates/capyctl-adapters/src/tensorfold/args.rs:332-334`), fails on 1.0 before it
  loads anything.
- Served flags CapyCTL cares about: `--host`, `--port`, `--name`, `--alias`, `--api-key`,
  `--api-key-file`, `--metrics-open`, `--dashboard`, `--context`, `--speed-up` (two-Mac
  Metal pairing), `--max-tokens`, sampling defaults, `--thinking`/`--no-thinking`,
  `--reasoning-effort`, `--thinking-budget`, `--loop-guard`, `--no-drafts`, `--keep-warm`
  (Metal only, `README.md:110`), `--compact-at`, `--compact-keep`, `--compact-memory`,
  `--prompt-cache-gib` and `--prompt-cache-over-cap` (Flash Next on Metal), `--snapshot-dir
  none` and `--max-snapshots 0` (only those values), `--parallel`, `--no-update-check` ("an
  accepted compatibility switch", `README.md:119`), `--backend` (`auto` or `cuda` on
  Linux), and on the CUDA build `--device` (a GPU ordinal) and `--segments`
  (`server/cli.zig:24-27`, `:31-91`).
- `--parallel auto` is 8; a number is a fixed count, and an engine whose memory fits fewer
  streams refuses rather than serving fewer (`server/cli.zig:237-248`,
  `native/cuda_memory.zig:73-79`). CapyCTL renders a number, so 1.0 fails closed where 0.6
  grew into its budget.
- `--context` bounds prompt plus reply. Unset, Nemotron's CUDA default is 16,384; `0` is the
  model's own window; a value above the window is refused (`families/nemotron/cuda_engine.zig:18`,
  `native/cuda.zig:69-76`, `:294-302`).
- The model is a directory, or a repository id already in the Hugging Face cache. `serve`
  never downloads (`server/hub.zig:22-50`); only `tensorfold pull` does.
- Variables honoured: `TENSORFOLD_API_KEY`, `TENSORFOLD_NO_LIVE`, `TENSORFOLD_SEED_SALT`,
  `TENSORFOLD_REQUEST_LOG`, `TENSORFOLD_NO_UPDATE_CHECK`, `HF_HOME`, `HF_HUB_CACHE`,
  `HF_HUB_OFFLINE`, and on CUDA `TF_CUDA_DEVICE`, `TF_CUDA_SEGMENTS`,
  `TENSORFOLD_CUDA_KERNELS`, `TENSORFOLD_MEMORY_RESERVE_GIB`, `TENSORFOLD_CUDA_MEMORY_LIMIT_GB`
  (`server/cli.zig:94-96`). `TENSORFOLD_REQUEST_LOG` appends every chat and completion body
  to a file "for replays" (`server/request_log.zig:1`).

### 3. Readiness surfaces

- The listener opens only after the engine has loaded the checkpoint, built its CUDA graphs
  and measured its rounds: `main` opens the engine (`server/main.zig:53-59`) before
  `serve.run` binds the socket (`server/serve.zig:132-142`). Until then a connection is
  refused; there is no 503 loading phase on 1.0.
- `GET /health` answers 200 `{"status": "ok", "model": <served name>, "model_ids": [...],
  "max_batch_size": <streams admitted>, "warming": false, "memory": {"active", "cache",
  "peak"}, "live": {"connections", "waiting", "decode_tokens_per_second",
  "prefill_tokens_per_second"}}` (`server/status_routes.zig:13-34`). It has **no `ok`, no
  `busy` and no `requests_running`**. With an API key configured it answers only
  `{"status": "ok"}` (`:14`). `live.connections` is running plus waiting requests, not open
  HTTP connections (`server/live.zig:15-24`). `warming` is a field of the status structure
  that the CUDA lane host never sets (`core/engine_api.zig:169`,
  `core/lane_host.zig:154-174`).
- So CapyCTL's 0.6 reads fail on 1.0: readiness waits for `"ok": true` forever
  (`crates/capyctl-adapters/src/tensorfold/adapter.rs:140-143`), and the idle read reports
  "health has no busy" as an unanswered engine (`tensorfold/http.rs:89-92`,
  `adapter.rs:205`), which the stop path treats as safe to signal at the bound.
- `GET /v1/models` lists the served name and aliases (`server/status_routes.zig:36-51`).

### 4. Work counters, cancellation and stop

- The lane host's status, read under its one mutex, gives `running` (admitted streams) and
  `waiting` (queued jobs) (`core/lane_host.zig:154-174`). `/metrics` renders both from one
  status read as `tensorfold:requests_running` and `tensorfold:requests_waiting`
  (`server/metrics.zig:90-93`, `:112-113`), the same names 0.6 used. It also renders
  `tensorfold:kv_cache_usage_ratio{pool="i"}` per live stream, the
  `request_latency_seconds` and `time_to_first_token_seconds` histograms CapyCTL forwards
  today, `request_time_per_output_token_seconds`, `device_memory_bytes` and
  `device_memory_peak_bytes` on CUDA, `client_disconnections_total`, and vLLM-named mirrors
  (`server/metrics.zig:112-143`). CapyCTL's load parser already prefers the `tensorfold:`
  families over the mirrors (`crates/capyctl-agent/src/load.rs:213-217`).
- The submit queue is unbounded; `Busy` (HTTP 503) comes only from an allocation failure
  (`core/lane_host.zig:124-144`, `server/chat.zig:226-229`, `server/errors.zig:48`).
- A request in its HTTP handler, before it is submitted (template, tokenization), is in
  neither count. That is the in-transit case ADR 0032 names for every engine; SPEC §10 as
  amended by owner decision 6 of 2026-10-21 already settles on an idle reading only a
  request the engine answered.
- Client disconnect: the handler polls its connection every 50 ms and then cancels the
  request (`server/chat.zig:424-452`, the wait at `:438`, the check at `:445`). The engine
  ends a cancelled request between rounds and still reports it finished
  (`core/engine_api.zig:185-186`); the handler waits for that end before it returns
  (`server/chat.zig:408-421`). No request ID that CapyCTL assigns reaches the engine or
  comes back, and there is no abort route (`server/routes.zig:38-66`), so ADR 0032's
  per-request proof is not available. `client_disconnections_total` is a count, which ADR
  0032 §4 rejects as evidence.
- SIGTERM and SIGINT stop accepting; the server then waits at most 2 s for open
  connections and exits 0, even with replies still open (`server/serve.zig:21-29`,
  `:158-165`). CapyCTL drains before it signals, so nothing of its own is open then.

### 5. Memory admission

- On a unified device (GB10) the pool is `/proc/meminfo`'s `MemTotal` and `MemAvailable`;
  on a discrete device, CUDA's counts (`native/cuda.zig:108-128`,
  `native/cuda_memory.zig:81-85`).
- The engine's room is `MemAvailable` less a reserve, and with
  `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` set, at most the cap less what the process already
  holds (`native/cuda_memory.zig:33-46`). The reserve is `TENSORFOLD_MEMORY_RESERVE_GIB`
  (at least 2 GiB), else a tenth of the pool and at least 4 GiB (`:48-56`): about 12 GiB on
  a GB10 [INFERENCE from its memory size; not read on host A].
- Before loading, the checkpoint's `.safetensors` bytes must fit the room; after loading,
  the room left must fit `--parallel` streams of `stream_bytes` each, each sized for the
  full window (`native/cuda.zig:335-356`). Each admitted stream allocates its whole buffer
  in one piece when it starts (`families/nemotron/cuda_state.zig:84-88`). So the peak is the
  model plus `--parallel` full-window streams; nothing grows past what the start admitted.
  This removes the growth ADR 0025 found on 0.6, where the streams' caches grew into the
  budget by use.
- The startup line prints the device, the model's measured bytes, the stream count, each
  stream's bytes at the window and the reserve (`native/cuda.zig:360-362`).
- Per stream, from `families/nemotron/cuda_state.zig:30-37` and
  `families/nemotron/cuda_mtp.zig:109-121` with this checkpoint's `config.json`: the
  window is rounded up to 512 keys after adding 16 verify rows
  (`families/nemotron/cuda_engine.zig:96-97`); each key costs 6,144 bytes in the six
  attention layers (2 KV heads of 128, BF16, keys and values) and 1,024 bytes in the MTP
  head's attention; the 23 Mamba-2 layers' state, convolution and verify buffers are fixed
  at about 64 MiB. Computed (not measured):

  | `--context` | One stream | 8 streams |
  |---|---|---|
  | 16,384 (the engine's default) | 0.18 GiB | 1.40 GiB |
  | 32,768 | 0.29 GiB | 2.28 GiB |
  | 131,072 | 0.94 GiB | 7.53 GiB |
  | 262,144 (the model's window) | 1.82 GiB | 14.53 GiB |

  Scratch buffers, CUDA graphs and the CUDA context come on top and were not computed.

### 6. Models

- The CUDA build registers one family, `nemotron_h`, reading one weight format,
  `mlx-q4g64` (MLX affine 4-bit, group 64) (`native/cuda.zig:11-20`,
  `families/nemotron/cuda_native.zig:11-12`). Any other `model_type` is refused at start:
  "the native CUDA engine has no backend for X checkpoints yet" (`native/cuda.zig:284-291`).
  The format name comes from `config.json` `quantization.bits` and `group_size`
  (`cli/hub.zig:117-128`). Qwen3.8-27B, Bonsai, Gemma 4, Qwen3.6 and DeepSeek-V4 stay on
  the Python line (`RELEASE-NOTES-1.0.0.md:17`).
- Qualified on CUDA: "Nemotron 3.5 Lightning 30B-A3B, MLX affine 4-bit, group 64, included
  MTP head", checkpoint `TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit`
  (`README.md:38-45`). The README and release notes say greedy and sampled
  (`README.md:54`, `RELEASE-NOTES-1.0.0.md:39-41`); the runbook says greedy and lists
  sampling gaps (`RUNBOOK.md:63`, `:87`). The two disagree; the TF rows run both.
- The checkpoint at `d9d758fb83953437f7263256b0d96157e2a348b8` (OpenMDW 1.1, not gated):
  four weight shards and `mtp-4bit.safetensors` (751,638,984 bytes), 18,527,064,363 bytes of
  safetensors (17.25 GiB) and 18,544,234,457 bytes in all. `config.json`: `model_type
  nemotron_h`, 52 layers (23 Mamba-2, 23 MoE, 6 attention), 2 KV heads of 128,
  `max_position_embeddings` 262,144, `quantization` affine 4-bit group 64. It is the same
  revision CapyCTL already runs on TensorFold 0.6.6 under its earlier repository id
  (`docs/examples/deployment-tensorfold.yaml`, `scripts/live/quick-check/remote.sh:34`);
  the earlier id answers the Hub with a redirect to this one.
- Concurrency: on CUDA, Nemotron's concurrent requests share each round
  (`README.md:54`). On 0.6.3 to 0.6.5, Nemotron-H ran one request at a time on CUDA
  whatever `--parallel` said (ADR 0023 §4 amendment).
- Replies carry the `tensorfold` object with `time_to_first_token`, `prefill_seconds`,
  `tokens_per_second`, `token_sha` and drafting counts (`server/chat.zig:501-530`); the
  router's per-request figures already read the first two
  (`crates/capyctl-router/src/engine_metrics.rs:6-8`). Completions return no token ids
  (no `return_token_ids` handling outside the Responses translation), so the completion
  probe answers with text, which a single launch's wake canary accepts (owner decision
  2026-10-09). `cache_salt` is not read anywhere in the server. Unknown request fields are
  ignored [INFERENCE: `server/fields.zig` refuses only named fields such as `n` above 1,
  `logprobs` and media parts; TF3 confirms with the completion probe's fields].

### 7. Parking

The native route table has no sleep, release or unload route (`server/routes.zig:38-66`).
`--keep-warm` keeps a Metal GPU busy while idle; on CUDA the engine has no keepalive target
and the flag does nothing (`server/server.zig:76-86`, `core/engine_api.zig` `keepalive`
"null when the backend is not Metal"). 1.0 is `restart_only` as 0.6 is.

### 8. Network, release check and telemetry

- `serve` makes no outbound connection: the only HTTP client is in `cli/pull.zig`. There is
  no release check in the 1.0 server; `--no-update-check` and `TENSORFOLD_NO_UPDATE_CHECK`
  are accepted and do nothing (`README.md:119`, `server/cli.zig:79`, `:95`).
- No usage reporting, no W3C trace context and no OTLP export: no `traceparent`, OTLP or
  OpenTelemetry string appears in the source.
- A listener on a non-loopback address without a key only warns (`server/serve.zig:91`).

### 9. TensorFold 1.1.5

Read at v1.1.5 (commit `84e0d56`, published 2026-10-25). Paths are under `zig/src/` at that
commit.

- **`/health`.** While the server drains after a stop signal it answers 503
  `{"status": "draining", "requests_in_progress": n}`; when the engine reports itself
  unhealthy it answers 503 `{"status": "unavailable"}`; otherwise 200 with the 1.0 fields
  (`status: ok`, `model`, `model_ids`, `max_batch_size`, `warming`, `memory`, `live`),
  plus `policy`, `memory.limit`, and `version`, `backend` and `device` when known; with a
  key configured, only `{"status": "ok"}` (`server/status_routes.zig:14-24`, `:27-65`).
  An engine becomes unhealthy on a sticky CUDA context fault (`CHANGELOG.md:119`) and
  while `--idle-unload` has closed it (`server/idle_unload.zig:84-90`, `:347-349`).
- **`--idle-unload SECONDS`.** Off by default (`0`); above 0 the engine closes after that
  many idle seconds, freeing the model's memory, and the next request reloads it through
  the same open the server started with; while closed, `/health` answers 503 and
  `/metrics` renders `requests_running` and `requests_waiting` as 0 without reading the
  engine (`server/cli.zig:95`, `:205`, `:294`; `server/idle_unload.zig:114-133`;
  `server/metrics.zig:96-112`; `CHANGELOG.md:89`). Only GLM CUDA with two or more ranks
  refuses it (`server/idle_unload_policy.zig:4-10`). An engine that unloads itself on its
  own timer contradicts SPEC §6.5 (the idle policy is CapyCTL's), and while unloaded it
  holds less than its charge and reloads without CapyCTL's admission.
- **Listener and stop.** The listener still opens only after the engine has opened
  (`server/serve.zig:197-223`). On SIGTERM it stays open through a drain: new requests get
  503, work in progress has `TF_DRAIN_S` seconds (default 20) to finish, then the server
  waits at most 2 s for open connections and exits (`server/serve.zig:146`, `:245-260`,
  `:266-272`). 1.0's stop was the 2 s wait alone.
- **Host and origin admission.** On a loopback bind the server accepts a `Host` naming
  `localhost` or a loopback IP at any port and answers 403 to any other; `--allowed-host`
  and `--allowed-origin` widen that admission (`docs/api.md:32-40`, `server/cli.zig:43-44`).
  `--allowed-controls` filters speech controls (`docs/speech-controls.md:3`).
- **Flags.** The 1.0 flags CapyCTL renders are all served natively
  (`server/cli.zig:64-123`). New native flags beside them: `--drafter`
  (`server/cli.zig:101`), `--tp`, `--rank`, `--master` and `--master-port` where the build
  serves tensor parallelism (`:124-127`), `--record` (`:103`), `--learn`, `--learn-dir`,
  `--learn-gib`, `--learn-min-free-gib`, `--learn-conversations`, `--learn-daily-gib`
  (`:139-144`), `--recall`, `--recall-dir`, `--recall-gib`, `--recall-read-only`
  (`:146-149`), `--cortheon` (`:151`), `--slide` and `--slide-graph` (`:99-100`).
  `--kv-dtype` stays unserved (`:130`). `--learn-conversations` writes every conversation's
  prompt states to disk (`CHANGELOG.md:503`); `--cortheon` runs web search and fetch from
  the server (`server/serve.zig:236`) and `BRAVE_SEARCH_API_KEY` joins the honoured
  variables (`server/cli.zig:155-156`). An unserved flag is refused at start naming the
  Python engine 0.6.6 and its pip command (`server/cli.zig:281`, `:284`).
- **Capabilities, models and memory.** `capabilities --json` still carries `schema: 1` and
  `engine: "zig"` (`server/cli_capabilities.zig:6`). The CUDA build registers ten families
  beside Nemotron-H, among them GLM, Qwen3.5, Flash Next and Gemma 4
  (`native/cuda.zig:30-35`). The reserve keeps its 1.0 rule on a unified device: at least
  2 GiB when set, else a tenth of the pool and at least 4 GiB
  (`native/cuda_memory.zig:115-131`). `/metrics` keeps `tensorfold:requests_running` and
  `tensorfold:requests_waiting` from one status read (`server/metrics.zig:153-154`).
  [INFERENCE: the 1.1.5 archive keeps 1.0's layout (`bin/tensorfold-native`, `VERSION`,
  `SHA256SUMS`, the kernel set) and Nemotron's full-window admission at start; the archive
  was not unpacked and TF11 and TF12 confirm both.]

### Summary

| | TensorFold 0.6.x | TensorFold 1.0.0 | CapyCTL consequence |
|---|---|---|---|
| Form | Python environment, `bin/tensorfold`, dist-info | archive with `bin/tensorfold-native`, `VERSION`, `SHA256SUMS`, kernel set | a second registration form |
| Build at start | torch extensions, compiler on PATH | none | no toolchain check, no extensions directory, no 1800 s bound |
| Parser | argparse, abbreviations | exact names; unserved flags refused | exact-name policy; `--drafter none` and `--kv-dtype` never rendered |
| Readiness | `/health` `ok`, 503 while loading | no listener until loaded; `/health` `status: ok`, `model_ids` | native readiness read |
| Idle signal | `/health` `busy`, `requests_running` | `/metrics` `requests_running`, `requests_waiting`, one snapshot | native idle read; no `/health` fold in load reports |
| Memory | grows by use inside the cap | admitted in full at start; cap and reserve | charge = model + streams × full window |
| Models on CUDA | many families | `nemotron_h`, `mlx-q4g64` only | refusal from the capabilities document |
| Groups | `--tp 2` across two hosts | none on CUDA | `multi_gpu_unsupported` on one host; `group_shape_unsupported:tensorfold` across hosts |
| Parking | none | none | `restart_only` |
| Release check | on unless turned off | none | the switch stays rendered |

## Decision

### 1. One engine kind, two lines

The native line stays the engine kind `tensorfold` in every closed set, with one adapter
module, `crates/capyctl-adapters/src/tensorfold/`, that serves two **lines**: `python`
(0.6.x, ADR 0023 as it stands) and `native` (1.x). The line is a property of the
installation, fixed at registration from its form (a Python environment with a
`tensorfold-*.dist-info`, or a release root holding `bin/tensorfold-native`), never from
comparing version strings. It is written to the profile as `line: native` (absent means
`python`, so every existing `engines.yaml` keeps its meaning), carried into the effective
configuration and the frozen revision, and so pinned per deployment: a profile that changes
line changes its build fingerprint, which is drift (ADR 0008).

What the two lines share: the engine kind, restart-only residency, no engine key, the
forwarder (`cache_salt` refused, responses passed through with the `tensorfold` object),
the shared wait before a stop signal (`tensorfold::wait_idle`), the Initialize skeleton
(spawn through the director's tool, watch the process, probe once), the `resources`
requirement and the short form, `--parallel` handling and its default of 8, and the load
report's metric names. What differs, and only there, branches on the line: registration,
rendering and environment, the reserved and sensitive option tables, resolution refusals,
the readiness read, the idle read, the load report's `/health` fold and the start bounds.

*Alternatives:* a new engine kind (`tensorfold-native`), rejected in "Alternatives
considered"; branching on the version number, rejected because 1.1.5 differs from 1.0.0
in readable ways that the readiness and stop reads handle per version (Evidence §9) and a
0.6-line build numbered 1.x cannot be ruled out.

### 2. Registration of a binary

The native installation is the archive's root directory, the directory above
`bin/tensorfold-native` (`~/tensorfold-1.0.0` on host A).

- **Detect** finds an executable regular file named `tensorfold-native` in `PATH` entries,
  in `bin/` of each directory directly in the home directory (`~/*/bin`, which covers
  `~/tensorfold-1.0.0`), in `/opt/*/bin`, `/usr/local/bin` and every `--path`, with ADR
  0018 §1's bounds, following no symlink out of its root and executing nothing. The version
  is the root's `VERSION` file (one line, at most 32 bytes, a `MAJOR.MINOR.PATCH`), else
  `unknown` until `add`. The line is `native`.
- **Add** takes the binary, its `bin` directory or the root, resolves lexically, and then,
  because the operator named it:
  1. runs the bounded version check (ADR 0018 §1: 60 s, 4 KiB, cleared environment, own
     process group) reading **standard output** for `tensorfold-native <version>`; a
     `VERSION` file that disagrees is `engine_version_failed`;
  2. when the root holds `SHA256SUMS`, checks every listed file against it (each path
     relative and inside the root, no symlink followed out); a missing or different file
     refuses the installation `engine_unsupported`, naming the first file and saying the
     archive was changed after it was unpacked; a root without `SHA256SUMS` registers and
     `engine list` says the publisher's list was absent;
  3. runs `capabilities --json` under the same bounds (64 KiB) and requires `schema` 1,
     `engine` `"zig"`, `version` equal to the checked version, `cuda` among `backends`, and
     among `serve.flags` every flag CapyCTL renders (`--host`, `--port`, `--name`,
     `--context`, `--parallel`, `--backend` with value `cuda`, `--snapshot-dir` with value
     `none`, `--no-update-check`, `--max-tokens`, `--thinking`, `--no-thinking`,
     `--no-drafts`) and `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` among `env`; anything missing is
     `engine_unsupported`, naming it. The document's `families` are recorded on the profile
     (§7). This replaces the Python capability probe for the native line, which has nothing
     to import (`runtime_integrity::required_files` is empty for it);
  4. measures the ADR 0008 fingerprint (below) and writes the profile with
     `security.deep_park: disabled`; `--deep-park enabled` is refused `capability_missing`,
     as for 0.6.
- **No toolchain check.** Nothing compiles at run time, so `toolchain_missing` never
  applies to the native line and `--cuda-home` is not asked for.
- **Fingerprint** (ADR 0008): the canonical manifest over every regular file under the
  root (the binary, `share/tensorfold/cuda/**`, `lib/**`, `VERSION`, `SHA256SUMS`, the
  notices), bounded as ADR 0008's walk. The kernel set is loaded code and must be covered;
  a digest of the binary alone would miss a replaced cubin. `build_fingerprint` is the
  checked version (`1.0.0`, `1.1.5`).
- **Profile name** (owner decision 2026-10-27, question 6). `engine add` names a native
  profile `tensorfold` when no profile of that name exists; when one does (typically the 0.6
  profile), `add` refuses without writing anything and asks the operator to pass `--name`
  (for example `--name tensorfold-1.1.5`). It never renames or replaces an existing profile.
- **The role's own engine.** `local_engine.tensorfold`, `--tensorfold-bin` and
  `CAPYCTL_TENSORFOLD_BIN` also take a `tensorfold-native` path; the line follows from the
  file name, and the toolchain check runs only for the Python line.
- **Kind detection on add.** A path ending in `bin/tensorfold` resolves as today (a Python
  environment, or refused when there is none); a file named `tensorfold-native`, or a
  directory holding `bin/tensorfold-native`, is the native line. A `tensorfold` file
  outside a Python environment is refused `engine_unsupported`, saying the native release
  is registered by its `tensorfold-native` binary.

### 3. Certified versions (owner decision 2026-10-27, question 1)

The verified set gains `(tensorfold, "1.0.0")` and `(tensorfold, "1.1.5")` for the native
line, each once its TF rows pass (TF1 to TF10 for 1.0.0, TF11 to TF14 for 1.1.5). Every
other native version (another 1.0.x, 1.1.0 to 1.1.4, a later release) registers when §2's
checks pass and runs as an uncertified custom setup: it is never refused for its version,
and `engine list`, `capyctl status deployment` and `validate config` show it as not
certified, naming the certified versions. §2's checks still refuse an installation
CapyCTL cannot drive (a changed archive, a version line it cannot read, a capabilities
document without a flag CapyCTL renders); those are not certification refusals. An
uncertified version gets the reads of the nearest certified version below it (1.1.5's
for any version from 1.1.5 on, 1.0.0's otherwise), and the readiness and idle reads of
§9 and §10 accept both shapes, so a version between the two still reads correctly
[INFERENCE: versions between 1.0.0 and 1.1.5 were not read]. The Python line keeps its
verified set (0.6.0, 0.6.1, 0.6.2, 0.6.3, 0.6.5, 0.6.6).

### 4. Launch

```text
<root>/bin/tensorfold-native serve <model dir> --name <served> --host 127.0.0.1
  --port <port> --no-update-check --backend cuda --snapshot-dir none
  --context <n> --parallel <n> [--max-tokens <n>] [--thinking | --no-thinking]
  [host args] [extra args]
```

- `--context` is always rendered from the required `context_length`; `--parallel` follows
  ADR 0023 §4's amendment unchanged (declared, else 8, else the host's or extra arguments'
  own `--parallel`, never both). A number makes 1.0 refuse rather than serve fewer streams
  (Evidence §2), which keeps the charge honest.
- Nothing is rendered for drafts: the native engine drafts with the checkpoint's own MTP
  head; 1.0 has no `--drafter`, and 1.1.5's is refused by CapyCTL (§6). `--no-drafts` is an
  ordinary extra argument.
- `--no-update-check` stays rendered, and the environment keeps
  `TENSORFOLD_NO_UPDATE_CHECK=1`, although neither 1.0 nor 1.1.5 has a release check
  (Evidence §8): the switch costs nothing and stays effective if a later release adds one.
- **Reserved** on the native line (refused in host and extra arguments, checked by exact
  name, with `--name=value` split at `=`): `--host`, `--port`, `--name`, `--alias`,
  `--backend`, `--context`, `--api-key`, `--api-key-file`, `--metrics-open`,
  `--snapshot-dir`, `--max-snapshots`, `--no-update-check`, `--device` (CapyCTL pins the
  GPU with `CUDA_VISIBLE_DEVICES`, and the engine's default ordinal 0 is the pinned
  device), `--speed-up` (two-Mac Metal pairing, a topology CapyCTL does not run),
  `--dashboard` (an extra page and `/stats` route on the engine's port), and, served from
  1.1.5 (Evidence §9): `--idle-unload` (the idle policy is CapyCTL's, SPEC §6.5; its
  default 0 is left in place and nothing is rendered), `--allowed-host` and
  `--allowed-origin` (CapyCTL is the engine's only client and reaches it at `127.0.0.1`),
  `--cortheon` (outbound web requests from the engine), and `--tp`, `--rank`, `--master`,
  `--master-port` (no group, §13). These are safety and ownership refusals and apply to
  every native version, certified or not.
- **Typed:** `--max-tokens` (`engine_config.tensorfold.max_tokens`) and `--thinking` /
  `--no-thinking` (`engine_config.tensorfold.thinking`) as on 0.6. `kv_cache_dtype` has no
  native flag (§6).
- **Ordinary:** every other served flag, among them sampling defaults,
  `--reasoning-effort`, `--thinking-budget`, `--loop-guard`, `--no-drafts`, `--segments`,
  the compaction options `--compact-at`, `--compact-keep` and `--compact-memory` (owner
  decision 2026-10-27, question 4), 1.1.5's `--record`, `--learn*`, `--recall*`, `--slide`,
  `--slide-graph` and `--allowed-controls`, and the Metal-only `--keep-warm`,
  `--prompt-cache-gib` and `--prompt-cache-over-cap`, which do nothing on CUDA. A flag the
  binary does not serve is refused by the binary at start; the launch failure names it and
  says that this native release does not serve it and a 0.6 installation may, replacing
  the engine's "serve this command with --engine python" (1.0) and "the Python engine 0.6.6
  serves it: python -m pip install ..." (1.1.5), which mean nothing to a CapyCTL user
  (`crates/capyctl-adapters/src/launch_failure.rs` learns both messages).
- **Zero data retention** (owner decision 2026-10-27, question 4). Under `retention: zero`
  (ADR 0033 §10), compaction is off: a deployment whose host or extra arguments carry
  `--compact-at`, `--compact-keep` or `--compact-memory` is refused
  `retention_zero:compaction` (exit 5), and one carrying an option that writes request
  state to disk (`--compact-memory` included, and 1.1.5's `--record`, `--learn`,
  `--learn-dir`, `--learn-conversations`, `--recall`, `--recall-dir`) is refused
  `retention_zero:engine_disk` (exit 5). The refusal follows ADR 0033 §10's rule for
  `lmcache: required`: an option the operator asked for is refused, not silently dropped,
  at resolution when the deployment sets `retention: zero` and at placement when the host
  does. Compaction is off by default in the engine (`compact_auto` false,
  `server/cli.zig:206` at v1.1.5), so CapyCTL renders nothing for it either way
  [INFERENCE: 1.0.0's default was not re-read; TF4 confirms on 1.0.0].
- CapyCTL never renders the option with the prefix rule on this line: the parser cannot
  expand an abbreviation, so exact names are the whole check, and the binary refuses the
  rest.

### 5. Environment

The native line's closed environment (SPEC §13.3) is: `PATH` (the closed system PATH, no
CUDA or installation `bin`, since the binary runs nothing), `HOME`, `CUDA_VISIBLE_DEVICES`,
`CUDA_DEVICE_ORDER`, `HF_HUB_OFFLINE=1`, `TENSORFOLD_NO_UPDATE_CHECK=1`,
`TENSORFOLD_CUDA_MEMORY_LIMIT_GB` (§8), `TENSORFOLD_MEMORY_RESERVE_GIB=2` (§8, owner
decision 2026-10-27, question 3), `CAPYCTL_ENGINE_LOG`, `DO_NOT_TRACK=1` under the host's
`engine_telemetry: off` (`engine_telemetry.rs`), and the resolved engine environment's
approved names. Dropped from the 0.6 list for this line: `TORCH_EXTENSIONS_DIR`, `CUDA_HOME`,
`MAX_JOBS`, `FLASHINFER_NVCC_THREADS`, `TRANSFORMERS_OFFLINE` and `TF_NCCL_LIB`. Never
carried, and refused as `--approve-env` names on a native profile: `TENSORFOLD_API_KEY`
(CapyCTL owns authentication, ADR 0023 §3), `TENSORFOLD_REQUEST_LOG` (writes every request
body to a file), `TENSORFOLD_CUDA_KERNELS` (would load kernels from outside the measured
installation), `TF_CUDA_DEVICE` (the pinned device is ordinal 0), `TF_CUDA_SEGMENTS`
(`--segments` is the ordinary spelling) and `BRAVE_SEARCH_API_KEY` (1.1.5's web search,
with `--cortheon` reserved).

### 6. Deployment configuration and what is refused

A native-line deployment resolves as a 0.6 one (ADR 0023 §4: `context_length` required,
`resources` required, the short form, `max_concurrent_requests` as `--parallel`), with these
refusals at resolution, each naming the native line and the fix:

- `kv_cache_dtype`: `capability_missing`, "TensorFold native has no KV cache type option;
  its KV cache is BF16".
- `model.draft`, and `--drafter` in any arguments: `capability_missing`, "CapyCTL renders
  no drafter on the native line; TensorFold native drafts with the checkpoint's own MTP
  head". 1.0 refuses `--drafter` itself; 1.1.5 serves it (Evidence §9), and this ADR does
  not design its use.
- a `topology`: `multi_gpu_unsupported` for several GPUs on one host (ADR 0035),
  or `group_shape_unsupported:tensorfold` for a multi-host shape (ADR 0028).
  Accepted owner-decision amendment, 2026-11-12: use these shared topology
  refusal codes; the native line still refuses both shapes before launch.

  Implementation: `capyctl_config::effective::resolve_effective_with_checkpoint`
  calls `native_topology_refusal(group)` before resolving the deployment.
  Its group arm returns `group_shape_unsupported:tensorfold`; its local arm
  uses `capyctl_config::topology::MULTI_GPU_UNSUPPORTED`.
  `crates/capyctl-config/tests/tensorfold_native.rs::native_refusals_carry_their_codes`
  asserts both exact prefixes. This is source evidence, not live qualification.
- `api: decisions`: `capability_missing:decisions`, as today (ADR 0030); 1.0's
  `/v1/decisions` checks requests but scores no labels yet (`RELEASE-NOTES-1.0.0.md:23`).
- `api: embeddings` if ADR 0036 lands: refused; 1.0 has no embeddings route, and 1.1.5's
  is not designed here.
- `residency` `deep` or `host_backed`: `capability_missing`, as today.
- under `retention: zero`, the compaction and disk-writing options (§4).

No checkpoint is refused for being uncertified (§7).

The derived start bound is ADR 0014 A1 and A7's (weights-based), not
`TENSORFOLD_FIRST_BUILD_MS`; the request deadline gets no 1800 s floor; a `restart_only`
wake gets the Initialize window (A23). TF2 measures the cold and warm starts.

### 7. Models: certified and uncertified (owner decision 2026-10-27, question 2)

Owner rule: certified combinations are advertised as certified, anything else is a custom
setup CapyCTL has not certified, and it is never refused for that. So resolution refuses
no checkpoint for its family, format or revision:

- certified: Nemotron 3.5 Lightning,
  `TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit@d9d758fb83953437f7263256b0d96157e2a348b8`
  (its earlier repository id, which redirects, resolves to the same revision and is the
  same checkpoint), on a GB10 of host A's class, with 1.0.0 once TF2 passes and with 1.1.5
  once TF12 passes;
- every other checkpoint, of a listed family or not, runs **uncertified**:
  `capyctl status deployment` and `validate config` say "not certified: TensorFold native
  certifies only Nemotron 3.5 Lightning at revision d9d758f on a GB10". At `engine add` the
  profile records the capabilities document's `families` (for 1.0.0 on Linux: `nemotron_h`
  reading `mlx-q4g64`; 1.1.5 lists more, Evidence §9). When resolution reads a
  `config.json` `model_type` or `quantization` (`bits`, `group_size`, `mode`) the
  installation does not list, the note adds "this installation does not list family X or
  format Y; the engine is expected to refuse it at start". The engine then refuses it at
  start, and the launch failure maps its message ("the native CUDA engine has no backend
  for X checkpoints yet") to that note and names the 0.6 line.

On a discrete GPU, or a GB10 other than host A's class, a native deployment runs
uncertified, as ADR 0023's Consequences say for 0.6.

### 8. Memory: the charge, the cap and the reserve

- **The charge** stays the operator's `resources` (ADR 0023 §4, ADR 0025). Because 1.0
  admits every stream at its full window at start (Evidence §5), the figure to declare is
  the model plus `--parallel` streams at `context_length`, plus scratch, graphs and the CUDA
  context, plus host RAM. For the qualified checkpoint at `context_length: 32768` and 8
  streams the computed part is 17.25 GiB of weights and 2.28 GiB of streams
  [INFERENCE: the rest is measured by TF2]. The TF rows run with the example's
  `resources: {gpu: 30GiB, ram: 2GiB}`, the figure CapyCTL already declares for this
  checkpoint on 0.6.6, and the recipe and guide figure for 1.0 is set from TF2's measured
  peak with the margin TF2 shows, never below it.
- **The cap**: `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` is rendered as on 0.6.3 and later: the
  declared Ready allocation on the GPU's memory domain (on a GB10, the sum of `gpu` and
  `ram`), in GiB. On 1.0 it bounds the room to the cap less what the process holds, and a
  launch whose model and streams do not fit fails at start with TensorFold's message naming
  `--parallel` or `--context`, which CapyCTL's launch failure maps to "lower
  `max_concurrent_requests` or `context_length`, or raise `resources`" (ADR 0023 §4).
  The CUDA context and driver allocations lie outside what the engine counts; TF2 compares
  `device_memory_peak_bytes` with CapyCTL's per-process reading of the engine to measure
  that difference, and if it is not small the rendered cap is the declared allocation less
  the measured difference.
- **The reserve**: the engine also holds back its own reserve from `MemAvailable`, about
  12 GiB on a GB10 by default (Evidence §5). CapyCTL already holds the host's reserve in
  its ledger, so the default can refuse a launch CapyCTL admitted when the pool is nearly
  full. CapyCTL renders `TENSORFOLD_MEMORY_RESERVE_GIB=2`, the smallest value the engine
  takes on a unified device at 1.0.0 and at 1.1.5 (owner decision 2026-10-27, question 3);
  TF4 confirms both behaviours, and the cap still bounds the engine.

### 9. Readiness and start

Ready on the native line is: a connection accepted (refused means not yet: the engine is
still loading), `GET /health` 200 with `status` `"ok"` and the served name in `model_ids`,
the served name in `/v1/models`, then the chat probe, where a non-empty `content` or
`reasoning_content` is an answer. A 503 (`unavailable` or `draining`, 1.1.5 and later,
Evidence §9) is not ready; one that lasts to the start bound fails the launch with the
body in the failure. SPEC §8.2 (reserved values verified after the engine's parser):
`/health` `max_batch_size` must equal the rendered `--parallel`; a difference is
`effective_args_mismatch` and the coordinator stops the launch on its recorded process.
The startup line (Evidence §5) is kept in the engine log, and `capyctl status deployment`
shows its stream figures when the log holds them.

### 10. Idle, drain, stop and cancelled requests

- **The idle signal** on the native line is one `/metrics` read with
  `tensorfold:requests_running` and `tensorfold:requests_waiting` both 0, as llama.cpp's
  (ADR 0029 §10). Both come from one status snapshot, so there is no disagreement rule to
  apply. A connection refused (the engine exited or is still loading) is not listening and
  may be signalled at once; a `/metrics` that does not answer may be signalled when the
  bound ends (30 s or the command's remaining time); an engine that still reports work at
  the bound is not signalled and the cleanup is uncertain (ADR 0023 §6, unchanged).
- **Stop** is the restart-only release: drain, the idle read above, SIGTERM to the owned
  process, verified exit, then release. 1.0 exits within about 2 s of SIGTERM; 1.1.5 first
  drains its own work in progress for up to `TF_DRAIN_S` (20 s, not set by CapyCTL), then
  waits up to 2 s (Evidence §4, §9). CapyCTL has already drained, so nothing should be in
  progress [INFERENCE: 1.1.5's drain ends early when nothing is in progress]; TF5 and TF13
  measure it.
- **Cancelled requests** keep today's rule (ADR 0032 item 6): the router closes the engine
  connection, `cancel_work` answers `Uncertain`, and a `cancelling` request settles on an
  idle reading taken after the hang-up only if the engine answered it (owner decision 6 of
  2026-10-21), else at the instance's next verified stop; requests held until the next stop
  that fill the deployment's 32 places restart the instance (ADR 0032 item 7). 1.0 offers no
  per-request evidence: no request ID of CapyCTL's reaches it, no abort route, no
  acknowledgement, and its disconnection counter is a count (Evidence §4).
- The guide's abort table (`docs/guide/requests.md`, "How quickly each engine stops")
  gains TensorFold native rows (1.0.0 and 1.1.5) measured by TF6 and TF14, with
  "`/metrics`: `tensorfold:requests_running`, `tensorfold:requests_waiting`" as the count
  read.

### 11. Load reports and per-request figures

The host scrapes the same `tensorfold:` families as on 0.6 (`requests_running`,
`requests_waiting`, `kv_cache_usage_ratio` per pool) and forwards the same two histograms.
On the native line the sample is **not** folded with `/health`
(`crates/capyctl-agent/src/load.rs:482-494` applies to the Python line only): 1.0's `/health`
carries no `busy`, so the fold would keep every sample busy and no remote cancelled request
would ever settle on an idle reading. `device_memory_bytes` and `device_memory_peak_bytes`
are read by the TF rows, not used for accounting. Per-request figures (SPEC §17) come from
the `tensorfold` object as today (`time_to_first_token`, `prefill_seconds`); TF7 checks
them on 1.0.

### 12. Parking

`restart_only`, as 0.6: `deep` and `host_backed` are refused `capability_missing`,
`capyctl park deployment` is refused as unsupported, parking is the restart-only release and
waking is a fresh launch of the same pinned effective contract. `--keep-warm` does nothing
on CUDA. Should a later release offer an unload and reload that answers when the memory is
free, a deep-park ADR reads it then, with ADR 0012's protections; 1.1.5's `--idle-unload`
is an engine-side timer, not that, and is reserved (§4, Evidence §9).

### 13. LMCache, groups, several GPUs, trace context

- **LMCache stays off** for the native line: ADR 0033 §2's row ("TensorFold",
  `engine_unsupported`, "TensorFold has no LMCache integration") covers both lines. Neither
  1.0 nor 1.1.5 has a KV connector, and nothing changes unless a later ADR qualifies one.
- **Groups and several GPUs**: none. 1.0 has no `--tp` on CUDA (Evidence §2); 1.1.5 serves
  `--tp` where its build does (Evidence §9), and CapyCTL reserves it (§4). A `topology` is
  refused (§6); ADR 0028 §10 applies to the Python line only. ADR 0035's question about
  TensorFold native is answered: one GPU.
- **Trace context**: neither 1.0 nor 1.1.5 reads `traceparent` or exports anything (no
  `traceparent`, OTLP or OpenTelemetry string under `zig/src/` at v1.1.5 either); CapyCTL's
  own span is all there is, as ADR 0037 proposes for TensorFold.

### 14. Listener check

The native line runs ADR 0031 §7's loopback check after the probe passes and whenever a
host re-proves the launch (owner decision 2026-10-27, question 5): any TCP listener of the
owned process on an address other than `127.0.0.1` or `::1` stops the launch with gone
evidence and fails it, reusing the custom engine's code under a TensorFold reason
(`tensorfold_listener_exposed`). CapyCTL renders the listener itself, so this is defence in
depth for a new binary whose other network paths (`--speed-up` links, the dashboard)
CapyCTL has not run. It runs for every native version, certified or not.

### 15. Host capability

A host that runs native-line launches declares `tensorfold_native` in its session (ADR
0017). Placement refuses a native-line deployment on a host without it
(`host_capability_missing:tensorfold_native`), so an older agent never renders a 1.0
installation with the 0.6 command.

### 16. Codes

No new exit code. Registration: `engine_unsupported` (17) for a changed archive, a
capabilities document missing what CapyCTL renders, or a `tensorfold` file outside a
Python environment; `engine_version_failed` (18) for a version line that cannot be read or
disagrees with `VERSION`; `add` without `--name` when a `tensorfold` profile exists.
No version or checkpoint is refused for being uncertified. Resolution:
`capability_missing` (`kv_cache_dtype`, `model.draft`, parking),
`capability_missing:decisions`, `multi_gpu_unsupported` for a one-host topology,
`group_shape_unsupported:tensorfold` for a multi-host shape (accepted
owner-decision amendment, 2026-11-12, matching §6); resolution or placement:
`retention_zero:compaction`, `retention_zero:engine_disk` (exit 5). Placement:
`host_capability_missing:tensorfold_native`. Launch: `effective_args_mismatch`
(`max_batch_size`), `tensorfold_listener_exposed`.

### 17. Texts that change with the implementation

- SPEC §9.3, after its last paragraph: "*Amended by ADR 0039:* TensorFold's native line
  (certified 1.0.0 and 1.1.5) is a native binary registered from its release directory
  (`bin/tensorfold-native`), without a build toolchain. Other native versions and
  checkpoints run as uncertified setups. It serves one GPU and no group, `restart_only`.
  It is ready on `/health` `status: ok` with the served name, and idle when `/metrics`
  `tensorfold:requests_running` and `tensorfold:requests_waiting` are both 0. It admits
  every stream at its full window at start, so its declared resources cover the model and
  `max_concurrent_requests` full-length streams."
- SPEC §10, the amendment of 2026-10-01: "TensorFold from `/health` `requests_running: 0`
  and `busy: false`" becomes "TensorFold 0.6 from `/health` `requests_running: 0` and `busy:
  false`, TensorFold native from `/metrics` `requests_running` and `requests_waiting` both
  0".
- SPEC §20, T41 gains: "the native line: registration from a release directory (version on
  standard output, `SHA256SUMS`, the capabilities document, the digest over the whole
  root), 1.0.0 and 1.1.5 certified and other versions uncertified, exact-name reserved
  options, refusals of `kv_cache_dtype`, drafters and topologies, uncertified checkpoints
  run with a note, compaction and disk-writing options refused under `retention: zero`,
  readiness from `/health` `status` and `model_ids` with `max_batch_size` verified, the
  `/metrics` idle signal, no `/health` fold in load reports, the loopback check (ADR
  0039)".
- ADR 0023 gains a pointer to this ADR in each of §1 to §8. ADR 0033 §10's list gains the
  native line's compaction and disk-writing refusals.
- Guide: `docs/guide/engines.md` ("TensorFold": the two lines, registering a native
  release, certified and uncertified versions and checkpoints, the memory figure; "First
  model on each engine" gains TensorFold 1.0.0 and 1.1.5 with Nemotron 3.5 Lightning;
  once TF1 to TF14 pass, the native line is the documented path for Nemotron 3.5 Lightning
  on a GB10 and 0.6.6 for every other TensorFold model, owner decision 2026-10-27,
  question 7), `docs/guide/requests.md` (the field table's TensorFold column read at
  1.0.0, the abort table's rows), `docs/guide/engine-flags.md` (the native line's reserved
  options), `docs/guide/errors.md` (the codes of §16), `docs/operations/configuration.md`
  (`line` in a profile), `docs/operations/data-retention.md` (the zero-retention
  refusals), a new `docs/examples/deployment-tensorfold-native.yaml`.
- `AGENTS.md`: the approved environments list gains TensorFold 1.0.0 at `~/tensorfold-1.0.0`
  (owner decision 2026-10-25) and TensorFold 1.1.5 at `~/tensorfold-1.1.5` (owner decision
  2026-10-27, question 1), both on host A only (question 8), and the current-phase line
  names the native line once TF rows pass.

## Consequences

- TensorFold deployments keep `engine: tensorfold` in their files whichever line the
  profile has; switching a deployment from 0.6.6 to a native release is pointing it at the
  native profile, a new revision.
- A second installation form joins the dist-info one and the bare llama.cpp binary: a
  release root with a version file, a publisher's checksum list and a capabilities
  document, executed twice at `add` (version, capabilities) and never during detection.
- The native line needs no compiler, no extensions directory and no lock cleanup; its
  first start is not a build, so its start bound is the ordinary one.
- The native line fails closed on memory: a deployment whose declared resources cannot hold
  the model and its full-length streams refuses to start instead of stopping requests
  later.
- Nemotron 3.5 Lightning on a GB10 with 1.0.0 or 1.1.5 is the only certified native
  combination; other native versions and checkpoints run uncertified and the engine itself
  refuses what it cannot load, at start, after CapyCTL reserved memory for the launch.
  0.6.x keeps every behaviour it has.
- Under `retention: zero`, a native deployment that names compaction or a disk-writing
  option is refused instead of running with it.
- Load reports from a native engine can read idle, which lets cancelled requests settle on
  a host as they do on the router's machine.
- Out of scope: Metal and macOS, two-Mac pairing (`--speed-up`), engine-side idle unloading,
  the drafter, learning, recall and web-search features of 1.1.5 beyond their refusals,
  embeddings, decisions, groups and several GPUs, LMCache, discrete-GPU qualification.

## Alternatives considered

- **A new engine kind, `tensorfold-native`.** Clean separation, but every closed set
  (configuration, protocol, store, groups, refusals, CLI) gains a member, deployments and
  recipes change their `engine`, and the request path, residency and load-report code are
  the same. The differences are confined to a handful of functions that branch on a
  recorded line.
- **One adapter that branches on the version number** (`>= 1.0`). Simpler to write, but
  the form of the installation, not its number, says how to start and read it, and the
  1.0.0 and 1.1.5 differences (health 503 states, the stop drain) are read from the
  answers themselves.
- **Detect 1.0 from a dist-info.** There is none: a pip install of 1.0 stops by design.
- **Keep the 0.6 adapter and adapt the engine** (a wrapper serving `ok`/`busy`). A shim
  CapyCTL would have to maintain against an engine that already reports the same counters
  under `/metrics`.
- **Refuse families and formats the installation does not list** (the proposal's §7). It
  refuses early what the engine cannot load, but it refuses for being uncertified, which the
  owner rule rules out (owner decision 2026-10-27, question 2); the binary still refuses at
  start, and the note says so in advance.
- **Refuse every checkpoint but the pinned revision.** Safest, but it blocks a fine-tune
  of the same architecture and format that the engine serves.
- **Idle from `/health` `live.connections`** (running plus waiting). Equivalent in value,
  but its name says connections and the route also carries readiness; `/metrics` names the
  two counters and is what load reports already read.
- **Refuse native releases from 1.1.0 on** (the proposal's recommendation). Rejected (owner
  decision 2026-10-27, question 1): 1.1.5 is certified, and its `--idle-unload` is handled
  by reserving the option, not by refusing the version.
- **Host approval by name for compaction, `--compact-memory` reserved** (the proposal's
  recommendation). Rejected (owner decision 2026-10-27, question 4): the three options are
  ordinary, and zero data retention is where they are refused.

## Implementation plan (target 0.2.0)

1. **Configuration.** `TensorfoldLine` (`python`, `native`) and the profile field `line`
   (`crates/capyctl-config/src/registration.rs`, profile parsing and publication); the
   native reserved and typed tables with exact-name matching (`engine_policy.rs`); the
   native refusals of §6, the zero-retention refusals of §4 beside ADR 0033's
   `lmcache_declaration` (`effective.rs:1444-1446`) and the uncertified checkpoint note of
   §7 (`effective/engine_config.rs`, `effective/core.rs`); the start bound and request
   deadline without the TensorFold first-build terms for the native line
   (`effective/timeouts.rs:216-217`, `effective.rs:1896-1899`); the verified set gains
   `(tensorfold, "1.0.0")` and `(tensorfold, "1.1.5")` once their rows pass, and the
   uncertified note for every other native version.
2. **Registration.** `tensorfold-native` scanning and the `VERSION` read
   (`crates/capyctl-agent/src/engines/detect.rs`); resolution of a binary, its `bin` or its
   root, the standard-output version check (`engines/resolve.rs`); `SHA256SUMS`
   verification, the capabilities document and the root digest
   (`installation.rs`); `required_files` empty for the native line
   (`runtime_integrity.rs`); no toolchain check, the default profile name `tensorfold` with
   the `--name` refusal and the kind checks (`crates/capyctl-cli/src/engine.rs`,
   `roles.rs`, `grammar.rs` help text).
3. **Adapter.** `tensorfold/native.rs` (render and environment for the native line);
   `http.rs` gains the native `/health` read (`status`, `model_ids`, `max_batch_size`, and
   1.1.5's 503 `unavailable` and `draining` bodies) and the `/metrics` gauges; `adapter.rs`
   branches readiness and `idle_before_signal` on the line; `initialize.rs` skips the
   extensions directory and verifies `max_batch_size`; `launch_failure.rs` reads the 1.0
   and 1.1.5 refusal and memory messages and the unlisted-family refusal; the completion
   probe accepts a text-only answer (it already does).
4. **Agent.** `load.rs` folds `/health` for the Python line only; the native launch skips
   the `TORCH_EXTENSIONS_DIR` lock cleanup (`native_execution.rs:1386-1390`); the listener
   check reused from the custom engine (`native_execution`), with its reason.
5. **Protocol.** The host capability `tensorfold_native` and its placement refusal
   (`crates/capyctl-protocol/src/capabilities.rs`).
6. **Fake engine.** A native mode in `crates/capyctl-testkit/src/fake_engine.rs`: no
   listener until "loaded", the 1.0 and 1.1.5 `/health` and `/metrics` shapes (with the 503
   bodies), exact-name parsing that refuses unserved flags.
7. **Docs.** The texts of §17; one change file with the release note.

Tests, tagged **T41** (with T17, T21, T29 and T37 where they apply): detection lists a
`tensorfold-native` with its `VERSION` and executes nothing; `add` reads the version from
standard output, refuses a `VERSION` mismatch, a changed file under `SHA256SUMS`, a
capabilities document missing a rendered flag or the cap variable, and a stray
`bin/tensorfold`; a 1.0.3 or 1.2.0 binary registers as uncertified, and 1.0.0 and 1.1.5
as certified; the profile is named `tensorfold` when free and `add` asks for `--name`
otherwise; the digest changes with a cubin; no toolchain is asked; the 0.6 profile and the
native one coexist; the native command renders exactly as §4, never `--drafter`,
`--kv-dtype`, `--idle-unload` or the prefix rule, and refuses each reserved option by exact
name and with `=value`; the closed environment holds exactly §5's names, with
`TENSORFOLD_MEMORY_RESERVE_GIB=2`; `kv_cache_dtype`, `model.draft`, a `topology`,
`api: decisions` and a parking residency are refused with their codes; the compaction
options are accepted, and refused `retention_zero:compaction` (and the disk-writing
options `retention_zero:engine_disk`) under a deployment's or host's `retention: zero`; an
unlisted family or format and an uncertified checkpoint of a listed family both run with
the uncertified note; readiness waits through refused connections and 503 bodies and needs
`status` `ok` and the served name; a different `max_batch_size` is
`effective_args_mismatch`; the idle read signals on 0 and 0, holds back on work at the
bound, signals a refused connection at once and an unanswered `/metrics` at the bound;
load reports from a native engine read idle without `/health`; a 0.6 engine still folds
`/health`; an old host never receives a native launch. CPU and Fake-engine tests are not
qualification.

## Live qualification (host A, TensorFold 1.0.0 and 1.1.5)

Run in a live session the owner schedules (one live session on the hosts at a time), on
host A only (owner decision 2026-10-27, question 8), with the installation at
`~/tensorfold-1.0.0` as it is (TF1 to TF10), the 1.1.5 installation at
`~/tensorfold-1.1.5` (TF11 to TF14), the approved TensorFold 0.6.6 environment for the
comparison rows, and the checkpoint
`TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit@d9d758fb83953437f7263256b0d96157e2a348b8`
(already in CapyCTL's model store from the 0.6.6 rows), `context_length: 32768`, the default
8 streams and `resources: {gpu: 30GiB, ram: 2GiB}` unless a row says otherwise. Each row
records the CapyCTL commit, the installation digest and the `/health` and startup-line
figures.

| Row | What it shows |
|---|---|
| TF1 | Registration: `engine detect` lists `~/tensorfold-1.0.0/bin/tensorfold-native` at 1.0.0 from `VERSION`; `engine add` checks the version on standard output, every `SHA256SUMS` line and the capabilities document, writes `line: native`, deep park disabled, no toolchain asked; with the 0.6.6 profile already named `tensorfold`, `add` without `--name` refuses and asks for it, and `add --name tensorfold-1.0.0` registers beside the 0.6.6 profile, which stays listed; `engine list` shows the digest, `verified` once the rows pass, and "LMCache off: TensorFold has no LMCache integration". |
| TF2 | Start and memory: the rendered command is exactly §4's; ready after the connection opens, `/health` `status: ok` with the served name and `max_batch_size` 8; cold and warm start times; the startup line's model bytes, stream count and stream bytes (compared with 0.29 GiB computed here); peak `device_memory_peak_bytes` under 8 concurrent full-context requests, CapyCTL's per-process reading of the engine and the pool's `MemAvailable` drop, which together set the recipe figure and say whether the cap needs the context's difference taken off (§8). |
| TF3 | Requests: chat streamed and collected, thinking on and off, greedy and sampled (the docs disagree), `reasoning_content`, the `tensorfold` object passed through, `cache_salt` refused, a `--no-drafts` deployment answering the same greedy tokens (`token_sha`) as a drafted one; decode tokens per second at 1 and 8 streams against 0.6.6 on the same requests. |
| TF4 | Refusals and admission: `kv_cache_dtype`, `model.draft`, a one-host `topology` with exactly `multi_gpu_unsupported`, a multi-host topology with exactly `group_shape_unsupported:tensorfold` (owner-decision amendment, 2026-11-12), and a parking residency refused at resolution; a Qwen3-4B BF16 checkpoint runs uncertified with the unlisted-family note, the engine refuses it at start, and the launch failure shows the note and names the 0.6 line; `max_concurrent_requests: 16` at a 262,144-token context under the 32 GiB cap (17.25 GiB of weights and 16 streams of 1.82 GiB) refused by the engine with the fix shown; with another deployment holding memory so that the pool's free memory is between the engine's default reserve and its need, the launch with `TENSORFOLD_MEMORY_RESERVE_GIB=2` (rendered) starts where the default reserve (set by hand in a scratch run) refuses; `--compact-at auto` in `extra_args` starts and compacts nothing by default otherwise, and the same deployment with `retention: zero` is refused `retention_zero:compaction` before any launch. |
| TF5 | Idle gate and stop: a stop under 8 running streams waits for CapyCTL's drain, reads the two gauges at 0, signals, and the process is gone within the measured time (expected about 2 s); a stop with the engine still busy at the 30 s bound is not signalled and reported uncertain; `capyctl park deployment` refused. |
| TF6 | Cancelled requests: the "How quickly each engine stops" protocol (four long generations, clients killed once the gauges read four, the gauges read every 100 ms), streamed and not, three repeats each, for the guide's table; a request cut before any output stays `cancelling` until the next verified stop; 32 such requests restart the instance (ADR 0032 item 7), journaled, and the next request is served. |
| TF7 | Host path: host A as a host of a server on the control host; load reports read idle when the engine is idle and busy under load, with `kv_cache_usage_ratio` per pool and both histograms forwarded; a cancelled answered request settles on the remote idle reading; per-request `ttft_ms` and `prefill_ms` from the `tensorfold` object. |
| TF8 | Switching and wake: on host A, the 1.0 deployment and a vLLM 0.32.0 deployment that do not fit together; a request for each in turn switches the pool per SPEC §10, the 1.0 wake is a fresh launch within the Initialize window, and the single-launch wake canary passes on the completion probe's text (no token ids). |
| TF9 | 0.6.6 unchanged: the same checkpoint on the 0.6.6 profile registers, starts, reads `/health` `ok`/`busy`, drains and stops exactly as before this change. |
| TF10 | Listener check: the owned process listens only on `127.0.0.1:<port>` after the probe and after a re-proof; no other socket is open. |
| TF11 | 1.1.5 registration: the archive unpacked at `~/tensorfold-1.1.5` with its checksum file checked; its layout matches 1.0.0's (`bin/tensorfold-native`, `VERSION`, `SHA256SUMS`, the kernel set); `engine add --name tensorfold-1.1.5` checks the version, `SHA256SUMS` and the capabilities document and records its families; `engine list` shows it beside 1.0.0 and 0.6.6. |
| TF12 | 1.1.5 start, memory and requests: the rendered command is exactly §4's; readiness through refused connections to `/health` 200 `status: ok` with `max_batch_size` 8 and `version` 1.1.5; startup line, peak memory and decode tokens per second at 1 and 8 streams as in TF2 and TF3; `--idle-unload 60` in `extra_args` refused as reserved. |
| TF13 | 1.1.5 idle gate and stop: as TF5, with the time from SIGTERM to exit after CapyCTL's drain (expected well under the 20 s `TF_DRAIN_S`) and `/health` read during the stop answering 503 `draining`; a stop with work still running at the 30 s bound is not signalled. |
| TF14 | 1.1.5 cancelled requests and host path: TF6's protocol for the guide's table, and TF7's load reports and remote idle settlement. |

## Owner decisions of 2026-10-27

The proposal of 2026-10-25 asked eight questions; the owner answered all of them. The
decision sections above already read as decided.

1. **Other native versions (changed from the recommendation):** TensorFold 1.0.0 and 1.1.5
   are both certified, and the owner approves installing 1.1.5 on host A. Its `/health`
   change and `--idle-unload` are designed in (Evidence §9; §4, §9, §10, §12). Every other
   native version runs as an uncertified custom setup and is never refused for its version
   (§3). Live rows TF11 to TF14 cover 1.1.5.
2. **Checkpoints other than the qualified one (changed from the recommendation):** no
   refusal. The owner's words: "we have certified engines and versions, anything else is
   just a custom setup that we haven't certified, we dont refuse, we just dont advertise as
   certified/verified". Only the pinned checkpoint is certified; every other checkpoint,
   of a listed family and format or not, runs uncertified with a status note (§7).
3. **TensorFold's own memory reserve:** render `TENSORFOLD_MEMORY_RESERVE_GIB=2`, as
   recommended; TF4 confirms (§5, §8).
4. **Context compaction (changed from the recommendation):** `--compact-at`,
   `--compact-keep` and `--compact-memory` are ordinary options, except that
   `retention: zero` disables compaction. Under zero retention CapyCTL refuses them
   `retention_zero:compaction`, as ADR 0033 §10 refuses `lmcache: required` (§4).
5. **Listener check:** on every native launch, as recommended (§14).
6. **Default profile name (changed from the recommendation):** `tensorfold` when free,
   else the operator passes `--name` (§2).
7. **Which line the docs recommend:** once TF1 to TF10 pass, the native line is the
   documented path for Nemotron 3.5 Lightning on a GB10, and 0.6.6 for every other
   TensorFold model, as recommended (§17).
8. **Host B:** host A only, as recommended.

Owner rule of 2026-10-27, applied throughout: certified engine, version and checkpoint
combinations are advertised as certified; anything else runs as an uncertified custom
setup and is never refused for being uncertified. Safety refusals (reserved options,
loopback-only controls, malformed requests) are unaffected.
