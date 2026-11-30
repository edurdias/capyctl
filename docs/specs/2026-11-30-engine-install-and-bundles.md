---
title: Engine installation and model bundles - Design notes
date: 2026-11-30
type: docs
---
# Engine installation and model bundles

## Goal and boundaries

An owner can discover a model recipe, inspect everything it requires, install its engine if necessary, and create an ordinary managed deployment without copying commands from a README.
Engine installation comes first; a bundle must not be a script runner disguised as a deployment.
These are proposed contracts ahead of implementation plans, not new capabilities or amendments already in force.
The eight owner choices at the end carry recommended defaults used throughout this design.

Existing deployments and manual `engine add` remain usable without a registry or bundle.
A bundle contains the information needed to obtain and run a model, not necessarily its large weights or a compiler toolchain.
Missing prerequisites, unavailable licences, unsupported engines and failed fit checks remain explicit reasons a bundle cannot run here.
Checkpoint conversion stays outside CapyCTL: `convert/` is provenance and instructions, never an automatic preparation hook.
No system-package, driver or CUDA installation; no privilege elevation; no automatic engine updates; no desktop marketplace.

### Existing rules to retain

| Rule | Authority and implementation anchor |
|---|---|
| Preparation, registration and readiness are different | SPEC §4.2, `docs/SPEC.md:152-160`; ADR 0018 §1, `docs/design/adr/0018-engine-registration.md:51-71` |
| Deployments cannot install executables or grant host policy | SPEC §15.1, `docs/SPEC.md:758-773` |
| Strict parse before effects, no shell interpolation | SPEC §15.3, `docs/SPEC.md:843-847`; launch contract §8.1, `docs/SPEC.md:385-395` |
| CLI and UI share management semantics | SPEC §14, `docs/SPEC.md:744-754`; `crates/capyctl-agent/src/host_admin.rs:1-27` |
| Registration identity and launch drift are retained | ADR 0008, `docs/design/adr/0008-engine-installations-and-runtime-types.md:93-106` |
| Browser code introduction requires preview and fresh confirmation | ADR 0040 §11, `docs/design/adr/0040-web-ui.md:214-235`; shared digest, `crates/capyctl-agent/src/host_admin.rs:130-167` |
| Model and drafter sources remain separately pinned | `crates/capyctl-config/src/model_source.rs:59-96`; ADR 0008 declared-drafter amendment |
| Host source policy wins over recipe wishes | `crates/capyctl-config/src/model_source.rs:557-598`; SPEC §15.2 |

The recipes repository at commit `dfe70e34fc4d49242aef72e0fb81092b871eda79` already contains ordinary deployment files, READMEs, conversion provenance and native-only exceptions.
Its root README's configuration-only description does not cover all its current files.
The Inkling recipe has `install.sh`, `patches/` and `launch.sh`; its installer pins engine source but resolves dependencies during installation and leaves kernels to cold-start JIT.
Two `install.sh` files exist, in that recipe and its comparison directory, rather than two independent managed recipes.
Do not import either as executable bundle hooks.
The native Super VL recipe also needs a managed deployment before a bundle can deploy it.
Issues #264 and #262 must deliver their own memory-share and looped-model support; packaging cannot substitute for either.

---

## A. Engine installation

### Declarative input

New `engine.yaml` is a closed `kind: engine_install`, `schema_version: 1` document.
The example is a shape illustration: angle-bracket values must be replaced with real verified inputs.
Paths are relative to the bundle root; a standalone engine spec uses its own directory as root.

