# ADR 0044 — Owner-confirmed user-local engine installation

**Status:** Accepted (owner decisions 2026-11-30); S2 is declarative parsing and read-only preview only. Installation execution is not implemented.
**Amends:** SPEC §§1.2, 4.2, 14, 15.1–15.3 and §20 (T54); ADR 0008 (receipt provenance), ADR 0018 (separate install/uninstall), ADR 0017 (future capability), ADR 0040 (install confirmation), ADR 0014 amendment A27 (persisted build/JIT settings).
**Related:** ADR 0031 remains unchanged. Binding design: [Engine installation and model bundles](../../specs/2026-11-30-engine-install-and-bundles.md) §§A, F–H.

## Context

Engine preparation must not become an implicit deployment effect or a recipe script runner. The owner chose a lighter standard installation mode, optional fully locked strict mode, and three separate confirmations: install, register-and-approve, then deploy. Engine installation and subsequent bundle work belong to the following release, not 0.2.0. Registries are explicitly owner-added unsigned local or Git directory trees; their separate bundle contract does not confer installation authority.

## Decision

### 1. Narrow scope exception (SPEC §1.2)

Permit owner-confirmed installation beneath the executing user's home and building the explicitly selected engine's kernels, including cold-start JIT. Do not install system packages, drivers or CUDA toolkits, elevate privileges, quantize checkpoints, install implicitly or update engines automatically. Missing prerequisites block with instructions. Engines remain independent of CapyCTL.

The default root is `$XDG_DATA_HOME/capyctl/engine-installs`, normally `/home/me/.local/share/capyctl/engine-installs`; a host may select another owner-protected directory under the same user's home. An unsuitable service-account home is `install_root_unavailable`, not permission to use another identity or sudo.

### 2. Declarative input and trust (SPEC §§15.1–15.3)

`engine.yaml` is a closed, bounded `kind: engine_install`, `schema_version: 1` document. Paths resolve beneath the bundle root, or the standalone spec's directory. Exact package versions and full immutable source object IDs are required; package and source are alternatives. Backends are the engine-aware `python_wheel`, `cmake` and `native_archive`, not arbitrary command arrays. Non-Python backends omit Python-only fields. Patches are hash-pinned, bounded and applied to pinned source with exact context and no fuzz; unsafe paths and unsupported binary patches are refused. Repository hooks, `install.sh`, `launch.sh`, conversion and post-install scripts are not executable spec fields.

Standard mode is the default: exact declared package/tool versions, full commits, hashed patches and explicitly selected package indexes. Check supplied artifact hashes before use. If an index supplies no hash, record the observed downloaded hash and disclose the absence of independent pinning; do not equate missing hashes with mismatches. Transitive runtime/build dependencies resolve during installation, with exact installed versions, origins and observed hashes recorded where obtainable. Unknown transitive downloads, sizes and hashes remain unknown in preview. Use an already available exact interpreter or an explicitly selected user-local interpreter artifact with the same hash reporting; never change system Python.

Optional strict mode requires a hash-bound complete lock covering platform/interpreter, runtime/build dependencies, tools, submodules, exact artifact URLs, origins, byte counts and SHA-256. Stage verified inputs before an offline filesystem/network-sandboxed build without re-resolution. Missing hashes, artifacts, enforceable limits or confinement refuse strict installation, never silently downgrade it or prevent standard installation/manual registration.

Fetch and preview only read and verify data. They do not import packages, run version checks, invoke metadata hooks, execute subprocesses or fetch dependencies. Syntax and schema validation precede effects; no-config startup remains non-executing.

Declarative builds still execute upstream code. Standard builds run as the host user with network and filesystem access; a venv is not a sandbox. Clear inherited package-manager configuration, credentials, preload variables and `PYTHONPATH`; render argv without a shell and scope host fetch secrets to approved origins rather than deliberately passing them to build code. Hashes identify bytes, not trustworthy publishers. Neither standard nor strict mode guarantees reproducibility: external toolchains, hardware, compiler nondeterminism and later JIT remain receipt uncertainties.

### 3. Preview and confirmation (SPEC §14; amendment to ADR 0040)

CLI and browser share preview semantics and a domain-separated plan digest binding operation, selected host, host policy, verified spec/optional lock and patch content, destination and effective plan inputs. Preview lists mode, declared downloads, origins, known sizes/hashes and unknown coverage, rendered executable/tool invocations, patches, destination and limits. Standard-mode install-time resolution and network access are explicit. Changed content, policy or host measurements require a new preview and confirmation.

Future `engine install --file engine.yaml --host HOST` first returns a plan. Execution requires `--confirm PLAN_DIGEST` plus terminal confirmation; noninteractive `--yes` still requires that digest. A browser uses the existing authenticated session boundary and the owner types the installation name against that same digest. Confirmation is operation-specific and fresh; it neither registers the result nor grants approvals or deploys a model. No frontend may bypass warnings or mode requirements.

### 4. Ownership, receipts and jobs (amendments to ADR 0008 and ADR 0017)

