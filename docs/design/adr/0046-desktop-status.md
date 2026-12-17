# ADR 0046 — Cached desktop status, subscription and local grants

**Status:** Accepted (owner decision 2026-12-02). Not part of 0.2.0.
**Related:** SPEC §§7, 14, 20; ADR 0021 (output); ADR 0040 (composition,
browser sessions, action hints). P1/P3/P5 form the first implementation unit;
P2 and P4 are separately buildable and reviewable units, not prerequisites for
an admin-authenticated one-shot read. No desktop vendor enters this contract.

## Context

A desktop needs a compact view of deployments and separate physical memory
pools, not the privileged snapshot, configuration or engine APIs. The existing
`/snapshot`, `/metrics/load`, `/metrics/latency` and `/events` handlers do not
activate an engine. A standalone `GET /hosts`, however, takes a read permit,
reads the embedded host document and **awaits its `DomainSampler` on every
request**. The production sampler uses `HostMemoryObservation::observe_sourced`:
host memory, the bounded GPU sampler and process-residency sampler. The handler
stamps those results with the request's time, reads installation views and drain
state, then returns the host inventory. GPU sampler caching does not make this
a no-probe endpoint. The server `/hosts` instead joins enrollment and its latest
agent sessions. Neither existing route changes under this decision.

Evidence: `crates/capyctl-management/src/{lib,hosts,metrics,events}.rs`,
`crates/capyctl-cli/src/{roles,host_observation}.rs`, and
`crates/capyctl-store/src/snapshot.rs`. Refusal language follows SPEC R15 and
`web/src/lib/vocabulary.ts`, checked by `web/tests/vocabulary.test.ts`: a code,
a plain reason and an action; no internal accounting vocabulary in that prose.

## P1 — Versioned projection

`GET /management/v1/desktop/status` takes no query. `capyctl desktop status`
uses it through the existing local-role resolver, with text by default and
`--json` / `--format json` per ADR 0021. No auxiliary `/hosts`, installation,
configuration or metrics request is permitted, including for text formatting.
The existing composed admin/session authentication remains available; P4 adds a
narrower desktop principal. Responses are `no-store`, authenticated and bounded
(two concurrent blocking reads; existing snapshot row/byte bounds).

The complete v1 shape is below. All fields shown are required; nullable fields
are explicit. IDs are opaque. Deployment revision stays a decimal string as in
the snapshot. Instance identity is `<deployment-id>:<index>`, stable across
restarts of that instance; its name is the deployment name and index. Hosts on
a deployment are the distinct placements of its instances, not a filter scope.
State strings are extensible. Unknown state values must never enable controls.
Actions are state hints; capabilities separately describe credential authority.
The handler rechecks the real state, deadlines, revision and capacity at action
time. A parked deployment's `start` is labelled **Wake** by the client; no wake
verb or engine command is introduced. Instance park is unavailable because the
existing instance handler supports only start and stop.

Memory is per domain, never a fleet total: `unified`, `discrete_gpu`, or
`host_ram`, translated from the authoritative policy. A unified domain appears
once, not once for RAM and again for GPU. `in_use_bytes = capacity_bytes -
free_bytes`; reserved is the controller's held charge on that same domain,
not physical consumption and not subtracted again from free. Reservation
allocations are counted once per owner/domain (host-KV is already included).
Missing or invalid observations have `status: "unavailable"`, null capacity,
in-use/free and null observation time/age, never zero. A known zero reservation
is zero even when observation is unavailable. Unknown reservation accounting
is null. `source` is `controller_observation`, `host_report`, or `unavailable`.
An available observation can be old: age is collection time minus sample time,
clamped at zero; clients display age and mark stale after 30 seconds. On a
server role, stale reports hold back Start/Wake. A standalone refreshes memory
at action admission: an old cached reading alone does not hold those actions
back. Missing/invalid observations or unknown memory kinds still do. Park,
Stop and Delete never depend on memory age; state and authority still apply.
Offline or unknown placements disable every control. Admission always checks
the memory it needs before activating an engine.

`operation` is the latest pending/running operation (id, kind, state,
`started_at_ms`), otherwise null. Start means durable acceptance, including queue time.
`last_problem` is the last known synchronous refusal since the last
accepted intent, or the latest accepted operation/instance failure. Refusals
are process-lifetime, bounded, in-memory records, cleared by a later accepted
intent and on restart; null means no retained evidence, not proof of success.
A refused start keeps the actual state. Only closed codes and fixed public
reason/action text cross this boundary: never raw host/engine diagnostic text.
An unknown closed failure code retains its code with the generic failure
reason/action below; malformed codes become `internal`. Names are bounded
plain-text labels; unsafe path/credential-like labels are withheld as
`[redacted]`. They still reveal workloads and must not enter lock-screen history.

Explicitly excluded, recursively: configuration, paths, environments, engine
keys, credentials, engine logs/log tails, outside process names/PIDs, inference
request content, prompts and responses. The projection is built with typed
allowlisted fields, never by deleting fields from an arbitrary JSON snapshot.

