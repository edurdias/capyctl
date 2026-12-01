# CapyCTL 0.2.0 qualification harness

This is the final 30-file harness from `live/v020-all-rows` (`c2c168b8`),
ported onto current main, not a merge of that integration branch. It includes
the embedding/tracing triage (`82f22afa`), TensorFold ownership/cleanup triage
(`de1b4613`), LMCache fixture triage (`f14bd19d`), preserving-environment and
vLLM 0.33 guard arms (`440824db`), and selected-prerequisite provisioning.
CPU tests, dry runs and setup import/health smokes never qualify a native engine.
There has been no live qualification of this port.

## Safety and existing infrastructure

Read `AGENTS.md` before any live command. This port does not grant an engine
installation, environment change, rental or live-session approval.

- Only one live session at a time. Keep the existing
  `LIVE-SESSION-IN-USE.txt` ownership marker. A matching `V020_SESSION_NAME`
  can resume a marker claimed by preparation; an unrelated marker refuses.
- Lab targets use `run.sh --host a|b`, resolving through
  `scripts/live/matrix/lib.sh` and the untracked
  `scripts/live/matrix/hosts.local.env`. Do not put real machine names,
  addresses or local user paths in tracked files. Lab commands require
  `--skip-setup --engines FILE`; supplied engine and model mappings are read-only.
  Host B additionally requires current owner release and `--host-b-freed`.
  A historic approval is not evidence that either host is free now.
- `--local` runs the same bounded command/copy protocol on the current
  machine without an SSH service. It cannot be combined with `--host` or
  `--ssh`. Existing-environment runs still use `--skip-setup --engines FILE`;
  local transport grants no installation or GPU-use approval. Session
  ownership, private role registries and model sources, the unrelated-GPU
  guard, and identity-verified process-group cleanup remain mandatory.
- Preflight refuses existing GPU compute processes. A background ownership
  guard also aborts when unrelated compute appears later, including software
  that starts itself. Never end that software. Cleanup signals only recorded
  process groups whose PID, start ticks and boot identity still match.
  Matrix `signal_owned.py` supplies the live identity probe; it is staged
  alongside the remote scripts, shared `proc_probe.py` settings reader and
  `otel_spans.py` decoder. The settings reader redacts credential arguments.
- Private state is not sufficient by itself: ADR 0018 A4 imports a legacy
  configuration-directory engine registry into fresh role state on first boot.
  The runner isolates `XDG_CONFIG_HOME` as well as state, clears inherited
  `CAPYCTL_*` role/engine settings, and keeps registries under each actual
  role's state directory. Isolated arms do not copy another arm's registry.
  ISSUE235's deliberately editable fixture changes only its private registry.
- Every run also sets a private `CAPYCTL_MODEL_SOURCES_PATH`, including
  enrolled-host configurations, separate from the read-only model links.
  Downloads, runtime files, caches and role documents cannot fall back to an
  ordinary installation's store.
- Stop interrupts Loading once recorded, live-verified ownership exists
  (stack step 04); older peers may still defer it. Cleanup does not rely
  solely on `stop` or `delete --stop`: until a launch records its process,
  there is no process to stop. It reads the owned launch/process journal,
  verifies recorded process groups, and terminates those groups. Final
  teardown fences owned roles and re-reads ownership evidence before proving
  no owned GPU processes remain.
- Never read engine keys, copy raw state or edit ledger contents. SQL is
  read-only. Faults use recorded owned identities, not process names.
  No driver, system CUDA, package, firewall, interface or reboot changes.
  Owner work and protected extraction trees are never touched.

The matrix host resolver, identity/settings probes and tracing decoder are reused.
The matrix tmux role manager and its fixed two-host ports cannot represent the
v020 harness's many isolated, replacement and old/new-binary arms, so v020 keeps
its own bounded role runner and private process/cleanup receipts rather than
starting a second matrix session. Similarly, its Python protobuf OTLP receiver
uses the selected tracing environment; it is not the matrix collector binary.
These are not permission to mix ownership conventions or overlap sessions.

