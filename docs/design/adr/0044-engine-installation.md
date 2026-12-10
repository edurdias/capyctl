# ADR 0044 — Owner-confirmed user-local engine installation

**Status:** Accepted (owner decisions 2026-11-30); S2–S4 provide declarative preview, the user-local worker, CLI/API durable jobs and the separate registration handoff.
**Amends:** SPEC §§1.2, 4.2, 14, 15.1–15.3 and §20 (T56–T58); ADR 0008 (receipt provenance), ADR 0018 (separate install/uninstall), ADR 0017 (`engine_install_v1`), ADR 0040 (install confirmation), ADR 0014 amendment A28 (persisted build/JIT settings).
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

After all build and install steps, compare every declared build package with final installed distribution metadata and require its exact declared version. Before installing a local wheel, compare its metadata name and version with the declaration; a filename alone is not identity evidence. Report a named package/version or wheel-identity failure rather than accepting dependency resolution that replaced a pin.

Receipts keep an index-supplied hash separately from the observed hash whenever index link data preserves one. Installer reports may contain a hash computed from downloaded bytes without identifying whether the index supplied it; that case is explicitly `provenance unknown`, never presented as an independently supplied pin. A known absence is `no hash supplied`. Git bundles record their selected commit and observed bundle hash, not a claim about a package index.

Optional strict mode requires a hash-bound complete lock covering platform/interpreter, runtime/build dependencies, tools, submodules, exact artifact URLs, origins, byte counts and SHA-256. Stage verified inputs before an offline filesystem/network-sandboxed build without re-resolution. Missing hashes, artifacts, enforceable limits or confinement refuse strict installation, never silently downgrade it or prevent standard installation/manual registration.

Fetch and preview only read and verify data. They do not import packages, run version checks, invoke metadata hooks, execute subprocesses or fetch dependencies. Syntax and schema validation precede effects; no-config startup remains non-executing.

Declarative builds still execute upstream code. Standard builds run as the host user with network and filesystem access; a venv is not a sandbox. Clear inherited package-manager configuration, credentials, preload variables and `PYTHONPATH`; render argv without a shell and scope host fetch secrets to approved origins rather than deliberately passing them to build code. Hashes identify bytes, not trustworthy publishers. Neither standard nor strict mode guarantees reproducibility: external toolchains, hardware, compiler nondeterminism and later JIT remain receipt uncertainties.

Render canonical parsed HTTPS URLs and reject control characters and backslashes before parsing. Remote origins default to public hosts and addresses; loopback, private and link-local mirrors require an explicit, digest-bound host origin exception. Direct artifact transport and Git staging check resolved addresses and pin the selected connection address. Standard upstream code still has ordinary user network access; these checks are not a network sandbox. Only a worker-staged local Git bundle fetch enables file transport. Remote and bundle fetches enable object fsck. HTTP downloads require a 2xx response; redirects are a separate refusal, not a payload hash or size mismatch.

Every package index rendered into a pip invocation is address-screened before
use, including artifact-bearing and package-only specifications. This is only a
pre-check: pip's later DNS, redirects and index links are not pinned to those
addresses. Standard upstream build code can fetch from anywhere and can read
the host user's files and CapyCTL's role credentials.

Source fetches require Git 2.37 or newer for connection-address pinning. Preview
remains inert and states that requirement. The confirmed job measures the actual
trusted-PATH Git in a cleared environment before any network contact or source
staging, failing `git_version_unsupported` with the found and required versions
when it cannot enforce the pin. This is an execution prerequisite, not a
preview-time or role-start probe.
Source commands keep that checked host PATH. Locked tool directories remain
available to build commands but cannot shadow source Git; receipts distinguish
the source Git measurement from a separately locked build Git.
The selected host tool directories must be root- or current-UID-owned and not
group- or other-writable. This is a capability and permissions check, not
integrity protection against same-user standard builds, which can modify
user-owned tools. Some LTS distributions ship older Git; check the actual
`git --version` rather than assuming the distribution meets this prerequisite.

