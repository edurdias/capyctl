# Status: Cached desktop status and scoped controls — 2026-12-02 (branch `feat/desktop-status`)

Owner decisions 2026-12-02, [ADR 0046](../design/adr/0046-desktop-status.md)
and its accepted manage/lifecycle amendment, SPEC §14 and T59/T60/T61. This work
is not part of 0.2.0.

I added authenticated cached-only desktop status and CLI text/JSON, plus a
single-stream watch broker with full-status records, cursor resync, heartbeats,
bounded reconnects, slow-output handling and cancellation. Status does not
sample hardware, call an engine, use `/hosts` or raise sampling cadence.
Missing observations stay unavailable; physical domains stay separate and unified
memory appears once. Typed summaries include qualified outside-use bytes with
no process identities, closed engine/API labels, durable operation acceptance
time, advisory host start eligibility and the existing stable installation ID.
Configuration, paths, credentials, logs and request content remain excluded.
Refusals retain real state and use fixed public vocabulary.

I added named local desktop grants ordered read < operate < manage. Read exposes
only cached status and payload-free change notices. Operate adds existing
deployment start/park/stop and instance start/stop. Manage adds only deletion of
an existing deployment, never a default; scopes cannot be edited. Issuance,
listing and revocation remain local-admin-only. Grants have no expiration:
revoke explicitly, or invalidate them through admin rotation on role restart
or reinitialized state. Action audit records identify the grant ID and name.
Revocation closes streams immediately and refuses the next request.

Grant lifecycle commands take the same explicit loopback address and private
token file or inherited FD as status/watch. They bypass role/admin state and
the request journal, read only desktop status for ID/revision and cleanup, and
omit the action deadline so the server derives the configured normal window.
Admin requests still require a deadline. Delete --stop submits Stop, waits up
to a fixed 30 seconds for cached Stopped/no operation, then requests Delete.
Unconfirmed cleanup, including an offline host, returns cleanup pending and
keeps the deployment. The server cleanup gate does not change.

I retain the hardened grant contract: valid-first authentication never charges
valid tokens; failed requests use four delayed slots, bounded per-token monotonic
windows and Retry-After, not a valid-token lockout. Separate read, stream and
command budgets leave admin/session capacity untouched; at most 16 grants exist.
The shared no-forwarding predicate includes all reviewed header families.
Private exclusive/no-follow token storage, revoke on delivery failure, the
terminal/stdout warning rule and default-deny route/method coverage remain.
Only genuine refusals for existing deployments become last_problem.
Request-side `desktop_scope_refused`, `invalid_request`, `unauthenticated`,
`queue_full`, `desktop_action_limit`, `not_found`, `method_not_allowed`,
`unsupported_media_type`, `body_too_large`, `deployment_already_running` and
`unsupported_capability` never become deployment `last_problem`. Canonical
grant action refusals preserve `Retry-After`.

I applied the fresh static security review follow-up (ADR 0046, 2026-12-02).
Status has two concurrency permits/eight reads per rolling second per grant;
event polling six separate permits; streams four overall/two per grant;
commands one slot acquired after bounded body reading. Each live grant has
eight audit attempts per rolling minute and 2,000 per rolling seven days,
reserving two requested/outcome rows per allowance (4,000 weekly rows).
A single-receipt accepted attempt also adds an identity link: about three rows
per accepted attempt, or 6,000 at the weekly cap, plus lifecycle events.
Multiple instance receipts, such as a deployment-wide Stop, add further links;
the estimate is not a total upper bound.
Minute exhaustion is retryable queue_full; weekly exhaustion is retryable
desktop_action_limit.
Monotonic bounded budgets reset on role restart/reissue, which grants cannot do.
Other grants/admin capacity is unaffected. Grants MUST omit deadlines; explicit
values are refused. Admin/session still require them. CLI instance-host text
uses the existing control-character cleaner.
Body readers allow one per grant and four overall, separate from the command slot.
Grant action bodies are limited to 4 KiB; privileged action bodies retain 1 MiB.