## Current-main compatibility and product dependencies

The CLI audit uses `crates/capyctl-cli/src/grammar.rs`, `views.rs`, role startup,
management handlers and store schemas, not the older branch's documentation.
Record views request JSON explicitly (ADR 0021); the historical 0.1.12 binary
uses its supported `--output json` spelling. Waking means
`start deployment`, not a separate wake command. Role documents are validated
before launch. Current runtime bindings, launch-scoped canaries, management
events and timing JSON/SSE shapes remain the evidence sources.

Specific shape changes are checked structurally: P3 engine-list entries match
the exact `profile`, `version` and native line, EM1 reads deployment/grant/API
fields rather than searching serialized text, LC17 reads each instance's
LMCache `warning` and `pool_source`, EM9 binds canaries to the current
incarnation, and TensorFold busy-stop evidence reads `lifecycle_runs` rather
than the nonexistent `operation_runs`. ISSUE235 uses a valid `0.5.23`
fingerprint in its private editable fixture so main reaches the actual
editable launch gate; that fixture does not certify printable display
fingerprint registration.

ADR 0014 A25 fixed memory share is opt-in. Existing byte/KV/resource fixtures
stay byte/KV/resource fixtures: adding a share would invalidate them, because
`memory.share` excludes `memory.request`, `memory.kv_cache` and explicit
`resources`, and is supported only by vLLM and SGLang. The harness does not
override `fixed_share_memory_total_changed` or
`fixed_share_total_exceeds_ceiling`, reinterpret a refusal as a pass, lower a
share from startup availability, or rewrite frozen plans. Standalone refreshes
fixed-share revisions after capacity changes; separate-server deployments must
be redeployed when the published denominator changes.

The following are **dependencies, not relaxed acceptance criteria**. All
listed product changes are included in `stack/0.2.0`, at the marker steps
below. CPU and Fake-engine tests are not qualification; native evidence and
the stated environments remain required.

| Rows | Product change required | Included stack step |
|---|---|---|
| EM4 | Retained embedding restart-reference comparison and durable `embedding_canary_checked` verdict/projection. A fresh reference is insufficient. | 07, embedding restart reference |
| LC13–LC16 and LC13U–LC16U | Destructive-sleep required-refusal/auto-off guard, zero held engine KV, prompt enrolled-host refusal propagation, source-recognized preserving sleep and the original 0.5.7 identity-backed salts/source compatibility. The 0.5.8 update is step 16 below. | 08, LMCache through sleep |
| EM8 | Fresh inference connections, disabled implicit TCP-user timeout at both inference hops, safe `inference_forward_failed` diagnostics, and negotiated enrolled-host body limits with a shared bounded ingress budget. | 06, inference transport; 19, host body bound |
| SGLang 0.5.23 P3/decision, embedding and tracing arms | The external-linker/protected-argument audit, native decision-mode fix and selected CUDA toolkit propagation in capability probes. Main's newer old/new ServerArgs layout and log-scrubber fixes remain. Printable editable display-fingerprint registration is also included, but ISSUE235's normalized fixture does not certify it. | 09, SGLang live fixes |
| P3-vllm033 and every 0.33 arm | vLLM 0.33 protected sleep/watchdog/Boolean-alias audit; an existing functional launch is not a VERIFIED entry or full qualification. | 10, engine versions |
| Earlier llama.cpp 0.9 integration | Tag-commit recognition, protected tunnel/router options and 0.9 compatibility, retaining main's typed `speculation: off`. Superseded as the current target by step 14. | 10, engine versions |
| Earlier native TensorFold 1.2.6 integration | Capabilities/library/metrics compatibility and zero-retention/reserved-option protections. Superseded as the current target by step 15. | 10, engine versions |
| P3-vllm034, embedding/tracing/EM6 arms | Stable vLLM 0.34.0 protected controls and source compatibility (ADR 0018 A5); qualification uses no LMCache. Earlier 0.32/0.33 regression arms stay exact. | 13, vllm |
| llama.cpp 1.1.0 chat/decision/embedding arms | Stable tag recognition, 1.x version handling, protected UI/proxy/media controls and dynamic-cache retention refusal (ADR 0029). | 14, llamacpp |
| Native TensorFold 1.3.7 main/P3 arms | Current native ownership/capability/library/metrics audit (ADR 0039), without replacing exact 1.0.0/1.1.5 rows. | 15, tensorfold |
| LMCache 0.5.8 arms | Relocated canonical IPC key, grouped/identity-backed salts and source recognition (ADR 0034). Owner 2026-12-01 permits only vLLM 0.33.0 and SGLang 0.5.23; the preserving vLLM arm remains blocked. | 16, lmcache |
| LMCache normal-stop, restart and forced-stop cleanup arms, including LC14/LC14U | Ownership-safe removal of `lmcache_kv_<pid>_<counter>` segments and `lmcache_fd_<request-port>.sock`, retaining ambiguous artifacts and another instance's resources (ADR 0034 A4). Native cleanup evidence remains required. | 17, LMCache shared-memory cleanup |