```yaml
schema_version: 1
kind: engine_install
engine: sglang
platform: {os: linux, arch: aarch64}
python: {version: "3.12.12"}
source:
  git: "<engine-git-url>"
  commit: "92e894ef904bfdb5c0cf2f2a541cbd4eec023573"
  subdirectory: python
  tree_sha256: "<64 lowercase hex>"
package_indexes:
  - {id: primary, url: "<https-package-index-url>"}
  - {id: tensor, url: "<https-tensor-package-index-url>"}
lock: {path: engine.lock.json, sha256: "<64 lowercase hex>"}
patches:
  - path: patches/loader.diff
    sha256: "46ec5d560bd8507c2a5f935092af98c1d803bb10d2c2cf872b6c68a1c0bf02d8"
    strip: 1
build:
  backend: python_wheel
  env: {MAX_JOBS: "2", CMAKE_BUILD_PARALLEL_LEVEL: "2", NVCC_THREADS: "1"}
  limits: {memory: 12GiB, swap: 0GiB, cpus: 2, timeout: 60m, disk: 30GiB}
prerequisites: {cuda_toolkit: "13.0", compiler: "<exact compiler requirement>"}
```

`package: {name, version}` replaces `source`, never accompanies it; `version` is exact, not a range.
Source commits are full immutable object IDs, not short hashes, branches or PR numbers.
Supported backend values are `python_wheel`, `cmake` and `native_archive`, implemented by engine-aware adapters, not arbitrary command arrays.
Native archives require URL, bytes and SHA-256; `cmake` uses closed build options and pinned tool inputs.
Non-Python backends omit `python` and Python-only fields.
Custom engines keep ADR 0031's separate whole-command manifest and confirmation; v1 engine installation does not create a new generic executable backend.
Patches apply only to the pinned source before building, with exact context and no fuzz; reject unsafe patch paths and unsupported binary patches.
The installer builds a wheel then installs it, rather than patching installed packages independently.
`install.sh`, `launch.sh`, repository hooks, arbitrary post-install commands and conversion scripts are not engine-spec fields.
Build backends and package installers nevertheless execute upstream code: declarative input is not a safety guarantee.

### Locking and execution

`engine.lock.json` records platform/interpreter, every runtime and build dependency, package name/version, originating index, exact artifact URL, bytes and SHA-256.
There is one selected index per package: no unconstrained extra-index fallback or dependency re-resolution at install time.
Source/submodule trees, patches, installer tools and build tools are also hashed lock inputs.
Python uses an already available exact interpreter, or an explicitly selected, hashed user-local interpreter artifact; no automatic system Python change.
Missing compiler/toolkit prerequisites block installation with instructions, not package-manager commands.
Locks are generated and reviewed by recipe authors in CI; generating a lock is not an operation on an unsuspecting owner's machine.
An unavailable pinned artifact fails closed instead of silently selecting another wheel or source distribution.

Fetch and preview only read and verify data; they do not import Python packages, run version checks or invoke build metadata hooks.
An explicit `capyctl engine install --file engine.yaml --host HOST` first returns a plan.
`--confirm PLAN_DIGEST` plus terminal confirmation, or browser confirmation typing the installation name, starts that exact plan.
Noninteractive `--yes` still requires the preview digest and is never inferred from `bundle add`.
The preview lists every download, size, hash, origin, destination, executable/tool invocation, patch and resource limit.
Installation executes only CapyCTL-rendered argv: create an environment, install locked build inputs, apply verified patches, build and install locked artifacts, then inspect the result.
No shell is used; inherited `PYTHONPATH`, package-manager configuration, credentials and preload variables are cleared.
Host-owned secret references are resolved only for approved fetch origins and never passed to build code.
Dependencies are downloaded and verified first; builds run without network in an unprivileged constrained worker.
A backend needing undeclared network access is unsupported, not silently retried online.

Pins identify inputs, not trustworthy authors or reproducible outputs.
A hash from the same hostile publisher detects change but does not establish trust.
Existing driver, kernel, CUDA toolkit, CPU/GPU, compiler and Python measurements go into the receipt; an external system dependency cannot be frozen by a Python lock.
Timestamps, compiler nondeterminism, hardware-specific code generation and later JIT can change outputs.
Record that uncertainty rather than label the installation reproducible.

### Location, limits and registration