#### Published installer translation and author responsibilities

The published source installer exposes five gaps that must be translated into
declarations, not preserved as shell execution:

1. **Requirements extraction.** Authors translate required inputs into exact
   `build.packages` entries, each with its selected declared index. CapyCTL does
   not read or execute a requirements-extraction script. The pinned upstream
   source declares remaining install-time dependencies; standard mode resolves
   them and records the resulting observations, not a fabricated complete lock.
2. **Recursive submodules.** `source.submodules` defaults to an empty list of
   closed `{path, git, commit}` declarations. Each HTTPS repository uses a full
   immutable commit and a unique safe source-root-relative path. Nested paths
   are allowed only when explicitly listed and are checked out parent first.
   Never discover repositories, URLs or recursion policy from `.gitmodules` or
   repository configuration. Strict locks must cover exactly these declarations.
3. **Binary-only dependency installation.** `install.only_binary` defaults to
   `false`; `true` renders pip `--only-binary=:all:` for declared package installs.
   It does not disable the explicitly selected source wheel build. The final
   install selects only the worker-validated local wheel, never an index
   substitute. Standard-mode runtime dependencies may resolve through the
   explicitly previewed indexes; strict mode uses its complete staged lock.
4. **Tool bootstrap.** Authors supply the exact compiler/build-tool prerequisites
   and arrange their availability outside CapyCTL. Missing tools block with
   instructions; no bootstrap shell, tool installer or system package manager runs.
5. **Python selection.** The existing exact `python.version` includes the patch
   level. An available interpreter must match it; choosing a nearby interpreter
   or automatically installing/changing system Python is not a fallback.

Git staging and checkout isolate system/global configuration, disable hooks,
credential helpers, configured filters, fsmonitor and templates, restrict
transports, and disable submodule recursion. Preview retains each remote origin
and commit while build argv consumes its privately staged Git bundle. Git apply
requires ordinary exact context and performs no fuzzy matching; the worker also
rejects offset-only application rather than treating Git's offset acceptance as
exact patch placement. Every pip install disables version checks and writes a
distinct `reports/<counter>.json` below the private destination for version,
origin and hash receipt observations. Each declared package uses only its
selected index, with no ambient fallback. Unknown source-wheel runtime
dependencies use only the declared, previewed indexes in standard mode.

### 3. Preview and confirmation (SPEC §14; amendment to ADR 0040)

CLI and browser share preview semantics and a domain-separated plan digest binding operation, selected host, host policy, verified spec/optional lock and patch content, destination and effective plan inputs. Preview lists mode, declared downloads, origins, known sizes/hashes and unknown coverage, rendered executable/tool invocations, patches, destination and limits. Standard-mode install-time resolution and network access are explicit. Changed content, policy or host measurements require a new preview and confirmation.

`engine install --file engine.yaml [--host HOST]` returns a retained operation and plan. Execution requires `--confirm PLAN_DIGEST` plus terminal confirmation; noninteractive `--yes` still requires that digest. A browser uses the existing authenticated session boundary and types the installation name against the same digest. Confirmation is operation-specific and fresh; it neither registers the result nor grants approvals or deploys a model. No frontend may bypass warnings or mode requirements.

An executable preview binds the immutable operation identifier, its concrete destination and the complete effective environment, including private `HOME` and `LANG=C.UTF-8`. The selected host allocates that identifier when retaining the preview; the explicit local data-only `--preview` remains non-executing and is not a retained execution authorization. A confirmation cannot authorize a different operation ID or an automatic retry.

Before any installation description may come from a registry or bundle, its
confirmation must state in plain words that standard mode runs the description's
build code as the host user with access to that user's files and CapyCTL's own
credentials. It must identify the description's source and unsigned trust status,
and typed consent must bind more than the engine's name. Until those conditions
are implemented and tested, only the explicitly selected local-file installation
flow may be used. This is a gate on the later ADR 0045 integration, not permission
for a registry to grant execution authority.