EM6 follows the owner decision: successful qualification is vLLM only, using
its separate observational environment. It records ASGI header names, byte
counts and monotonic timestamps, never values or engine keys. SGLang and
llama.cpp are not claimed qualified from that evidence.

Native TensorFold topology refusals are exact:
`multi_gpu_unsupported` for one host with multiple GPUs and
`group_shape_unsupported:tensorfold` across hosts. TF4 exercises refusal
fixtures; it is not native multi-host serving.

### Runnable, waiting and blocked

“Runnable” means the harness can attempt the protocol with its stated
prerequisites, not that the row passed. The integrated core supports the
base embedding contracts, tracing, concurrency/no-floor and graph-phase
regressions, and the native TensorFold base lifecycle. EM1–EM9, OT1–OT11,
ISSUE225/235/236/240, LC13–LC17 and LC13U–LC16U, TF1–TF14 and the
release-scoped P3 rows have their product dependencies included. Their
engine-version arms still need the stated environments and approved live
evidence. The patch and issue blockers below remain unchanged; no group is
declared qualified by this stack.

- **LC12 and LC18: blocked pending patch regeneration.** Their committed
  historical patches embed older source context and fail zero-fuzz application
  against current main. They remain in the catalogue with full criteria, but
  provision nothing, build nothing and cannot use a supplied old receipt to
  bypass the blocker. Regenerate against the final integrated source and
  verify zero fuzz before enabling them; do not loosen patch application.
- **vLLM preserving sleep with LMCache: blocked.** Owner decision 2026-12-01
  supersedes the November 12 test-only dependency exception. LMCache 0.5.8
  caps OTel API at 1.40.0; stable vLLM 0.34.0 requires at least 1.45.1.
  Setup never provisions their combination or a resolver override. LC13–16/U
  retain an explicit blocked vLLM preserving arm, execute the complete
  required-refusal/auto-off/park/wake guard on vLLM 0.33.0, and execute every
  original preserving correctness, endurance, enrollment and cost check on
  SGLang 0.5.23. Successful allowed arms cannot make the row pass.
- **EM8 through an enrolled host: runnable, including all nine large-upload cells.**
  Step 19 resolves issue #301: authenticated `inference_body_limits` negotiation
  makes the host follow this router's 64 MiB body bound, sharing one ingress
  budget capped at 512 MiB. The full latency/load and response checks are
  unchanged; native evidence must still show an upload above 8 MiB succeeding
  and an upfront `request_too_large` refusal naming the limit above the bound.
- EM8 additionally cannot pass retrieval without a pinned retrieval dataset.
  Missing SDK-free/tracing/observer environments, native versions, baseline
  models, capture/ptrace permission or required measurements remain explicit
  non-pass evidence. Functional-only runs never qualify measurement rows.
