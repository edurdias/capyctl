# Status: Engine-install preview, worker and management controls — 2026-11-30 (branch `feat/engine-install-spec`)

The owner approved the narrow user-local engine-installation and selected-engine kernel/JIT exception in [ADR 0044](../design/adr/0044-engine-installation.md), amending SPEC §§1.2, 4.2, 14 and 15.1–15.3. Installation, registration-and-approval, and deployment remain separately confirmed. Standard mode is the default; fully locked offline sandboxed strict mode is optional. Persisted registration/launch build settings in ADR 0014 A28 are not implemented and must be reconciled with A27's reserve-aware startup limits first. Custom-engine gates remain unchanged.

S2 adds the closed declarative engine-spec parser and read-only preview: exact declared versions and source commits, verified patch inputs, standard/strict mode distinctions, honest unknown hash/download coverage and explicit network/resource-limit warnings. Parsing and preview do not execute an installer, package import, version check or build metadata hook. S3 adds the separately confirmed host-local worker. S4 exposes durable jobs through the CLI and authenticated management API, negotiates `engine_install_v1`, supplies real store usage to uninstall and attaches receipt provenance during explicit registration. These protocol and durable-state changes target the minor release **0.3.0**, never a 0.2.x patch; patches must come from the 0.2 release branch rather than this feature-bearing main.

T56 covers hostile-input rejection, supplied-hash mismatches versus missing hashes, complete strict locks, preview disclosure and no execution or input mutation. T57 covers tiny offline wheel and patched-source builds, stale confirmation, clean environments, bounded redacted logs, deadlines, cancellation, crash reconciliation, duplicate requests, in-use uninstall and no-follow cleanup. Tests that require unavailable delegated resource controls name their skip reason. CPU and Fake-engine tests are not qualification.

T58 covers host-bound retained previews, stale confirmation, bounded input/result transfer, reconnect without duplicate builds, cancellation, explicit registration handoff, optional receipt provenance, real store usage, durable uninstall fencing, ledger admission/settlement, paged receipts, named capability refusal and text/JSON commands.

Three prerequisite-dependent tests remain ignored: `delegated_scope_has_enforced_limits_when_available`, `cgroup_oom_stops_only_the_install_worker`, and `strict_scope_denies_network_and_outside_writes`. They require delegated cgroup controls and, for strict execution, offline confinement. That enforcement path has never run; ignored entries are not successful tests. CPU and Fake-engine tests are not qualification.

S3 binds confirmation to one operation and its concrete destination, including the private HOME and locale shown in preview. It remeasures host facts before a new installation; reconnect inspects the existing operation before freshness checks and never rebuilds. Final metadata must retain every declared build-package version, and local wheel metadata must match its declaration. Receipts distinguish supplied hashes, observed hashes and unknown provenance, retain head-and-tail diagnostics with explicit truncation, and publish completion only after successful inspection.

Delegated resource controls enforce memory, swap, CPU and process ceilings when available, including owned-scope termination. Standard mode otherwise retains bounded parallelism and warns that memory is not capped and processes escaping the process group cannot be tracked. Strict mode requires its resource controls and offline filesystem/network confinement. Host tool directories must be present and protected from group or other writes, and reachable in strict mode. Orphaned directories remain uncertain, inspectable and untouched without blocking unrelated installs. Uninstall has its own fresh file preview and refuses charged, uncertain, profile, process or retained-deployment use.

Two closed fields make source recipes practical: `source.submodules` explicitly pins every nested source path, and `install.only_binary` controls dependency installer policy without replacing a selected source build. Requirements extraction and tool availability remain author responsibilities; the existing Python field already requires an exact patch version. Tool directories are explicit host facts rather than inherited build configuration. Source-built engines install only the validated local wheel; standard runtime dependencies still resolve through the previewed indexes.

Downloads require successful HTTP status and distinguish redirects from mismatched bytes. Canonical HTTPS origins reject ambiguous characters and default to public addresses, with explicit host mirror exceptions; local Git file transport is limited to staged bundles and fetched objects are checked. Cancellation and owned-process exit waits are bounded, and disk monitoring no longer walks the installation on the asynchronous monitor thread.

S4 commands preview and confirm installation, inspect or cancel the same durable operation, list jobs and receipts, and separately preview and confirm uninstall. Inputs cross the management boundary as bounded digest-verified chunks. A disconnected reply never starts another build. Success prints the exact registration command and existing approval requirements without registering or approving anything. Receipt identity accompanies, never replaces, the measured registration fingerprint; manual registration is unchanged.