### 4. Ownership, receipts and jobs (amendments to ADR 0008 and ADR 0017)

Installation is a durable operation, not a synchronous build inside a `host_admin` reply. The versioned capability `engine_install_v1` is negotiated before sending any installer control, preserving existing older-host and drain-only behavior for ordinary work. The existing bounded administration envelope carries only upload chunks, preview and short operation-control acknowledgements. The host owns the detached worker; a lost acknowledgement or control-session reconnect never replays a build. Inputs are bounded and SHA-256-verified before immutable preview snapshots are consumed.

Use immutable receipt IDs and locked private directories. Account downloads, expanded inputs, temporary outputs and final allocated disk blocks; cap requested limits by host policy and reserve build capacity separately from deployment owners using observed live headroom. Never evict models implicitly. Default Python kernel builds to two jobs and one compiler thread; clamp supported parallelism knobs, including Cargo and Ninja. Use delegated cgroup-v2 memory, swap, CPU and process limits, plus deadlines and disk accounting where available; delegation is usable only when `cgroup.kill` is available too. Standard mode may continue without cgroups only with bounded parallelism and explicit preview/receipt warnings that no enforced memory ceiling exists, the build may exhaust host memory, and a process escaping its process group (for example with `setsid`) cannot be tracked or stopped. Strict mode requires enforceable limits and its sandbox. An OOM/timeout stops only the owned worker, with no automatic larger-memory retry.

Journal `planned -> downloading -> building -> installed`, or `failed`, `cancelled`, `outcome_unknown`. Reconnect inspects the same operation ID, not a second build. Reconcile worker identity and journal after restart before releasing reservations. Cancellation kills and reaps the worker before cleanup; uncertain ownership retains its charge. Cleanup uses descriptor-relative no-symlink traversal within the receipt directory, after verified worker exit, and retains failure receipts and bounded redacted diagnostics. Verified immutable download caches may survive with accounting and explicit pruning.

A directory without a valid job record is reported by inspection and reconciliation as an uncertain charge, not adopted as an installation or deleted automatically. It cannot establish a memory reservation and does not block unrelated installs; its existing bytes still reduce filesystem headroom. A surviving recorded process is signalled after owner loss only after its boot/start-time identity matches. A mismatched identity or unverified exit retains uncertainty and forbids file cleanup. Cancellation waits are bounded and may return a pending-owner result while the durable cancellation request remains.

An admitted operation that never acquired a job still needs host-verified end evidence. Status or cancellation takes the host's start lock and durably abandons that operation before reporting an uncharged terminal outcome; later starts of that identifier refuse. A lost reply, offline host or server crash between admission and dispatch retains the charge until this reconciliation succeeds. A confirmation typo is not end evidence and must not consume the operation or release another request's reservation. Repeated preview of the same pending inputs on the same host must not stack build charges.

Receipts record spec/optional lock digests, requested/installed versions, origins, expected/observed hashes and unknown coverage, measured toolchain/system facts, complete output-file manifest, build-log digest, effective limits, warnings and result. Keep a venv at its original absolute path and atomically mark completion only after success. Managed installation cannot report success without its complete output manifest. ADR 0008's measured registration identity and launch-drift policy remain authoritative: receipt provenance accompanies the fingerprint, never replaces it. Manual installations retain measured/unmeasured behavior.

Registration runs as the installation role's user with its actual home/data
environment, configuration and state directory, never by widening ownership for
root. It reads the whole output once under the engines-file lock, polling
cancellation within the total 180-second add budget. Multi-GB outputs incur a
proportional full read; no real-engine timing is claimed. Missing or invalid
completion evidence reports `completion_record_unavailable` without a registration
command. Bounded verification reports `registration_verification_timeout` or
`registration_verification_cancelled`, not permission to reconstruct evidence.

Diagnostics retain a bounded redacted head and tail separated by an explicit truncation marker. The log digest includes that marker and the receipt records whether truncation occurred. Disk monitoring runs its tree walk on the blocking pool rather than stalling the asynchronous cancellation/deadline monitor.