```json
{
  "schema_version": 1,
  "api_version": "1",
  "controller": {"role": "standalone", "version": "0.2.0", "installation_id": "01M5E0M1C4VQT1DXDZNMJ75NRN"},
  "cursor": "01M5E0M1C4VQT1DXDZNMJ75NRN:12",
  "collected_at_ms": 1800000000000,
  "capabilities": {"projection_version": 1, "cached_only": true, "watch": true, "desktop_grants": true, "credential_kind": "admin", "grant_scope": null, "actions": ["start", "park", "stop", "delete"]},
  "hosts": [{
    "id": "desktop", "name": "desktop", "connectivity": "online",
    "eligible_for_start": true, "start_refusal_code": null,
    "domains": [{
      "id": "system", "kind": "unified", "status": "available",
      "capacity_bytes": 34359738368, "in_use_bytes": 8589934592,
      "free_bytes": 25769803776, "reserved_bytes": 6442450944,
      "outside_use": {"status": "unavailable", "bytes": null},
      "observation": {"observed_at_ms": 1799999999000, "age_ms": 1000, "source": "controller_observation"}
    }]
  }],
  "deployments": [{
    "id": "01M5E0MPXN61STKHGZ6BTEFVM3", "name": "local-model", "revision": "1",
    "engine_kind": "vllm", "api": "chat",
    "hosts": ["desktop"], "state": "ready", "operation": null, "last_problem": null,
    "actions": [
      {"action": "start", "allowed": false, "refusal": {"kind": "refusal", "code": "runtime_retained", "reason": "The model’s engine is still being cleaned up.", "action": "Wait until the model shows stopped, then try again."}},
      {"action": "park", "allowed": true, "refusal": null},
      {"action": "stop", "allowed": true, "refusal": null},
      {"action": "delete", "allowed": false, "refusal": {"kind": "refusal", "code": "delete_requires_cleanup", "reason": "The model is still running or still being stopped.", "action": "Stop the model, or use Stop and delete, and wait until it shows stopped."}}
    ],
    "instances": [{
      "id": "01M5E0MPXN61STKHGZ6BTEFVM3:0", "name": "local-model #0", "index": 0,
      "host": "desktop", "state": "ready", "operation": null, "last_problem": null,
      "actions": [
        {"action": "start", "allowed": false, "refusal": {"kind": "refusal", "code": "runtime_retained", "reason": "The model’s engine is still being cleaned up.", "action": "Wait until the model shows stopped, then try again."}},
        {"action": "park", "allowed": false, "refusal": {"kind": "refusal", "code": "unsupported_capability", "reason": "This Keystone role or host cannot do that.", "action": "Upgrade the host or the role, then try again."}},
        {"action": "stop", "allowed": true, "refusal": null}
      ]
    }]
  }]
}
```

## P3 — Last observations, no additional sampling

The controller retains the last successful valid observation per host/domain
in memory when its existing `ServiceObservation` is called for ordinary
lifecycle/admission/configuration work, including the resident-observation
variant. It stores memory scalars, qualified aggregate outside-use bytes and
sample time only, no outside processes. Memory and attribution are read together
under the cache lock, so they cannot refer to different samples.
The cache starts empty after role restart; ordinary policy publication seeds
it with its already-required startup reading. Missing new samples retain the
last sample and its real age; the desktop never initiates a sample. Server roles
read their existing agent-session domain reports, including retained offline
reports where present, and policy-domain identities when reports are missing.
Policy identities and reservations are existing bounded store reads. Neither
P1 nor its source has an engine or sampler callback. P1 never calls `/hosts`.
The passive cache retains at most 4,096 host/domain pairs. At its bound it still
updates known pairs; new pairs remain unavailable rather than triggering I/O.

No periodic observation task or faster sampler is added. Existing host reports and ordinary
controller activity alone refresh observations. An idle standalone role may
show memory unavailable indefinitely, or a growing age: that is intentional,
not a reason to poll the sampler. P2 uses a 30-second cached read to notice
freshness/observation changes because durable SSE is not a live-metrics feed.

The model's action hint, not the display's age label, decides whether Start/Wake
is available. A standalone takes a new host/GPU observation during admission;
the passive desktop cache may therefore be old while Start is available. A
server relies on host reports and keeps the 30-second desktop freshness bound.
An unavailable or invalid sample remains unknown, not evidence of free memory.

No observation event/store migration is necessary. Status and watch never
trigger a probe or engine call; a requested lifecycle action still performs
its ordinary admission. This is not a zero-power guarantee for the role.

## P5 — Authenticated capabilities and fail-closed clients

`capabilities` is inside the authenticated projection. `projection_version`
must equal `schema_version`; `cached_only` must be true. `watch` is true after
P2's separate implementation unit. `actions` lists exactly the
lifecycle verbs the current credential may submit, independently of state hints
(read: empty; operate: start, park, stop; manage/admin/session: those plus delete).
It does not advertise other admin authority and does not grant it.
`desktop_grants` advertises role support. `credential_kind` is `admin`,
`session` or `desktop_grant`; `grant_scope` is `read`, `operate` or `manage`
for a grant and null otherwise. These describe the authenticated request, not
the caller's presumed access from its action list. Missing/unknown credential
metadata does not prevent reading an otherwise compatible old projection.
Absent metadata decodes to `desktop_grants: false`, `credential_kind: "unknown"`
and `grant_scope: null`, never invented administrator access. A consumer that
cannot establish grant authority keeps controls read-only.

Require API `"1"`, schema/projection 1 and cached-only semantics. Missing or
unknown required capability/version means **Upgrade needed**, unavailable
readings and disabled actions, never zeros or a fallback to `/hosts`. Unknown
additive fields and unknown action strings are ignored, not rejected. Clients
only execute verbs they implement. Unknown state/domain kinds keep labels and
ages but disable actions dependent on them; no capacity summation. A client
requiring watch must decline normal watch mode when `watch` is false. Open UI
remains available. No unauthenticated capability discovery route is added.

## P2 — Cached status subscription

`capyctl desktop status --watch --json [--after <cursor>]` emits one complete
JSON value per line, no text banners. Text watch renders one simple line per
record; it is not JSON table scraping. Record schema version 1 has five kinds:
`snapshot`, `status`, `resync`, `disconnected`, `heartbeat`. Every record has
`schema_version`, `kind`, `cursor`, `collected_at_ms`; cursor is null only
before the first successful read. Snapshot/status carry a full `status`
projection, not patches. `status.capabilities.watch` is true. Exact envelopes
(the full status payload is the P1 example above) are pinned in the watch
fixtures alongside this ADR.

