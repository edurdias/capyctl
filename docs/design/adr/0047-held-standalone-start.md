# ADR 0047 — Held starts and explicit resume across roles

**Status:** Proposed (revised to the owner's direction, 2026-12-03; next minor release).
**Amends if accepted:** SPEC §§6.3–6.5, 11, 13.1–13.3; ADR 0011 (recovery waits while held), ADR 0017 (`held_start_v1`).
**Related:** [Issue 362](https://github.com/edurdias/capyctl/issues/362), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0040](0040-web-ui.md), [ADR 0048](0048-start-admission-query.md); ADR 0044 on `feat/engine-install-spec` (installation jobs), ADR 0046 on `feat/desktop-status` (desktop grants).

## Context

A user who runs the standalone role under a supervising process needs to inspect retained work and re-verify engine code before allowing execution. The same need applies to a server with separate hosts. I propose a simple instruction: **start held; do not resume by yourself**.

Empty registration files are not a fence. Accepted deployments retain frozen profiles (`crates/capyctl-controller/src/engine_bindings.rs:570–605`); missing current registrations do not prohibit their execution (`installation_gate.rs:548–558`). Replacing a same-name profile does not replace that frozen executable. Invalid configuration still refuses startup.

The governing requirements remain [SPEC §§5–7, 11 and 13](../../SPEC.md): reconcile ownership before dispatch, reserve every group member, distinguish liveness from readiness, and retain uncertain charges until verified cleanup. A hold changes permission to begin work, not ownership or the meaning of a successful Stop.

## Decision

### 1. One start option, one resume command

Support `capyctl start standalone|server|host --hold`, default off. There is no persisted hold setting or remembered resume permission. A supervisor **passes `--hold` on every start of each role it wants held**, including crash restarts. Every such invocation starts held, even if the previous process resumed. Omitting it restores ordinary recovery; CapyCTL cannot recover an intention the launcher omitted.

`capyctl resume` releases everything waiting in its target role's scope. It takes no profile/deployment selector or required boot token. A supervisor may supply `--snapshot <fingerprint>` from status; a changed snapshot refuses the whole request with HTTP 409 `resume_snapshot_changed`, before releasing anything. Without that option, the caller approves the complete current scope at acceptance. Both forms are all-or-nothing approval, not permanent per-profile grants. Once resumed, ordinary future work is allowed under normal policy; a changed profile does not silently re-hold the role.

I do not include `capyctl hold` in the first version. Restarting with `--hold` is the way to establish another hold. A distributed re-hold would need acknowledgements, races with already-sent work and a separate completion meaning; it is not a cheap synonym for closing a local boolean. Omitting it keeps the promised interface and safety boundary small.

Install the hold before role composition can run any engine installation or source job, not just before scheduling. Acquire normal ownership, recover SQLite/journals and reconstruct records/accounting. Data-only configuration validation, private-state writes and CapyCTL runtime-file preparation remain allowed: this is not a non-writing preflight. Defer installation `--version`, imports and code-running checks. Hardware inventory/reporting uses trusted CapyCTL/system observation code only; any collector using an installation interpreter or its packages waits too (`crates/capyctl-cli/src/roles.rs:2184–2202`). Missing facts stay unavailable until safely collected.

Use a distinct per-role held gate, not the uncertainty/initializing bit. Check immediately before every effect and dispatch opening, including after asynchronous waits and before replay/retry. Original operation deadlines keep running; expired work settles, never launches late merely because Resume arrived.

### 2. What each role holds

| Role started with `--hold` | Scope and release |
|---|---|
| **Standalone** | Its controller and embedded host recover together, but start no new engine, source or installation work and open no inference dispatch. Local `capyctl resume`, or Resume in its signed-in web UI, releases that whole scope. |
| **Server** | Accept host connections, inventory, retained-effect reports and cleanup evidence, but dispatch no new effectful work to any host and open no inference dispatch. `capyctl resume` at the server releases its own hold and requests authenticated resume of held hosts in the accepted scope. |
| **Host** | Reconnect and report inventory, ownership, held state and retained effects, but launch, wake, restore, probe models, build, install, download or hash nothing new; keep local ingress closed to new requests. Resume either through its server or through its local administrative endpoint; whichever valid request arrives first releases this boot's hold. |

A server's hold is **not** a claim that every machine is held. A host started without `--hold`, or an older host without support, may finish previously accepted work. Status must name connected hosts as `held`, `unheld` or `hold_unsupported`, with unknown/offline state separate. It must explicitly warn which connected hosts are not holding. For a no-new-work guarantee on every machine, the supervisor must start every participating host held as well as the server.

I allow local host Resume and server-driven Resume because either local administration or the enrolled controller already controls execution as that host's service user. Neither is a weaker inference/desktop identity. Local Resume cannot clear a server's hold or reopen its router; server Resume cannot override a host's new held boot with an old request. Resume never undoes an operator Stop or explicit-activation policy, and does not start every catalog model: it releases pending valid intent and ordinary future policy work.

### 3. Distributed state, scope and acknowledgement

Negotiate the additive capability **`held_start_v1`** under ADR 0017 before any new host control. A supporting host reports its fresh role-boot ID, held state, hold-state revision and pending-effect fingerprint on Connect and subsequent changes, alongside retained ownership. The server acknowledges support. New authenticated resume control binds the enrolled controller identity and current server boot/session, host identity, current host boot, hold revision, request ID and deadline; it is not a Launch command or a general execution credential.

At the server, the scope of Resume is its current waiting work plus all known held host boots. Capture that scope at acceptance, even without the optional fingerprint. Send Resume to each connected supporting host and await acknowledgement before treating that host as unheld. A lost reply is reconciled by the same request ID and current boot report, never by assuming success. An offline known boot can remain pending and receive the same request on reconnect; a different boot is excluded and needs another explicit Resume. Newly enrolled or newly restarted held hosts are not released by an earlier Resume.

All-or-nothing describes **approval of the complete accepted scope**, not an impossible cross-host atomic effect. The receipt lists acknowledged, pending and changed-boot hosts; it must not report “everything resumed” while a host is still held. Acknowledged unheld hosts may proceed once the server's own hold is released; a group still requires every member unheld. There is no selective approve-half request. Stop and cleanup remain possible while acknowledgements are outstanding.

Status fingerprints bind the role boot, held-state revision, waiting deployment/revision/binding and intended actions, frozen execution identities, pending source/installation operation identities, and participating hosts' current boots, held states and effect fingerprints. Show registration `match|missing|mismatch`; do not replace a retained executable with a current same-name registration. Exclude timestamps and observation-only counters so routine status refresh does not invalidate an unchanged list.

For `resume --snapshot`, compare under the local acceptance lock before changing the local gate or sending remote controls. A server also obtains a data-only conditional-prepare acknowledgement from every scoped host for its boot/revision/effect fingerprint; any stale, unavailable or changed participant refuses the request without release. Each prepared host seals that held list until commit, cancellation or the bounded prepare deadline; it defers new activation/configuration acceptance that would add or replace entries. Stop and safety cleanup never wait: a list change invalidates preparation. The server seals its own scope and rechecks the reported participant revisions at approval, without keeping a database transaction open across waits. Once every participant matches, audit one complete approval and send idempotent commit-resume controls for that prepared request. An invalidated or expired preparation cannot be committed. After approval, a host refusal or lost acknowledgement remains explicitly failed/pending, not a claim of cluster rollback or permission to replay model work. This compares the status view and each host's prepared list, not simultaneous physical observations. After a server restarts with `--hold`, observe old receipts but resend no pending resume control until a new explicit Resume; after a host restarts held, its new boot cannot consume the old preparation. Without `--snapshot`, approve each host's current waiting scope without this exact-list preparation. This extra check is optional protection for supervisors, not the default operator ceremony.

A held host is excluded from placement and retained dispatch, and status lists its waiting effects as held. If it restarts held while the server is unheld, close its routes immediately on the authenticated boot report; do not re-dispatch retained deployments until explicit Resume and ordinary reconciliation/readiness pass. A stale in-flight control is also stopped by the host gate. Inference can use another already-ready unheld instance, otherwise returns `startup_held`.

Before group prepare, reservation-driven activation, member launch/restore or automatic recovery, the server must establish that **every required member is unheld**. A held member blocks the group with `startup_held` and named host IDs; do not launch the remaining ranks or evict their incumbents. Recheck before each send and at each host. If a member restarts held after some effects began, close group dispatch and use ordinary owned cleanup/accounting; do not claim cross-host rollback or release unseen workers (SPEC §11).

### 4. Effect inventory

The existing paths below are relative to `crates/` in 0.2.0. The server prevents sending new work; the standalone/host executor prevents performing it. Neither boundary substitutes for the other.

| Path and source | While held |
|---|---|
| Adopted planned Initialize (`capyctl-store/src/ordinary_lifecycle/worker.rs:144–208,773–808`); explicit Start, deploy activation, revision replacement, preinitialization (`capyctl-controller/src/coordinator/scheduler.rs:713–728`) | Recover intent/deadlines, but do not prepare executable runtimes or activate. New effectful commands refuse `startup_held` before creating activation work; data-only configuration acceptance is allowed. |
| Completed Ready/Parked and interrupted adoption (`capyctl-store/src/ordinary_lifecycle/local_recovery.rs`; controller `coordinator/local_adoption.rs`, `local_readiness.rs`, `remote_execution.rs`) | Recover owned handles and charges, never replay Initialize. Defer code-running reconstruction, model/canary/listener probes and reopening dispatch, on local and remote paths. |
| Deep Restore, host-backed wake, restart-parked respawn (adapter `vllm/adapter.rs:189–227`, `sglang/adapter.rs:473–487`, `vllm/initialize.rs:189–210,279–284`) | No restore/import, engine spawn or new LMCache helper. A restart-only wake is execution too. |
| LMCache retirement/relaunch (controller `coordinator/scheduler.rs:184–199,509–524`; store `ordinary_lifecycle/lmcache.rs`) | Required Stop/retirement may settle; the relaunch marker waits, including paths not requiring `recovery: reconcile`. |
| Inference activation, request-held restart, switching/eviction (controller `coordinator_port.rs:694–790`; store `ordinary_lifecycle/switching.rs`) | Refuse before queueing activation, clearing an operator Stop or evicting victims. No inference path clears a hold. |
| Reconciliation, failure recovery, scheduled/policy work (controller `coordinator/native_failure.rs:550–605`, `scheduler.rs:674–728`; SPEC §6.5) | No automatic start, Park/Restore, preinitialize, replacement, reload or import. Idle Stop and required cleanup may run through trusted termination, not an engine parking hook. |
| Registration/version/security checks (CLI `roles.rs:1056–1060,1119–1123,1487–1492`; controller `installation_gate.rs`) | Data-only reads allowed; executable probes/imports/custom-program checks wait. A registration edit never resumes a role. |
| Source pinning, downloads, sizing, digest/materialization (agent `sources.rs:510–620,988–1142`; management `check.rs:181–253`; controller `checkpoint_digests.rs`) | Hold local work and host requests, including draft fit-check work. Recorded sizes/digests may be read. Downloads and checkpoint hashing consume resources/credentials and are effects, not harmless preparation. Hashing the already loaded status document is allowed. |
| Engine installation jobs if ADR 0044 lands: pending confirmations, retries, downloads, version checks, build stages | Recover receipts/worker ownership; do not start/replay/resume workers. Role Resume does not replace installation plan confirmation or authorize an otherwise unconfirmed install. |
| Kernel builds/JIT (adapter `kernel_builds.rs:1–9`; Initialize paths) | No new compiler/prewarm or engine start that triggers compilation; compiler helpers stay owned through verified exit. |
| Group prepare, member launch/restore and replay; remote command execution (controller `group_activation.rs:1260–1320`, `agent_sessions.rs`, `remote_execution.rs`; agent `native_execution.rs:2767–2881`) | Server gates every send/retry; host gates every acceptance/effect, including replayed model probes. One held member blocks the whole group before new activation. |

### 5. What keeps working, and what a hold cannot stop

Status, listing, configuration/receipt reads, data-only validation and the read-only admission query remain available. A check requiring source or engine work reports that component held rather than bypassing the gate.

Stopping, cancellation, revocation, drain, exit observation and verified cleanup **always remain available** (SPEC §§6.3, 7.3, 13.2). Use recorded process identities and trusted controller termination, never arbitrary installation cleanup hooks. Settle accepted requests and expired work. Unknown ownership/exit stays pending and charged: a vanished port, expired lease or disconnected host is not release evidence. Keep cleanup controls allowed even when ordinary work and model probes are held.

**An engine that survived keeps running, but receives no new requests until resume.** Already accepted requests may finish. A surviving installer/compiler may already be downloading or executing code; the hold does not freeze operating-system processes or invent safe replay points. Show survivors separately from waiting work. The supervisor must Stop/cancel and verify them if it requires no continuing activity. In a server installation, the host's own held ingress enforces this even before the server processes its new boot report; the server hold also closes router dispatch.

### 6. Resume authority, audit and visible state

Proposed management routes are `GET /management/v1/hold` and `POST /management/v1/resume`, with optional `snapshot` and a request identity. The CLI uses its configured role target; a host-local `capyctl resume` uses an owner-protected local administrative endpoint and the host's local administrator credential. Loopback alone is not authentication.

Permit Resume with the **administrator credential or a signed-in browser session**, using the existing session revocation and mutation/CSRF protections (ADR 0040). The web UI shows what is held and one Resume control; ordinary click approves the current complete scope, not a required exact-list token. It may submit the displayed fingerprint when exact-list checking is desired. **Never accept a desktop grant of any scope**, inference credential, header, model alias or inference endpoint as Resume authority. All inference APIs, including chat, embeddings, decisions and extraction, share this boundary.

Write an audit event with the initiating principal, request ID, role/boot, accepted scope/fingerprint, whether the optional comparison was requested, time and result before opening the gate. Audit failure leaves it held. The server forwards the authenticated initiating-principal identity in boot-bound resume control; hosts audit the controller and that principal. Local host Resume records its local principal. Exact retries reconcile one receipt; concurrent local/server Resume of the same boot reports already resumed without replaying lifecycle work. Audit history never acts as a persistent resume grant for a new boot.

Text and JSON say `held: true|false`, show role/session/boot, snapshot fingerprint, waiting effects/actions and reasons/deadlines, registration matches and pending cleanup/survivors, with no secret-bearing argv/environment. Server status additionally shows each host's held/support/connection state and pending resume acknowledgement. Readiness remains separate: unheld is not Ready.

Authenticate inference normally, then refuse a target blocked by either server or required host hold with **HTTP 409, `startup_held`, `retryable: false`**, before queueing/wake/eviction or clearing Stop. This code means “the role is held; resume it explicitly,” not “retry until a timer releases it.” Authentication failures stay 401/403. Route to another ready unheld instance if ordinary routing permits. After Resume, usual operator-stop, admission and readiness checks still apply.

## What the operator sees

**Illustrative proposed commands/output; not available in 0.2.0.** Each command uses that machine's normal role configuration and administrative target.

```text
$ capyctl start standalone --hold
Standalone started held.
$ capyctl status standalone
held: true
chat revision 3: restore waiting; startup_held; registration missing
install job-2: build waiting; normal installation confirmation still required
1 surviving engine remains charged; no new requests are admitted.
snapshot: sha256:abcd…
$ capyctl resume
Resumed all waiting work. Normal admission and readiness checks still apply.
```

```text
On the host:
$ capyctl start host --hold
Host started held; connected and reporting retained effects.

On the server:
$ capyctl start server --hold
Server started held; no new work is dispatched.
$ capyctl status server
held: true
host-1: held; chat restore waiting
snapshot: sha256:1234…
$ capyctl resume --snapshot sha256:1234…
Server resumed; host-1 acknowledged resume for its current boot.
```

If the list changed, the last command instead reports `resume_snapshot_changed; nothing released`. A host that restarts held later stays held until another Resume at the server or locally on that host. A supervisor may leave a role held indefinitely; models remaining down is its choice, never a timeout CapyCTL bypasses.

## Consequences and verification

Default behavior is unchanged without `--hold`. This is an execution/dispatch control, not a sandbox against the administrator, a signed-in browser session, the service UID or modified binaries/configuration. Browser Resume uses the same trusted administrative session boundary that can already introduce programs; desktop grants remain deliberately less powerful.

New routes, audit events and `held_start_v1` host controls ship in the **next minor release** (ADR 0017 §2). Preserve old command encodings/digests when new fields are absent. A supporting server never sends resume/prepare fields to a host without the capability; a resume attempt requiring that feature reports `host_capability_missing:held_start_v1`. Such an older host cannot be made held remotely, and its old CLI rejects unknown `--hold`. A held server still withholds its own dispatch and clearly reports that host as `hold_unsupported`, not safely held. Ordinary version-incompatible/drain-only restrictions remain stricter than Resume: releasing a hold cannot make that host eligible.

In the other direction, a supporting host never drops its hold just because the server lacks the feature. If ADR 0017 permits the session, it reports support and remains locally gated; absent negotiation means no remote Resume, and legacy effect commands refuse while held. Local administrative Resume remains possible. A newer-minor host refused by an older server keeps that existing refusal and hold. New clients treat missing routes/fields or 404 as unsupported, never successful Resume. A supervisor requiring this guarantee must require supporting binaries on every relevant role; downgrading loses it.

Implementation acceptance must tag T08/T24/T30 (retained starts, Stop, deadlines, audit and crash/restart), T14/T16 (uncertain accounting), T15 (wake/LMCache), T21/T23 (browser/administrator versus desktop/inference principals and all inference APIs), and T18 (both skew directions, host restarts, offline/lost acknowledgements and every group member). Include no-execution sentinels for probes, downloads/hash scans, installers and JIT; snapshot mismatch and distributed prepare/commit failure tests; simultaneous local/server Resume; and stale commands after host reboot. Exercise every effect-table row on standalone and remote execution paths. CPU and Fake-engine tests are not qualification; native lifecycle qualification remains necessary after implementation. This design PR implements and qualifies nothing.

## Alternatives considered

- **Empty/replaced registrations:** frozen bindings survive; removing a file is neither Stop nor a hold.
- **Maintenance mode that terminates serving engines:** conflates no-new-work with cancellation and can hide uncertain ownership. Hold closes new requests without pretending surviving processes stopped.
- **Persist the hold or resume permission:** a stored hold unexpectedly disables an ordinary later start; stored approval carries old trust across reboot. Each role's supervisor passes `--hold` every time.
- **Selective profile/deployment approval:** mutable names and shared jobs/helpers complicate the boundary. Resume is all-or-nothing, and ordinary configuration/Stop policy controls what should run.
- **Mandatory snapshot/boot tokens:** burdens the normal operator with an unnecessary ceremony. Plain Resume deliberately approves the current complete scope; an optional fingerprint gives a supervising program exact-list protection.
- **Standalone-only, server-only, or only a scheduler gate:** misses remote members, startup probes, source jobs or retained dispatch. Both the controller's send boundary and each executor must enforce their own hold.
- **Re-hold without restarting:** useful, but not cheap across separate hosts and in-flight effects. The first version provides start-held and explicit Resume, not a misleading instantaneous distributed stop.

## Owner review

The owner requested the simple `--hold`/`resume` vocabulary, all-or-nothing resume with optional snapshot checking, browser-session authority, and server-plus-hosts scope on 2026-12-03. I choose both local and server-driven host Resume, no re-hold command in the first version, and explicit pending receipts rather than a claim of cross-host atomic execution. No further product decision is needed to read this proposal; the revised record still awaits owner acceptance.