### 5. Separate registration, upgrade and uninstall (amendment to ADR 0018)

Installed is not registered, approved, qualified or ready. Explicit `engine add PATH --name NAME` retains existing metadata/version/fingerprint/probe, approval and publication semantics, attaching receipt identity. Sensitive options, remote code, paths and environment approvals come from existing host registration policy, not spec defaults. Publication failure leaves a completed unregistered installation and a registration retry, not a rebuild.

Install upgrades side by side, register a new name and explicitly revise deployments. Never mutate a running installation, retarget a name or copy approvals to a changed build. Rollback still rechecks drift and host policy. `engine remove NAME [--drain]` remains two-phase profile retirement and never deletes installation bytes. `engine uninstall INSTALL_ID` previews receipt-owned files and refuses registered profiles, active/uncertain processes or retained deployment bindings. It cannot delete manual environments, checkpoints or shared caches. Bundle removal is metadata-only; lifecycle and byte deletion remain separate explicit actions.

ADR 0031's whole-command custom manifest, pinning and confirmation gate is unchanged. Installation v1 introduces no generic executable backend and cannot bypass that gate.

### 6. Persisted build/JIT settings (ADR 0014 amendment A28)

Persist bounded build/JIT parallelism and cache locations as installation settings and expose them in registration and effective launch. They do not make resource, listener, key or device flags bundle-owned or override host ceilings and adapter-reserved settings. Cold-start JIT is charged to ordinary startup reservations; use available cgroup limits and repeat the no-enforced-memory-ceiling warning when only parallelism is bounded. Strict recipes requiring cold JIT require strict launch confinement too; standard mode is not refused solely because that confinement is unavailable. A25–A27 remain unchanged.

**A28 is not implemented in S2–S4.** Installer parallelism and caches affect its
own commands only. Registration and effective launch do not inherit those
settings. Reconcile persistence with A27's reserve-aware startup limits before
implementing it; a saved installation default must not override the ordinary
first-start compiler budget.

## Delivery and evidence

S2 delivers the closed declarative parser, standard/optional strict input contracts and read-only preview under T56. S3 adds the host-local worker, durable jobs, receipts, cancellation/reconciliation and receipt-only uninstall under T57. S4 adds CLI/API controls, capability negotiation, real-store accounting and usage, and receipt provenance on explicit registration under T58. Bundles, registries and installation web pages remain separate work. All these steps belong to the release after 0.2.0.

Commands are `engine install --file FILE [--host HOST]`, `engine install status|cancel OPERATION`, `engine installs`, and `engine uninstall INSTALL_ID`. Installation and uninstall execute only with their own preview digest and terminal confirmation, or `--yes` with the digest. ADR 0021 applies: text by default, complete JSON on request. Success prints the exact separate registration command and describes required option/path/environment/remote-code approvals; it never registers, approves or deploys.

Authenticated API resources are host-scoped `/management/v1/hosts/{host}/engine-installs/inputs`, `/preview`, and `/engine-installs`; receipt removal uses `/engine-installs/{id}/uninstall/preview` and `/uninstall`. Durable status is `GET /management/v1/operations/{id}?host=HOST`, cancellation `POST /management/v1/operations/{id}/cancel?host=HOST`. Input chunks are hex-encoded within the bounded control envelope and checked against their content digest; the plan binds the selected host and retained verified input references as well as the operation-specific worker plan. A changed local spec requires a fresh preview, not substitution at confirmation.

The executing role must have a suitable user home and explicitly supplied exact interpreter facts (`CAPYCTL_INSTALL_PYTHON_VERSION` and `CAPYCTL_INSTALL_PYTHON_EXECUTABLE` for Python builds). Preview never discovers Python by executing it. Confirmation independently checks the interpreter and enforceable execution prerequisites. The real resource ledger reserves a separate build owner against fresh host memory/disk observations and current deployment commitments, without model eviction. The owner survives uncertain replies and role restarts; status reconciliation releases memory only on verified end evidence and keeps retained bytes charged. Standard-mode overrun remains possible without delegated controls.