- TR1–TR11, TR3-140RC3 and both TensorRT P3 entries are **held out** of 0.2.0.
  They stay catalogued, always report `skip` with the release decision, and
  never install or launch TensorRT, MPI or its toolkit prerequisites.

## Environments and approvals

Use complete read-only mapping files on lab hosts, with explicit empty values
for unavailable keys; paths are parsed as data, not shell code. Keep those files
untracked and their machine-specific locations in `hosts.local.env`.
Relevant keys are listed by `setup_selection.py --only ROWS [--unified]`;
selected held-out or patch-blocked rows have no prerequisites.

| Group | Required environment |
|---|---|
| Embeddings | Qwen3 Embedding 4B/8B, matching GGUFs and chat model; vLLM 0.34.0 without LMCache, SGLang 0.5.23, llama.cpp 1.1.0; EM6 additionally `EM6_VLLM` stable observer. Full EM8 needs pinned retrieval input. |
| Tracing | Separate `VLLM_034_TRACING` (OTel API/SDK/exporter 1.45.1), `SGLANG_0523_TRACING` (1.39.1), `SGLANG_0523_SDK_FREE`; real `opentelemetry-proto`, loopback receiver, existing CAP_NET_RAW for header-name capture. OT7 requires same-session successful OT8 noise baseline. Stable vLLM remains LMCache off. |
| Sleep LMCache | Separate 0.5.8 source builds against each engine's own torch: `LMCACHE` vLLM 0.33.0 guard only and `LMCACHE_SGLANG` SGLang 0.5.23 full preserving protocol; corresponding base environments and chat model. No permitted vLLM preserving environment exists: that arm stays blocked. Discrete LC13–16 and unified LC13U–16U remain distinct hardware gates. LC15/U enrolls a co-resident host, not a second machine. |
| TensorFold | Native `TENSORFOLD_137` 1.3.7 for P3 and main registration/measurement arms; exact `TENSORFOLD_100` 1.0.0 for TF1–10 and TF11 coexistence, exact `TENSORFOLD_115` 1.1.5 for TF11–14, Python `TENSORFOLD_066` 0.6.6 for TF1/3/9/11/12. The 1.0.0 archive has no pinned x86 provisioner; supply an approved read-only installation or retain non-pass. Pinned Nemotron checkpoint; TF5/13 require pre-existing ptrace permission and private strace 6.3. |
| Regressions/P3 | Exact 0.32/0.33 vLLM and 0.5.22/0.5.23 SGLang regression arms; new `P3-vllm034` uses stable 0.34.0 without LMCache. Editable 0.5.23 refusal fixture, pinned old 0.1.12 binary, llama.cpp 1.1.0, native TensorFold 1.3.7, chat/Clef/GGUF models as selected. ISSUE235's official-image laptop check remains a separate owner-required live check. |
| Two-host TensorFold serving | Existing matrix Python TensorFold 0.6.6 environments, identical checkpoints/build fingerprints, direct-link peer configuration, owner-freed host A and host B, and the matrix's existing tuning/permissions. Native TensorFold refuses this topology. |

Unified hosts use only owner-approved existing engines and a read-only
`CUDA_HOME`; never run setup there through the lab launcher. A busy host is
not a measurement host. This engine-running harness refuses unrelated GPU
compute even with `--functional-only`; it is not a GPU-less control-role tool.