Default root is the executing host user's `$XDG_DATA_HOME/capyctl/engine-installs`, normally `/home/me/.local/share/capyctl/engine-installs`.
A host may configure another owner-protected directory under that same user's home, never a system installation directory.
A service account without a suitable home reports `install_root_unavailable`; it does not install under another user's identity or use sudo.
Installations use immutable receipt IDs; the same spec on different platforms need not yield the same bytes.
Locks prevent concurrent writes to an installation; disk reservations include downloads, expanded sources, temporary build outputs and the final installation.
Host policy caps spec limits; a bundle cannot raise them or consume memory reserved to deployments.

For Python kernel builds, default to two build jobs and one NVCC thread; clamp all supported backend parallelism knobs, including Cargo and Ninja.
`MAX_JOBS` alone is not a memory limit.
Use a cgroup-v2 worker with `memory.max`, `memory.swap.max`, CPU and process limits, a wall deadline and disk accounting; refuse if enforceable confinement is unavailable.
Require sufficient live headroom after the host reserve and existing commitments, and account build memory as a separate host owner.
Never evict managed models to make a build fit without an explicit lifecycle action.
Persist bounded JIT parallelism and cache locations as installation settings, visible in registration and the effective launch.
Cold-start JIT remains inside ordinary startup reservations and launch process limits, not an uncharged background build.
The existing launch path needs an enforceable JIT memory bound before enabling an installation that builds kernels at first start.
An OOM or timeout stops only the owned worker/process group and reports failure; no automatic higher-memory retry.

A durable receipt records spec/lock digests, inputs, observed toolchain, output-file manifest, build log digest, limits and result.
Keep the final venv at its original absolute path: venv shebangs are not relocatable.
Create it in a private receipt directory, mark it complete atomically only after success, and never register an incomplete directory.
Installed is not registered, approved, qualified or ready.
After installation, explicit `capyctl engine add PATH --name NAME` uses the existing built-in metadata/version/fingerprint/probe and publication path; attach receipt identity without replacing its fingerprint (ADR 0018 §1).
Manual installations remain measurable or unmeasured under ADR 0008; a managed install requires a complete output manifest before it can report success.
Sensitive options, external paths, environment overrides and remote code use the existing registration approvals, not defaults taken from the engine spec.

### Failure, upgrade and removal

A durable job has `planned -> downloading -> building -> installed`, or `failed`, `cancelled`, `outcome_unknown`.
Reconnecting inspects the same operation ID; a lost response never starts a second build.
On restart, reconcile the owned worker identity and journal before releasing memory/disk reservations.
Cancellation kills and reaps the worker before cleanup; uncertain ownership retains its charge.
Remove only files beneath the private receipt directory using descriptor-relative, no-symlink traversal.
Retain the failure receipt and bounded redacted diagnostics; delete partial executable output after verified worker exit.
Verified immutable download cache entries may survive, still charged and eligible for explicit pruning.
A registration/publication failure leaves a completed, unregistered installation with a clear retry action; do not rebuild it.

Upgrade means resolve and preview a new spec/lock, install side by side, register a new name, then explicitly revise deployments.
Never mutate a running installation, retarget a name silently or copy approvals into a changed build.
Rollback selects the previous installation/deployment revision and still rechecks drift and host policy.
`engine remove NAME [--drain]` retains its existing two-phase profile retirement and never deletes installation bytes (SPEC §4.2).
New `engine uninstall INSTALL_ID` previews receipt-owned files and refuses while any registered profile, active/uncertain process or retained deployment binding uses them.
It never deletes manually installed environments, checkpoints or shared caches.
`bundle remove ID` removes only imported metadata; deleting deployments, retiring engines and pruning bytes remain separate explicit actions.

### Required authority changes

ADR **0044** should permit owner-confirmed user-local engine installation and building an explicitly selected engine's kernels, including cold JIT, as a narrow amendment to SPEC §1.2 (`docs/SPEC.md:54-58`).
It does not authorize driver/toolkit changes, implicit installs or checkpoint quantization.
Amend SPEC §§4.2, 14, 15.1–15.3 for install jobs/receipts and their separate authority; keep no-config startup non-executing.
ADR 0008 gains provenance alongside measured installation identity; its manual-registration/drift policy remains intact.
ADR 0018 gains install/uninstall before and after, not instead of, `add`/`remove`.
ADR 0017 gains a versioned `engine_install_v1` host capability; long jobs are not squeezed into synchronous `host_admin` replies.
ADR 0040 gains digest-bound install preview/confirmation with the same session boundary; ADR 0031's custom-command gate remains unchanged.
ADR 0014 records persisted build/JIT settings without making resource, listener, key or device flags bundle-owned.