Future installation is a durable operation, not a synchronous `host_admin` reply. Reserve versioned capability `engine_install_v1`; negotiate it before dispatch and keep existing older-host and drain-only refusals. S2 does not advertise this capability or add execution transport, commands or endpoints. Artifact transfer is digest-verified and bounded, not an unbounded control-session manifest.

Use immutable receipt IDs and locked private directories. Account downloads, expanded inputs, temporary outputs and final bytes; cap requested limits by host policy and reserve build capacity separately from deployment owners using observed live headroom. Never evict models implicitly. Default Python kernel builds to two jobs and one compiler thread; clamp supported parallelism knobs, including Cargo and Ninja. Use delegated cgroup-v2 memory, swap, CPU and process limits, plus deadlines and disk accounting where available. Standard mode may continue without cgroups only with bounded parallelism and explicit preview/receipt warning that no enforced memory ceiling exists and the build may exhaust host memory. Strict mode requires enforceable limits and its sandbox. An OOM/timeout stops only the owned worker, with no automatic larger-memory retry.

Journal `planned -> downloading -> building -> installed`, or `failed`, `cancelled`, `outcome_unknown`. Reconnect inspects the same operation ID, not a second build. Reconcile worker identity and journal after restart before releasing reservations. Cancellation kills and reaps the worker before cleanup; uncertain ownership retains its charge. Cleanup uses descriptor-relative no-symlink traversal within the receipt directory, after verified worker exit, and retains failure receipts and bounded redacted diagnostics. Verified immutable download caches may survive with accounting and explicit pruning.

Receipts record spec/optional lock digests, requested/installed versions, origins, expected/observed hashes and unknown coverage, measured toolchain/system facts, complete output-file manifest, build-log digest, effective limits, warnings and result. Keep a venv at its original absolute path and atomically mark completion only after success. Managed installation cannot report success without its complete output manifest. ADR 0008's measured registration identity and launch-drift policy remain authoritative: receipt provenance accompanies the fingerprint, never replaces it. Manual installations retain measured/unmeasured behavior.

### 5. Separate registration, upgrade and uninstall (amendment to ADR 0018)

Installed is not registered, approved, qualified or ready. Explicit `engine add PATH --name NAME` retains existing metadata/version/fingerprint/probe, approval and publication semantics, attaching receipt identity. Sensitive options, remote code, paths and environment approvals come from existing host registration policy, not spec defaults. Publication failure leaves a completed unregistered installation and a registration retry, not a rebuild.

Install upgrades side by side, register a new name and explicitly revise deployments. Never mutate a running installation, retarget a name or copy approvals to a changed build. Rollback still rechecks drift and host policy. `engine remove NAME [--drain]` remains two-phase profile retirement and never deletes installation bytes. Future `engine uninstall INSTALL_ID` previews receipt-owned files and refuses registered profiles, active/uncertain processes or retained deployment bindings. It cannot delete manual environments, checkpoints or shared caches. Bundle removal is metadata-only; lifecycle and byte deletion remain separate explicit actions.

ADR 0031's whole-command custom manifest, pinning and confirmation gate is unchanged. Installation v1 introduces no generic executable backend and cannot bypass that gate.

### 6. Persisted build/JIT settings (ADR 0014 amendment A27)

Persist bounded build/JIT parallelism and cache locations as installation settings and expose them in registration and effective launch. They do not make resource, listener, key or device flags bundle-owned or override host ceilings and adapter-reserved settings. Cold-start JIT is charged to ordinary startup reservations; use available cgroup limits and repeat the no-enforced-memory-ceiling warning when only parallelism is bounded. Strict recipes requiring cold JIT require strict launch confinement too; standard mode is not refused solely because that confinement is unavailable. A25 and A26 remain reserved for their independent work.

## Delivery and evidence

S2 delivers the closed declarative parser, standard/optional strict input contracts and read-only preview only, under SPEC §20 T54. It does not implement installation, uninstall, durable jobs, CLI/API effects, capability advertisement, registration handoff, bundles or registries. Execution and live qualification follow later delivery steps in the binding design.

The S2 terminal entry is `capyctl engine install --file engine.yaml --preview`, with text output by default and `--format json` for the complete plan. Without `--preview`, it refuses as not implemented in this build before reading inputs. It neither creates role state nor advertises execution capability. Exact local interpreter facts are supplied as `CAPYCTL_INSTALL_PYTHON_VERSION` and `CAPYCTL_INSTALL_PYTHON_EXECUTABLE`; preview never discovers them by running Python. The terminal conservatively reports bounded parallelism and unavailable strict confinement rather than claiming delegation it has not established. The execution worker must independently measure and bind facts before future confirmation.

T54 requires hostile-input rejection, honest missing-versus-mismatched hash handling, complete strict locks, warning/mode disclosure and no preview execution or input mutation. CPU and Fake-engine tests are not qualification. Real pinned-wheel/patched-source installation, cold JIT, enforced-limit and warned-fallback paths, cancellation/recovery, in-use uninstall and remote confirmation still require their later implementation and live evidence.