```json
{"schema_version":1,"kind":"snapshot","cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:12","collected_at_ms":1800000000000,"status":{"schema_version":1,"api_version":"1","controller":{"role":"standalone","version":"0.2.0","installation_id":"01M5E0M1C4VQT1DXDZNMJ75NRN"},"cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:12","collected_at_ms":1800000000000,"capabilities":{"projection_version":1,"cached_only":true,"watch":true,"desktop_grants":true,"credential_kind":"admin","grant_scope":null,"actions":["start","park","stop","delete"]},"hosts":[],"deployments":[]}}
{"schema_version":1,"kind":"status","cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:13","collected_at_ms":1800000001000,"status":{"schema_version":1,"api_version":"1","controller":{"role":"standalone","version":"0.2.0","installation_id":"01M5E0M1C4VQT1DXDZNMJ75NRN"},"cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:13","collected_at_ms":1800000001000,"capabilities":{"projection_version":1,"cached_only":true,"watch":true,"desktop_grants":true,"credential_kind":"admin","grant_scope":null,"actions":["start","park","stop","delete"]},"hosts":[],"deployments":[]}}
{"schema_version":1,"kind":"resync","cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:12","collected_at_ms":1800000001000,"code":"cursor_expired","reason":"The live updates were away too long to catch up.","action":"Read the current desktop status and resume after its cursor."}
{"schema_version":1,"kind":"disconnected","cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:12","collected_at_ms":1800000001000,"code":"management_unavailable","reason":"Keystone could not be reached.","action":"Check that the selected role is running, then retry.","retry_after_ms":1000}
{"schema_version":1,"kind":"heartbeat","cursor":"01M5E0M1C4VQT1DXDZNMJ75NRN:12","collected_at_ms":1800000015000}
```

One broker/client owns one existing SSE connection, shared across panels and
monitors. Initial read then subscribe after its cursor; `--after` requests
continuity, never substitutes for an initial authoritative projection. Persist
only the last processed cursor with private client state, not raw events.
Coalesce event-triggered reads to at most one per second, never overlapping;
use a cached read every 30 seconds while idle. No implicit load/latency reads.
The standalone controller has no fixed observation cadence: ordinary work may
leave an idle cache unchanged indefinitely. The fixed 30-second timer reads
only that cache, never requests a sample or manufactures a collection time for
the underlying observation. Server reports keep their own existing cadence.
This clarifies that “bounded by observation cadence” cannot mean adding a new
standalone sampling schedule. Only projection collection time is ignored when
deciding whether to emit a changed status; observation age remains meaningful.
SSE idle comments become heartbeat records every 15 seconds; these prove stream
liveness, not observation freshness. Reconnect at the existing 300-second
stream end after the last processed cursor, without replaying notifications.

`410 cursor_expired` (including a different store incarnation), or terminal
`management_stream_error` with `resnapshot_required`, emits resync, discards
continuity, reads a fresh projection, emits snapshot and subscribes after that
new cursor. Invalid cursors also resync with `invalid_cursor`. Other temporary
failures emit disconnected and use delays 1, 2, 5, 15, 60 seconds then 60 seconds,
respecting a longer Retry-After. Reset after a successful connection. Auth and
version refusals disable controls and require authorization/upgrade, not endless
rapid retries. Cancellation closes the stream immediately; no per-row streams.
The broker encodes a complete bounded line before writing it. On cooperative
SIGINT/SIGTERM it drops the upstream request/response first, discards a line
whose write has not begun, and finishes an already-started line while stdout
remains open. A stalled reader can delay that final drain, never retain a
management connection or grow a record queue. Idle pipe closure is checked
without waiting for a heartbeat. No byte-stream protocol can promise an intact
line after SIGKILL or the reader closes mid-write; clients discard an incomplete
final line at that external boundary.
The existing 16-stream limit and 429 queue_full remain authoritative for the
admin token and browser sessions; grants have separate, smaller budgets (P4).
P4 streams must filter to status invalidation/cursor only, never raw event payloads.

## P4 — Local desktop grants (implemented)

CLI: `capyctl desktop authorize --scope read|operate|manage [--name NAME] [--token-file PATH | --print-token]`,
`capyctl desktop grants`, `capyctl desktop revoke NAME_OR_ID`, and
`capyctl desktop revoke --all`. Issuance/list/revoke require the existing local
admin bearer credential; neither a browser session nor a desktop grant may manage
grants. A service owner explicitly delivers the token to the selected desktop
user, without loosening the service admin file or installing broad sudo rules.
There is no `--uid` option: the owner arranges recipient ownership separately.

Delivery has one rule: the token reaches its holder in a private file, or on a
terminal. With `--token-file` the CLI prints metadata only. Without it the token
is printed once to stdout, which is then the only delivery, so the CLI writes a
one-line warning to stderr; and a stdout that is not a terminal (a pipe or file
that may land in logs or history) is refused before anything is minted unless
`--print-token` says that is intended. `--print-token` conflicts with
`--token-file`. If the token file cannot take the token after the grant was
minted, the CLI revokes that grant by its id, best effort, before it reports the
failure, so no live grant is left without a holder. The same cleanup follows a
token the server returned malformed or not at all.

| Admin-only management route | Result |
|---|---|
| `POST /management/v1/desktop/grants` | Issue a named read, operate or manage grant; return its token once. |
| `GET /management/v1/desktop/grants` | List metadata only. |
| `POST /management/v1/desktop/grants/{name-or-id}/revoke` | Delete one grant and cancel its streams immediately. |
| `POST /management/v1/desktop/grants/revoke-all` | Delete all grants and cancel their streams immediately. |

Metadata is `id`, `name`, `scope`, `created_at_ms`, and nullable
`last_used_at_ms`, never a hash. Mint 256 random bits from the OS; bearer spelling
is `desktop_<64 lowercase hex digits>`. Store only the SHA-256 digest, random
ULID id, bounded name, scope, creation/last-use times and current admin
fingerprint in `desktop_grants`. Grant storage is migration 68, immediately
after engine installation at 67. Stores from the preview that used 67 for
grants are incompatible. P1/P2/P3/P5 need no schema change.
Last use is null until the first authenticated request; update it in memory and
write through at most once per minute, not on every read. At role start remove
grants with a mismatching admin fingerprint. Re-initializing role state creates
a fresh store, not inherited authorizations. Grants have no expiration, TTL or
automatic renewal; creation and last-use timestamps are metadata, not deadlines.