---

## B. Bundle contract

`bundle.yaml` sits beside the recipe's deployment and README.
This is a new distributable object, not ADR 0008's internal frozen launch recipe.

```yaml
schema_version: 1
kind: bundle
id: example-publisher/model-small
publisher: example-publisher
description: A pinned chat model with a measured single-device variant.
license: {bundle: Apache-2.0, model: Apache-2.0, notices: [LICENSE]}
source: {repository: "<git-url>"}
content_manifest: content.json
engine: {spec: engine.yaml}
variants:
  - id: arm-unified
    hardware: {os: linux, arch: aarch64, gpu_count: 1, memory_kind: unified}
    deployment: deployment.yaml
    management: managed
approvals_requested:
  options: [--attention-backend]
  paths: []
  env: [MAX_JOBS]
  remote_code: false
evidence:
  catalog: drafters.yaml
  measurements: [short-c1, long-c1]
```

Each variant has a unique ID, an engine requirement (top-level or variant override), explicit hardware constraints and exactly one ordinary deployment, or `management: outside_capyctl` with `reason` and a README path instead.
Outside recipes remain discoverable but cannot install-and-deploy or launch a native script through CapyCTL.
A hardware match is eligibility to check, not qualification; never silently substitute a smaller-context or similar-GPU variant.
The owner chooses a variant when more than one fits.
Model and external drafter pins stay in `model.source`/`model.draft` of the deployment; normalize any shorthand to immutable revisions in the lock before effects.
Built-in MTP is part of the target checkpoint and launch settings, not an invented second download.
No credentials or absolute local paths ship in a portable bundle; host-local overrides are explicit plan inputs and create a new resolved digest.
Existing declared-source policy and approved containment remain authoritative.
Requests enumerate permissions to explain, not permissions to grant; deriving additional sensitive requirements from a deployment must expose any declaration mismatch.
Engine registration and ordinary deployment validation recheck them even if the bundle lists none.
Model/engine/bundle licences and required notices remain separate; a licence declaration does not manufacture access to gated weights.

`content.json` is a sorted list of `{path, bytes, sha256}` for every payload file, including engine spec, lock, patches, deployments, evidence, notices and documentation.
It excludes itself and `bundle.yaml`; the generated lock hashes both explicitly and hashes every listed payload.
Unlisted files cannot become inputs to install/deploy, and a source build's full pinned tree has its own locked manifest.
The resolver writes an immutable `bundle.lock.json` envelope containing `source.repository`, `source.commit`, `source.path`, publisher claim, manifest digest, bundle digest, engine lock and normalized model/drafter pins.
The immutable source commit lives in this envelope, not as a self-referential commit inside its own Git tree.
Bundle identity is repository + full commit + path + content digest; `publisher/id` is a display/search name, never proof of ownership.
Existing installations satisfy a requirement only with a matching engine-spec receipt and measured output identity, or an explicit manual binding with its measured fingerprint and clearly marked provenance unknown.
Never match only by profile name or version string.

### Evidence uses the incoming drafter catalog

