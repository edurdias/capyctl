# ADR 0051 — Required, opt-in filesystem confinement for engines

**Status:** Accepted (owner decision, 2026-12-04; files level only).
Owner decision 2026-12-04: scheduled for 0.4.0 (accepted earlier that day for 0.3.0).
**Amends:** SPEC §§9.1, 13, 14, 17 and 18; ADR 0014's effective launch configuration; ADR 0017's capability catalogue.
**Related:** ADR 0027 (owned helpers), ADR 0028 (groups), ADR 0031 (custom engines), ADRs 0033–0034 (LMCache); installation ADR 0044 and build-phase ADR 0049 on their branches.
**Issues:** [366](https://github.com/edurdias/capyctl/issues/366).

## Context

An engine runs as the role's user. Today CapyCTL clears the child environment, records process identities and owns process groups, but a hostile engine, imported model code or native dependency can still read the role user's files, including the role's credentials and other deployments' models. Packaged service restrictions surround the role and all engines together; a read-only home still permits reading it.

I add **one protection: filesystem confinement of each engine with Landlock**. It is **opt-in and off by default**, and it is **required** when requested: a start that cannot be confined is refused with a named reason. There is never a silent fallback to an unconfined start. I assume hostile engine code; I do not assume a hostile administrator, a compromised kernel or a compromised GPU driver can be contained here. It does not separate requests inside one engine or prevent malicious answers.

The engine necessarily sees the requests it serves and its own serving credentials. It must not gain the role's credentials, the role's state, or another deployment's model files.

## Decision

### 1. The setting

One setting, `engine_isolation`, with two values: `off` (today's launch, no new claim) and `files`. The role default is `host.engine_isolation` (standalone uses the same embedded-host field), `off` unless set. A deployment's `engine_isolation` overrides it. An unknown value is an error. A policy change applies at the next launch, including a restart-only wake; a running engine is never relabelled by a configuration edit, a role restart or a kernel upgrade.

### 2. One launcher shim below every adapter

A small single-threaded CapyCTL shim, installed and fingerprinted with CapyCTL, sits at the common process-launch boundary in `crates/capyctl-launchers`:

```text
role -> durable ownership gate -> isolation shim -> exec(adapter argv) -> engine and descendants
```

The shim executes the engine in place: **same PID and process group**, never a wrapper PID reported as the engine, so ownership and cleanup evidence do not change. Every launch with `files` goes through it, including custom engines, restart-only wakes and every helper CapyCTL launches for the deployment. A helper that cannot go through the shim is refused (`engine_isolation_sidecar_unsupported`), not left unconfined.

**Descriptor discipline.** The shim receives a bounded sealed policy descriptor, not shell text or secrets in arguments. It closes the launch gate and every unrelated descriptor, replaces standard input with null, and keeps only approved sealed credentials, append-only log pipes and declared observation channels. No role file, directory descriptor, database handle or socket reaches engine code. Policy descriptors close before the engine runs, with the setup pipe close-on-exec so an exec failure is distinguishable from a successful handoff.

Before any engine code runs it sets a private working directory, `HOME`, config and temporary directory, sets `PR_SET_NO_NEW_PRIVS`, applies the Landlock rules and then executes the exact argument vector. Descendants inherit the policy. A setup failure exits before engine code; the role keeps ownership and accounting until verified cleanup. The launch record stores an enforcement receipt (ABI, rights, policy digest). Health is not evidence of confinement.

### 3. What the engine may touch

Landlock reports its ABI; that report, not the kernel version string, decides admission. `files` requires **ABI 3 or later (kernel 6.2)** so read-only content cannot be truncated. All content rights, including write, create, remove, cross-directory rename and truncation, are denied unless a path is declared. A required right is never dropped on a best-effort basis.

The allowlist is built from resolved, qualified manifests, not from `/home`, the whole model store, the role state root, all of `/dev` or all of `/proc`:

| Access | Paths |
|---|---|
| Read and execute | The engine installation and executable; the interpreter, standard library and site-packages for Python engines (a native engine gets its binary and libraries, not an unrelated Python environment); CapyCTL's checked runtime entries, copied to a separate read-only runtime tree; the loader, system libraries and the NVIDIA driver, CUDA and framework libraries the engine needs. A custom engine declares its program, code and extra paths, each typed read, execute or read-write. |
| Read only | This deployment's complete pinned model source, tokenizer, templates and approved custom code. No other deployment's source tree. The system certificate bundle. |
| Devices | The selected `/dev/nvidia*` nodes, `/dev/nvidiactl` and `/dev/nvidia-uvm`; only needed capability nodes. Resolved by device identity, not by GPU ordinal. |
| Narrow system views | Selected GPU information under `/proc/driver/nvidia` and `/sys`, CPU and memory information, and the engine's own `/proc/self` views. No administrative writes. |
| Read and write | The deployment's private `HOME`, config and temporary directories; the deployment's own log paths; declared private shared-memory objects; and **the kernel and compiler caches the engine uses today** (see §4). |
| Denied | Role state and credential files, other users' homes, the rest of the launching user's home, sibling models, undeclared paths. |

A runtime that needs to write beside its installed code, or to create files under a shared parent such as all of `/dev/shm`, is refused (`engine_isolation_ipc_unsupported` or `engine_isolation_policy_invalid`), never granted a wider tree. The GPU, driver and library closure is confirmed per hardware tuple during qualification, not assumed.

**Residual limits.** Landlock content rules are not hidden metadata or a read-only mount: stat and chmod are not comprehensively covered, and descriptors that are already open keep their access, so the descriptor sweep is part of the boundary. `/proc` still shows that other processes exist. There is no private process view and no separate user. Before Landlock ABI 6, same-user signals are not scoped. Pathname Unix sockets are not mediated by these rights. **`files` is not a network or IPC confidentiality claim: the network stays fully open.** Shared GPU driver access remains a substantial kernel attack surface.

### 4. The kernel cache stays shared

The owner chose speed over this protection (2026-12-04). With `files` on, the engine can still write the same kernel, compiler and JIT caches it uses today: the resolved cache roots the adapter identifies (for example the TensorFold extension directory and the vLLM, SGLang, Torch, Triton and FlashInfer cache roots), not the whole home. **A compromised engine can therefore place a poisoned compiled kernel in the shared cache, and another deployment's engine on the same machine, with isolation on or off, can later load it.** I accept that risk so that a first start builds kernels once and later starts, and other deployments, reuse them instead of paying hours of compilation again.

### 5. Required semantics, status and refusals

- A request for `files` that the machine cannot honour refuses the start with a code from the table below and the text **"The engine was not started."** A failure after exec uses "The confined start failed" and records cleanup. No refusal retries with `off`.
- Every launch checks the kernel, Landlock and manifest again; a cached capability never authorizes a weaker start after a reboot or policy change.
- Status text and JSON show the requested value and its source, the launch-effective value, the Landlock ABI and handled rights, the policy digest and `restart_required`. A launch recovered without a receipt is `not_recorded`, never inferred protected. The web UI shows the same fields and the words `Files confined; network allowed; kernel cache shared`, never a generic "isolated" badge. No keys, full environment or private paths appear in status.
- The change is a configuration, protocol and durable-record change, so it ships in a minor release under ADR 0017: the capability **`engine_isolation_v1`** is negotiated, and placement of a deployment that requires `files` on an older host refuses `host_capability_missing:engine_isolation_v1` before any download or launch.
- Installation builds (ADR 0044) are not confined by this setting.

| Code | Reason | Action |
|---|---|---|
| `engine_isolation_value_invalid` | The isolation value is not supported. | Choose `off` or `files`. |
| `host_capability_missing:engine_isolation_v1` | This host cannot enforce the isolation launch contract. | Upgrade the host before placing this deployment there. |
| `engine_isolation_landlock_unavailable` | Landlock is missing, disabled or blocked by host policy. | Ask the administrator to enable Landlock. |
| `engine_isolation_landlock_abi_too_old` | Landlock ABI {actual} lacks a required feature; `files` needs ABI 3. | Use a supporting kernel. |
| `engine_isolation_no_new_privs_unavailable` | No-new-privileges could not be set. | Correct the host launcher policy. |
| `engine_isolation_policy_invalid` | A path, descriptor or policy fingerprint is undeclared, unsafe or changed. | Re-resolve the approved path manifest and retry. |
| `engine_isolation_gpu_unavailable` | The selected GPU devices or matching driver files are not available under this policy. | Correct the selected GPU manifest; do not expose all devices. |
| `engine_isolation_source_incomplete` | The local source lacks a required artifact. | Materialize the complete pinned source first. |
| `engine_isolation_ipc_unsupported` | Unrelated host paths or shared-memory locations cannot be excluded for this recipe. | Use a recipe with a qualified private path. |
| `engine_isolation_sidecar_unsupported` | A helper or retained server cannot go through the shim. | Disable that feature or use `off`. |
| `engine_isolation_setup_failed` | Confinement setup or its receipt failed before exec. | Correct the named setup step and retry; no unconfined retry is made. |

### 6. Groups, custom engines and park/wake

Qualified group manifests may run under `files`, and still show ADR 0028's unauthenticated peer-transport warning. A custom engine is confined exactly like a built-in one; its declared paths must be deployment data or approved runtime dependencies, never role credentials or state. Park and wake keep their existing behavior: an unchanged user and IPC namespace are not proof that a narrow file rule still permits the shared-memory or observation paths, so a recipe qualifies those or is refused. A live deep wake keeps its original confinement; a restart-only wake applies the current policy.

### 7. Qualification before any claim

CPU and Fake-engine tests are not qualification. For each supported engine, dependency and driver tuple, on a discrete GPU and a unified-memory machine, I test `off` and `files` with real requests, streaming and cancellation; first build, cached start, park and wake, and role restart with the engine alive. **Negative tests run from inside the confined engine process:** reads of the role credentials and sibling models fail; writes and truncation of model and code fail; no unintended descriptor is open; undeclared devices fail; and every refusal code above fires before the engine runs. I make no performance claim; any measured difference between `off` and `files` is reported as measured.

## Later, not in this release

Network isolation, an administrator-installed system-manager backend, a private Unix control transport, a host-wide minimum setting, a throughput and latency gate for the performance claim, a separate host user, and full container or namespace isolation are removed from this record. Each needs its own decision when taken up, and the shared kernel cache is revisited with them.

## Owner decisions, 2026-12-04

1. The original 0.3.0 decision covered the files level only: Landlock filesystem confinement, opt-in, off by default, with required semantics (a named refusal, never a silent fallback). The move to 0.4.0 did not change that scope.
2. The kernel cache stays shared, even with isolation on: speed over that protection.
3. Network isolation moves to a later release; the administrator step, the system-manager backend, the private Unix control transport, the host floor setting and the performance claim gate fall away with it.