Revocation normally makes the unchanged token unusable on its next request.
Restoring a database backup from before revocation restores that grant if the
administrator credential is unchanged. After restoring a backup I rotate the
administrator credential and restart the role before exposing the management
listener, so the startup fingerprint sweep removes restored grants.

Accept this bearer principal only from a loopback peer with no forwarding
header. Reuse the actual forwarding predicate, one function shared with the
admin token's loopback rule: any `x-forwarded-*` or `tailscale-*`, and
`Forwarded`, `X-Real-IP`, `Via`, `CF-Connecting-IP`, `True-Client-IP`,
`X-Client-IP`, `X-Cluster-Client-IP`, `Fastly-Client-IP`,
`X-Original-Forwarded-For`, `Client-IP` and `X-Envoy-External-Address`,
regardless of case or value. The last six names were added after review. The
admin rule uses the same function, so a loopback request carrying one of them
is no longer accepted as admin, exactly as for the older names; the CLI and the
web UI sign-in send none of them, only a relaying proxy does, which that rule
exists to refuse. Browser sessions have no header list (they use cookie, origin
and UI-header checks), so nothing changed for them. Merely matching a
non-loopback local bind is insufficient. Invalid/unknown tokens, non-loopback
peers and forwarding headers receive `401 unauthenticated`. Authorization
headers decide without cookie fallback. Existing browser sessions have exchange
concurrency bounds, not a failed-authentication limiter.

Failed grant authentication is a throttle, not a lockout. The token is looked
up first, by the constant-time full scan, and a match is never charged to any
failure budget. Only failures are charged. A failing request takes one of 4
slots and waits 250 ms before its `401`; one with no free slot is refused at
once with `429 queue_full` and `Retry-After: 1`. A presented token (keyed by
its digest) that has failed 8 times within 60 seconds is then refused with
`429 queue_full` and a `Retry-After` of the seconds left in that window, so one
stale token polling in a loop is limited alone. That map holds at most 256
digests, reclaims expired entries first and, when still full, throttles new
digests through the slots only. Windows use a monotonic clock, so a clock step
cannot extend a limit. A valid grant and the admin token are served whatever the
failures are doing; admin authentication is unaffected.

Grants draw on their own capacity, never the admin token's or a browser
session's: status has two concurrency permits, while event polling has six
separate read permits. Event streams allow four overall and at most two per
grant. All grants share one command slot, acquired only after the bounded body
read; a slow body cannot occupy that slot. Admin/session capacity is separate.
Body readers allow one per grant and four overall, independently of the command
slot, so one grant cannot monopolize all body readers.
Grant action bodies are limited to 4 KiB; privileged action bodies retain their
1 MiB limit.
At most 16 grants exist; issuing past that is `409 desktop_grant_limit`, which
a revocation lifts. Each authenticated grant request scans that bounded table.
Each grant may read status eight times per rolling second, independently of
the two status concurrency permits; exhaustion is retryable `429 queue_full`.
Each grant may submit 64 action requests and attempt eight event-stream opens
per rolling minute. Charge actions after the route/scope gate but before body
reading or target lookup. Charge stream opens before taking stream or event
read capacity. Neither limit substitutes for the audit-attempt window or the
two live streams per grant; either returns retryable `429 queue_full` with the
remaining `Retry-After`.

A refusal is retained as a deployment's `last_problem` only for a deployment
(and instance) on record, and never when the refusal is about the request
itself: `desktop_scope_refused`, `invalid_request`, `unauthenticated`,
`queue_full`, `desktop_action_limit`, `not_found`, `method_not_allowed`,
`unsupported_media_type`, `body_too_large`, `deployment_already_running`,
`unsupported_capability`. A grant cannot fill the bounded map with invented
identifiers or overwrite a real deployment's problem with those. A genuine
refusal of an existing deployment is recorded as for admin.

| Scope | Method and path | Restrictions |
|---|---|---|
| read, operate, manage | `GET /management/v1/desktop/status` | No query. |
| read, operate, manage | `GET /management/v1/events?view=desktop[&after=<cursor>]` | Filtered invalidations only. |
| operate, manage | `POST /management/v1/deployments/{id}/actions` | `start`, `park`, `stop`; manage alone also permits `delete`; no `evict: true`. |
| operate, manage | `POST /management/v1/deployments/{id}/instances/{index}/actions` | Only `start`, `stop`; instance park and delete unsupported; no `evict: true`. |
| manage | `GET` or `POST /management/v1/inference/keys`; `POST /management/v1/inference/keys/{name-or-id}/revoke` | List metadata, create with one-time secret delivery, or revoke (ADR 0050). |

Every other path/method, including unknown routes, is refused with the same
typed `403 desktop_scope_refused`: no route-existence leak. Unfiltered events
are refused with that code; unknown view selectors remain `400 invalid_request`.
No deploy, replace/update, preinitialize, configuration, engines/custom programs,
enrollment/hosts, registries/bundles, sign-in links, sessions, grants, playground,
inference or service startup. Delete is refused under read and operate; manage
adds deletion of an existing deployment and key management. Existing lifecycle handlers retain revision,
idempotency, admission, cleanup and receipt semantics. A grant MUST omit
`deadline_ms`; an explicit value is refused, not clamped. The server privately
derives the normal action window from the deployment's configuration.
Admin/session requests still require a deadline.
Capabilities are separate from state hints: read has no actions; operate has
start/park/stop; manage/admin/session also have delete. Grant action refusals
preserve the ordinary status, code, retryability and `Retry-After` header, but
replace administrative diagnostic text/details with the projection's fixed
public vocabulary.