Freshness of capacity observations is measured from the server's receipt time, not by comparing the host's wall clock with the server's. The host independently rechecks its own live headroom at execution.

Accounting deliberately gives no inferred resident credit to deployment owners, so a busy host may be refused conservatively rather than having a model evicted. Memory enters the existing `resource_owners` ledger and persistent disk charges track planned build space, then retained receipt-owned bytes. Transient input/result staging is capped at 256 MiB and 8192 entries. Admission prunes orphan transfers and results after 24 hours and abandons expired, never-started previews under the start lock before expiring their inputs. Terminal-job inputs may also expire. Durable authorization, abandonment and removal records are outside that transient quota and remain available for reconciliation; their bytes are still reported and reduce observed filesystem headroom. Staging is not attributed to an individual receipt's disk charge. Large control results use bounded, digest-verified chunks; receipt inspection returns an explicit summary and local complete-receipt path, and receipt lists are cursor-paginated.

The worker measures current host facts at confirmed execution, independently of the inert preview, and rejects a changed digest as `confirmation_stale` for a new operation. Existing operation IDs are inspected before host remeasurement or stale-plan rejection, so reconnect never rebuilds. Host-selected tool directories are explicit, digest-bound host facts, not an inherited `PATH` or recipe-controlled bootstrap. Each must exist, be owned by the invoking user or root and have no group or other write permission. Strict mode refuses directories outside its reachable read-only system mounts rather than silently omitting them. The private operation destination is already concrete in its executable preview and is never relocated afterwards.

Source and submodule inputs are verified Git bundles. Native archives and optional locked interpreter/tool payloads use bounded POSIX tar (uncompressed or gzip-compressed `.tar.gz`/`.tgz`, with regular-file expansion limits and a 64:1 decompression-ratio cap) with regular files/directories only; links, special entries, unsafe paths, unsupported compression formats and unsupported archive features refuse. Locked tools retain their declared executable path, or `bin/<tool>`, within the private tool payload. Strict execution mounts journals, staged inputs and locked tools read-only and exposes only its private build/output areas for writes; it is unavailable without the required namespace confinement and delegated resource controls. Standard builds remain unsandboxed user code.

Git source links are checked from their pinned text without following host paths. Internal links, including links to generated files, remain usable; absolute targets, escaping link chains and cycles refuse before further submodule writes or building. Final Python distribution metadata is inspected alongside installer reports, so installed versions and bundled installer provenance are not inferred solely from requested pins.

Receipt publication is atomic and follows successful inspection and a complete output manifest. Failure and cancellation keep redacted bounded diagnostics and observed input evidence; partial executable output is deleted only after owned-process exit. Cgroup identity and process identity survive reconnects. Uncertain ownership retains its charges and blocks uninstall. Uninstall requires a fresh receipt-file preview, the current host profile files and authoritative store process/retained-deployment usage. Registration-file locking and a durable store uninstall fence prevent new registration or binding during removal; uncertain deletion retains the fence.

The uninstall fence records uncertainty or verified removal, not a permanent penalty for a refused request. A definitive host refusal, including local profile use, stale confirmation, a busy root or unavailable usage evidence, releases the pending fence; publication, binding and startup publication may then use the retained installation again. A lost uninstall reply retains the fence until the host authoritatively resolves it. Registration revalidates installation existence and removal markers while holding the same host lock as uninstall, so a completed deletion cannot acquire a new profile.

Removal reconciliation must also exclude a delayed confirmation still in flight. It takes the host start lock and durably invalidates that confirmation before reporting that removal never began. A later uninstall preview supplies fresh consent; denying one confirmation does not forbid keeping or later removing the installation. Generic absence of an intent in an unlocked status response is not sufficient evidence to clear a pending fence.