PR **#282** introduces ADR 0042 and the authoritative measurement shape; it is a dependency, not present on current main.
Reuse `drafters.yaml` and its validator rather than defining `bundle.metrics`.
The shape is in `crates/capyctl-config/src/drafters.rs:23-86` and `schemas/drafters.schema.json:1312-1441` in that PR.
Entries bind `target`, optional `drafter`, `engine_build`, method and deployment; `Measurement.entry` binds observations back to those pins.
`scope` carries `engine_build`, `device`, `context`, `concurrency`, `workload`, `launch_settings`, `cache` and `uncertainty`.
`metrics` contains optional `decode_tps`, `aggregate_tps`, `ttft_s`, `peak_memory_gib`; `quality` and immutable `source` stay separate.
Retain explicit `baseline` links and exact-scope comparison; missing values remain unknown, not zero.
Lifecycle/cold-start/vision limitations stay explicit prose until the shared evidence schema gains corresponding typed fields; no parallel bundle-only measurement schema.
Validate referenced measurement IDs, target/drafter pins and launch settings against the selected variant; show native-only evidence as native-only.
A content hash authenticates the recorded claim's bytes, not whether the claimed experiment happened.
Evidence never grants approvals, raises resource limits or supplies trusted admission measurements.

---

## C. Registry

Recipes CI generates a closed `kind: bundle_index`, `schema_version: 1` index after strict bundle, engine-lock, content-manifest and deployment validation.
Each entry contains `id`, publisher claim, description, licence, hardware summary, managed/outside marker, repository, full commit, path, bundle SHA-256 and content-manifest SHA-256.
The index identifies the recipes commit and has a canonical payload hash excluding its own hash field.
A refresh resolves the index repository to an immutable commit and stores that commit plus the verified payload hash; pinned HTTPS index artifacts use an owner-supplied expected SHA-256 instead.
Checksums fetched beside unsigned data provide integrity identity, not publisher authentication.
`capyctl registry add URL --name NAME`, `registry refresh NAME`, `registry list` and `registry remove NAME` manage several owner-selected indexes.
Cache the last verified snapshot; offline browsing labels its age and never resolves an update implicitly.
Namespace IDs by registry; collisions are displayed with provenance, never last-writer-wins.
A registry removal does not remove installed bundles or deployments; refresh cannot mutate their pinned lock.
Unsigned registries require an explicit initial trust acknowledgement, with no special privileged registry.
Signing, key rotation, revocation and rollback/freshness policy come later as one contract; do not describe a later signature as proof that engine code is safe.
ADR **0045** records the bundle/index trust and identity contract.

---

## D. URL import and explicit effects

Proposed command: `capyctl bundle add <git-url>[@ref][#path]`.
Provide `--ref` and `--path` equivalents to avoid ambiguity with URL user-info and literal `@`; reject ambiguous shorthand rather than guess.
V1 accepts HTTPS Git URLs and explicitly configured SSH transports without changing host keys or consulting repository-supplied configuration.
Reject local paths, `file:`, `ext:`, remote helpers, embedded passwords and option-like repository arguments.
Default ref is the repository's advertised default, resolved once to a full commit before reading the selected path.
No bundle at the selected directory means an actionable error, not a scan-and-execute fallback.

1. **Resolve/fetch as data.** Bounded object/tree reads with no working-tree checkout, hooks, filters, LFS execution or automatic submodules; apply source-origin policy and verify redirected destinations.
2. **Parse.** Bound manifest to 256 KiB, each deployment to the existing 1 MiB limit, metadata payload to 16 MiB/1024 files, nesting depth and object-fetch bytes/time to host caps; reject duplicate/unknown fields, YAML tags and aliases that expand without bounds.
3. **Lock/plan.** Verify the content set, lock pins and local policy; persist only an imported data record and immutable lock, never deployment intent.
4. **Present.** Return plan ID/digest, selected host/variant, download/reuse bytes (unknown explicitly), disk/build peaks, engine installed/missing/mismatch, exact execution preview, approvals requested, licence/access requirements and fit verdict.
5. **Install.** Explicit `engine install --bundle BUNDLE_ID --host HOST --confirm DIGEST`; refresh stale host/resource facts first.
6. **Approve/register.** Explicit `engine add PATH --name NAME` with individually selected existing `--approve-option`, `--approve-path`, `--approve-env` and remote-code approval; preview reflects the actual post-build fingerprint.
7. **Deploy.** `capyctl bundle deploy BUNDLE_ID --variant VARIANT --host HOST --engine NAME` submits ordinary intent; only `--activate [--wait]` starts it.