The existing SSE handler's `view=desktop` emits kind `desktop_changed`, ordinary
durable cursor as id, and entire data `{"api_version":"1","cursor":"<cursor>"}`.
Every durable event kind becomes a generic invalidation regardless of payload;
no raw event type, metadata, identifiers, reason or payload survives. Heartbeat,
resume, expiry, lifetime and stream limits stay unchanged. Grant-owned watch
brokers use this selector. Revocation immediately cancels their streams.

Client storage: desktop-user-owned mode-0700 parent directory, mode-0600 regular
single-link file, no symlinks. Creation is exclusive/no-follow, refusing an
existing target or unsafe parent; no atomic replacement or ownership relaxation.
Validate owner/modes before use; never chmod someone else's file. A token is
never in argv, environment, QML state, menu files, logs, notification history or
browser cookies. `desktop status --address <loopback-IP:port>` and lifecycle
`start|park|stop|delete deployment` with either `--token-file PATH` or private
inherited `--token-fd FD` bypass role/admin state and its request journal entirely,
including watch. Lifecycle resolution and cleanup polling read only desktop
status, never snapshot, hosts or configuration. Without a token source the
existing local-role resolution is unchanged. Keep the token file across
invocations and transient disconnects; explicitly revoke and remove it when no
longer wanted. An offline role still needs revocation when it returns.
A management listener bound only to a network address is not reachable by a
grant client: the CLI requires loopback and the server refuses non-loopback
grant peers. A loopback-reachable listener is required; there is no fallback.
Private caches/IPC have the same ownership and mode rules.

Threat model: file modes exclude other unprivileged local users. A stolen token
file permits workload disclosure under read and resource disruption under
operate until revoked; hash-only server storage does not undo theft. A malicious
same-user process or replaced desktop shell can read the token or control the
broker, so this is least authority, **not same-user isolation**. A forwarded
request is refused even on a loopback-facing reverse proxy. Header-free tunnels
that originate a real loopback socket cannot be distinguished from local code;
the owner must not expose such a transport. Root, the role user, a compromised
kernel/controller, arbitrary same-user execution, malicious plugins, model
content attacks and admin-token compromise are explicitly outside protection.
Read names and states are private even without request content.

- **Port squatting (accepted risk, mitigations documented, hardening planned).**
  The CLI sends the bearer token to whatever answers on the `--address` it was
  given. While the role is down, any local user can bind that port when it is
  above 1023, answer as the role and capture the token; the token stays valid
  once the role is back. The admin-token CLI has the same weakness. Mitigations
  that keep the port from being free: systemd socket activation of the
  management listener (not available today: the role binds its own listener
  and does not accept an inherited socket); `ip_local_reserved_ports` with a
  port outside the ephemeral range (it stops the kernel assigning the port as a
  source port, not an explicit bind, so alone it is not enough); and, usable
  now, a port that needs privilege to bind (`net.ipv4.ip_unprivileged_port_start`
  above it, `AmbientCapabilities=CAP_NET_BIND_SERVICE` on the service unit).
  After a suspected squat, revoke and reissue. Planned hardening, not built in
  this unit: a challenge-response in which the role first proves it holds the
  token's digest, so the token is never sent to an unauthenticated peer.
- **Operate scope is fleet-wide.** There is no per-deployment allow-list.
  `start` also lifts the operator stops on that deployment's instances, as it
  does for admin. `stop` sets an operator stop that suspends on-demand
  activation until someone starts the deployment, so a stolen operate token can
  cause lasting inference unavailability, not only a pause. Accepted as resource
  disruption under operate; recover by revoking the grant and starting the
  affected deployments.
- **Linux only.** The CLI checks the token file and an inherited descriptor
  through `/proc/self/fd`, so on another platform it fails closed and refuses
  the credential. The admin token travels in clear to whatever management
  address the CLI resolves, as before this unit; the admin commands P4 adds
  inherit that.

## Refusals and failures

P1 retains the existing management envelope/status for admin/session callers:
401 unauthenticated, 403 origin_refused for cookie checks, 400 invalid_request
(any status query), 429 queue_full, 500 internal; unknown routes/methods remain
404 not_found / 405 method_not_allowed for those callers. P4 grant requests
instead default-deny with 403 desktop_scope_refused, even on unknown paths.
Public reason/action text defaults to the web vocabulary. Grant-presented
authentication failure has its own fixed permission wording:

| Code | Reason | Action |
|---|---|---|
| unauthenticated (non-grant) | This browser is not signed in. | Run `capyctl open ui` on the box and open the link it prints. |
| unauthenticated (grant) | This desktop permission is missing, revoked or unreadable. | Create the desktop permission again and save it in a private file. |
| origin_refused | The request did not come from this CapyCTL page. | Reload the page from the address CapyCTL is served on and try again. |
| invalid_request | CapyCTL did not accept the request. | Reload the page and try again. If it keeps happening, the UI and the server may be different versions. |
| queue_full | CapyCTL is busy with other requests. | Wait a moment and try again. |
| internal | CapyCTL hit an internal error. | Try again. If it keeps happening, check the role’s log on the box. |
| not_found | That item no longer exists. | Go back to the list; it may have been deleted. |
| method_not_allowed | CapyCTL does not offer that action here. | Reload the page; the UI and the server may be different versions. |
| runtime_retained | The model’s engine is still being cleaned up. | Wait until the model shows stopped, then try again. |
| lifecycle_conflict | The model’s current state does not allow that action. | Wait for the model to settle, then try again. |
| deployment_already_running | The targeted instances are recorded as running. | No start is needed; inspect status, or stop before starting again. |
| desktop_action_limit | Too many actions from this desktop permission this week. | Wait for the desktop action limit to reset, or open the full UI. |
| delete_requires_cleanup | The model is still running or still being stopped. | Stop the model, or use Stop and delete, and wait until it shows stopped. |
| reconciliation_required | CapyCTL is still checking what is running. | Wait a moment and try again. |
| unsupported_capability | This CapyCTL role or host cannot do that. | Upgrade the host or the role, then try again. |
| capacity_blocked | There is not enough free memory, GPU or port room on the host. | Park or stop another model, or use Make room and start. |
| host_ineligible | No allowed host can run this model right now. | Check the hosts’ health on the Hosts page, or allow another host. |
| observation_stale | CapyCTL does not have a current view of this host. | Check that the host is connected and wait for its details to refresh before starting another change. |
| cursor_expired | The live updates were away too long to catch up. | Read the current desktop status and resume after its cursor. |
| invalid_cursor | The live updates could not resume from where they left off. | Read the current desktop status and resume after its cursor. |
| management_unavailable | CapyCTL could not be reached. | Check that the selected role is running, then retry. |
| desktop_scope_refused | This desktop authorization does not allow that action. | Ask the role owner for the required desktop scope, or open the full UI. |
| desktop_grant_limit | CapyCTL already has as many desktop authorizations as it allows. | Revoke a desktop authorization you no longer use, then try again. |
| desktop_grant_name_taken | A desktop permission with this name already exists. | Choose another name, or revoke the existing permission before creating it again. |
| desktop_storage_unsafe (CLI) | The desktop credential cannot be stored or read safely here. | Choose a private directory and file owned by the desktop user. |
| unknown closed failure code | The model could not complete the action. | Open the full UI to review the failure before trying again. |

