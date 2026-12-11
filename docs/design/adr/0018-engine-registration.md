# ADR 0018 — Engine registration: detect, add, list and remove, with live reload

**Status:** Accepted (owner decision 2026-09-25).
**Amends:** `SPEC.md` §4.2 (how host administrators register trusted runtime profiles) and
§15.1 (a new mllm-owned engines file beside the role document; the role document itself is
never rewritten).
**Related:** ADR 0008 (engine installations, fingerprints, capability probes), ADR 0012
(deep parking default-on), ADR 0017 (capability gating). Design:
`docs/specs/2026-09-25-engine-registration-design.md`.

**Amended by:** ADR 0023 (2026-10-01): detection also reads `tensorfold-*.dist-info`,
the entry point `<env>/bin/tensorfold`, and the verified set gains TensorFold 0.6.0,
0.6.1, 0.6.2, 0.6.3 and 0.6.5.
ADR 0029 (2026-10-09, not yet implemented): a llama.cpp installation is a bare
`llama-server` binary; detection finds the file and executes nothing, the version
check reads its standard error, and the fingerprint covers the shared libraries beside
it.
ADR 0038 (2026-10-28): a sixth installation kind, TensorRT-LLM (`tensorrt-llm`).
Detection reads `tensorrt_llm-*.dist-info` with §1's roots and bounds and executes
nothing; the entry point is `<env>/bin/trtllm-serve`. The bounded version check runs
the environment's interpreter in isolated mode on `importlib.metadata` and never
imports `tensorrt_llm` or runs `trtllm-serve` (an import initializes MPI and CUDA); the
same query records the versions of `torch`, `tensorrt`, `flashinfer-python`,
`transformers` and `mpi4py` as the profile's `companions`. The fingerprint covers the
import packages `tensorrt_llm/` and `triton_kernels/`, compiled libraries included,
excluding bytecode. A verified-set entry names the version and its `torch` build; the
set is empty until the TR rows pass.

## Context

mllm runs engines the user already installed, but registering one was manual. Standalone
took its engine only from `MLLM_VLLM_BIN` or `MLLM_SGLANG_BIN` and refused both at once. A
host's runtime profiles were hand-written into `host.yaml` (executable, build fingerprint,
security settings) and took effect only after a host restart. Users often do not remember
where their engine environment lives.

## Decision

### 1. Commands

*Amended by [ADR 0039](0039-tensorfold-1.md) §2:* a third installation form joins the
Python environment and the bare llama.cpp binary: a TensorFold native release root holding
`bin/tensorfold-native`, its `VERSION` and `SHA256SUMS`, registered with `engine add` by
its version line and capabilities document.

`mllm engine detect [--path DIR]...`, `mllm engine add [PATH] [--name NAME] [--deep-park
enabled|disabled] [--drift warn|refuse] [--arg ARG]...`, `mllm engine list`, `mllm engine
remove NAME [--drain]`, and on the server `mllm list engines --config server.yaml`. They
behave the same on a host and in standalone.

- `detect` reads package metadata only (`vllm-*.dist-info`, `sglang-*.dist-info` under a
  `site-packages` directory). It executes nothing, follows no symlink out of the root it
  scans, and is bounded in roots, entries and depth. Locations: `PATH` entries (their
  environment), conda environments (`~/.conda/environments.txt` and the roots `~/miniconda3`,
  `~/anaconda3`, `~/miniforge3`, `~/mambaforge`, `~/.conda`, `/opt/conda`, `/opt/miniconda3`,
  `/opt/anaconda3`), `~/venvs/*`, `~/.venv`, `~/.virtualenvs/*`, uv tool environments,
  pipx venvs, `/opt/*`, every directory directly in the home directory that holds a
  `pyvenv.cfg` (one level deep), and every `--path`.