Retained installation and removal previews print a complete `sha256:…`
confirmation digest, accepted verbatim by `--confirm` and the management API.
The bare 64-character lowercase hash is also accepted. An explicit local
`--preview` without `--host` is read-only and cannot be confirmed; omit
`--preview` to retain a confirmable host plan. Missing or malformed confirmation
reports `confirmation_required`; an unknown or changed plan reports
`confirmation_stale`. Neither starts a new build.
A cancelled preview that never created an installation has nothing to uninstall
and reports `operation_not_found`.

Failed-job status includes the recorded command phase, program name and exit
code or signal, without arguments or environment values. It names the job's
log on the executing host and returns a redacted tail of at most 64 KiB in text
and JSON output. Log reads use the engine-log export's bounds and redaction,
and refuse replaced links. Missing or unreadable logs are reported separately
without hiding the job's outcome. Earlier jobs can lack command metadata.

Build admission adds a separate owner to the real host resource ledger, using server-received fresh host observations, the host's selected memory policy and existing deployment commitments. It never evicts models or stacks a second host build charge behind an uncertain operation. A status watchdog reconciles the same operation after disconnect or role restart. A never-started operation is abandoned under the host start lock before its charge is released, so a delayed start cannot run after settlement. A confirmation typo neither consumes consent nor releases another request's reservation. Standard-mode fallback still cannot enforce a memory overrun.

Uninstall checks real retained bindings and process usage, serializes with local registration and fences new store bindings while deletion is outstanding. Definitive host refusals release the fence only after digest-bound host reconciliation prevents a delayed confirmation from deleting the retained installation. Lost replies and partial deletion retain it. A fenced host may reconnect for reconciliation without granting placement authority; publication can retry after the fence is cleared. Preview and confirmation verify the receipt manifest and bounded path/size/symlink metadata on the blocking pool, not a new hash of every installed byte. Traversal and deletion have explicit entry, size and five-second bounds.

The ledger covers build memory and planned/retained receipt-owned disk bytes. Transient staging is bounded to 256 MiB and 8192 entries. Orphan transfers/results and unused preview payloads expire after 24 hours; unused previews are abandoned under the start lock before expiry, and charged or uncertain jobs keep their inputs. Durable consent, abandonment and removal records remain outside the transient quota, with their bytes reported and counted against observed filesystem headroom. Full receipts remain host-local; the API returns identified receipt summaries and transfers large previews as bounded digest-verified result chunks.

Live qualification must still prove real pinned-wheel and patched-source installs, pinned submodules and binary-only dependencies, actual interpreter/tool prerequisites, complete provenance and output inspection, enforced limits and warned fallback, and bounded cold JIT. S4 additionally needs standalone and server-plus-host lost-response/reconnect checks, cancellation with verified charge release, separate registration approval/publication, in-use uninstall, and side-by-side upgrade/rollback. CPU fixtures are not engine qualification.

Under SPEC §15.3 and ADR 0044, same-user standard build code can forge both the
outside completion record and receipt/preview records. These records establish
continuity, not authenticity. Existing pip-report, build-writable-input,
observed-only hash and canonical-path-only uninstall alias limits still apply.

Follow-ups remain: reconcile startup policy migration with an unsettled install
charge, so recovery does not require a role that cannot start; move remaining
short synchronous accounting, cleanup, report/metadata/status reads and orphan
waits off asynchronous workers; qualify real engine probes that may mutate the
installed tree; add seccomp hardening; and enforce the registry/bundle source,
unsigned-trust and consent gate before ADR 0045 integration. The live rows owed
also include registration of a real multi-GB environment and a real engine whose
version/probe may write caches or lock files into its tree. No timing measurement
or live qualification is claimed.

The owner permits merging this feature into `main` for 0.3.0 after review and
tests; publishing 0.3.0 still waits for an actual GPU engine installation.
Later 0.2.x patches use `release/0.2`. Startup retains 0.2.1's controller
ownership before installation reconciliation and generated-policy migration.
Read-only preflight uses the shared store compatibility rule: released schema
66 needs the append-only installer migration 67, while a 0.2.x binary refuses
schema 67 as newer.
The workspace version remains 0.2.1 here to avoid changing fleet version-skew
admission and publishing install snippets for an unavailable development tag.
A source build's version text alone therefore does not establish store
compatibility. Before starting it, run `capyctl preflight --state-dir DIRECTORY
--role standalone --json` (or `--role server`) and read `binary.store_max`:
66 for published 0.2.1, 67 with this feature. Back up stopped state first;
after migration, rollback requires that backup, not just the old binary.