Other existing action-handler codes use the exact `MANAGEMENT_REFUSALS`
reason/action pair in the web vocabulary when known, otherwise the fixed
unknown-failure pair. Raw reason/message strings never become desktop text.
The vocabulary test additionally checks desktop pairs against that authority,
including P4's new codes. The capacity action is an explicit owner option,
never permission for a desktop to evict automatically.

## Acceptance rows and implementation boundaries

SPEC T55 remains the released kernel-build timeout row. Engine installation
uses T56–T58; this desktop branch uses T59–T61:

| ID | Unit | Required acceptance |
|---|---|---|
| T59 | P1/P3/P5 cached desktop core | Authenticated endpoint and CLI text/JSON; schema/API/capability versions; equivalent-state fixtures; recursive excluded-key/path/key checks; zero additional sampler/engine calls; unified memory once; absent/invalid observations unavailable; independent healthy/offline hosts; unknown states fail closed; refusal preserves state and fixed reason/action; qualified outside attribution and bounded remainders without identities; closed engine/API labels and undecodable revisions; exact accepted operation time; host eligibility precedence; stable installation identity across restart/rotation/retention, changed on fresh state. |
| T60 | P2 subscription | Initial snapshot, event-coalesced full status, cursor resume, 410/incarnation resync, 15-second heartbeat, 300-second reconnect, bounded backoff/Retry-After, one cancellable stream per client; safe records only; slow-consumer bounds and stream-limit refusal; zero sampler/engine calls. |
| T61 | P4 grants and lifecycle | Random hash-only named grants, at most 16; private exclusive/no-follow file and inherited FD; loopback/no-forwarding; exact scope/route/method/verb allowlists and default denial; manage-only delete; no escalation/eviction; filtered SSE; revoke/rotation/fresh state; bounded last-use writes; valid-first bounded monotonic authentication throttle and Retry-After; two status permits and eight reads per rolling second per grant; separate six event-read/four overall stream/two per grant/one command budgets; bounded body read before command-slot acquisition; eight audit attempts per rolling 60 seconds and 2,000 per rolling seven days per live grant; retryable minute queue_full and weekly desktop_action_limit; existing-target preflight, durable requested audit and attempted outcome; honest accepted receipts and delete replay without new audit; admin/session capacity unaffected; failed-delivery revoke, stdout rule, immutable scope and manage warning; status-only lifecycle without admin state/journal; mandatory grant deadline omission and admin/session deadline requirement; bounded cached stop/delete cleanup; hostile text control cleaning without weakening forbidden-content checks. |

T59, T60 and T61 describe this branch's implementation contract. The fixture
directory contains exact projection examples for empty, serving, loading,
parked, refused, failed, offline host, unknown future states and missing
observations, plus every watch kind. Tests keep examples and serialization in step.

## Decided safe summaries for desktop clients

The owner requested these five additional safe summaries on 2026-12-02.
They are part of the complete schema version 1 contract: nothing has been
released. They land together with fixtures, CLI text and T59 coverage.
They do not implement P2 or P4.

1. **Outside use per memory domain:** add
   `"outside_use":{"status":"available","bytes":2147483648}` or
   `"outside_use":{"status":"unavailable","bytes":null}` to each domain.
   `bytes` is memory attributed to processes this controller does not own,
   not capacity minus free and not reservations. Reduce the sampler's existing
   qualified outside-holder observations to an aggregate **when the ordinary
   sample is collected**, before the controller cache discards identities.
   Include any bounded remainder's bytes exactly once. Mark unavailable if
   attribution is missing, incomplete or cannot be associated with this same
   physical domain/sample; an absent process list is not evidence of zero.
   Zero is valid only when the sampler positively attributes zero outside use.
   Unified RAM/GPU attribution must not sum overlapping process measurements;
   if no deduplicated attribution is available, it is unavailable. The figure
   shares the domain observation's age/source, and never adds a sampling call.
   Keep names, PIDs, paths, ownership identities and process counts out of both
   the projection and its passive cache. Extend the strict forbidden-content
   test, without removing any forbidden key or string checks.

   The current NVIDIA collector enumerates compute processes only. It cannot
   certify complete whole-domain attribution (graphics use may be absent), so
   it, unified memory, host RAM and legacy host reports show unavailable.
   A collector's explicit completeness marker defaults to false; only complete,
   same-domain/sample attribution can produce available bytes. This corrects
   the earlier assumption that an existing process list alone was qualified.
   No new telemetry request or faster sampling is introduced.