- `add` resolves the environment lexically (a venv's `python3` symlink is never followed),
  reads the engine and version from its `dist-info`, and only then, because the operator
  named or picked it, runs the bounded version check (60 s, 4 KiB, cleared environment,
  own process group), measures the ADR 0008 fingerprint and runs the deep-park probe. The
  profile name defaults to the engine (`vllm`, `sglang`); a name already registered, or
  declared in the role document, is refused `profile_exists`. The entry point is `<env>/bin/vllm` for vLLM and `<env>/bin/python3` for
  SGLang; `build_fingerprint` is the checked version.
- A version outside the verified set (vLLM 0.29.0 and 0.30.0, SGLang 0.5.20 and 0.5.21) is shown as `custom`.
  The mark is derived when listing; nothing is written for it. Owner decision 2026-10-14:
  the verified set also gains vLLM 0.31.0. Owner decision 2026-10-21: and vLLM 0.32.0,
  qualified live for chat with deep parking (decisions stay refused, ADR 0030 §6).
- A probe that reports `deep_park` missing writes `security.deep_park: disabled` unless the
  operator asked for `enabled`, so deployments on it resolve `restart_only`.

### 2. The engines file

mllm never rewrites the role's own document (`host.yaml`, `standalone.yaml`). Registered
profiles live in `engines.yaml`, an mllm-owned file (`kind: engines`, `schema_version: 1`,
`runtime_profiles`), mode 0600, beside the role's configuration file: `--config dir/x.yaml`
(or `$MLLM_CONFIG`) means `dir/engines.yaml`; without one it is
`~/.config/mllm/engines.yaml` (`$XDG_CONFIG_HOME/mllm/engines.yaml`), for a host and for
standalone alike. The role merges it with its own document at load; a profile name declared
in both is refused. A write holds `engines.yaml.lock`, writes a temporary file in the same
directory, syncs it, renames it over the file and syncs the directory. The first line
records the revision, `# mllm-document-revision: N`, increased by one per write; the parser
ignores comments. A host whose merged document would exceed the 32 KiB publication bound is
refused before anything is written. `engine remove` removes only registered profiles; one
declared in the role document stays the operator's to edit.

The `mllm engine` CLI is the only writer of `engines.yaml`; a running role only reads it
(review decision C1, 2026-09-25). A rewrite keeps the file's owner and mode. When the CLI
runs as root (`sudo mllm engine …` under the system units) and creates the file, it creates it
and its lock for the owner of the role's state directory (the service user), mode 0600, so the
role can read it and a read-only `/etc` (`ProtectSystem=strict`) never blocks the role.

### 3. Live reload

The role listens on `<state_dir>/control.sock`, a Unix socket with mode 0600 whose
connections are accepted only from the user id running mllm and from root (`SO_PEERCRED`). A
client speaks only to a socket served by its own user id; root speaks to the owner of the
socket's private (0700) directory, the role's service user. It carries one
JSON request and one JSON response per connection, `add` (reload the engines file), `remove` and
`list`, and nothing else. It never reaches an engine.

On `add` the host agent re-reads its document merged with `engines.yaml`, refuses it if
anything outside `runtime_profiles` changed ("restart the role"), re-measures every profile and sends
`PublishProfiles` on its live session. While that is outstanding the host authorizes launch
plans against either the accepted or the pending document, and sends no inventory refresh.
The server validates the document as it validates a startup publication, accepts it only if
`runtime_profiles` alone changed and every removed profile's retirement is confirmed, and
then replaces the approved snapshot in one transaction. A rejection keeps the previous
snapshot and the session; the CLI prints the reason as `publish_rejected`, and `engine list`
shows the profile `not published`. If the role is not running `engines.yaml` stays written
and the CLI reports `agent_unreachable`: the profile is published when the role starts.

Re-publishing is capability `live_profile_update` (ADR 0017), declared by the host in
`Connect.capabilities` and by the server in `SessionReady.capabilities` (field 5). The server
sends `ProfilesPublished` and `ProfileRetirement` only to a host that declared it. If either
side lacks it, `engine add` writes `engines.yaml` and says a restart of the role is needed.
An agent that predates this ADR never reads `engines.yaml`; its profiles are published once
the host runs a release with it.

### 4. Removal

Two phases, so no placement slips in between the check and the removal. The host asks the
server to retire the profile (`RetireProfile`). In one transaction the server writes a
durable retirement for (host, profile), which placement excludes from then on, and names the
deployment instances on that host holding a runtime of that profile. None: confirmed. Some,
without `--drain`: the retirement is deleted in the same transaction and the request is
refused `profile_in_use` with the list. Some, with `--drain`: each is stopped through the
ordinary stop path (drain up to `switching.drain_timeout`, then terminate, gone evidence
required), and the retirement is confirmed only when every stop succeeded and a fresh
enumeration is empty. An unsettled or failed stop keeps its accounting; at the drain window
(900 s) the retirement ends and the CLI reports `profile_in_use` with what is unsettled.
The role answers `remove` once the retirement is confirmed and writes nothing. The CLI then
rewrites `engines.yaml` without the profile and sends `add`; the role re-publishes, and the
publication transaction deletes the retirement. Any accepted publication, at startup or live,
clears the confirmed retirement of every profile it does not list. A retirement keeps the key
it was first written under until it is cleared, so a retried `remove` (after a lost answer, a
dropped session, a crash between the confirmation and the CLI's write, or a failed reload)
resumes it and finishes the removal; a retirement still draining is resumed as draining. A
profile the role never published is removed from `engines.yaml` without a retirement. A
published profile is never removed while a running role does not take the request
(`agent_unreachable`, nothing written); with no role running, see amendment A3. A `remove` the role took but did not answer (the connection closed or the
CLI's bound, the role's 960 s plus a margin, passed) is reported as an unknown outcome, with
`mllm engine list` to settle it.

### 5. Standalone

Standalone runs the same steps in one process: the same socket, the same CLI-written
`engines.yaml`, the same retirement over the embedded host. The embedded host is not enrolled,
so its published profiles are recorded as an embedded publication (store v36) that placement
reads as it reads a server's approved document: a profile it no longer publishes takes no new
instance, explicit or on demand. A reload that would drop a published profile without a
confirmed retirement is refused (`publish_rejected`). Standalone expires abandoned
retirements at start and every 30 s, and its startup publication clears confirmed
retirements of profiles it no longer lists, so a role stopped mid-drain never wedges a name. `MLLM_VLLM_BIN` or `MLLM_SGLANG_BIN` alone still
gives profile `local`; both give `local-vllm` and `local-sglang`. They coexist with added
profiles; a name collision is refused at start with `profile_exists`. Environment profiles are
not removable with `engine remove`. (A2: the last profile may be removed.)

### 6. Errors

Closed codes and CLI exit codes: `engine_not_found` 16, `engine_unsupported` 17,
`engine_version_failed` 18, `profile_exists` 19, `profile_in_use` 20, `publish_rejected` 21,
`agent_unreachable` 22, `not_interactive` 23, `profile_not_published` 24. Exit code 9 stays
unused.

### 7. Deploy fails fast

A deploy naming a `runtime_profile` that no allowed host publishes is refused at once
(`profile_not_published`, HTTP 409) and nothing is stored. The refusal names the profile,
each allowed host with the profiles it publishes, and the fix: `mllm engine add <path>
--name <profile>` on a host, then deploy again. Deployments are never re-resolved after
`engine add`; an allowed host that lacks the profile while another has it is recorded
refused (`profile_not_published`) for that deployment.

## Consequences

- A host's approved document can now change during a session. Every consumer already reads
  it per use (`Store::host_publication`); placement additionally requires the deployment's
  profile to be present in it and not retiring.
- Existing deployments are not re-resolved; a deploy whose profile no allowed host publishes
  is refused up front instead of being stored unplaceable.
- A host and a standalone role that both use implicit documents on one machine share
  `~/.config/mllm/engines.yaml`; the CLI asks for `--config` when both implicit documents
  exist.
- Older hosts list `live_profile_update` among `capabilities_missing` in `mllm list hosts`.
- `mllm list engines` shows what the server accepted; a profile only in a host's
  `engines.yaml` is visible in that host's `mllm engine list`.
- The role never needs write access to its configuration directory: under the system units
  `/etc/mllm` stays read-only to it, and the operator runs `sudo mllm engine … --config
  /etc/mllm/host.yaml` (review decision C1). The CLI runs the version check and the
  deep-park probe of a named installation as the user that invoked it, root in that case.
- A crash between a confirmed retirement and the CLI's write leaves the profile in
  `engines.yaml` while the server keeps it out of placement; running `engine remove` again
  finishes it.

## Verification

CPU and transport tests (`crates/mllm-config/tests/registration.rs`,
`crates/mllm-agent/tests/engines.rs`, `control_socket.rs`,
`crates/mllm-store/tests/instances_placement.rs`, `host_publication.rs`,
`crates/mllm-controller/tests/live_profiles.rs`, `crates/mllm-management/tests/engines.rs`,
`configuration.rs`, `crates/mllm-cli/tests/engine_cli.rs`, `standalone_engines.rs`). They are not qualification. Live rows ENG1–ENG4
(`scripts/live/matrix/rows/`) on host-a and host-b with the existing engine
environments are.

## Amendment A1 (owner rule 2026-09-25: every setting three ways)

The role's own installation (§5) is no longer standalone-only and no longer
environment-only. Both roles that run engines resolve it, by one rule in
shared code (`mllm_config::engine_settings`): CLI flag > environment > YAML >
default.

- YAML: `local_engine` (`vllm`, `sglang`, `build_fingerprint`, `args`,
  `kv_cache`, `deep_park`, `trust_remote_code`, `installation_drift`) in a host
  document, or under `host:` in a standalone document; `runtime_dir` and
  `resource_policy.endpoint_port_range` beside it.
- Flags on `start host` and `start standalone`: `--vllm-bin`, `--sglang-bin`,
  `--engine-fingerprint`, `--engine-args`, `--deep-park`,
  `--trust-remote-code`, `--installation-drift`, `--runtime-dir`,
  `--engine-ports`; `--kv-cache` on standalone only (a host generates no
  deployment).
- Variables: as before, with `MLLM_ENGINE_PORTS` for both roles and
  `MLLM_STANDALONE_ENGINE_PORTS` kept as a deprecated alias (warned once).

On a host the installation is published as the profile `local` (both engines:
`local-vllm` and `local-sglang`), built as `engine add` builds a profile, and
the `local_engine` block itself is not published. The names in
`ENVIRONMENT_PROFILES` are therefore reserved on a host as in standalone:
`engine add` refuses them, and a name declared in `runtime_profiles` or
`engines.yaml` and also by the local installation is refused at start. A live
reload carries the start-time settings over (§3): they change on restart only.

## Amendment A2: a role with no engine (owner decision 2026-10-01)

A host or standalone role starts with no profile and publishes an empty profile list. It
keeps its existing deployments and places none until a profile is published. Its start
banner and `capyctl status deployment <name>` say to run `capyctl engine add <path>`.

`engine remove` may remove the last registered profile. It retires the profile through §4:
deployments using it drain and stop first. (A3: with no role running, `engine remove`
edits `engines.yaml` directly.) A new deploy that
names a profile no host publishes still fails fast (§7).

## Amendment A3: offline removal and unknown engine kinds (owner decision 2026-10-02)

**Offline removal.** When no role listens on the control socket (it does not
exist, or a stale one refuses the connection), `engine remove` removes a
registered profile from `engines.yaml` under the file's lock, as `engine add`
writes offline, and succeeds with `published: role_not_running`. Nothing runs
on the profile while the role is stopped; the role publishes the removal at
its next start, and a deployment that names the profile is then refused as an
unpublished one (§7). A role that is running keeps the §4 path (retire,
confirm, write, reload); one that takes the request and does not answer is
still an unknown outcome. This replaces A2's "start the role, remove, stop it
again".

**Unknown engine kinds.** A newer release may write a profile whose `engine`
names a kind this release does not know (for example `tensorfold`, read by
0.1.0). A role skips that profile at start and on reload, warns once at start
naming the profile and its kind, and starts with the rest. The file keeps the
profile, so the newer release still finds it, and `engine remove` can remove
it. A profile of a known kind, or one whose `engine` is missing or not a
string, is validated as strictly as before. This helps only releases that
carry it; an older binary still refuses such a file.

## Amendment A4: the engines file lives in the role's state directory (owner decision 2026-11-13)

ADR 0040 lets a signed-in browser add and remove engines (§10, §11), so the running role now
writes `engines.yaml` itself, through the shared host administration module, not only the
`capyctl engine` CLI. Under the system units the role cannot write beside its document:
`/etc/capyctl` is root-owned and `ProtectSystem=strict` keeps it read-only for the service
user, and a write needs a temporary file and `engines.yaml.lock` in the same directory
(milestone review of 2026-11-13, blocker 3). The owner decided:

- The engines file moves to the role's state directory: `<state dir>/engines.yaml` (for
  example `/var/lib/capyctl/host/engines.yaml`, `/var/lib/capyctl/standalone/engines.yaml`),
  which the service already writes. The CLI and the role resolve the same path from the
  state directory, by the same rule as every other state file. `/etc/capyctl` stays
  read-only to the service.
- The first time a role or `capyctl engine` command of a release that carries this
  amendment finds no `engines.yaml` in its state directory but one at the previous location
  (beside its document, or `~/.config/capyctl/engines.yaml` without one), it copies it into
  the state directory, with its revision line, the state directory owner and mode 0600,
  and leaves a one-line note in the role log. The old file is never moved or changed:
  under the system units `/etc/capyctl` is read-only to the service, another role with
  another state directory may share the same old file (found 2026-11-13: a demo role
  started with its own state directory would have taken the operator's
  `~/.config/capyctl/engines.yaml`), and an older release still reads it. From then on the
  role reads only its copy; the old file may be deleted once nothing else uses it. No
  manual step is needed, and the installer does not touch role configuration or state.
  `custom-engines.yaml` follows the same rule.
- §2's write rules stand (lock, temporary file, rename, directory sync, revision line, the
  32 KiB bound, refusing a profile declared in both files); "the CLI is the only writer"
  and "a running role only reads it" are withdrawn.