New `bundle plan BUNDLE_ID --host HOST` refreshes the read-only plan without re-resolving its commit.
Fit reuses ADR 0040 §9's `fits`, `needs_room`, `does_not_fit`, `unknown` with estimated/measured provenance (`docs/design/adr/0040-web-ui.md:167-179`).
A missing engine means launch fit may be unknown, not that installation or startup is safe.
Admission rechecks current capacity and policy; a preview is not a reservation or readiness promise.
Confirmations bind operation, host identity, variant, resolved pins/content, engine spec and toolchain, destination, limits, licence acknowledgements and policy revision.
Installation and registration have different digests; knowing an install digest cannot authorize future remote code or a changed installed result.
A changed input returns `confirmation_stale` and a fresh preview, not a new action under old consent.

All paths use bounded normalized relative components; reject absolute paths, `..`, NUL, backslashes/drive forms, symlinks, hardlinks, devices, duplicate normalized names and case-colliding names.
Read and create beneath owned directory descriptors without following symlinks; validate patch destinations too.
Archives are hash-verified before bounded extraction; declared compressed and expanded sizes are independently enforced.
No archive entry may overwrite private state or another installation.
Model-store downloads still use their existing verification, origin/secret handling and disk accounting; bundle importing does not replace that policy.
Bundle/model/engine fetches deny loopback, link-local and private-network targets by default, including redirects and re-resolved addresses; explicit host policy can authorize a mirror.
Never fetch embedded documentation images or follow evidence links automatically; render text with the existing UI CSP.

---

## E. One management API, four front ends

CLI and the Svelte web UI exist; bundle/registry pages, engine installation, desktop packaging and Omarchy integration are new.
Keep current `/ui/`, sessions, local admin-token boundary and host-owned execution (SPEC §14; ADR 0040 §§1–4, 10–14).
No frontend runs pip, shell commands, lifecycle recovery or an independent model controller.

New management resources are `/management/v1/bundles`, `/registries`, host-scoped `/engine-installs/preview` and `/engine-installs`, and `/operations/{id}` for durable job inspection/cancellation.
Bundle plan/deploy endpoints call the same normalization, host-admin registration and deployment acceptance code as the CLI.
Artifact content travels by verified digest/download, not an unbounded server-to-host manifest message; negotiate `engine_install_v1` and keep existing older-host refusals.
Mutations require the existing authenticated management authority and operation-specific confirmation; status consumers receive no credentials in URLs or snapshots.
Web pages show provenance, outside-only/incompatible reasons, estimated fit, evidence limitations, install progress and separate install/register/deploy actions.

New `GET /management/v1/status-snapshot` and `capyctl status --snapshot --format json` return the same `schema_version: 1`, monotonic `revision`, `generated_at`, `stale_after`, host summaries, deployment state, supported-action hints and install-job summaries.
Exclude secrets, private URLs, full commands/env, prompt content and local paths; details require authenticated inspection.
Support conditional polling by revision/ETag and a small bounded result; never infer stopped from an unavailable/stale snapshot.
An optional user-owned mode-0600 snapshot file is atomically replaced for local widgets and contains the same redacted data.
The Omarchy plugin adds an owner-requested launcher opening `capyctl open ui` and a bar widget reading that versioned snapshot, not a Bash management backend.
Widget actions invoke the CLI/API and open the normal confirmation page; no bearer token is placed in a launcher or bar command.
The desktop app is a thin wrapper around the same embedded UI and management API, with no Node integration, a sandboxed renderer, restricted navigation and OS-protected session storage.
Closing either wrapper does not stop engines or the foreground/service-managed role (SPEC §4.3, `docs/SPEC.md:164-166`).

---

## F. Hostile-input analysis