2. **Engine and served API per deployment:** add `engine_kind` and `api`.
   Closed engine labels are `vllm`, `sglang`, `tensorfold`, `llamacpp`,
   `custom`, and `unavailable`. These describe the recorded revision. A saved
   revision of an engine removed from this release (TensorRT-LLM, removed in
   0.3.0) reports `unavailable`.
   API labels are `chat`, `embeddings`, `decisions`, `extractions`, and
   `unavailable`. Keep the existing API's spelling `extractions`, not a new
   singular alias. Derive both from the current frozen revision's typed engine
   and API enums, never a profile name, executable, engine key or raw config.
   An undecodable/missing revision yields `unavailable`, not a guessed default.

3. **Operation elapsed time:** add `started_at_ms` to a non-null `operation`,
   as an integer UTC Unix millisecond timestamp, or null when unavailable.
   Define operation start as the controller's durable acceptance of that intent
   (the existing operation `accepted_at` timestamp), including time queued.
   This is not when an engine started loading or became ready. Parse the
   recorded timestamp exactly; never substitute collection time, a deadline,
   process time, zero or a client estimate. Clients compute elapsed time locally
   and hide it when the timestamp is unavailable. Failed/refused intents must
   not fabricate an operation start.

4. **Host start eligibility:** add `eligible_for_start` (boolean) and
   `start_refusal_code` (closed string or null). Null is required when eligible.
   Reuse the controller's existing session eligibility and durable drain state;
   do not build another placement/admission policy. Map offline/unresponsive
   to `observation_stale`, unreconciled to `reconciliation_required`,
   draining/revoked to `host_policy_denied`, incompatible version to
   `host_upgrade_required`, and another recorded ineligibility to
   `host_ineligible`. Apply that precedence in the order revoked, offline,
   unresponsive, unreconciled, draining, version, other. No raw explanation,
   missing-capability payload or host document is exposed. Standalone uses its
   existing embedded-host drain/reconciliation facts, not `/hosts` or a probe.
   Eligibility remains advisory: the existing start handler is authoritative.

5. **Stable controller identity:** add `controller.installation_id`, an opaque
   persisted ULID, not a host name, address, path, credential or token digest.
   Reuse the existing store/event incarnation ULID
   (`snapshot.cursor.incarnation`) after checking that it survives ordinary
   restart, event retention and admin rotation and changes when the role's
   state is re-initialized. The identity is `(controller.role,
   controller.installation_id)`; it is public authenticated metadata, not an
   authentication factor. Independent controllers with identical display names
   must differ. No new store schema is needed for an identity already held by
   the role; only P4 requires a migration for separate authorization records.
   The existing SQLite `event_meta` singleton row (`singleton = 1`) holds
   `incarnation`; event retention changes its floor, not its identity. Explicit
   restore-incarnation rotation also changes this ID, intentionally establishing
   a new continuity boundary.

Every projection fixture, nested watch projection, the full JSON example above,
and the CLI text view include these fields. T59 coverage includes:
Known-zero versus unavailable outside attribution and
bounded remainders without process disclosure; every closed engine/API label
and undecodable revisions; exact recorded operation time and missing time;
healthy, offline, revoked, draining, unreconciled and old-version eligibility;
and identity stability across restart/rotation/retention versus independent
or re-initialized roles. Re-run zero-sampler/zero-engine-call assertions and
the unchanged forbidden-content walker against every new summary.

## Amendment — 2026-12-02: manage scope and grant lifecycle commands

**Status:** Accepted (owner decision 2026-12-02). I adopt the narrow manage
scope and lifecycle command path from the action addendum §2.2–§2.4. The owner
authorized implementation now. The fresh static security review led to the
follow-up below; joined verification and a real desktop-VM issuance, action,
cleanup and revocation check remain owed. CPU/Fake results are not desktop
or native-engine qualification.

**Why.** I need deletion of an existing deployment without granting creation,
configuration or engine execution authority. Delete stays outside operate.

The scopes are ordered `read` < `operate` < `manage`, each including the one
before it. Manage adds `delete` on an existing deployment and, under ADR 0050,
create, list and revoke on named inference keys. Issuance warns that a manage
grant can delete deployments and create or revoke inference keys.
Scope is immutable: widening or narrowing means revoke and reissue. Manage is
never a default. Any later power requires its own amendment and review.

| Credential | `capabilities.actions` |
|---|---|
| read | `[]` |
| operate | `["start","park","stop"]` |
| manage | `["start","park","stop","delete"]` |
| Admin token or browser session | `["start","park","stop","delete"]` |

The closed action list gains delete without a new field or projection version.
Clients ignore unknown verbs, infer none, and offer deletion only when delete is
advertised. Every deployment includes the snapshot's existing delete state hint,
regardless of credential: cleanup pending means `delete_requires_cleanup`;
unverified state means `reconciliation_required`. Instances gain no delete hint.
These hints never grant authority or replace the handler's checks.

Delete uses the existing handler, expected revision, idempotency key and receipt.
It shares the one grant command slot. Until every instance is stopped and cleanup
verified, the server returns `409 delete_requires_cleanup`; it never stops an
engine implicitly to allow delete. Genuine refusals of an existing deployment
are retained as last_problem; not_found, scope and request-level refusals are not.
Audit events identify the grant ID and name within the preflight boundary below.
Accepted operations and receipts durably identify principal `desktop:<id>`.
Revocation refuses the next request and immediately closes streams, but does
not cancel an already accepted operation.

The lifecycle CLI uses the same explicit loopback `--address` and private
`--token-file` / inherited `--token-fd` as desktop status. It reads no role/admin
state or request journal. It takes the ID/revision from cached desktop status,
never `/snapshot`, `/hosts` or configuration. Its existing action POST omits
`deadline_ms`, as grants MUST; an explicit deadline is refused. The server
privately derives the deployment's configured normal action window.
Admin/session requests require a deadline. No extra read exposure, timeout
field or grant administration route is added.
Each invocation generates fresh request identities and does not promise
cross-invocation replay without a journal. Explicit `--request-id`, `--wait`,
`--evict` and initialization-timeout overrides are refused before grant I/O,
not silently ignored. A pending delete is repeated normally without a request ID;
the server's ordinary per-request idempotency and cleanup checks remain.

