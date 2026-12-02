# Status: Engine-version compatibility — 2026-12-01 (branch `port/engine-versions`)

Owner decision 2026-11-30 brings the older engine-version compatibility
changes into 0.2.0 without claiming native qualification. SPEC §§8.2, 9.1,
13.3 and 17, ADR 0014 §3 and ADR 0017 §2 still govern the launch boundary.

## vLLM 0.33.0

The base already has the moved `cli_env_setup` import fix. This port adds
`sleep_mode_backend` and `watchdog_config` to the protected entry's optional
owned destinations and to the deployment policy, retaining every existing
reservation. The backend selects registered code; the watchdog can write
stack dumps. Inverse `--enable-*` and `--disable-*` boolean aliases retain
their reservations, including abbreviations. Older parsers remain supported.
The installation guide now names vLLM 0.33.0 with PyTorch 2.14.0 and CUDA 13.0.

The source audit recorded in commit `02671498` compared extracted, unimported
0.32.0 and 0.33.0 binary wheels. This port preserves its conclusions, not a
claim that the audit was repeated or that a native engine ran:

| Surface | Recorded upstream evidence and conclusion |
|---|---|
| CLI setup, validation and dispatch | `entrypoints/cli/main.py` and `serve.py`: the moved startup import is already handled; parser construction and dispatch remain compatible. |
| Owned and typed destinations | `engine/arg_utils.py`, `entrypoints/common/cli_args.py`, `config/logging.py`: existing destinations remain; add the sleep backend and watchdog, including dotted configuration. |
| Boolean aliases and preprocessing | `utils/argparse_utils.py:120-151,313-451,532-605`: inverse aliases share destinations; markers and config-file refusal need no new bypass handling. |
| Plugins and authentication | `plugins/__init__.py`, middleware `register.py` and `authenticate.py`: unchanged plugin groups, empty-list pin, middleware hook and protected API prefixes. |
| Parking and rendezvous | Development sleep, RPC and cache routers are identical; `utils/network_utils.py` is identical. Environment transport semantics and capability probes remain applicable. |
| Readiness and metrics | Health, model discovery, metrics instrumentation and logger retain endpoint and gauge names. Fixed chat and embedding probes remain applicable. |
| Decisions | `entrypoints/generate/structured_decisions`: retained request fields and answers; new optional joint diagnostics do not require an adapter change. |
| LMCache | Connector factory and transfer configuration are identical; the new sleep-support check is interface evidence, not proof of cache preservation. ADR 0034 qualification is separate. |
| Environment | Telemetry, key, plugin and transport controls retain their meaning. New central variables control resource bounds, kernels, decoding or logging, not targets; inherited engine inputs remain cleared. |
| Other new options | `--reasoning-effort-map` and `--monokernel` select request mappings and kernels, not listeners, code paths or disk destinations. |
| Installation identity | Distribution/import name stays `vllm`; metadata reports 0.33.0 and torch 2.14.0. Whole-package fingerprinting includes relocated files. |

`registration.rs::VERIFIED` lists vLLM 0.29.0, 0.30.0, 0.31.0 and 0.32.0
on both the base and the old integration branch, before and after the audit.
It is unchanged here: 0.33.0 still registers as `CUSTOM yes`. ADR 0018 §1
requires recorded live qualification; functional launch evidence does not
satisfy it. Issue #239 also requests `draft_lm_head_quantization`; neither
branch allows it in the Rust or Python speculative-config key table, and
this port deliberately does not add it.

The new sleep/watchdog regression failed before the reservation with five
accepted overrides; the inverse-alias runtime regression already passed
because parser-destination checks protect existing owned booleans. Final
CPU checks are recorded in the commit messages. CPU and Fake-engine tests
are not qualification. Live chat, decisions, embeddings, deep and host-backed
park/wake, and ADR 0034 LMCache checks remain owed. Issue #239 additionally
owes rendered-flag compatibility, parked-request wake isolation,
`reload_weights`, multi-turn hybrid DFlash2 prefix-cache comparison and
8k/32k time-to-first-token comparisons against 0.32.0; then recipe remeasurement.

## llama.cpp v0.9.0

The base recognized only the v0.6.0 release commit and lacked the new
tunnel/router reservations. This ports commit `63f91fc8` onto the existing
exact-name policy (ADR 0029 §2 and §6): recognize v0.7.0 (`620d222`) and
v0.9.0 (`cd959ba`), reserve `--connect`, `--connect-code` and
`--models-memory-margin`, and retain all newer reservations and the typed
`speculation: off` behavior of ADR 0042. The build helper receives the same
one-line v0.9.0 pin as the qualification harness. The guide explains CUDA
architecture selection and the unsupported MiniCPM OCR decision contract.

T42/T14 coverage includes underscore and equals spellings, host-fixed
arguments, final-vector injection and hidden environment inputs. T42/T43
fixtures cover readiness metadata, native timings and concurrent
multi-question decisions. The release-tag regression failed before the
release-commit additions. `VERIFIED` remains empty for llama.cpp on both
branches, before and after: recognition is not qualification. CPU and
Fake-engine tests are not qualification. Native CUDA loading/offload,
readiness, chat and decision probes, streaming, cancellation and idle
metrics remain owed on x86_64 and aarch64.

## TensorFold native 1.2.6

The base supports the native line but lacked 1.2.6's Unix-socket reservation,
disk-option retention rules and capabilities fixture. This ports commits
`fb1c62ab` and `80c0b9d7`: reserve `--unix-socket`, refuse
`--prompt-cache-disk` and `--spill-gib` under zero retention, and cover the
complete capabilities document, grammar-library drift, rendered commands,
readiness metadata and omitted parked work gauges (T41/T14/T22/T37).
The fixture's apostrophes require shell quoting in the test helper.
Existing native and Python option reservations are retained.

ADR 0039's old 2026-11-10 amendment was Proposed. The owner accepted this
compatibility target on 2026-11-30 for 0.2.0, without certification. On
both branches before and after, native certification entries remain
1.0.0 (TF1–TF10, not passed) and 1.1.5 (TF11–TF14, not passed); 1.2.6
has no passed entry. The Python verified set stays 0.6.0, 0.6.1, 0.6.2,
0.6.3, 0.6.5 and 0.6.6.

Before implementation, zero retention accepted the new prompt-cache disk
option and the native registration regression failed because the
capabilities shell script could not quote the document. The guide now
gives checksum-verified archive installation and required runtime libraries.
CPU and Fake-engine tests are not qualification. Native registration,
CUDA loading, readiness, chat/streaming, cancellation, idle/stop, ownership,
retention and memory-pressure checks remain owed on x86_64 and aarch64;
the existing TF1–TF14 obligations are not replaced by compatibility fixtures.

# Release note: Engines

- **vLLM 0.33.0 keeps launch controls private.** Its sleep backend and watchdog configuration are reserved, including inverse boolean aliases. Installation instructions name 0.33.0; it remains `CUSTOM yes` pending live qualification.
- **llama.cpp v0.9.0 compatibility.** Recognizes v0.7.0 and v0.9.0 tag builds, refuses tunnel and router controls, and documents v0.9.0 installation. MiniCPM OCR decisions remain unsupported; native qualification is pending.
- **TensorFold native 1.2.6 compatibility.** Adds archive installation instructions, reserves the Unix-socket listener and refuses disk-cache and spill options under zero retention. Native qualification remains pending.