Uninstall preview and confirmation do not rehash installed payloads. Consent binds the directory identity, receipt identity and digest of the complete path, size and symlink-target inventory, including empty directories. Public status omits host paths; the uninstall preview gives the requesting administrator the path to the private inventory file, its digest and a bounded summary. Confirmation recomputes that inventory before deleting anything. Both walks refuse to cross onto a different filesystem and keep the shared limits of one million entries, depth 64 and 64 MiB of metadata. Inventory also caps apparent bytes at 1 TiB and allows five seconds plus one millisecond per four recorded or visited entries, whichever count is larger, up to 255 seconds. Confirmed removal has no wall-clock deadline or cap tied to the preview count: files created inside the directory during removal are removed too.

Before the first unlink, the host records the directory's device number, inode and birth time outside the installation, along with the receipt identity. If the filesystem supplies no birth time, the record says so and the host compares the device and inode. If removal stops, the host keeps that identity and the role keeps its accounting fence. The administrator previews what remains and confirms a new digest for the same directory. This works even after deletion of the job record and receipt. An old confirmation cannot authorize recovery, and a different directory cannot stand in for the original. Only verified absence completes the removal.

T56 requires hostile-input rejection, honest missing-versus-mismatched hash handling, complete strict locks, warning/mode disclosure and no preview execution or input mutation. T57 exercises tiny offline wheel and patched-source installs, stale confirmation, clean environments, deadlines, cancellation, crash reconciliation, duplicate operations, in-use uninstall and no-follow cleanup. Tests needing unavailable cgroup delegation or strict confinement name their skip reason. CPU and Fake-engine tests are not qualification. Real pinned-wheel/patched-source installation, cold JIT, enforced-limit and warned-fallback paths, actual tool/interpreter payloads and remote confirmation still need live evidence.

## Recorded security limits and follow-ups

- Standard mode is same-user execution, not a credential-isolation boundary.
  Completion evidence binds the retained host preview and an output-tree digest
  recorded outside the build directory, then compared at registration. Same-user
  standard build code can forge both that outside completion record and the
  receipt/preview records. This evidence establishes continuity, not authenticity:
  it does not establish a trustworthy publisher, benign code or signed artifact.
  The existing measured registration fingerprint remains authoritative.
- Strict confinement starts a new session. A seccomp filter remains follow-up
  hardening; no syscall-isolation guarantee is made by this version.
- Standard pip reports and hash labels are observations, not independent
  attestation: upstream code can forge reports or replace build-writable staged
  inputs. Signed report URLs can contain credentials, so receipts remain private
  host-local evidence. Hardening those report fields and staged-input ownership
  remains follow-up work before stronger provenance claims.
- Uninstall matches canonical paths and receipt identity, not arbitrary
  operator-created symlink aliases. Alias-aware usage checking remains a
  follow-up; registration should use the exact handoff path.
- Standard mode continues to permit absent independent hashes and records them
  as observed-only evidence. Requiring hashes on direct artifacts is a policy
  change, not implied by these fixes.

## Amendment 2026-12-09: interpreter and tool directories, three ways

"Delivery and evidence" names the interpreter facts by their variables only.
Under the owner rule of 2026-09-25 (every setting as YAML, flag and variable,
flag over environment over YAML) the executing role now takes the exact Python
version, its interpreter and the tool directories from `engine_install` in its
document (under `host:` in a standalone document), from
`--install-python-version`, `--install-python-executable` and
`--install-tool-directories` on `start host` and `start standalone`, or from
the unchanged `CAPYCTL_INSTALL_*` variables. An empty value states nothing.

Nothing else in this decision changes. The facts stay explicit operator
facts: no form discovers or runs Python. The role resolves them at start and
carries them as written; each installation request still checks them and
refuses with the same codes, so a wrong value never stops the role from
starting. Only a block of the wrong shape is refused at start, as any
malformed document is. The block is published with the host document and no
deployment is resolved against it. A local `--preview`, which has no role
document, takes `--python-version` and `--python-executable` ahead of the two
Python variables.