| Step / hostile attempt | What stops it; remaining risk |
|---|---|
| Registry impersonates a publisher or silently rolls back | Registry namespace, pinned snapshots, visible provenance, explicit new plan and no deployed mutation; unsigned initial trust is still an owner decision |
| Git URL runs a helper, reads credentials or probes private services | Restricted transports, isolated Git config, no hooks/checkout, bounded fetch, origin/address checks and scoped host secret references |
| Huge trees, YAML bombs, path traversal or malicious patches | Byte/file/depth/time caps, closed parser, complete manifests, no-follow descriptor-relative paths, bounded extraction and exact source patching |
| Version/tag moves or a dependency is substituted | Immutable resolved commits plus content hashes, complete per-platform lock, one origin per artifact and no install-time resolver |
| Build backend exfiltrates secrets, writes outside its root or exhausts memory | Explicit code-execution consent, clean environment, no-network unprivileged worker, read-only inputs, isolated writable root/caches, cgroup and disk bounds; kernel/sandbox escape and malicious toolchains remain risks |
| Bundle grants remote code, widens paths or overrides launch ownership | Requests are inert; existing `engine add` approval and custom-command confirmation plus ordinary host policy and adapter checks remain mandatory |
| Stale preview targets changed content or a different host | Domain-separated digest with host/policy/content identity and host remeasurement; registration confirms actual output after building |
| Fake evidence or a similar device claims qualification | Validate evidence binding, exact scopes and explicit unknown/native-only labels; evidence never becomes trusted admission data or quality approval |
| Registry Markdown attacks browser or phones home through images | Text-only rendering, no automatic remote media/evidence fetch, existing CSP and restricted desktop navigation |
| Removal follows a link or kills unrelated work | Receipt-only ownership, no-follow deletion, retirement and verified process-exit evidence; uncertain ownership retains charges and blocks deletion |

The build worker's filesystem/network isolation is a new prerequisite, not a property of a Python venv or cgroup.
Registration and engine execution still introduce trusted code as the host user under existing policy; hashes and confirmation do not sandbox an engine at inference time.
No frontend or registry is allowed a trusted-local bypass.

---

## G. PR-sized delivery order