Only structurally valid, scope-authorized existing-target actions with budget
get a durable requested audit and attempted outcome. Pre-action malformed,
scope, deadline, queue-full, unknown-target and compose-layer 403 refusals have
no audit; accepted delete replay adds no intent/audit rows. Accepted operations
and receipts retain desktop:<id>. An outcome append failure must not mask the
real success or refusal. Administrator activity durably links the grant ID to
the accepted operation ID even when the separate action outcome is missing.
The requested intent retains the grant name and request key without requiring
a preallocated operation ID.
Restoring a pre-revocation backup with the same admin credential restores grants:
I rotate it and restart the role before exposing the management listener.
Ordinary revocation refuses the unchanged token's next request.

Delete frees names/routes/instance rows and tombstones deployments; revisions,
operations and journal remain for audit but settings/revisions are unavailable
through the product. Recovery remains revoke and redeploy; model files,
engines/registrations and logs stay.
Desktop widget adoption is being built against the current controller branch;
its private file/FD grants, capabilities and closed refusal pairs, including
desktop_action_limit, still need their own end-to-end review.

T61 covers two independent rolling-minute limits: 64 action requests per
grant, checked before body reads and target lookups, and eight event-stream
open attempts per grant, even if the client disconnects between requests.
Both return retryable `429 queue_full` with `Retry-After`. A second grant
keeps its own capacity.

The engine-installation preview supports stores through **67**. This desktop
build supports **68**: a released store at 66 needs both migrations; an installer
store at 67 needs only the grant migration. An older desktop preview stamped
its grants table 67 and has no upgrade path. Preflight and startup also refuse
a store at 68 if its grants table is missing or differs from the released schema.
On startup the controller lock precedes the grant
store and credential sweep; the store closes before ownership is released.
Released T55 remains kernel timeout, installer owns T56–T58, and desktop uses
T59 core, T60 watch and T61 grants/lifecycle.

I corrected the first consumer's grant contract: capability metadata identifies
grant support and the credential kind/scope; unknown fields and action strings
remain readable. Grant authentication has permission-specific words, retryable
CLI errors carry numeric `retry_after_ms`, unsafe/missing token files have a
storage refusal, duplicate names have a specific conflict, and an
authentication-ending watch exits nonzero.

A completed grant-mode `delete --stop` uses two independently audited attempts,
one per command; pending cleanup after Stop uses one. I kept the eight-attempt
limit rather than adding a new paired-request accounting protocol.

I keep status readable when a later role adds fields or action strings, without
executing unknown verbs. Starting an already running deployment preserves
`deployment_already_running` rather than becoming `internal`. Park hints follow
the actual frozen engine/residency support; an unsupported Park does not become
a deployment's problem, and Stop remains available.

The deep suite remains owed. A desktop-VM stand-in
check exercised Start/Stop/Delete and revocation, not Park/Wake, a real native
engine or GPU. Widget grant adoption still needs its own review. CPU/Fake tests
and that stand-in check are not native-engine or GPU-power qualification.

The [desktop integrations guide](../guide/desktop.md) covers issuance/list/revoke,
private file/FD lifecycle examples, immutable scopes, budgets and token theft.
Old server reports hold back only Start/Wake; a standalone instead refreshes
memory at action admission, so its old cached figures alone do not disable
those actions. Missing/invalid memory remains unknown. Park/Stop/Delete remain
available subject to state, authority and offline/unknown-placement restrictions.

# Release note: Controller

- **Desktop status and controls without sharing the admin token.** A local
  read grant shows cached status and follows changes. Operate also starts,
  parks and stops existing deployments; manage also deletes them. Grants
  use private files or inherited descriptors and can be revoked independently.
  A stolen manage grant can stop and delete every deployment. Revocation
  stops further access; saved deployment files allow redeployment. Model
  files, engine installations and logs remain. Pending cleanup is not deletion.
- Each desktop grant can submit 64 action requests and attempt eight event
  stream connections per rolling minute. Clients that receive `429 queue_full`
  should wait for `Retry-After` before trying again.
- Scripts now receive exit 3 for `unauthenticated` and exit 2 for
  `deployment_already_running`. Neither sets a deployment's last problem.