For `delete deployment <id> --stop`, the CLI submits Stop, then polls only cached
desktop status until Stopped with no open operation before submitting Delete.
This wait is fixed at 30 seconds, distinct from the server's action window.
If cleanup cannot be confirmed, including an offline host or lost connection,
JSON reports `cleanup: "pending"` and leaves the deployment in place. A later
invocation can finish. The server rechecks the authoritative cleanup gate.

I narrow the old stale-placement display rule: old or unavailable memory can
hold back only Start/Wake, according to P3's admission-derived freshness rule.
Park, Stop and Delete can free memory and remain available subject to state,
authorization and connectivity. Offline or unknown placements still disable
every control. Unknown states fail closed. This does not weaken admission
freshness checks or permit a client to request eviction.

**Threat model.** There is no per-deployment allowlist. A stolen manage token
can stop and delete every deployment on every host. Delete frees the name,
serving routes and instance rows and tombstones the deployment. Revisions,
operations and journal remain physically retained for audit, but settings and
revisions are no longer available through the product. Model files, installed
engines and their registrations, original deployment files and engine logs stay.
I recover by revoking the grant and redeploying from saved files or in the UI;
new deployments get new IDs. I keep deployment files because UI-only settings
otherwise need to be entered again. Operate's disruption can instead be undone
by starting the affected deployments. Manage reads nothing beyond read.
P4's private-storage, same-user/root, port-squatting and transport risks apply
unchanged. There is no expiration in this decision; last-use time is not a lease.

**Acceptance.** SPEC T61 covers this amendment with the hardened P4 contract
above, including manage's full default-deny walk, all credential capability
sets, delete-hint parity, fixed refusal vocabulary, warning, immutable scope,
audit attribution, status-only lifecycle traffic, deadline derivation and the
bounded pending cleanup path. Joined verification and real desktop qualification
are still owed.

## Fresh-review follow-up — 2026-12-02

**Status:** Accepted. I apply the second static security review's named fixes
without expanding grant authority. This section governs T61.

Only a structurally valid, scope-authorized action on an existing target with
available budget gets a durable `requested` audit event before dispatch, then
an attempted `accepted` or `refused` outcome event. Malformed, scope, deadline,
queue-full, unknown-target and compose-layer 403 refusals produce no audit.
Replay of an already accepted delete receipt creates no new intent or audit
rows. Accepted operations and receipts retain principal `desktop:<id>`.
Failure to write the requested event prevents dispatch. Failure to append an
outcome must not mask either the real success or the real refusal. A mandatory
desktop-only `operation_command_accepted` event is committed in the same
transaction as the receipt and effect, carrying `principal_id` as `desktop:<id>`,
`operation_id` and `deployment_id`. Administrator activity shows the grant ID
and operation ID even if the separate action outcome append fails. The durable
requested intent retains the grant name and request key; it has no preallocated
operation ID.

Each live grant has eight audit attempts per rolling 60 seconds and 2,000 per
rolling seven days. One allowance reserves the requested/outcome pair (two
rows), not two attempts: at most 4,000 requested/outcome rows per grant per
rolling week. A single-receipt accepted attempt also writes one
`operation_command_accepted` identity link: about three rows per accepted
attempt, or about 6,000 rows per grant at the weekly cap, plus the lifecycle's
own events. This is an estimate, not a total upper bound: an action such as a
deployment-wide Stop can accept multiple instance receipts and add further
identity links. The existing instance and event-retention bounds still apply.
Attempt tracking is monotonic and bounded per live grant.
Minute exhaustion is retryable `queue_full`; weekly exhaustion is retryable
HTTP 429 `desktop_action_limit` with the closed reason/action above.
Other grants/admin callers are unaffected. Budgets reset on role restart or
grant reissue; grants cannot perform either administrative act.

The separate eight-status-reads-per-rolling-second limit, two status permits,
six event-poll read permits, four streams overall/two per grant and one command
slot are independent bounds. Grant action body reading is limited to 4 KiB
(privileged action bodies retain 1 MiB) and happens before the shared command
slot is acquired.

Restoring a pre-revocation backup with the same admin credential can restore a
revoked grant. I rotate that credential and restart the role after restoration,
before exposing the management listener. Ordinary revocation still invalidates
the unchanged token; restoration is the explicit exception.

The first widget consumer now uses grants. A desktop-VM check exercised real
Start/Stop/Delete operations and revocation on a custom stand-in process; it
did not exercise Park/Wake, a real engine or GPU. End-to-end private file/FD,
capability and closed-refusal handling still needs its own review.
Neither controller tests nor that stand-in check qualify an integration or
native engine.

## Consumer follow-up — 2026-12-03

Grant authentication uses the permission-specific closed words above, not
browser sign-in advice. Unsafe/missing token files are `desktop_storage_unsafe`;
duplicate names are `desktop_grant_name_taken` without replacing or widening
the existing grant.

CLI `queue_full` and `desktop_action_limit` errors preserve a valid HTTP
`Retry-After` as optional numeric `retry_after_ms`, a relative minimum delay.
The per-minute audit limiter now supplies its known reset delay as well as the
weekly limiter. No raw header crosses into error JSON. An authentication-ending
watch writes its closed terminal record and exits nonzero; cancellation and
stdout closure still succeed.

A completed `delete --stop` is two independently authorized/audited HTTP
commands and consumes two attempts; pending cleanup after Stop consumes one.
The eight-attempt limit is unchanged. A plain Delete of a stopped deployment
is one attempt. No pairing token or special accounting bypass is introduced.

Readers MUST ignore unknown fields and unknown action strings, while never
executing an unknown verb. This keeps a later additive capability from making
an otherwise compatible projection unreadable. CLI `not_found` continues to use
exit 2, shared with usage/input errors; the closed JSON code distinguishes them.