Fresh setup is only for a separately approved disposable session. All writable
tools/models/engines live below its private root with a created-path ledger.
No system installation is allowed. Setup provisions only selected runnable
dependencies. llama.cpp v1.1.0 is pinned to
`171527522610996f5f0acf12334e185156ca8f44` (ADR 0029).
LMCache 0.5.8 source is pinned to audited tag commit
`651617efcd556edf27387b646997869a2805fad2` (ADR 0034), checked before
independent no-build-isolation builds against each engine's installed torch.
Native TensorFold 1.3.7 x86 archive SHA256 is
`3693872fadf625d9ef4527e48b13dd279448f6292ae97e06dcd8407a853469af`
([audited release installation evidence](../../../docs/guide/install-engines.md#tensorfold-native-137-qualification-pending)).
Every native archive also requires its internal `SHA256SUMS`.
Stable vLLM wheel URLs and published SHA256s are pinned from
[PyPI 0.34.0 metadata](https://pypi.org/pypi/vllm/0.34.0/json):
x86_64 `79ca4b3cd74aec08c4bf476bdf0cb15735b605ae5368526a2faae1e30f044ca2`,
aarch64 `7d96231fc141ad4b3a441292b77362b285b335ca7d1b0e2ab441d4ebde82f405`.
No rc wheel hash is relabelled as stable. Missing pin evidence remains a
refusal, never a fabricated digest. Supplied environments remain read-only.
Model revisions resolve once into `models.lock.json`.

There is no dependency exception or `--no-deps` fallback. Import and
model-free loopback health/metrics smokes of allowed LMCache builds record
`row_metrics_verified: false`; they establish no hits, retrieval, sleep
survival, timing or qualification. vLLM 0.33 guard evidence cannot substitute
for a preserving arm's full protocol.

## Commands

First obtain current approvals and an idle host. In the untracked
`hosts.local.env`, set `V020_BINARY` to the local binary being tested and
`V020_HOST_A_ENGINES` to a local read-only mapping file for host A.
The following runs the single-host embedding group on host A, including
explicit failures/blockers rather than silently dropping pending cells:

```bash
source scripts/live/matrix/lib.sh
scripts/live/v020/run.sh --host a --binary "$V020_BINARY" \
  --skip-setup --engines "$V020_HOST_A_ENGINES" \
  --only EM1,EM2,EM3,EM4,EM5,EM6,EM7,EM8,EM9 \
  --out target/live/v020/host-a-embeddings --max-seconds 36000
```

For actual **two-host Python TensorFold** rows, reuse the matrix runner rather
than pretending a co-resident enrolled host is another machine. Only after the
owner frees both hosts, set `V020_HOST_B_FREED=1` in the same untracked file
for this session, then:

```bash
(
  source scripts/live/matrix/lib.sh
  test "${V020_HOST_B_FREED:-0}" = 1 || exit 2
  M=scripts/live/matrix
  trap '$M/roles.sh down' EXIT
  $M/roles.sh up normal
  $M/run_row.sh MN3
  $M/run_row.sh MN5 --tag tensorfold -- tensorfold
  $M/run_row.sh MN6 --tag tensorfold -- tensorfold
)
```

Those commands assume the matrix's approved binary/runtime and fixtures are
already staged; do not run its build/sync or tuning instructions without their
separate approvals. To exercise the native cross-host **refusal** instead, run
v020 `--only TF4` on the approved unified host. No second host is launched by
that refusal fixture.

`run.sh --dry-run` prints the full setup/catalog without SSH, a binary or
host configuration. Other transport flags remain `--ssh` (approved disposable
target only), `--ssh-port`, `--remote-binary`, `--only`, `--keep`,
`--purge-only`, `--functional-only` and `--max-seconds`.
Use the existing independent deletion supervisor for approved disposable
sessions; keeping files never overrides its deadline/deletion obligation.

## Evidence and aggregate verdicts

Evidence checkpoints after every row/cell, with sanitized launch diagnostics,
binary/settings fingerprints and a SHA256 manifest. No raw role state,
credentials, engine keys or environment/argv dumps are exported. Failed launch
logs are preserved; an empty log cannot prove expected refusal.

`summary.txt` reports one `pass`, `fail`, `blocked` or `skip` and reason per
catalog row. `summary.json` additionally reports each row's `release_scope`
Boolean, the exact `release_scope` ID list and the `held_out` ID list.
Held-out TensorRT rows always remain visible as **skip**, never pass; only
those permanent release hold-outs are excluded from `qualified`.
Every release-scoped row must pass for `qualified: true`, including P4,
hardware-specific rows and patch/issue blockers. A partial selection cannot
qualify the release. Different hardware protocols require their own evidence;
a single machine cannot claim the other hardware's rows. `selected_pass`
requires a nonempty release-scoped selection and every selected release row
passing. Earlier failures, blockers or skips cannot be hidden by a later pass.

The imported triage remains: EM8 has its four-hour row budget, EM5 uses the
supported deadline fixture, EM7 reads persisted controls/domain mappings, EM9
waits for the latest completed park residue, OT7 needs OT8, and TensorFold
replacement-controller/listener cleanup is ownership checked. LMCache no
longer supplies the controller-owned SGLang cache-report flag, LC17 uses exact
`13067437998B` rather than rounded GiB, and LC18's off arm does not park a
restart-only engine. None of these fixes is a successful native rerun.

## CPU verification

```bash
python3 -m pytest scripts/live/v020 -q
scripts/live/v020/run.sh --dry-run
scripts/ci-local.sh --only shellcheck
shellcheck -x scripts/live/v020/{run,remote,setup}.sh scripts/live/llamacpp-build.sh
scripts/check-name.sh
```

Use shellcheck v0.11.0, the repository's pinned version. An interpreter with
pytest already installed is required; do not install packages just to run
these checks. No Rust build, SSH, engine install or native live run is part of
the port's CPU verification.

## Row acceptance and budgets

Budgets are maximum seconds per row, not elapsed-time promises.

| Row | Priority | Budget (s) | Pass criterion / explicit unimplemented protocol |
|---|---:|---:|---|
| ISSUE225 | P1 | 1500 | vLLM 0.32.0 and 0.33.0 each serve two co-resident models, each rendered utilization <0.75, with positive explicit KV bytes |
| LC13 | P1 | 2300 | ADR0034 §2: 32k park/wake correctness, whole-chunk hits, salts, store race, footprint and wake bounds; uncertified required versus auto. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. |
| LC14 | P1 | 2500 | ADR0034 §2: 15 alternating-prompt park/wake cycles, off-reference answers, no held KV or server stops, covered charges and <=256MiB server GPU growth. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. |
| LC15 | P1 | 1500 | ADR0034 §2: enrolled host through the control server, 32k park/wake/hit and passing wake canary. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. |
| LC16 | P1 | 2100 | ADR0034 §2: five cold/engine-evicted/post-park trials at 8k/16k/32k; wake <=1.1x off, cold TTFT <=1.1x off, 32k post-wake TTFT <=0.25x off. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. |
| ISSUE236 | P1 | 1200 | SGLang 0.5.22 and 0.5.23 answer with prefill disabled and decode native in the managed native ServerArgs settings |
| ISSUE235 | P1 | 1500 | current server/current host refuse editable SGLang before launch; a 0.1.12 server refuses a 0.2.0 host with host_version_newer_than_server (ADR 0017 §2) |
| ISSUE240 | P1 | 1800 | 48 durable in-flight leases coexist on a managed engine; traffic survives server-first then host upgrade from 0.1.12 to 0.2.0 |
| EM1 | P2 | 900 | Qwen3-Embedding-4B BF16/Q8_0: native 2560 dimensions, ordered batch, API/certification/LMCache evidence and memory/start/charge. |
| EM8 | P2 | 14400 | Embedding latency/load matrix and pinned retrieval; Qwen8B 2048-input float/base64 router memory bound. |
| OT8 | P2 | 3000 | 200 requests per tracing arm/engine, phase arrays and throughput; SGLang trace levels 1 and 3. |
| TF2 | P2 | 900 | TensorFold cold/warm readiness, full-context eight-stream device/process/host memory and startup sizing. |
| TF3 | P2 | 1200 | TensorFold request options, drafted/no-draft greedy SHA equivalence and 1/8 stream baseline throughput. |
| TR3 | P2 | 3000 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR3-140RC3 | P2 | 3000 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| P3-vllm033 | P3 | 600 | Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang. |
| P3-vllm034 | P3 | 600 | Register stable vLLM 0.34.0 without LMCache; ready, collected/SSE chat, deep park/wake and canary, verified stop. |
| P3-sglang0522 | P3 | 600 | Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang. |
| P3-sglang0523 | P3 | 600 | Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang. |
| P3-llamacpp110 | P3 | 600 | Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang. |
| P3-tensorfold137 | P3 | 600 | Register, ready, collected and SSE chat, verified stop; deep park/wake on vLLM/SGLang. |
| P3-TENSORRT_LLM_121 | P3 | 600 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| P3-TENSORRT_LLM_140RC3 | P3 | 600 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| P3-decisions-sglang0523 | P3 | 600 | Clef-Flash becomes ready and answers /v1/systemone, then stops with verified exit. |
| P3-decisions-llamacpp110 | P3 | 600 | Clef-Flash becomes ready and answers /v1/systemone, then stops with verified exit. |
| LC13U | P4 | 2300 | ADR0034 §2: 32k park/wake correctness, whole-chunk hits, salts, store race, footprint and wake bounds; uncertified required versus auto. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. GB10 deep-parking counterpart. |
| LC14U | P4 | 2500 | ADR0034 §2: 15 alternating-prompt park/wake cycles, off-reference answers, no held KV or server stops, covered charges and <=256MiB server GPU growth. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. GB10 deep-parking counterpart. |
| LC15U | P4 | 1500 | ADR0034 §2: enrolled host through the control server, 32k park/wake/hit and passing wake canary. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. GB10 deep-parking counterpart. |
| LC16U | P4 | 2100 | ADR0034 §2: five cold/engine-evicted/post-park trials at 8k/16k/32k; wake <=1.1x off, cold TTFT <=1.1x off, 32k post-wake TTFT <=0.25x off. Full original preservation protocols remain required for vLLM and SGLang. LMCache 0.5.8 permits vLLM 0.33.0 guard and SGLang 0.5.23 preserving arms only; vLLM 0.34.0 preserving arm is blocked by incompatible OTel bounds (owner 2026-12-01), never substituted by its guard. GB10 deep-parking counterpart. |
| LC12 | P4 | 7200 | ADR0034 LC12: per-engine historical qualified lmcache_driven deep launch, registration fallback or park/hit comparison, read-only GB10 fabric-handle support; qualifies nothing. |
| LC17 | P4 | 14400 | ADR0034 LC17: auto pool basis, 32k retention with 4k interference, derived/raised caps, second-pool room exhaustion, stated pool and 15GiB server start bound. |
| LC18 | P4 | 14400 | ADR0034 LC18: both engines, engine-driven restart_only, 15 alternating cycles with off answers, whole-prompt hits, stable covered GPU charge, no held KV or stops. |
| TR1 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR2 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR4 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR5 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR6 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR7 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR8 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR9 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR10 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| TR11 | P4 | 1 | TensorRT-LLM is held out of 0.2.0 (ADR 0038 owner decision 2026-11-11) |
| EM2 | P4 | 1200 | Full embedding input/encoding/dimension/error contract on vLLM, SGLang and llama.cpp. |
| EM4 | P4 | 1200 | Restart each embeddings deployment and require a journaled passing reference canary. |
| TF1 | P4 | 120 | Exact TensorFold 1.0.0 and current 1.3.7 registration, archive checksums and native capabilities beside 0.6.6, with explicit name collision refusal. |
| TF11 | P4 | 120 | Exact TensorFold 1.1.5 registration beside 1.0.0 and 0.6.6, archive checksums and native capabilities. |
| OT11 | P4 | 300 | Non-loopback engine tracing and reserved profile argument/environment refusals. |
| EM3 | P4 | 2400 | ADR0036: 20 start/restart/wake probes and 20 64-input batches at eight clients; measured tolerance plus margin <=0.02; 100 pinned cross-engine sentences. |
| EM5 | P4 | 3600 | ADR0036: 2048-input running gauges, hangup/deadline engine connections and cancelling leases, 32 answer settlements without restart, killed-answer verified-stop settlement. |
| EM6 | P4 | 1500 | ADR0036: vLLM-only separately enrolled host ingress validation and incremental relay, echoed request ID absent from engine headers (owner decision 2026-11-11). |
| EM7 | P4 | 2400 | ADR0036/SPEC10: mutually exclusive embedding/chat grants, automatic pool switches, deep wake canary or llama.cpp restart. |
| EM9 | P4 | 1800 | ADR0036: five deep park/wake cycles plus parked-arrival wake; per-launch release proof, measured residue, passing canary and timings. |
| OT1 | P4 | 1800 | ADR0037 OT1: default off; no tracing launch options, environment names or collector connections. |
| OT2 | P4 | 2400 | ADR0037 OT2: streamed/collected chat and decisions, caller/new/malformed traces and request IDs. |
| OT3 | P4 | 2400 | ADR0037 OT3: all content sentinels absent from CapyCTL and both engines, including quoted validation errors. |
| OT4 | P4 | 2400 | ADR0037 OT4: cold launch, linked wake/readiness/canary, forced-switch drain/release and <=1ms timing agreement. |
| OT5 | P4 | 2400 | ADR0037 OT5: vLLM/SGLang span parentage, SGLang request ID and llama.cpp no trace header. |
| OT6 | P4 | 3000 | ADR0037 OT6: separately enrolled server/host on loopback; ingress, wake and endpoint-free propagation. |
| OT7 | P4 | 1800 | ADR0037 OT7: collector outage under traffic, OT8 noise comparison, bounded notices, dropped counters and resumed export. |
| OT9 | P4 | 1800 | ADR0037 OT9: retention zero disables engine tracing and trace headers, while CapyCTL exports. |
| OT10 | P4 | 1200 | ADR0037 OT10: independently verified SDK-free SGLang serves with not_installed. |
| TF4 | P4 | 3600 | Native refusals, exactly multi_gpu_unsupported on one host and group_shape_unsupported:tensorfold across hosts, unlisted-family launch diagnostic, 16-stream engine refusal, reserve-pressure comparison and retention-zero compaction refusal. |
| TF5 | P4 | 1800 | Eight running streams drain to both work gauges zero before stop; busy engine survives the 30-second bound; parking is refused. |
| TF6 | P4 | 3600 | Four-client cuts, sampled every 100 ms, streamed and collected, three repeats each; unanswered cancellation stays held; 32 held requests restart and recover. |
| TF7 | P4 | 1800 | Enrolled-host idle/busy reports, per-pool KV metrics, both forwarded histograms, remote cancelled-answer settlement and native request timings. |
| TF8 | P4 | 1800 | Mutually exclusive native/vLLM grants switch in turn; fresh native wake finishes inside Initialize and passes its text completion canary. |
| TF9 | P4 | 1800 | TensorFold 0.6.6 registers beside native, starts the same checkpoint, reports health ok/busy, drains and stops. |
| TF10 | P4 | 1800 | Owned native process has only its IPv4 loopback listener after readiness and controller re-proof. |
| TF12 | P4 | 3600 | 1.1.5 exact command, refused-to-ready health, startup/peak memory and 1/8-stream throughput; reserved idle-unload refusal. |
| TF13 | P4 | 1800 | 1.1.5 eight-stream drain, SIGTERM-to-exit measurement and health 503/draining; busy 30-second bound does not signal. |
| TF14 | P4 | 3600 | 1.1.5 complete TF6 cancellation protocol and TF7 enrolled-host reports and settlement. |
