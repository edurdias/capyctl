# ADR 0047 — A held start for a supervised standalone role

**Status:** Proposed (owner approval required; next minor release).
**Amends if accepted:** SPEC §§6.3–6.5, 13.2–13.3; ADR 0011 (recovery remains subordinate to boot authorization).
**Related:** [Issue 362](https://github.com/edurdias/capyctl/issues/362), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0048](0048-start-admission-query.md); ADR 0044 on `feat/engine-install-spec` (installation jobs), ADR 0046 on `feat/desktop-status` (desktop grants).

## Context

A user who runs the standalone role under a supervising process needs to inspect retained work and re-verify engine code before allowing execution. I propose an optional execution boundary, not a change to normal reboot recovery.

Deleting current registrations is not that boundary. Accepted deployments keep frozen profiles; `engine_bindings.rs:570–605` reconstructs them, and `installation_gate.rs:548–558` permits retained execution without a matching current installation wrapper. Replacing a same-name profile does not replace the retained executable. Invalid registration documents can still refuse startup; a hold is not permission to ignore invalid configuration.

The governing requirements remain [SPEC §§5–7 and 13](../../SPEC.md): recover ownership before dispatch, do not confuse liveness with readiness, and retain uncertain charges until verified cleanup. This proposal changes permission to begin effects, not the meaning of ownership, readiness or a successful Stop.

## Decision

### 1. Request the hold on every process start

I propose `capyctl start standalone --hold-startup`, default off. There is no persisted role setting or environment-variable equivalent in this release. The supervisor keeps the intent in its own service command and **passes the flag on every start**, including automatic restart after a crash. Every invocation with the flag begins held, even if the previous process had authorized execution. A restart without it has ordinary recovery behavior; CapyCTL cannot infer a supervisor's omitted intent.

Install the hold before role composition can invoke an installation, not merely before the scheduler starts. Acquire normal ownership, recover SQLite, initialize the coordinator session and reconstruct records and accounting. Configuration validation, CapyCTL runtime-file preparation and normal private-state writes remain allowed: this is not a non-writing preflight. Installation objects that require an executable version probe must remain data-only/unverified until authorization; missing facts must not be filled by running `--version` during startup.

The startup inventory call (`crates/capyctl-cli/src/roles.rs:2184–2202`) and later hardware observations may run only through trusted CapyCTL/system observation code that does not load an engine installation. Any collector using an installation interpreter or importing its packages must wait too. Publish unavailable facts honestly until authorized collection can establish them; recovering a saved binding is not permission to execute an inventory helper from that binding.

The hold uses a distinct boot-authority state, not the scheduler's uncertainty/initializing bit. Check it immediately before each effect and dispatch opening, including after asynchronous waits. Hold no database transaction across a wait. Original operation deadlines keep running: expired work settles normally and cannot launch late after release.

### 2. Scope: the embedded standalone host only

This first version fences the standalone role's complete embedded host, including all local GPUs, engines, cache helpers and installation jobs. Reject `--hold-startup` for server and host roles with `hold_scope_unsupported`; do not silently ignore it. It does not fence another CapyCTL installation or a separate server-plus-hosts installation. A standalone role cannot authorize remote group members through this feature.

I choose this scope because a local flag cannot safely fence remote members already executing under another controller. SPEC §11 requires every group member to retain its own ownership and accounting. A later host-role equivalent would require a negotiated capability, a fresh host boot/hold identity in Connect and status, server-side placement exclusion, and authorization binding every member's current boot and execution snapshot. The server would have to know each member's held state before prepare/launch/restore, digest or materialization, reject an older host lacking the capability, and recheck after reconnect. A server-only switch would not meet that contract. Existing group behavior outside standalone is unchanged, not claimed safe under this hold.

### 3. Effects covered, including work accepted while held

This inventory names the existing paths in the 0.2.0 source; paths below `crates/` are repository-relative. Every entry is subject to the same gate, not a collection of optional scheduler checks.

| Path and source | Behavior while held |
|---|---|
| Planned Initialize adopted from an earlier session (`capyctl-store/src/ordinary_lifecycle/worker.rs:144–208,773–808`); explicit Start, deploy activation, revision replacement and preinitialization (`capyctl-controller/src/coordinator/scheduler.rs:713–728`) | Recover intent and deadlines, but do not prepare an executable runtime, initialize or activate. A new effectful command refuses `startup_held` before creating an activation operation; configuration-only acceptance remains possible. |
| Completed Ready/Parked and interrupted local adoption (`capyctl-store/src/ordinary_lifecycle/local_recovery.rs`; `capyctl-controller/src/coordinator/local_adoption.rs`, `local_readiness.rs`) | Adopt ownership records for observation and cleanup, never replay Initialize. Defer reconstruction that executes installation code, model/canary/listener readiness probes and reopening dispatch. Uncertain launches remain charged. |
| Deep Restore, host-backed wake and restart-parked respawn (`capyctl-adapters/src/vllm/adapter.rs:189–227`, `sglang/adapter.rs:473–487`, `vllm/initialize.rs:189–210,279–284`) | No restore/import, engine spawn or new LMCache helper spawn. Restart-only wake is execution too. |
| LMCache retirement and automatic relaunch (`capyctl-controller/src/coordinator/scheduler.rs:184–199,509–524`; `capyctl-store/src/ordinary_lifecycle/lmcache.rs`) | Required retirement/Stop and verified settlement may continue. The retained relaunch marker waits; no relaunch without authorization, even where `recovery: reconcile` is not required. |
| Inference wake, cold activation, request-held restart reconciliation, switching and victim selection (`capyctl-controller/src/coordinator_port.rs:694–790`; `capyctl-store/src/ordinary_lifecycle/switching.rs`) | Refuse before queueing activation, clearing an operator Stop, or evicting another deployment. No request path can release the gate. |
| Reconciliation, failed-launch recovery and policy/timer work (`capyctl-controller/src/coordinator/native_failure.rs:550–605`, `scheduler.rs:674–728`; SPEC §6.5) | No scheduled start, preinitialize, automatic Park/Restore, replacement, reload or import. Idle Stop and required safety cleanup may proceed using trusted controller code; do not call an engine parking hook merely because it normally saves memory. |
| Registration/version/security checks (`capyctl-cli/src/roles.rs:1056–1060,1119–1123,1487–1492`; `capyctl-controller/src/installation_gate.rs`) | Data-only reads are allowed. Defer executable probes, imports, canaries, custom-program checks and registration approval that runs code. Updating a registration never authorizes its code. |
| Source planning, pinning, downloading, sizing and digest jobs (`capyctl-agent/src/sources.rs:510–620,988–1142`; management `check.rs:181–253`) | Hold new network fetches, checkpoint scans/hashing and materialization, including work requested by a draft fit check. Existing recorded digests and sizes may be read. I count these as effects: they spend disk, memory, bandwidth and possibly credentials, even without engine imports. Hashing the small, already loaded status/authorization document is allowed; it never scans an installation to discover new facts. |
| Engine installation if ADR 0044 lands, including confirmed but not started jobs, worker retries, downloads, version checks and build stages | Boot authorization is an additional prerequisite, not a replacement for plan-digest confirmation. Recover receipts/worker ownership and cancel or inspect safely. Do not start, resume or replay a worker. A new installation plan or operation requires a new boot snapshot authorization and its normal installation confirmation. |
| Kernel compilation/JIT (`capyctl-adapters/src/kernel_builds.rs:1–9`; engine Initialize paths) | No new build/prewarm command or engine start that can trigger compilation. Kernel compilation is code execution, not harmless preparation; compiler helpers remain owned through verified exit. |
| Group adoption/recovery and member prepare/launch/restore (`capyctl-controller/src/coordinator/native_failure.rs`; SPEC §11) | Not a remote escape hatch: unsupported in the held standalone scope. A future distributed fence must guard every member before sending work, not only its head. |

The contract is **no new unauthorized effects initiated by this role**, not suspension of arbitrary operating-system processes. A surviving engine or installer may already be running code, finishing requests, downloading or compiling when the new role takes ownership. The hold neither freezes it nor invents a safe replay point. Status identifies such in-flight survivors; inspection/cancellation/owned termination remains possible. The supervisor must stop and verify them if it requires a machine with no continuing engine activity.

### 4. What remains available

Status, listing, configuration/receipt reads, data-only validation and configuration acceptance remain available. A check with a code-running or source-fetching component must report that component held rather than bypass the gate. The admission query in ADR 0048 can read the held state without releasing it.

Administrative Stop, cancellation, revocation, drain and verified cleanup **must still run** (SPEC §§6.3, 7.3, 13.2). Use recorded process identities and trusted controller termination, not installation imports or arbitrary cleanup hooks. Observe exits, settle accepted requests, expire deadlines and account resources. Cleanup that cannot be verified stays pending and charged. A port disappearing, a stale lease or an unresponsive process is not proof of release. The hold alone does not kill survivors, remove storage, discard bindings or reset an operator Stop. It keeps their new dispatch closed.

### 5. Authorize one exact role snapshot, as administrator

I choose **all effects in one displayed immutable role snapshot**, not named profiles or deployments. The scope includes retained deployments, current installation probe identities, source jobs and any installation operation awaiting execution. Profile/deployment selectors could miss shared helpers or approve a different frozen executable with the same name. The owner either verifies the complete displayed scope or keeps this small standalone installation held; selective authorization is not part of this proposal.

Proposed interfaces:

```text
capyctl status standalone --json
capyctl authorize startup --all --boot BOOT --snapshot SHA256
capyctl hold startup --boot BOOT
GET  /management/v1/startup
POST /management/v1/startup/authorize
POST /management/v1/startup/hold
```

The authorize body requires `boot_id`, `snapshot_digest` and `scope: all`. The snapshot binds the boot/session, authorization generation, each host/engine/line/executable, frozen profile/build/security/custom scope, deployment ID/revision/binding, source identity and installation operation/plan identity. Show current-registration `match`, `missing` or `mismatch` beside retained identities. `--all` explicitly includes displayed missing/mismatched retained identities; it never substitutes the current same-name profile. A registered label is not proof of installation bytes. The supervisor must verify the actual code through its own trusted means; the hold does not manufacture that verification.

Reject a stale boot, generation or snapshot with HTTP 409 `startup_authorization_stale`. Authorizing affects only the frozen entries, not future profiles, revisions, installation operations or changed execution inputs. An unrelated new entry stays held without revoking already authorized entries. Releasing a snapshot does not itself Start a stopped model or undo suspension. Existing valid retained intent can proceed only after normal admission, installation-drift, readiness and deadline checks. A changed identity requires a new displayed snapshot and approval.

Only the management administrator credential may authorize or re-hold, through the existing authenticated management boundary (SPEC §13.3). Require the management-credential principal explicitly: inference credentials, inference headers/endpoints, browser sessions and **desktop grants of any scope** cannot authorize, mint this authority or delegate it. A local caller must still supply the administrator credential; loopback or service-user access alone is not authentication. Do not add startup authorization to ordinary desktop lifecycle permissions.

Record successful authorize/re-hold decisions in the management audit journal before acknowledging: principal identity, boot/session, authorization generation, snapshot digest, selected nonsecret IDs, timestamp and request identity. Exact retries keep their receipt. Audit rows do not restore grants after a restart. Grants live only in memory for this boot; an audit-write failure cannot release execution. This is a new journal event contract for the minor release, not a patch change.

Re-hold is supported without restart. Atomically close the effect/dispatch gate, advance its authorization generation and invalidate grants so queued tasks cannot use an earlier approval. New effects are forbidden from that point; already initiated effects and accepted inference are not retroactively cancelled. Report `holding` until gate entrants settle, then `held`, with survivors/in-flight effects still visible. A response must not claim all code has stopped. Stop/cancel is separate; reauthorization uses a fresh snapshot and rechecks all ordinary preconditions.

### 6. Status and inference

Text and JSON expose `boot_id`, session, hold requested, authorization generation, `held|holding|authorized` state, snapshot digest, and held/authorized entries. Each waiting effect names its deployment/revision/binding or job, execution identity, intended action, registration match, `startup_held`, original deadline/expiry and required administrator action. Show ongoing survivors and pending cleanup separately from effects waiting for approval. Never show secret-bearing argv, environment or credentials.

Authenticate inference normally, then return **HTTP 409, code `startup_held`, `retryable: false`** for an unauthorized target before queueing, wake, eviction or mutation. It needs an administrator's action, not an automatic retry. Authentication failures remain 401/403. The hold takes precedence over inactive activation diagnostics for that target; after authorization, ordinary operator-stop and explicit-activation refusals still apply. No special inference header, model alias, endpoint (chat, embeddings, decisions or extraction), or desktop grant can authorize. Surviving dispatch is not reopened merely because its engine is healthy.

## What the operator sees

**Illustrative proposed commands and output; not available in 0.2.0:**

```text
$ capyctl start standalone --hold-startup
Standalone started held. Boot: boot-7. No new engine or source work is authorized.
$ capyctl status standalone
Startup: held (boot-7)
chat revision 3: restore waiting; startup_held; current registration missing
install job-2: build waiting; startup_held; normal confirmation still required
1 surviving engine remains charged; new requests are closed.
Snapshot: sha256:abcd…
$ capyctl authorize startup --all --boot boot-7 --snapshot sha256:abcd…
Displayed snapshot authorized for this boot. Normal checks still apply.
$ capyctl hold startup --boot boot-7
New effects and requests closed. Already accepted work may still finish.
```

The supervisor can leave the role held forever. Models staying down in that case is its choice, not a timeout that CapyCTL may bypass.

## Consequences and verification

Default recovery is unchanged without the flag. The feature is deliberately standalone-only and cannot claim protection against someone controlling the service UID, administrator credential, binaries or configuration. Installation code is not sandboxed by a hold. Administrative trust is narrower here than ordinary browser-session execution approval in ADR 0040; that is intentional.

New management routes, status fields and journal events belong in the **next minor release**, under ADR 0017 §2. New clients must treat absent support/404 as unsupported, never as successful authorization; supervisors must require a supporting binary and verify the reported held boot before trusting it. No new host wire command is needed for the embedded scope. Old clients continue ordinary operation when the hold is off; while held, unsupported effectful actions fail closed. A downgrade cannot preserve this guarantee and must not be used by a supervising launcher that requires it.

Implementation acceptance must tag tests T08/T24/T30 (retained starts, Stop, deadlines, re-hold races and crash/restart), T14/T16 (accounting and unknown cleanup), T15 (wake/LMCache), T21/T23 (all inference APIs and denied principals), and T18 (unsupported remote scope). Include executable-probe, source, installer and JIT sentinels that must not run before authorization. Recheck every row in the effect inventory, including work accepted while held and identity changes after awaits. CPU and Fake-engine tests are not qualification; native lifecycle qualification remains required after implementation. This design PR implements and qualifies nothing.

## Alternatives considered

- **Empty/replaced registration files:** frozen bindings remain authoritative for retained work. File deletion is neither Stop nor execution revocation.
- **A maintenance mode that also stops serving:** conflates authorization with drain/termination and can hide uncertain ownership. This hold blocks new dispatch without killing a surviving process; explicit Stop remains available.
- **Persist the hold or persist grants:** a stored hold can unexpectedly disable later ordinary starts; stored grants can silently carry old trust across a crash. The supervisor already owns restart intent and must pass the flag every time.
- **A role setting as well as a flag:** two sources and override rules obscure the per-boot contract. One required service argument is sufficient.
- **Named-profile/deployment authorization:** names are mutable and do not cover shared or installation-only effects. One exact snapshot is simpler to audit, at the cost of selective startup.
- **Hold only scheduler Initialize:** misses startup probes, restore, LMCache, source jobs and dispatch re-proof. A single final effect gate must cover the whole inventory.

## Owner approval questions

1. Approve standalone-only scope and mandatory supervisor reapplication of the flag on every restart?
2. Approve whole-snapshot rather than selective authorization, including explicitly displayed missing/mismatched retained profiles?
3. Approve management-credential-only release/re-hold, with no browser-session or desktop-grant delegation?
4. Approve holding downloads/hashing as well as executable work, and the stated limit that surviving processes are not frozen?