Each step gets its own implementation plan, inline SPEC citations and allocated acceptance-matrix tags.
Do not take ADR 0042/T51 (#282), ADR 0014 A25/T52 (#264) or A26/T53 (#262); allocate later T rows when implementation starts.
CPU and Fake-engine tests are not qualification.
The test paths below are proposed files unless the table identifies an existing contract.

| Step | Scope and primary files | CPU acceptance | Live checking / release |
|---|---|---|---|
| S1 | Land #264, #262 and managed recipe revisions; existing context-fit, memory policy and adapter renderers | Affected tests assert fixed-share admission and looped KV/state facts; deployment/native argv agrees | Inkling and Super VL ordinary deployments, cold/warm memory bounds, correctness and lifecycle; **0.2.0 gate** |
| S2 | ADR 0044, SPEC amendments, closed engine spec/lock and preview; `crates/capyctl-config/src/engine_install.rs`, `crates/capyctl-config/tests/engine_install.rs` | Reject missing/transitive hashes, mutable refs, wrong platform, unsafe patches and unsupported backend; preview executes nothing | No GPU needed for parser; owner approves scope change; **0.2.0 target** |
| S3 | User-local constrained install worker, receipts and uninstall; `crates/capyctl-agent/src/engine_install/`, `crates/capyctl-agent/tests/engine_install.rs` | Tiny offline wheel/source fixture installs in a temporary home; no network/outside writes; memory limit, cancellation/crash reconciliation, partial cleanup and in-use removal refusal | Real pinned wheel and patched source install with capped kernel builds/cold JIT; **0.2.0 target, must not ship without these checks** |
| S4 | CLI/API install jobs and existing add-path handoff; `crates/capyctl-cli`, `crates/capyctl-management`, protocol capability; `crates/capyctl-management/tests/engine_install.rs` | Preview/confirm stale rejection, missing capability, disconnect queries same job, post-build registration approval and unchanged manual add semantics | Standalone plus remote-agent job reconnect, publication and upgrade/rollback; **0.2.0 target** |
| S5 | ADR 0045, bundle schema/lock and safe URL importer; `crates/capyctl-config/src/bundle.rs`, `crates/capyctl-agent/src/bundles.rs`, `crates/capyctl-agent/tests/bundles.rs` | Hostile tree/archive/URL fixtures rejected; branch resolves once; no fetch-time execution; offline locked replan; outside-only deploy refused | Real recipe import, engine install/approve/deploy and source-policy enforcement; **later, after engine installation** |
| S6 | Recipes CI index and multi-registry management; recipe `bundle.yaml`/manifests and `crates/capyctl-management/tests/registries.rs` | Deterministic index hashes, tamper/collision/rollback display, cached offline browsing, #282 evidence binding; refresh changes no deployment | Validate downloadable recipe artifacts and licence/gated-source UX; **later** |
| S7 | Shared bundle/registry/install web pages and status snapshot; `web/src`, `crates/capyctl-management/tests/status_snapshot.rs`, `web/tests/bundles.spec.ts` | API/CLI parity, authentication, stale snapshot, redaction, all confirmation boundaries and hostile text rendered inert | Browser-to-agent install, cold managed launch, role/UI restart leaves engine owned; **later** |
| S8 | Omarchy launcher/widget and thin desktop packaging; proposed `packaging/omarchy/`, `packaging/desktop/`, their fixture tests | Snapshot version compatibility/staleness, no secret launch args, restricted navigation, wrapper close never sends stop | Actual Omarchy session and desktop install/update/uninstall on supported architectures; **later** |
| S9 | Registry signing and freshness/key policy, ADR 0045 amendment, registry signature fixtures | Wrong/revoked keys, replay/expiry, key rotation and unsigned-policy behavior are explicit | Initial trust/bootstrap and rotation exercise; **later** |

S2 depends on the owner's approval of ADR 0044; S3 depends on S2; S4 depends on S3.
S5 follows S4 and #282; S6 follows S5; S7 follows S4–S6; S8 follows S7; S9 follows S6.
The 0.2.0 target for S2–S4 is a recommendation, not an existing release promise; S1 remains mandatory even if installation misses that release.
Do not advertise URL installation, a registry or four finished frontends in 0.2.0 unless their complete later gates actually land.
Affected-crate CPU tests, affected-crate clippy and formatting accompany implementation; no design-only change claims runtime verification.

---

## H. Eight owner decisions

| # | Decision | Recommended answer and reason |
|---|---|---|
| 1 | Permit engine installation despite current §1.2? | **Yes, the narrow ADR 0044 exception above.** Explicit user-local engine builds are necessary; drivers, system packages, CUDA changes and implicit installation stay excluded. |
| 2 | What enters 0.2.0? | **S1 required; S2–S4 targeted only with live checks; bundles/registry/frontends later.** This preserves the managed-model commitment and delivers installation before a distribution layer. |
| 3 | Execute existing recipe installers? | **No; translate them into closed engine specs and locks.** Scripts lack a predictable preview and their dependency resolution is not a lock; upstream build code still needs explicit consent. |
| 4 | What if build confinement or full dependency hashes are unavailable? | **Refuse managed installation and keep manual `engine add` available.** A venv and MAX_JOBS do not enforce isolation or memory bounds. |
| 5 | How is an unsigned registry trusted initially? | **Owner opts into each URL, with pinned snapshot/hash and visible unsigned status; signatures later.** Checksums alone cannot establish publisher identity. |
| 6 | Should bundles install, approve and start in one click? | **No; separate previewed install, actual-output registration/approval and deployment/activation.** Build outputs and requested host permissions are different consent boundaries. |
| 7 | How should native-only recipes appear? | **Keep `outside_capyctl` entries, evidence and incompatibility reasons, but no native launch button.** This preserves useful measurements without inventing managed capability or bypassing #262/#264. |
| 8 | How much logic belongs in desktop and Omarchy? | **Thin UI/launcher wrappers and one versioned redacted status snapshot.** Shared management semantics prevent four competing lifecycle owners; choose wrapper tooling in its packaging plan. |
