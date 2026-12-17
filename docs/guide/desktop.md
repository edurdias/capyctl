# Desktop integrations

I use a desktop grant when a panel or local automation needs model status and
limited controls without the service administrator's credential. A grant is a
separate, named bearer credential: whoever holds its token has its scope on
this controller. It is not a browser sign-in, a service account or isolation
from other programs running as the same user. Desktop grants are available
from 0.3.0.

## Choosing a scope

The scopes are ordered `read` < `operate` < `manage`; each includes the previous
one. I choose the least authority the integration needs and name it so I can
recognize it later. `manage` is never a default.

| Scope | What it allows | Advertised `capabilities.actions` |
|---|---|---|
| `read` | Cached desktop status and filtered change notices. | `[]` |
| `operate` | Read, plus start, park and stop existing deployments; start and stop existing instances. | `["start","park","stop"]` |
| `manage` | Operate, plus delete an existing deployment and create, list or revoke inference keys. | `["start","park","stop","delete"]` |

Admin tokens and browser sessions advertise `["start","park","stop","delete"]`
in desktop status; their other authority is not advertised there. A parked
model uses `start`, labelled **Wake**. There is no instance park or instance
delete. State hints and capabilities answer different questions: a state hint
says what could work now; capabilities say what this credential may request.
I check both, ignore unknown verbs and never infer Delete from Stop.

No grant can create, replace or update deployments, preinitialize, evict another
model, read configuration or engine logs, install or register engines, manage
hosts, registries or bundles, open sessions, manage grants or start a service.
I cannot use a desktop grant directly for inference, but a `manage` grant can
create an inference key that calls every model. The only readable model view is
desktop status, not `/snapshot` or `/hosts`; events contain only generic
invalidations and cursors.

A scope cannot be edited. To widen or narrow access I issue a new grant and
revoke the old one. There is no expiration or automatic renewal: grants remain
valid until revoked, invalidated by admin rotation on role restart, or discarded
with reinitialized role state. A transient disconnect does not revoke a grant.
Any future power beyond the table needs a separate design amendment and review.

With `manage`, my desktop can list or create keys with `GET` or `POST /management/v1/inference/keys` and revoke a key with `POST /management/v1/inference/keys/{id}/revoke`. Creating a key returns its secret once. I keep it out of logs and never use my desktop grant as an inference key. Key actions name the grant in administrator activity, not in desktop status or its change notices.

## One grant from start to finish

This walk-through ran on a 0.3.0 standalone role with no deployments. The host
name is replaced with `gpu-box`. As the role's owner I issue a `read` grant
into a private directory; only metadata is printed:

```bash
install -d -m 0700 "$HOME/.keystone-desktop"
keystone desktop authorize --scope read --name desktop-panel \
  --token-file "$HOME/.keystone-desktop/desktop.token"
```

```text
Desktop grant authorized

  ID             01M9EARA7MBSR2P25CDVSQC95D
  Name           desktop-panel
  Scope          read
  Created (ms)   1796851116276
```

The panel reads status with that file and the management listener's loopback
address. It needs no role state and no admin credential:

```bash
keystone desktop status --address 127.0.0.1:7443 \
  --token-file "$HOME/.keystone-desktop/desktop.token"
```

```text
Keystone standalone · 0.3.0 · installation 01M9EAMBA5BHBD4F1TV5W7KECP · collected 1796851116304 ms

gpu-box: online · new starts: eligible
  gpu0 (discrete_gpu): 7.1 GiB in use / 16.0 GiB capacity · 8.9 GiB free · 0.0 GiB reserved · unavailable outside use · 129513 ms old (controller_observation)
  system (host_ram): 13.8 GiB in use / 57.2 GiB capacity · 43.4 GiB free · 0.0 GiB reserved · unavailable outside use · 129513 ms old (controller_observation)

No deployments yet — Open UI to add one.
```

A wider scope is a separate grant with its own file. Issuing `manage` prints a
warning on standard error:

```bash
keystone desktop authorize --scope operate --name desktop-controls \
  --token-file "$HOME/.keystone-desktop/controls.token"
keystone desktop authorize --scope manage --name desktop-admin \
  --token-file "$HOME/.keystone-desktop/admin.token"
```