Role shutdown cancels and joins installation resume/watch tasks. Tasks waiting
for the coordinator lock give up; ledger transactions that have begun finish
before controller ownership is released. Stopping inspection sends no build-cancel
request and does not clear an unsettled charge. Stopping the host or standalone
process can interrupt its local build; restart reconciles the retained charge.

Strict interpreter artifacts currently require an uncompressed tar archive
without links. Usual compressed standalone-interpreter distributions cannot
be supplied directly; repacking and hosting a matching artifact is necessary.
Compressed-archive support with the existing expansion limits and a ratio bound,
or exact preparation guidance, remains a follow-up before the 0.3.0 release.
The first live full-install attempt must use standard mode; strict mode's
confinement probe is not a full interpreter installation.

Registration uses the installation role's user and actual home/data environment,
configuration and state directory, not an invocation with another user's
defaults. One complete output read runs under the engines-file lock within the
180-second total add budget and polls cancellation. Other registration/uninstall
changes wait for that lock; multi-GB outputs incur proportional full-read cost.
Status withholds the handoff and reports `completion_record_unavailable` when
completion evidence is missing or invalid. Timeout and cancellation use
`registration_verification_timeout` and `registration_verification_cancelled`.
These outcomes do not authorize reconstructing evidence or automatically rebuilding.

# Release note: Engines

- **Prepare engines through confirmed durable jobs.** Preview with `engine install --file`, confirm its digest, inspect or cancel the operation, list receipts with `engine installs`, and preview removal with `engine uninstall`. Authenticated management resources use the same semantics. Standard mode is explicitly not a sandbox; strict mode requires additional confinement. Successful installation prints a separate registration command and grants no approvals.
- **Declare pinned source submodules and binary-only dependency policy in 0.3.0.** Nested source commits and installer policy are closed inputs, not recipe script hooks. Source fetches require Git 2.37 or newer from host tool directories checked to be root- or current-UID-owned and not group- or other-writable, not downloaded tool payloads. These checks do not protect user-owned tools against same-user standard builds. The confirmed installation checks Git before network contact or staging; some LTS distributions ship older Git, so check the actual version. Read-only preview remains non-executing. These changes do not establish live qualification.
- **Remarks before trying installation.** Nothing downloads or runs until the owner explicitly confirms the retained preview's digest and installation name; `--yes` still needs that digest. CapyCTL fetches declared packages, resolved dependencies, pinned source/submodules and selected interpreter/tool artifacts from the declared HTTPS origins. In standard mode, upstream code can also fetch from anywhere and access the host user's files and CapyCTL's own role credentials: a virtual environment is not a sandbox. Package indexes are address-screened before use, but pip's later DNS, redirects and index links are not pinned to those checked addresses. Hashes do not make a publisher trustworthy. Strict mode refuses incomplete locks or unavailable confinement instead of falling back. Missing tools, Python, drivers or CUDA prerequisites need separate attention; CapyCTL never installs system packages or changes drivers or CUDA.
- **Keep the operation ID after a lost response.** Inspect or cancel that same job rather than previewing another build. A completed installation is still unregistered, unapproved and unqualified. Registration uses the role's state-directory engine files and keeps every release refusal, including TensorRT-LLM's unavailability. Existing engines and approvals are not changed; upgrades need a separate installation and registration.
- **Qualification remains owed.** Actual engine installation on a GPU machine has never been run. The delegated-control tests and the real installation, cold-JIT, reconnect, cancellation, registration, uninstall and upgrade/rollback rows remain required before qualification. CPU and Fake-engine tests are not qualification.
- **TensorRT-LLM is not offered.** Installation refuses `engine_unavailable_in_release:tensorrt_llm` before producing a preview or downloading engine inputs, through the same release gate as registration and launch.
- **Compilation has a deadline, not always a memory cap.** The installer has a wall-clock deadline of at most one hour. Memory is capped only with delegated resource controls; otherwise parallelism is limited to two jobs and the build can exhaust host memory. The enforcement tests are ignored and that path has never run. Installation admission refuses while a deployment on that host is initializing. A model start is not held back by a running installer: do not start a model during installation on a small machine or run cold builds together on one memory pool.
- **Status before confirmation closes that preview.** Inspecting or cancelling an operation that has never started durably abandons it. Request a new preview and confirmation if installation is still intended.
- **Back up stopped state before upgrading.** A source build's version text alone does not establish store compatibility. Before starting it, run `capyctl preflight --state-dir DIRECTORY --role standalone --json` (or `--role server`) and read `binary.store_max`: 66 for published 0.2.1, 67 for engine-installation builds. After migration, rollback requires the pre-upgrade backup, not just the old binary. Development stores from older installer rebases are not released upgrade inputs; discard them rather than editing schema stamps.