SPEC §15.1's table entry for the engines file changes accordingly.

## Amendment A5: vLLM 0.34.0 source audit and SGLang 0.5.22 evidence (2026-12-01)

This is a source audit, not engine qualification (§1, SPEC §8.2, T21).
The upstream tags examined were v0.34.0 (`62d4bc3c`), v0.33.0
(`4ba787ec`) and v0.32.0 (`5df63a72`). Source was read without installing,
importing or executing the engines. CPU and Fake-engine tests are not qualification.

### Parser and policy decisions

Comparing `engine/arg_utils.py` and the frontend parser (moved from
`entrypoints/launchers/cli_args.py` in 0.32 to `entrypoints/common/cli_args.py`
in 0.33), 0.34 adds these options and removes or renames none:

| Option | Policy | Reason |
|---|---|---|
| `--headless-client-handshake-address` | reserved | Internal frontend handshake can dial another endpoint. |
| `--enable-extensible-kv-cache` | reserved | Changes the owned physical KV allocation strategy. |
| `--checkpoint-prepare-on-startup` | reserved | Starts non-serving until checkpoint restore; lifecycle is owned. |
| `--max-num-inflight-kv-loads` | ordinary | Bounds scheduler admissions, not connector selection or destination. |
| `--cache-aware-admission-window` | ordinary | Queue look-ahead tuning, default 0. |
| `--cache-aware-admission-threshold` | ordinary | Queue tuning, default 0.5. |
| `--shuffle-safetensors-files` | ordinary | Changes read order only, default false. |