```text
warning: this manage grant can delete deployments and create or revoke inference keys
```

```bash
keystone desktop grants
```

```text
ID                           NAME               SCOPE     CREATED (MS)    LAST USED (MS)
01M9EARA7MBSR2P25CDVSQC95D   desktop-panel      read      1796851116276   1796851116304
01M9EARNFBQYJWBAWR1AEFHVH5   desktop-controls   operate   1796851127787   -
01M9EARNFY99VZGCHYS8D6PCH8   desktop-admin      manage    1796851127806   -
```

What each scope adds shows in the `capabilities` block of
`keystone desktop status --json`, read with each token file in turn. `read` has
no actions, `operate` adds Start, Park and Stop, and `manage` adds Delete:

```text
{"actions":[],"cached_only":true,"credential_kind":"desktop_grant","desktop_grants":true,"grant_scope":"read","projection_version":1,"watch":true}
{"actions":["start","park","stop"],"cached_only":true,"credential_kind":"desktop_grant","desktop_grants":true,"grant_scope":"operate","projection_version":1,"watch":true}
{"actions":["start","park","stop","delete"],"cached_only":true,"credential_kind":"desktop_grant","desktop_grants":true,"grant_scope":"manage","projection_version":1,"watch":true}
```

This role had nothing to start or park, so the walk-through sends no action.
The commands are in
[Reading and controlling without admin state](#reading-and-controlling-without-admin-state).
One live check of them is recorded in the
[0.3.0 release notes](../operations/release-notes-0.3.0.md): on 2026-12-09, on
one x86-64 laptop GPU, an `operate` grant parked a running vLLM 0.35.0
deployment (GPU memory went from 12,289 MiB to 603 MiB) and woke it again
(12,217 MiB), and the model then answered an authenticated chat request. The
notes record no Delete under a `manage` grant against a real engine.

Each grant may send 64 action requests and try to open eight event streams per
rolling minute. Past either limit it gets `429 queue_full` with `Retry-After`;
[the other budgets](#what-a-stolen-token-can-do) are listed below.

I revoke a grant by name or ID. Its token is refused on the next request, and
the command exits 3:

```bash
keystone desktop revoke desktop-panel
```

```text
Desktop grant revocation complete

  Revoked   yes
```

```bash
keystone desktop status --address 127.0.0.1:7443 \
  --token-file "$HOME/.keystone-desktop/desktop.token"
```

```text
error [unauthenticated]: This desktop permission is missing, revoked or unreadable. Create the desktop permission again and save it in a private file.
```

With `--json` the same refusal is
`{"code":"unauthenticated","message":"This desktop permission is missing, revoked or unreadable. Create the desktop permission again and save it in a private file."}`.
I then delete the token file; revocation does not remove it.

## Issuing, listing and revoking

Only the local service administrator can issue, list or revoke grants. Browser
sessions and grants cannot. For a user-owned standalone role I run:

```bash
install -d -m 0700 "$HOME/.keystone-desktop"
keystone desktop authorize --scope read --name desktop-panel \
  --token-file "$HOME/.keystone-desktop/desktop.token"
keystone desktop grants
```

The target file must not already exist. For lifecycle controls I explicitly
choose `--scope operate`; for deletion I explicitly choose `--scope manage`.
Issuing `manage` also warns on standard error that this grant can delete
deployments and create or revoke inference keys. At most 16 grants exist; `desktop_grant_limit` means I must revoke
one before issuing another.

For an installed service I issue as its owner into a private transfer directory
(substituting the service's account and state directory if different):

```bash
sudo install -d -o keystone -g "$(id -gn keystone)" -m 0700 /var/lib/keystone/desktop-transfer
sudo -u keystone keystone --state-dir /var/lib/keystone desktop authorize \
  --scope read --name desktop-panel \
  --token-file /var/lib/keystone/desktop-transfer/desktop.token
sudo -u keystone keystone --state-dir /var/lib/keystone desktop grants
```

I deliver it privately to a fresh recipient-owned destination, not over an
existing credential (replace `me` with the desktop account):

```bash
sudo install -d -o me -g "$(id -gn me)" -m 0700 /home/me/.keystone-desktop
sudo install -o me -g "$(id -gn me)" -m 0600 \
  /var/lib/keystone/desktop-transfer/desktop.token /home/me/.keystone-desktop/desktop.token
sudo rm /var/lib/keystone/desktop-transfer/desktop.token
```

The private directory must be owned by the consuming user with mode 0700; the
token must be an owned mode-0600 regular file with one link, without symlinks.
Issuance creates exclusively and does not replace or loosen existing storage.
Unsafe storage is `desktop_storage_unsafe`. If delivery fails after issuance,
the CLI attempts to revoke the new grant before reporting failure.

Without `--token-file`, issuance prints the token once to a terminal and warns
on standard error. Non-terminal stdout is refused before issuance unless
`--print-token` explicitly requests it; that option conflicts with `--token-file`.
I prefer a private file so the token never enters shell history or logs.

To revoke, I run as the role owner, or use the installed-service form:

```bash
keystone desktop revoke desktop-panel
keystone desktop revoke --all
sudo -u keystone keystone --state-dir /var/lib/keystone desktop revoke desktop-panel
```

A grant ID also works in place of its name. Revocation closes its streams
immediately and refuses its next request; it does not undo an accepted action.
I remove the recipient's token file separately. An offline role still needs
revocation when it returns. Rotating the admin credential invalidates old grants
on role restart; reinitializing role state does not preserve them.

Restoring a pre-revocation database backup with the same administrator credential
restores the grant. After restoration I rotate that credential and restart the
role before exposing the management listener. Ordinary revocation still refuses
the unchanged token's next request.

## Reading and controlling without admin state

I select an explicit loopback IP and management port, then a private file or
inherited descriptor. The desktop account needs no role selection, service
state, admin credential or request journal. A remote URL or non-loopback address
is not accepted; the service must have a loopback-reachable listener.
A listener bound only to a network address cannot serve grant clients.

```bash
keystone desktop status --address 127.0.0.1:7443 \
  --token-file "$HOME/.keystone-desktop/desktop.token" --json
keystone desktop status --address 127.0.0.1:7443 \
  --token-file "$HOME/.keystone-desktop/desktop.token" --watch --json

# 3 is a descriptor number, not a token.
keystone desktop status --address 127.0.0.1:7443 --token-fd 3 --watch --json \
  3<"$HOME/.keystone-desktop/desktop.token"
```

With `operate` or `manage`, I take a deployment ID from that status and use the
same connection options for lifecycle commands:

```bash
keystone start deployment 01M5E0MPXN61STKHGZ6BTEFVM3 \
  --address 127.0.0.1:7443 --token-file "$HOME/.keystone-desktop/desktop.token" --json
keystone park deployment 01M5E0MPXN61STKHGZ6BTEFVM3 \
  --address 127.0.0.1:7443 --token-fd 3 --json \
  3<"$HOME/.keystone-desktop/desktop.token"
keystone stop deployment 01M5E0MPXN61STKHGZ6BTEFVM3 \
  --address 127.0.0.1:7443 --token-file "$HOME/.keystone-desktop/desktop.token" --json

# manage only: stop, confirm cleanup, then delete.
keystone delete deployment 01M5E0MPXN61STKHGZ6BTEFVM3 --stop \
  --address 127.0.0.1:7443 --token-fd 3 --json \
  3<"$HOME/.keystone-desktop/desktop.token"
```

The CLI reads only `GET /management/v1/desktop/status` for the ID/revision and
cleanup polling, never `/snapshot`, `/hosts` or administrative state. It sends
the existing action route with `expected_revision` and an idempotency key but
MUST omit `deadline_ms`; explicit grant deadlines are refused. The server
privately derives the configured normal action window. Admin/session requests
require a deadline. Acceptance is not proof that the engine finished its work.

Each grant invocation uses a fresh request identity. Grant mode refuses
`--request-id`, `--wait`, `--evict` and custom initialization timeouts rather
than silently ignoring them. I repeat a pending delete normally, without
`--request-id`; the server still checks state and cleanup on each request.

Plain delete is refused with `delete_requires_cleanup` until every instance is
stopped and cleanup is verified. `delete --stop` submits Stop first, then waits
up to a fixed **30 seconds** on cached desktop status for Stopped with no open
operation before submitting Delete. This client wait is not the deployment's
stop window. If cleanup cannot be confirmed, including an offline host or lost
connection, JSON reports `cleanup: "pending"` and leaves the deployment in place.
I check status and repeat the command later. The server never stops a model
implicitly to make deletion possible and rechecks cleanup before accepting it.

A completed grant-mode `delete --stop` uses **two** audit attempts: one for Stop
and one for Delete. If cleanup stays pending after Stop, only that first attempt
has happened. Plain Delete of an already stopped, verified deployment uses one.
The limit stays eight attempts per minute; Stop and Delete remain independently
authorized and audited, without a separate pairing protocol.

## Consumer contract

The authenticated `capabilities` block includes:

| Field | Meaning |
|---|---|
| `desktop_grants` | `true` when this role supports desktop grants |
| `credential_kind` | `admin`, `session` or `desktop_grant`, for the credential that produced this response |
| `grant_scope` | `read`, `operate` or `manage` for a grant; `null` for admin/session |
| `actions` | The verbs this credential may request, separate from current state hints |

For widget controls, I require `desktop_grants: true`,
`credential_kind: "desktop_grant"`, a scope I understand, a known verb in
`actions` and an allowed hint for that model. An admin projection is not proof
that the widget uses its own permission. Missing or unknown credential metadata
keeps the reader useful but controls read-only. Legacy watch decoding labels a
missing credential kind `unknown`, rather than inventing administrator access.

I require API/schema/projection version 1 and cached-only semantics; watch also
requires `watch: true`. I **ignore unknown fields and unknown action strings**
instead of refusing the projection. I never execute a verb I do not understand.
A later action or scope must not make an existing status reader fail.

For retryable CLI errors, optional `retry_after_ms` is a minimum delay in
milliseconds, not a timestamp or raw HTTP header. It carries a valid
`Retry-After` for `queue_full` and `desktop_action_limit`. I respect it when
present and use bounded backoff otherwise.

Under a grant, `unauthenticated` means: "This desktop permission is missing,
revoked or unreadable." The action is: "Create the desktop permission again and
save it in a private file." It never asks the desktop account to sign in to a
browser. An authentication-ending watch emits its closed record and exits 3;
intentional cancellation or stdout closure still exits 0.

An unsafe or missing token file is `desktop_storage_unsafe`, not a generic
request refusal. A duplicate grant name is `desktop_grant_name_taken`; I choose
another name or revoke the old permission before issuing its replacement.


## Display and refusal rules

I use the [compact status contract](controller.md#compact-desktop-status), not
raw management events or diagnostic messages, for the panel. Missing memory is
unavailable, not zero; old memory keeps its actual age and is marked old after
30 seconds. A server's old reports hold back **Start/Wake only**. A standalone
refreshes memory at action admission, so its old cached figures alone do not
disable Start/Wake. Missing/invalid samples or unknown memory kinds still do.
I follow the model's action hint rather than reapplying an age rule locally.
Park, Stop and Delete never depend on memory age. Park also needs the revision's
engine and residency to support it; otherwise I use Stop. State, credential and
host connectivity still apply. Offline or unknown placements disable every
control; a connection failure never proves a model stopped. The server checks
every action again, and the panel never requests eviction automatically.

I show only the fixed reason/action pair for a closed refusal code, not the
command's raw message or details. Unknown codes use the generic failure advice.
Request-side refusals are `desktop_scope_refused`, `invalid_request`,
`unauthenticated`, `queue_full`, `desktop_action_limit`, `not_found`,
`method_not_allowed`, `unsupported_media_type`, `body_too_large`,
`deployment_already_running` and `unsupported_capability`. None becomes a
deployment's `last_problem`. Canonical grant action refusals preserve
`Retry-After` as well as the status, code and retryability.
The [errors guide](errors.md#desktop-grants-and-lifecycle) explains authentication,
scope, storage, budget and cleanup refusals. Grant action audit records identify
the grant by ID and name in administrator activity; the grant itself cannot read
that broader activity stream.

## What a stolen token can do

- **Read reveals workloads.** Names, states and memory figures are private even
  without prompts or responses. I keep caches private and out of lock-screen
  notifications, and never put a token in arguments, environment variables,
  desktop settings, menu files or logs.
- **Operate can interrupt every deployment.** There is no per-deployment allowlist.
  Stop blocks on-demand activation until someone starts that deployment again.
  After theft I revoke the grant and restart affected models.
- **Manage can stop and delete every deployment, on every host.** Delete frees
  names, routes and instance rows and tombstones the deployment. Revisions,
  operations and journal remain physically retained for audit, but settings and
  revisions are unavailable through the product. Model files, engines and their
  registrations, original deployment files and logs stay. I revoke and redeploy
  from saved files or in the UI under new IDs; UI-only settings need reentry.
- **Manage can create and revoke inference keys.** Revoking a stolen grant
  blocks further key changes but leaves keys it already created usable. I check
  administrator activity for that grant's ID and revoke those keys separately.
- **File permissions are not same-user isolation.** A malicious program running
  as the desktop user can read the token. Root or a compromised role/controller
  is also outside this protection.
- **Loopback is not remote access.** Forwarding headers are refused. A header-free
  tunnel opening a real loopback connection looks local, so I do not expose one.
- **Port squatting can steal a token.** While the role is down, another local
  user may bind its unprivileged port and capture the bearer token the CLI sends.
  A privileged management port with the matching service bind capability is a
  current mitigation. Reserving ephemeral ports alone does not prevent explicit
  binds. Socket activation and challenge-response are not implemented. After a
  suspected squat I revoke and reissue. Admin-token commands share this exposure;
  their resolved management connection also carries that token unencrypted.
- **Credential file checks are Linux-only.** Other platforms fail closed rather
  than skipping `/proc/self/fd` validation.

Status has two concurrency permits and eight reads per rolling second per grant.
Event polling has six separate read permits; streams allow four overall/two per
grant. A grant may try to open eight streams per rolling minute, even when it
disconnects immediately. All grants share one command slot after body reading.
Body readers allow one per grant and four overall, separate from command capacity.
Grant action bodies are limited to 4 KiB; privileged action bodies retain 1 MiB.
Each grant may send 64 action requests per rolling minute. Creating or revoking
an inference key counts toward the same limit as a deployment action. It applies
before the controller reads the body or looks up the target, even if the
request would not produce an audit entry. Exceeding either request limit
returns `429 queue_full` with `Retry-After` for that grant.
Each live grant has eight audit attempts per rolling 60 seconds and 2,000 per
rolling seven days. One allowance reserves requested plus outcome (two rows,
up to 4,000 such rows weekly). Accepted operations also have identity links.
A request that stops several instances can create several operation links;
those and normal lifecycle events are additional to the 4,000-row figure.
Minute exhaustion is retryable `queue_full`; weekly exhaustion is retryable
`desktop_action_limit`. Tracking is monotonic and bounded.
Other grants/admin capacity are unaffected. Budgets reset on role restart or
grant reissue; grants cannot perform those admin acts. I respect `Retry-After`.

Only structurally valid, scope-authorized actions on existing targets with
available budget get a durable requested audit, then an attempted outcome.
Malformed, scope, deadline, queue-full, unknown-target and compose-layer 403
refusals produce no audit. Accepted delete replay adds no intent/audit rows.
An outcome append failure must not mask a real success or refusal. Administrator
activity still shows the grant ID linked to the accepted operation ID even if
the separate action outcome is missing. The requested activity identifies the
grant by name and ID; grants cannot read this broader activity.

The first widget consumer now uses grants. A desktop-VM check exercised
Start, Stop, Delete and revocation with a custom stand-in process, not a real
engine or GPU; Park and Wake were not exercised there. Its private file/FD
handling, authenticated capabilities and closed refusals still need their own
review. The [desktop contract](../design/adr/0046-desktop-status.md) records the
consumer corrections. The 0.3.0 release notes record one check against a real
engine, the park and wake under an `operate` grant
[described above](#one-grant-from-start-to-finish): one deployment, one engine
version, one machine. CPU/Fake tests and the stand-in check are not
native-engine or GPU-power qualification.