Boolean options accept `--no-` forms. `EnableDisableAction`, introduced in
0.33, also pairs enable/disable prefixes and retains old no-enable/no-disable
spellings; policy normalization and installed-parser destinations protect
these aliases and abbreviations. Nested JSON/dotted destinations remain owned.
The 0.32-to-0.33 additions remain: `--sleep-mode-backend` and
`--watchdog-config` reserved (registered code and dump paths), `--monokernel`
ordinary (kernel selection), and `--reasoning-effort-map` ordinary (request
effort mapping). Tool strictness changed from `auto` to parser-specific `None`.
Removed historical `--device`, `--swap-space` and `--disable-log-requests`
remain refused, not aliases reintroduced by 0.34.

Listener, API key, served name, memory fraction, explicit KV bytes, sleep
enablement, logging, development mode and collective-RPC ownership do not
transfer to deployment arguments. The built-in sleep backend and empty
watchdog configuration stay selected. `serve/dev` routes are unchanged except
sleep/release-KV now default `reset_connector=true`; collective RPC and wake
remain development-only, loopback and guarded by the per-launch key.
Checkpoint routes remain internal controls, never router ingress.
Upstream API-key authentication adds `/cohere` but still does not secure every
route; it is not a substitute for CapyCTL's middleware.

### Speculation, cache and telemetry

Issue #239: admit `draft_lm_head_quantization` under the existing named
`--speculative-config` approval. In 0.33 and 0.34 it is the closed
`fp8`/`nvfp4` choice for the drafter's shared LM head; it cannot redirect a
listener, path, key, target model or memory grant. It is absent in 0.32.
The engine validates supported methods and head placement. Rust and Python
allowlists agree; arbitrary quantization configs and `speculator_options`
remain refused. 0.34 moves method validation into the speculator registry
and permits registered method names; this does not approve custom plugin
loading or configuration keys.

`--kv-transfer-config` remains named sensitive JSON, not ordinary tuning:
LMCache is rendered through CapyCTL's private-cache integration. The connector
factory adds UMBPStoreConnector, splits NIXL pull/push selection and discovers
`kv_cache_access`; LMCacheMPConnector lacking that method falls back to legacy
IPC. These do not authorize arbitrary cache connectors or endpoints.
The OpenTelemetry endpoint and detailed-trace settings remain reserved.
Usage opt-outs `DO_NOT_TRACK`, `VLLM_DO_NOT_TRACK`, `VLLM_NO_USAGE_STATS`
remain owned; new engine environment variables are not implicitly approved.

The protected entry's imports (`entrypoints.cli.serve`,
`utils.argparse_utils.FlexibleArgumentParser`,
`entrypoints.common.startup.cli_env_setup`, with the older fallback) still
exist. LogitsProcessor moved internally to the GPU worker sampling interface;
CapyCTL does not import it. W8 still reads `vllm:num_requests_running` and
`vllm:num_requests_waiting`; per-request metrics stay enabled.

### Changed defaults and installation constraints

`CacheConfig.DEFAULT_BLOCK_SIZE` changes 16 to 64. Extensible KV is auto-enabled
on CUDA/ROCm unless explicit KV bytes disable it (or platform/connector
constraints intervene); its unset utilization resolves to 1.0 instead of 0.92.
CapyCTL renders the grant's fraction and/or explicit KV bytes when supplied;
the explicit-bytes path disables extensible KV, while fraction-only launches
can use the new allocator under the same fraction. Neither unset upstream
fraction replaces a rendered grant. Fraction-only launches therefore need
fresh allocation/sleep measurements. An omitted block-size can also change
allocation granularity and must be measured live.
NUMA binding changes false to automatic soft binding where supported.
EPLB redundant experts become automatically rounded rather than fixed zero.
The V1 runner and `VLLM_USE_V2_MODEL_RUNNER` switch disappear; layerwise NVTX
becomes deprecated model-call markers. `VLLM_SKIP_P2P_CHECK` defaults true;
XGrammar cache defaults to 512 MiB rather than zero. CPU KV-cache space
becomes unset rather than zero; DP master defaults to loopback. These
changes are not live evidence for unchanged recipes.

CUDA requirements pin torch 2.14.0, torchvision 0.29.0, torchaudio 2.11.0,
FlashInfer 0.7.3, and torchcodec >= 0.14. Common requirements raise
OpenTelemetry API/SDK/OTLP exporter to >= 1.45.1, huggingface-hub to >= 2.0.0,
tokenizers to >= 0.23.3, filelock to >= 4.2.4, mistral-common to >= 1.13.0;
transformers is >= 5.16.1 and < 5.23.0. Connector extras require NIXL 1.5.2
and Mooncake >= 0.3.14. LMCache 0.5.8 caps opentelemetry-api at 1.40.0,
so its API requirement has no intersection with vLLM 0.34.0's >= 1.45.1.
Owner decision 2026-12-01: qualify vLLM 0.34.0 without LMCache. LMCache
0.5.8 is paired only with vLLM 0.33.0 and SGLang 0.5.23; the historical
test-only dependency exception does not apply to these release targets.
Silent downgrades or resolver bypasses are refused.

### Verified evidence and remaining live gate

The SGLang set changes from 0.5.20/0.5.21 to
0.5.20/0.5.21/0.5.22 only. The vLLM set stays 0.29.0–0.32.0.
Recorded evidence in `docs/runbooks/f2-current-status.md`:

- **2026-10-20, “Containers run live on a GB10”**: “Qwen3-4B on SGLang
  0.5.22 (deep park)”, collected/streamed HTTP 200, park 2 s, wake 59 s,
  with measured startup and parked memory.
- **2026-10-17, “SGLang 0.5.22 launches”**: Clef-Flash “as an
  `api: decisions` deployment was ready in 165 s”; routed decision 0.11 s.
- **2026-10-23, “Live check”**: SGLang 0.5.22 chat and owned telemetry on
  the lab hardware. Release notes 0.1.5 corroborate decisions; 0.1.9 records
  five SGLang deep-park/wake cycles and three host-backed cycles on two GPUs.

There is no completed EM1–EM9 evidence in that runbook: its current inherited
capabilities section explicitly says those rows remain required. A design's
certified-version list is not a live embeddings result. This table correction
removes the custom-version warning; it does not modify the independent
embeddings/decision certification predicates or deep-park capability probe.

Before 0.34 enters VERIFIED, record native startup and routed chat (streamed
and collected), key enforcement on every control path, loopback-only
listeners and no ingress controls; explicit fraction/KV grant and measured
startup/awake/parked memory; repeated deep park/wake with canary and actual
release, built-in backend/no watchdog dumps, collective RPC and connector reset;
W8/per-request metrics and telemetry opt-outs; #239 DFlash head quantization
and prefix-cache reuse; embeddings EM1–EM9 for any embeddings claim;
decision readiness and `/v1/systemone` before any decision certification;
and LMCache dependency resolution plus private-cache isolation/reuse,
park/wake and cleanup rows before any new cache-combination claim.

## Amendment A6: vLLM 0.35.0 source audit (2026-12-08)

This is a source audit, not engine qualification (§1, SPEC §8.2, T21).
The upstream tag examined was v0.35.0 (`4cc0dd4c`), compared against v0.34.0
(`62d4bc3c`). Source was read without installing, importing or executing the
engine. CPU and Fake-engine tests are not qualification.

### Parser, guard and policy decisions

Comparing `engine/arg_utils.py`, `entrypoints/common/cli_args.py` and the
configuration dataclasses between 0.34.0 and 0.35.0:

| Option | Policy | Reason |
|---|---|---|
| `--log-config-file` | removed upstream; stays reserved | Removed in 0.35.0 (#67679). Deploy-time validation still refuses it; `vllm_entry.py` moves `log_config_file` from unconditional `RESERVED` into `RESERVED_IF_DEFINED` while requiring at least one of `log_config_file` or `logging_config` to exist on the installed parser (`vllm_core` checks the same pair). |
| `--enable-scale-out` | reserved; explicitly disabled | 0.35.0 defaults `enable_scale_out` to `VLLM_SERVER_DEV_MODE` (#66478). Parking launches set `VLLM_SERVER_DEV_MODE=1`, so `vllm_entry.py` appends the installed parser's negative switch (`--disable-scale-out` or `--no-enable-scale-out`) to the reserved block and fails closed if `enable_scale_out` resolves `True`. As defense in depth, `capyctl_vllm_guard.py` requires the admin key on `/inference/v1/abort_requests`. |
| `--tokens-only` | reserved | Unconditionally registers scale-out endpoints (`/inference/v1/generate`, `/inference/v1/abort_requests`, `/render`, `/derender`) and disables OpenAI text detokenization. |
| `--mm-tensor-refs-config` | reserved | Downloads client-referenced multimodal tensors from S3-compatible stores (`s3_allowed_uri_prefix`) and reserves unbudgeted server memory (#68477); requires scale-out or tokens-only. |
| `--mm-shm-cache-buffer-name` | reserved | Names a POSIX shared-memory object in `/dev/shm` (#68900); keeping the per-process generated name avoids cross-deployment SHM collision. |
| `--data-parallel-coordinator-startup-timeout-seconds` | reserved (family) | Already owned by the `--data-parallel-` / `data_parallel_` reserved family. |
| `--ec-events-config` | sensitive (`ListenerOrEgress`) | Encoder-cache sibling of `--kv-events-config` (`PublisherConfig`, default `tcp://*:6558`, #67030); refused by default at deploy and launch time and requires explicit named host approval. |
| `--async-scheduling-depth`, `--dbo-schedule`, `--enable-lora-embedding-modules`, `--encoder-cache-size`, `--lora-split-k-reduction`, `--mamba-prefill-backend`, `--masked-token-ids`, `--max-async-kv-loads-per-step`, `--max-expert-lora-rank`, `--pp-microbatch-min-tokens`, `--max-tokenize-tokens`, `--mm-shm-cache-max-object-size-mb` | ordinary | Scheduling, LoRA, kernel backend, tokenizer-cap and per-object size tuning; no listener, path, code-loading or ownership change. |

Removed upstream flags `--mamba-cache-mode` (#63830) and
`--disable-cascade-attn` (#68789) are not rendered by CapyCTL. The deprecated
`grpc_server`, `api_server`, `run_batch` entrypoints (#66688) and `torchao`
backend (#69066) are scheduled for removal in v0.37.0; CapyCTL launches through
`vllm.entrypoints.cli.serve` (`ServeSubcommand`), not the deprecated entrypoints.

### Speculation, cache, tracing and telemetry

`SpeculativeConfig` adds `draft_enable_eplb`, `prefill_context_kv_only`,
`resolved_draft_num_redundant_experts` and `subfolder`; CapyCTL's closed
`SPECULATIVE_CONFIG_KEYS` allowlist stays unchanged (keeping `subfolder` refused).

For LMCache sleep preservation (ADR 0034), 0.35.0 retains the full
`reset_connector=false` drain-and-preserve chain across
`entrypoints/serve/dev/sleep/api_router.py`, `v1/engine/async_llm.py`,
`v1/engine/core_client.py`, `v1/engine/core.py` and
`v1/core/sched/scheduler.py`, adding a `reset_mm_cache` parameter to
`EngineCore._finish_pause`, `EngineCore._reset_caches` and
`EngineCoreProc.pause_scheduler`. The shape check in `lmcache_install.rs`
accepts both the 0.34 two-argument and 0.35 three-argument forwarding calls and
continues to fail closed on any missing or mutated `reset_connector` check.

`InstalledVllm` imports (`vllm.entrypoints.cli.serve`,
`vllm.utils.argparse_utils.FlexibleArgumentParser`,
`vllm.entrypoints.common.startup.cli_env_setup`), all deep-park dev routes
(`/sleep`, `/wake_up`, `/is_sleeping`, `/collective_rpc`,
`/reset_prefix_cache`), load gauges in `vllm/v1/metrics/loggers.py`, tracing
imports in `vllm/tracing/otel.py`, and usage opt-outs in
`vllm/usage/usage_lib.py` (`DO_NOT_TRACK`, `VLLM_DO_NOT_TRACK`,
`VLLM_NO_USAGE_STATS`) are unchanged.

### Changed defaults and installation constraints

Default CUDA release wheels move from CUDA 13.0 to **CUDA 13.2.1** (#55387)
with `torch==2.14.0`, `torchvision==0.29.2`, `torchaudio==2.11.1`,
`torchcodec>=0.16`, `flashinfer-python==0.7.6.post1`,
`nvidia-cutlass-dsl[cu13]==4.8.0`, `nvidia-cudnn-frontend>=1.33.0`, and
`transformers>=5.16.1,<5.26.0`. Official Docker images switch from Python 3.12
to Python 3.14 (#68457), while PyPI and GitHub release wheels remain
`cp38-abi3` (`requires-python = ">=3.11,<3.15"`), so Python 3.12 virtual
environments remain installable.

`--renderer-num-workers` defaults to 4 for online serving (#69041); measure its
memory and process overhead live on constrained hosts. Extensible KV cache
allocator caps now lift and restore cleanly across sleep/wake
(`release_physical`/`recommit`, #71851), which requires live verification on
fraction-only parking launches.

Common requirements still pin `opentelemetry-api`, `opentelemetry-sdk` and
`opentelemetry-exporter-otlp` to `>= 1.45.1`. LMCache 0.5.8 (and 0.5.9 on PyPI)
still caps `opentelemetry-api` at `<= 1.40.0`, so no normal dependency-resolved
vLLM 0.35.0 / LMCache pairing exists. Qualify vLLM 0.35.0 without LMCache; do
not bypass resolver bounds.

### Verified set and remaining live gate

`VERIFIED` stays vLLM 0.29.0–0.32.0; vLLM 0.35.0 remains `CUSTOM yes` until it
clears the same live qualification checklist recorded in Amendment A5 (native
startup and routed chat, key enforcement including scale-out disabled and
`/inference/v1/abort_requests` admin-only, CUDA 13.2 driver/runtime checks on
target hardware, explicit fraction/KV grants with repeated deep park/wake and
extensible KV release/recommit, renderer-worker memory footprint, W8/per-request
metrics and telemetry opt-outs, plus EM1–EM9 and decision probes for those APIs).

## Amendment A7: SGLang 1.0.0 source audit (2026-12-09)

This is a source audit, not engine qualification (§1, SPEC §8.2, T21).
The upstream tag examined was v1.0.0 (`168f85b3`), compared against v0.5.23.
Source was read without installing, importing or executing the engine. CPU and
Fake-engine tests are not qualification.

### Parser, guard, observation and policy decisions

Comparing `python/sglang/srt/arg_groups/fields/*.py`, `server_args.py`,
`environ.py`, `utils/auth.py`, `utils/auth_levels.json`, `entrypoints/http_server.py`,
`function_call/function_call_parser.py`, `plugins/__init__.py` and
`platforms/__init__.py` between 0.5.23 and 1.0.0:

| Option or variable | Policy | Reason |
|---|---|---|
| `--tool-call-parser qwen25` | auto-selector updated to `qwen` | Removed in 1.0.0 (#51074) and rejected during both CLI parsing and Python `ServerArgs.resolve_once()` (`validation_hook.validate_removed_options`). `"qwen": Qwen25Detector` has been registered since SGLang 0.5.20, so `crates/capyctl-config/src/parsers.rs` switches Qwen3 and Qwen3.5 JSON tool-call auto-selection from `qwen25` to `qwen` across all SGLang versions. |
| `--enable-dp-attention`, `--smg-grpc-mode`, `--smg-http-sidecar-port`, `--enable-pdmux` | removed upstream; stay reserved at deploy time | Removed from `ServerArgs` in 1.0.0 (#51074, #43898). `sglang_server_args.py` and `engine_capabilities.py` already admit their absence via `SGLANG_FIELD_REPLACEMENTS` (`attn_dp_size`, `grpc_mode`/`grpc_port`, `sidecar`/`sidecar_args`). `sglang_saver_residency.topology()` and `sglang_scheduler_observer._topology()` are updated to accept `attn_dp_size == 1` when `enable_dp_attention` is absent and fail closed if neither field is declared; `native_execution::dp_attention` also recognizes `attn_dp_size > 1` / `--attn-dp-size`. |
| `--allow-local-media-files` / `--no-allow-local-media-files` | reserved; explicitly disabled | New in 1.0.0 (`fields/mm.py`), enabled by default (`True`), allowing client multimodal requests to name arbitrary local filesystem paths or `file://` URLs with no directory confinement. Reserved in Rust (`SGLANG_RESERVED_FIELDS`, `SGLANG_RESERVED_ALIASES`) and pinned `False` when declared in `sglang_server_args.py` (`_RESERVED_VERSIONED`), with post-resolution drift rechecked. |
| `--kda-dwdp-size` | reserved; pinned `None` | New in 1.0.0 (`fields/parallel.py`): attention-DP weight sharding for Kimi-K3 KDA layers. Reserved in Rust (`SGLANG_RESERVED_FIELDS`), pinned `None` when declared in `sglang_server_args.py` (`_RESERVED_VERSIONED`), and checked `None` when declared in saver observation topology. |
| `--hicache-storage-head-partition`, `--hicache-storage-key-scheme`, `--hicache-storage-layer-partition` | reserved (family) | Already owned by the `--hicache-storage-` / `hicache_storage_` reserved family. |
| `--disaggregation-max-top-logprobs-num` | reserved (family) | Already owned by the `--disaggregation-` / `disaggregation_` reserved family. |
| `--allowed-media-domains` | sensitive (`ListenerOrEgress`) | Remote HTTP(S) media fetch domain allowlist (`fields/mm.py`, enforced in `serving_hook.handle_media_url_security`). Classified explicitly as `ListenerOrEgress` in both Rust (`SGLANG_SENSITIVE`, `SGLANG_SHAPED`) and Python (`extra_args_policy.py`), matching vLLM. |
| `--engram-config`, `--moe-ascend-ops-config` | sensitive (`Config`) | New JSON configuration options in 1.0.0 (`fields/exec_.py`). Caught by the `-config` / `_config` shape and added to `SGLANG_SHAPED` so abbreviations are refused at deploy time without explicit host approval. |
| `SGLANG_ADMIN_API_KEY` | owned environment variable | New in 1.0.0 (`environ.py`, `serving_hook.handle_admin_api_key_env`): populates `ServerArgs.admin_api_key` whenever `admin_api_key` is `None` (such as on multi-node group workers). Added to `OWNED_NAMES` in `engine_env.rs` and refused before native imports in `sglang_startup_guards.enforce_python_server()`. |
| `--hybrid-cache-checkpoints-level`, `--gc-freeze-on-idle-secs`, `--shortest-prefill-aging-factor`, `--paged-experts-enable-disk`, `--paged-experts-host-memory-gb`, `--disable-normalize-embedding`, `--media-url-timeout`, `--log-schedule-decisions`, `--enable-token-space-processor`, `--enable-prefill-weight-versions`, `--enable-dsa-fp4-indexer`, `--enable-flashmla-prefill-token-packing`, `--enable-fp4-indexer`, `--cp-kv-layout`, `--indexer-kv-cache-dtype`, `--layernorm-sp-min-tokens`, `--speculative-dspark-lm-head-dtype` | ordinary | Scheduling, cache checkpointing, GC, kernel, embedding and paged-expert tuning; no listener, external egress, code-loading or request-data dump surface. (`decode_state_free_radix_default` and `speculative_dflash_draft_kv_ring` have `no_cli=True`.) |

Removed upstream CLI flag `--disable-cuda-graph` (#51074) is not rendered by
CapyCTL (`sglang_server_args.py` already renders per-phase
`disable_{prefill,decode}_cuda_graph` and `cuda_graph_backend_{prefill,decode}`),
and `--disable-cuda-graph` stays refused as a typed-field spelling at deploy
time. Legacy `SGL_*` environment variables are rejected at startup in 1.0.0;
CapyCTL renders none.

### Route auth, Rust server, plugins, LMCache and tracing

- **Admin auth (`utils/auth.py`, `utils/auth_levels.json`, #49896, #50559):**
  1.0.0 requires `--admin-api-key` (`admin_force`) on `/release_memory_occupation`,
  `/resume_memory_occupation` and `/update_weights_from_disk`, and keeps
  `/flush_cache` and `/abort_request` at `admin_optional` (accepting only
  `admin_api_key` when both keys are set). CapyCTL already launches with distinct
  `api_key` and `admin_api_key` and sends `admin_api_key` on all five control
  routes and `api_key` on inference/readiness routes (`/v1/models`,
  `/v1/chat/completions`, `/generate`, `/v1/embeddings`, `/v1/systemone`).
  `/metrics` stays allowed without a key, and all five control response shapes
  in `http_server.py` are unchanged.
- **Experimental Rust server and plugins:** `SGLANG_RUST_SERVER` stays off by
  default in 1.0.0, and `sglang_startup_guards.enforce_python_server()` already
  pins `SGLANG_RUST_SERVER=0` (valid under 1.0.0's strict `EnvBool` parser) and
  `SGLANG_HTTP_SERVER_APP_PATH=sglang.srt.entrypoints.http_server:app`.
  `sgl-model-gateway` and `smg-grpc-servicer` were removed in favor of `grpcio` /
  `protobuf` (`sglang.srt.plugins` and `sglang.srt.platforms` loader semantics
  are unchanged; `REQUIRED_PLUGIN_DISTRIBUTIONS` stays backwards-compatible with
  0.5.22/0.5.23).
- **Capability probes and observation:** `http_server.launch_server` keeps its
  `run_scheduler_process_func` parameter, `torch_memory_saver_adapter` keeps
  `TorchMemorySaverAdapter`, `_TorchMemorySaverAdapterReal` and `import_error`,
  `observability/metrics_collector.py` keeps all three load gauges, and
  `managers/scheduler.py` keeps `Scheduler.process_input_requests`,
  `run_event_loop` and `run_scheduler_process`.
- **LMCache and tracing (ADR 0033, ADR 0034, ADR 0037):** `mem_cache/registry.py`,
  `arg_groups/fields/memory.py`, and
  `mem_cache/storage/lmcache/lmcache_unified_radix_cache.py` retain the unified
  radix cache selection, `cache_salt` propagation, and non-clearing `reset()`
  (verified with verbatim `sglang-1.0.0` fixtures in `lmcache_install.rs`).
  `observability/trace.py` keeps the same OpenTelemetry imports and `pyproject.toml`
  pins `torch==2.14.1` with unpinned `opentelemetry-*` under `[tracing]`, so
  LMCache 0.5.8 and 0.6.0rc1 do not hit vLLM's `opentelemetry-api >= 1.45.1`
  conflict.

### Dependencies and changed defaults

PyPI `sglang==1.0.0.*` requires Python `>= 3.11`, CUDA 13 driver and CUDA
toolkit 13.0+ on NVIDIA GPUs, `torch==2.14.1`, `transformers==5.19.0`,
`flashinfer_python[cu13]==0.7.4`, `nvidia-cutlass-dsl[cu13]==4.8.0`,
`sglang-kernel==0.4.11`, `sgl-deep-gemm==0.2.9`, `sgl-flash-mla==1.0.5`,
`sgl-fa3==0.1.0` (Linux `x86_64` only), `torch_memory_saver>=0.0.9.post1`, and
`pillow<13`. Hybrid Mamba models now default to
`--hybrid-cache-checkpoints-level 2` (fork points and request ends); pass `3`
for the prior every-chunk behavior.

### Initial discrete-GPU live qualification (2026-12-09)

On the maintainer's discrete-GPU laptop (`x86_64`, RTX 4090 Laptop GPU, 16 GiB
VRAM, CUDA 13.5 toolkit) with `~/sglang-1.0.0-venv` (`sglang==1.0.0`,
`torch==2.14.1`, `torch-memory-saver==0.0.10`, without LMCache, `pip check`
clean) and local `Qwen3-4B-Instruct` (`8.04 GB` weights):

- **`P3-sglang100` (`v020.py --only P3-sglang100 run`, `verdict: pass`):**
  registered `1.0.0` with `capabilities_missing: []`, resolved `ServerArgs` with
  `allow_local_media_files=False`, `kda_dwdp_size=None`, `attn_dp_size=1`,
  `enable_dp_attention=False` and auto-selected Qwen3 tool-call parser `qwen`
  (`source: model_family`); measured startup peak `14.33 GiB` (`gpu0`) /
  `2.10 GiB` (`system`), answered collected chat (HTTP 200) and SSE streaming
  chat (HTTP 200, `done: true`), recorded live `attn_dp_size == 1` saver
  observation (`capyctl_observation_served`, `outcome: observed`), deep-parked
  to `1.53 GiB` `gpu0` residue (releasing `~12.80 GiB` VRAM) with retained PIDs,
  woke in `3.55 s` (`resume_memory_occupation` -> `update_weights_from_disk` ->
  `flush_cache`) with passing completion wake canary (`mismatch_operation_id:
  null`, journal `restored`) and post-wake HTTP 200 chat, and stopped cleanly
  with zero leftover GPU processes or `/dev/shm/sglang_loads_*` files.
- **Additional live checks (`host_backed` startup and routed inference):**
  verified live structured tool calling via auto-selected `qwen` parser
  (`get_weather`, HTTP 200), prefix-cache reuse (`cached_tokens: 606 / 613`),
  `SGLANG_RUST_SERVER=0` on the spawned scheduler,
  `SGLANG_PLUGINS=capyctl-loads-no-plugins` on the parent process, and absence
  of `SGLANG_ADMIN_API_KEY` from process environments.

### Verified set and remaining live gate

`VERIFIED` stays SGLang 0.5.20–0.5.22; SGLang 1.0.0 remains `CUSTOM yes` until
the remaining live checklist clears (repeated multi-cycle `host_backed` and
`deep` park/wake with retried release/resume (#51398), explicit unauthenticated
admin/inference route refusal and live `file://` media refusal checks, W8 gauge
content and OTLP tracing OT1–OT11, embeddings EM1–EM9, decision
`P3-decisions-sglang100`, LMCache `LMCACHE_SGLANG_100` rows, and unified-memory
`aarch64` qualification).

## Amendment A8: vLLM 0.35.0 enters the verified set (owner decision 2026-12-09)

Live row `P3-vllm035` passed on 2026-12-09 on a maintainer's discrete-GPU
machine (one NVIDIA GeForce RTX 4090 Laptop GPU, 16 GiB, driver 620.70.10,
x86_64), standalone role, with the checksum-verified PyPI vLLM 0.35.0 wheel
(torch 2.14.0+cu132) and Qwen3-4B at a 32,768-token context, LMCache off. The
row registers the installation, starts it, serves a collected and a streamed
chat request, parks and wakes it with deep parking and a passing wake canary,
and stops it with a verified exit. It passed twice: on a build of the 0.2
release branch (commit `93ddce55`) and on the published 0.3.0 release binary
(commit `75da757c`).

The owner decided on that evidence to add vLLM 0.35.0 to `VERIFIED`, for chat
with deep parking, as 0.32.0 entered it (ADR 0018 §1). vLLM 0.33.0 and 0.34.0
stay `CUSTOM yes`.

The rest of the Amendment A6 checklist has not run on 0.35.0 and is still
owed: the key-enforcement probes (scale-out disabled,
`/inference/v1/abort_requests` admin-only), explicit fraction and KV grants
through repeated park and wake with extensible KV release and recommit, the
renderer-worker memory footprint, W8 and per-request metrics, the telemetry
opt-outs, EM1–EM9, the decision probes, and any unified-memory host. This one
row on one discrete GPU is the basis for the `VERIFIED` entry; the 0.3.0
release notes record other live uses of vLLM 0.35.0 (desktop park and wake,
harness chat, offline loading), which are not qualification rows. CPU and
Fake-engine tests are not qualification.

## Amendment A9: SGLang 1.0.0 enters the verified set (owner decision 2026-12-10)

On 2026-12-10 these live rows passed on a maintainer's discrete-GPU machine (one
NVIDIA GeForce RTX 4090 Laptop GPU, 16 GiB, driver 620.70.10, x86_64), standalone
role, with the approved `~/sglang-1.0.0-venv` (SGLang 1.0.0, torch 2.14.1+cu130,
`torch-memory-saver` 0.0.10, without LMCache) and Qwen3-4B at a 32,768-token
context, on the published 0.3.0 release binary (commit `75da757c`):

- `P3-sglang100`: register, ready, a collected and a streamed chat request, deep
  park and wake on the same engine process with a passing wake canary, and a
  verified stop. It had also passed on 2026-12-09 (amendment A7).
- `P3-cycles-sglang100-deep` and `P3-cycles-sglang100-host-backed`: three park
  and wake cycles on one launch with a correct answer after each wake, the deep
  engine process unchanged and a passing canary each time (memory release and
  resume repeated, upstream #51398); the engine listener refused requests without
  keys with HTTP 401 on `/v1/models`, `/v1/chat/completions`,
  `/release_memory_occupation`, `/resume_memory_occupation`,
  `/update_weights_from_disk` and `/flush_cache`; the resolved server arguments
  held `allow_local_media_files=False` and `kda_dwdp_size=None`. Deep park took
  1.1 s and wake 3.1 s; host-backed park took 5.2 s and wake 3.1 s. The
  host-backed row raised the parked limit to 20 GiB, because the default parked
  limit of this 64 GiB machine (15.3 GiB) is below the host-backed parked charge
  of this model (#456).

The owner decided on that evidence to add SGLang 1.0.0 to `VERIFIED`, for chat
with deep and host-backed parking. SGLang 0.5.23 stays `CUSTOM yes`.

Still owed from the amendment A7 checklist: W8 gauges, OTLP tracing OT1–OT11,
embeddings EM1–EM9, the decision row `P3-decisions-sglang100`, the LMCache rows
with SGLang 1.0.0, and any unified-memory `aarch64` host. A live `file://` media
request was not sent; the row reads the resolved setting. CPU and Fake-engine
tests are not qualification.
