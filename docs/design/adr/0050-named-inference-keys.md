# ADR 0050 — Named inference keys for individual clients

**Status:** Proposed (owner approval required; next minor release, not 0.2.1).
**Amends if accepted:** SPEC §§10, 13.3, 14 and 16.5; ADR 0019's single inference key; ADR 0040's management-authorized playground composition.
**Related:** [Issue 356](https://github.com/edurdias/capyctl/issues/356), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0040](0040-web-ui.md); ADR 0046, “Cached desktop status, subscription and local grants”, on `feat/desktop-status`.

## Context

The owner decided on 2026-12-03 to put named inference keys in the next minor release. A desktop integration needs “a key for this agent that I can cancel”. Today every client of one server or standalone role shares its inference key. Removing a client's local copy cannot revoke access, and replacing the shared key disrupts every client.

I propose a separate, named inference credential for each client. This record is a design for approval, not an implementation or a claim that the commands below work in 0.2.0.

### What exists today

The [network guide](../../operations/network-access.md#default), [request guide](../../guide/requests.md#the-api-key) and [configuration reference](../../operations/configuration.md#secrets) describe a generated 256-bit inference key:

- Standalone writes 64 hexadecimal characters to `<state root>/identity/credentials`, alongside the distinct `admin_token`, on first start. `crates/capyctl-config/src/defaults.rs` creates the credentials file exclusively with mode 0600 and its private directories with mode 0700. It draws both secrets independently from the operating system. `crates/capyctl-cli/src/roles.rs` reads `api_key` at startup and refuses missing or unreadable credentials; it has no fallback key.
- A server's `init server` writes independent `api_key` and `admin_token` values to `<identity_dir>/server-credentials.json`. `crates/capyctl-cli/src/remote_roles.rs` loads them. `crates/capyctl-agent/src/identity_storage.rs` requires an owner-owned, mode-0700 identity directory and owner-owned, regular, single-link mode-0600 bundles, with protected ancestors and no symlink aliases.
- Both raw secrets are therefore stored in the protected credentials file today. Management retains a SHA-256 digest in its verifier, not a raw token (`crates/capyctl-management/src/lib.rs`, `ManagementCredentials`). It also checks that the management and inference secrets differ. Browser sessions and sign-in links are stored only as SHA-256 digests, with separate random IDs and session metadata ([ADR 0040 §§2–7](0040-web-ui.md)). They are not copies of the inference key.
- `crates/capyctl-router/src/lib.rs` accepts only the inference key on the public inference routes, compares it in constant time and checks it for every request, including `GET /v1/models`. The administrator's token is never an inference credential. The separately management-authorized playground uses an internal keyless router; it does not make a management token valid on the public inference listener.
- A server verifies the client's key at its router, not again at host ingress. `crates/capyctl-router/src/forwarders.rs` builds forwarding credentials from the leased launch. Host ingress verifies a different, generation-bound gate key (`crates/capyctl-agent/src/ingress.rs`, `authorize`), then rebuilds the engine request with the launch's native key where applicable. It never receives the client's inference key. These per-launch gate/native engine keys are not client credentials and are not managed by this proposal.
- A standalone verifies the client at its router and uses its existing local launch/guard path afterwards. A host role has private ingress, not a public inference listener.

There is **no configuration setting containing an inference key value**. `listeners.inference.authentication: api_key|none` selects whether authentication is required; `--no-inference-auth` and `CAPYCTL_INFERENCE_AUTH` override that choice. The setting is under `server.` in a standalone document. It does not supply a secret and has no precedence over a key store because no such store exists today.

The 0.2.0 notes' [Configured inference limits](../../operations/release-notes-0.2.0.md#new-features) means concurrency follows a deployment, not a caller. Queue, body-byte, deadline and running-request bounds are shared; none identifies or limits an individual client. [Data retention](../../operations/data-retention.md) describes temporary request records containing deployment/launch/request/router-session identifiers, not client identity. Latency and load figures are in memory until restart; current trace attributes do not identify the inference caller. A router session is not a browser session or a user.

ADR 0046's desktop grants supply useful patterns: 256-bit prefixed tokens, hash-only storage with independent IDs, private one-time delivery, a store migration, bounded last-use writes, audit attribution and next-request revocation. Grants also have separate read/stream/command and audit budgets. They authorize local status and selected management actions, **not inference**. This record reuses credential handling, not their authority or their budgets.

## Decision

### 1. One management surface, two kinds of administrator

I propose these commands on a running server or standalone role, through the existing local role/credential resolver. Text is the default; `--json` and `--format json` follow ADR 0021.

| Command | Meaning |
|---|---|
| `capyctl inference keys create NAME [--key-file PATH] [--deployment NAME_OR_ID]... [--api KIND]... [--expires-in DURATION]` | Create a new key; deliver its secret once. Omitted restrictions mean all deployments and all API kinds. |
| `capyctl inference keys list` | List metadata, never secrets or hashes. |
| `capyctl inference keys revoke NAME_OR_ID` | Revoke one key, including `default`; no restart. |
| `capyctl inference keys revoke --all` | Revoke every key, including `default`; useful after theft or restoring a backup. |
| `capyctl inference keys rename NAME_OR_ID NEW_NAME` | Change the label only, without changing the secret, ID, scope or expiry. |

There is no rotate command in the first version. I create a replacement under a temporary name, install it in the client, revoke the old ID, then optionally rename the replacement. This allows deliberate overlap during handover and does not pretend CapyCTL can atomically update another program's credential file. Scope and expiry are immutable: changing either also means create and revoke.

The management API has these routes under `/management/v1/inference/keys`:

| Method and suffix | Request and result |
|---|---|
| `POST /` | JSON `name`, optional `deployment_ids`, `api_kinds`, `expires_in`; HTTP 201 with metadata and `key` once. CLI deployment names resolve to IDs before submission. |
| `GET /` | HTTP 200 with `keys`, an array of metadata. |
| `POST /{name-or-id}/revoke` | Empty JSON object; HTTP 200 with the revoked ID. |
| `POST /revoke-all` | Empty JSON object; HTTP 200 with the number revoked. |
| `POST /{name-or-id}/rename` | JSON `name`; HTTP 200 with updated metadata. |

The collection path has no required trailing slash. A path selector is URL-encoded; an ID is preferred for automation. Metadata is `id`, `name`, `created_at_ms`, nullable `last_used_at_ms`, nullable `expires_at_ms`, `expired`, and the deployment/API restrictions. Deployment restrictions include stored IDs and their current display names when available, not deployment configuration. Creation of the migrated key records the migration time, with `origin: legacy`; its original creation time is unknown. Newly issued keys have `origin: issued`.

The existing administrator credential and an authenticated browser session may list and manage inference keys. Browser requests retain every cookie, UI-header and origin check from ADR 0040; remote use requires its opt-in management access. The administrator bearer token retains its existing local-peer and forwarding-header restrictions. A desktop grant may do **none** of these operations, even with `manage` scope. A later amendment would be needed to change that. An inference key may not manage itself or other keys.

I use the existing management error envelope: 400 `invalid_request` for invalid names, restrictions or durations; 404 `not_found` for a missing selector or deployment; 409 `inference_key_name_taken` for duplicate names and `inference_key_limit` at the count bound. Unauthenticated requests remain 401; desktop grants retain their uniform scope refusal. All metadata and issuance responses are `Cache-Control: no-store`. No new unauthenticated discovery route is added.

### 2. Secrets are recognisable, random and delivered once

A new bearer value is `inference_` followed by 64 lowercase hexadecimal characters: 74 characters in total, carrying 256 random bits from the operating system. The prefix distinguishes it from the unprefixed administrator token and ADR 0046's `desktop_` grant. Prefixes describe a credential type; they do not grant authority. The unchanged legacy key is the one deliberate unprefixed exception.

The server stores only SHA-256 of the complete bearer value. A random, independent ULID with the public prefix `ik_` is its ID, never its digest or part of its secret. Password stretching is unnecessary for a randomly generated 256-bit secret. The raw key exists only in the creation response, the CLI's delivery buffer and the client's chosen storage. No list, rename, audit or error response can recover it. Losing it means revoke and create again.

With `--key-file`, the CLI prints metadata only. It uses ADR 0046's private-file rules: an owner-owned mode-0700 parent, protected ancestors, an exclusively created mode-0600 regular single-link file, no symlinks or overwriting, and no permission repair of somebody else's file. Validate the destination before issuance; flush the file before reporting delivery. If delivery fails after creation, attempt revocation by the returned ID, remove only the file this invocation created, and report the ID and whether revocation succeeded. An unavailable role may leave a live key that the owner must revoke later. A lost issuance response is never a reason to mint silently again: list the chosen unique name, revoke that ID, and retry explicitly.

Without `--key-file`, print the key once to terminal stdout with a stderr warning to save it privately. Refuse non-terminal stdout before minting; automation uses `--key-file`, not shell redirection. This also applies to JSON output: without a file its one-time creation result contains `key` only on a terminal; with a file it contains metadata only. The API returns the secret once because the web UI needs to copy it; it never includes it in a URL. The key must not appear in argv, role logs, events, tracing, notifications or shell history. Extend credential redaction to recognise the new prefix before shipping.

### 3. Scope is inference only, with optional restrictions

A key always authorizes only the public inference surface: model discovery and requests for allowed deployments. It never authorizes management, status, lifecycle commands, engine controls, the playground or desktop grants. Keep the administrator token, browser cookie, desktop grants and launch credentials invalid as public inference credentials (SPEC §13.3, T37).

An optional deployment allowlist resolves existing names or IDs to **stable deployment IDs at creation**. No wildcard, checkpoint/repository identity, future name reservation or separate model-name policy is added. The client's `model` still names a deployment's public serving route. A rename of that deployment keeps permission; deletion and creation of another deployment under its old name does not inherit permission. Revisions of the same deployment remain allowed, subject to API restrictions. The operator must trust the administrator not to replace that deployment's model with something different.

An optional API allowlist uses the existing spellings `chat`, `embeddings`, `extractions`, `decisions`. It combines with deployment scope by intersection. In particular, decisions and extractions share `/v1/systemone`; the deployment's frozen `api`, not the body or path alone, selects the kind. An explicit empty list, unknown kind or unknown deployment is refused, not interpreted as unrestricted. Each allowlist has at most 64 entries; duplicates are invalid.

`GET /v1/models` returns only enabled routes allowed by **both** restrictions, with the existing discovery shape and no wake. A syntactically valid request for a deployment outside either restriction gets the same HTTP 404 `unknown_model` envelope and message as an unknown model, never a 403 naming what exists. Resolve the route and apply permission before API-mismatch details, extraction schemas, activation, admission or forwarding. Do not disclose the hidden deployment's API, field types or current state. Normal malformed-body errors still apply where a model cannot be extracted. This hides names and metadata, not every possible timing side channel.

`--expires-in` is optional, defaults to no expiry, and accepts a positive integer duration with `s`, `m`, `h` or `d`, from one second through 365 days. The API `expires_in` uses the same string grammar. Store an absolute UTC expiry calculated by the role, not a client clock. Check it on every authentication, including an already-open keep-alive connection's next request. Expired and revoked credentials get the same 401 `unauthorized` as an unknown key. A clock rollback can delay expiry; the owner keeps the role's clock correct and uses revocation when access must end now.

I add **no per-key rate, concurrency, token or spend cap in the first version**. The existing deployment and shared router bounds continue to apply across keys; another key does not multiply those bounds. This supplies independently revocable access without inventing a second queue or a quota promise that cannot account for uncertain engine work. It does not guarantee fairness: one allowed client can consume the deployment's available capacity. ADR 0046's per-grant status, stream, action and audit budgets protect different management work and must not be copied as inference limits. A later per-key cap needs its own scheduling and cancellation design.

### 4. One verifier per inference authority

Load the bounded key table from the store at startup into a shared in-memory map keyed by the presented bearer value's SHA-256 digest. Hash the bounded input once; verify a candidate digest with a constant-time comparison, using a dummy comparison on a miss. Hash-table lookup itself is not a claim of constant-time execution. Do not scan raw secrets, allocate per stored key, read SQLite or take its read permits on every authentication. Carry the matched immutable key ID and scope as the request's principal, not its secret.

Authenticate every inference request before reading trace headers or the body. Reject duplicate Authorization headers and enforce bounded bearer syntax; accept the Bearer scheme case-insensitively as today. The legacy exception accepts exactly the migrated value through its digest, not arbitrary unprefixed credentials. The administrator's digest is explicitly excluded from inference registration and authentication, preserving the current distinctness check after the legacy plaintext field disappears.

Create, rename and revoke serialize through this verifier and the authoritative store writer. Commit the state change and its audit event first, then publish the updated table before releasing the mutation barrier or returning success. Authentication cannot use an old snapshot across that boundary. A failed durable write leaves the old verifier state and reports failure. Failure to publish committed state closes inference admission until the table reloads; it must not leave a revoked key accepted. A process crash reloads committed state before opening inference. No background poll or restart is needed for revocation.

Revocation is effective for **new authentications immediately**, including new requests on existing HTTP connections. A request that already passed authentication may finish, even if it is still queued or waiting for activation. An in-flight non-streaming request finishes; an open stream finishes. Expiry has the same rule. Revocation does not cancel or replay engine work and does not change conservative request accounting (SPEC §10, T17/T19). This differs from desktop grants, whose open management event streams close on revocation. To halt already accepted inference, the administrator uses the existing Stop and cleanup path.

On a server-plus-hosts installation the **server's router alone** verifies named client keys and scope. Hosts never receive client keys, their digests or the key table. Existing server-to-host, generation-bound ingress gate authentication stays in use; ingress then uses the existing native launch credential for the engine. Do not forward the original Authorization header, or add a caller-key header. A host cannot keep accepting a revoked client by caching a stale copy: it never had that credential. It still enforces its launch, path, body and engine contract.

Standalone owns the same store/verifier boundary at its public router, before its local launch/guard path. Host roles expose no key-management surface. The internally management-authorized playground retains its separate principal (`management` for accounting); do not replace it with a reusable all-model inference key.

This requires an upgraded server or standalone role and a supporting CLI/UI. An older CLI or server reports an unsupported command/route; a helper must stop, not fall back to copying `default` or using an administrator token for inference. No host wire-protocol change or named-key host capability is needed: existing eligible hosts still accept the same gate credentials. The normal server-first upgrade and ADR 0017's version/capability rules still govern host compatibility. This is not permission to bypass those checks.

### 5. Durable migration and configuration compatibility

Add an `inference_keys` table to the server/standalone store with the digest, ID, name, scope, origin, creation, expiry and last-use metadata. Use the store's owner-only database and sidecar protection (private directories 0700, files 0600). Assign the next available schema migration at integration, not a guessed number that collides with the desktop branch. The marker described below is part of the durable store too.

On the first upgrade start, under normal exclusive role ownership and before serving:

1. Read and validate the existing protected credentials with the old rules. Refuse a missing, unreadable, empty or administrator-equal inference key; never generate a substitute for lost state.
2. In one transaction import its digest as `default`, with a fresh ID, all deployments/API kinds, no expiry and null last use. Commit a durable “legacy inference key imported” marker and a migration audit event. The exact old bearer value continues to work; no client reconfiguration is required.
3. Atomically rewrite the protected credentials file/bundle without `api_key`, preserving `admin_token` and unrelated identity fields, then sync the replacement and directory. Version the server credential bundle as version 2 and update both roles' credential readers for the post-migration shape; the store marker distinguishes standalone cutover. If cleanup fails, refuse to open listeners until it succeeds. The migration never stores a plaintext copy or creates a backup containing the raw key.
4. On restart, a committed import marker means finish any pending plaintext removal, **never reimport** a remaining field. If the transaction had not committed, the original protected file is still the source. Do not remove the plaintext first. Test both crash boundaries.

Only the hashed store is authoritative afterwards. Revoking `default` remains effective across restart; editing or restoring an `api_key` field alone cannot recreate it. An unexpected legacy field after cutover is removed under the same rule, not treated as configuration. Existing client copies and older backups still contain their secrets; deleting the current file field is not secure erasure of snapshots or storage media. An owner who has not kept the old value cannot retrieve it after migration and must issue a replacement.

For a fresh installation there is no legacy import and no automatically saved plaintext inference key. Start with the hashed table empty and authentication enabled: every public inference request is refused until the owner runs `create`. The management credential is still generated through the existing protected path. The operator sees a startup/status instruction to create an inference key; no secret is printed at start. This intentionally changes first-client setup, not upgraded clients.

The schema and credential-file change are **durable-state changes for a minor release**, not a 0.2.1 patch. Back up the complete role state before upgrade. An old binary must refuse the newer schema; replacing only the binary is not rollback. Restore the matching pre-upgrade state and binary to roll back.

No per-client secrets in YAML, environment or generic `--set` are added. The existing authentication-mode precedence stays flag, environment, document, default. In `api_key` mode only non-expired stored keys work; `default` has no exemption and can be revoked. In `none` mode all callers remain unauthenticated and unrestricted, even if they present a stored or revoked key: there is no meaningful key revocation or scope guarantee with authentication disabled. Keep the existing non-loopback warning and show that named-key restrictions are inactive. Explicitly opting out of authentication does not authorize management tokens; it bypasses inference authentication for everyone.

Unlike desktop grants and browser sessions, inference keys are **not invalidated by administrator-token rotation**. Changing a management credential must not unexpectedly break all inference clients. Preserve the no-equal-credential check when rotating it. The owner revokes inference keys explicitly when needed.

### 6. Accounting, activity and privacy

Use the immutable key **ID**, not its mutable name, as the caller label on router request metrics and temporary request records. Keep existing deployment-wide metrics; expose per-key breakdowns only on authenticated management metrics. Bound their in-memory lifetime to the role process and their series count to 64 key IDs: drop a revoked/expired key's series after its accepted work drains, and refuse new series rather than evicting live accounting when full. Public per-request metrics do not reveal other keys or their labels. No raw key or digest is a label, and no caller identity is sent to hosts or engines. Traces gain no caller attribute in this version; a later export decision must document collector retention.

The administrator's Activity view shows create, rename and revoke events with key ID, name, time and actor (`admin` or browser-session ID), plus active inference counts and last-used time by ID/current name. It does not create a permanent request history. Rename events hold old and new names; a name reused after revocation does not merge identities. Historical key names may reveal which agent or person called: names are private metadata, not anonymous labels. The desktop status projection exposes **nothing** about keys: no key list, names, IDs, scopes, counts, last use or creation controls. An inference request does not become a desktop key event.

Reuse the existing bounded management event store for the key-management audit trail, not the never-pruned lifecycle journal. Creation, rename and revocation require their event in the same durable transaction, with metadata only; failed authentication and every inference request do not generate audit rows. Retention remains 7 days, at most 100,000 rows and 64 MiB, pruned on writes. It is a bounded operational trail, not a tamper-proof compliance log. Desktop grant action/audit budgets are not extended or consumed by key management, which grants cannot invoke.

Update `last_used_at_ms` only for authenticated, unexpired use; it records authentication, not a successful model answer. Keep the current value in memory and write through at most once per minute per key, as for grants. List uses the live value; a crash can lose the unflushed last minute. No write after revocation may recreate a deleted row. Durable metadata/digests last until revocation; expiry alone leaves a visible expired row until the owner revokes it. Revocation deletes the key row and digest; existing request records retain only the ID until their ordinary completion/failure/cleanup deletion. Old records decode with a null caller ID, never a guessed `default`.

This is new stored information about **who called**, even without prompts. Request records keep the ID only for their existing in-flight/uncertain lifetime; per-key figures remain in memory until restart or earlier series removal; last use survives restart until revocation; key-management names/actors remain in bounded events until pruned. Role logs keep their existing external retention and must not gain per-request key labels. `retention: zero` still forbids content, not these necessary identifiers and bounded administrative events. The implementation must update [Data retention](../../operations/data-retention.md), its summary table and restore instructions, plus the request, network and configuration guides. This design-only PR does not describe the proposal as released behavior there.

### 7. Web UI, names and bounds

Add an **Inference keys** page to the management web UI: list name, ID, creation, last use, expiry and restrictions; create with explicit restriction/expiry choices; show/copy the secret once; rename; revoke with confirmation naming the key. Warn before revoking `default` or all keys because clients will stop authenticating. After closing the one-time dialog or reloading, the key cannot be shown again. Keep its value only in transient component memory, not URLs, local/session storage, saved playground state or notifications. A copy action is deliberate; the user's clipboard remains outside CapyCTL's control.

At most **64 unrevoked keys**, including migrated `default` and expired rows, may exist. Revocation frees a slot. Check the count and name uniqueness transactionally, not only in the UI. A bound of 64 suits a personal installation and keeps authentication, metadata and metric cardinality small. No unbounded revoked-key table is added; the bounded event store retains recent history.

Names are unique within the role, case-sensitive, 1–64 UTF-8 bytes, with no leading/trailing spaces, slash or backslash; `.` and `..` are forbidden selectors. Reserve the `ik_` prefix for IDs so name-or-ID selection cannot be ambiguous. Reuse `capyctl_config::custom::validate_build_fingerprint`'s visible-text mode and byte bound, which rejects control, format, invisible, separator and default-ignorable characters; do not invent a weaker validator. Apply the extra selector rules afterwards. Preserve accepted Unicode bytes without case folding or normalization. Names are plain text in the UI, never HTML. Prefer IDs for scripts and do not put secrets or personal data into names.

Restoring a backup taken before revocation **brings the revoked key back**, as it does for desktop grants. Before exposing the restored inference listener, run `capyctl inference keys revoke --all` and issue replacements; update clients, then reopen network access. Administrator-token rotation alone does not revoke named inference keys. Restoring only older credentials is not a supported state rollback and cannot override the store. Reinitializing all role state starts a fresh empty key table, not inherited authorizations.

### 8. Threat model in plain words

A stolen named key can discover allowed models, call them, wake or switch them through ordinary inference policy and consume their available compute until expiry or revocation. It can keep already accepted work or a stream running after revocation. With unrestricted scope, that means every deployed model. Naming a key does not bind it to a person, machine or agent process: anyone holding it can use it.

It cannot create or list other keys, change deployments or configuration, stop engines through management, register code, enroll hosts, mint browser sessions or use a desktop grant. Normal inference can still cause on-demand activation and eviction under existing policy; “inference only” does not mean no resource effects. Hash-only server storage limits exposure from a read-only database leak, not from a compromised controller, root or the client holding the plaintext. File modes do not isolate mutually hostile programs running as the same user. The key does not create a private cache partition; existing `cache_salt` behavior is unchanged.

Keys are not a substitute for network controls. Plain HTTP leaks bearer keys, prompts and answers to anyone able to observe that network. Keep the key on, use a private encrypted network or TLS proxy, and limit who can reach the inference listener. Scope and revocation do not stop connection floods, prevent a stolen key being copied or prove a server's identity to a client. A local process impersonating a stopped listener can capture a client's bearer value; no new transport-authentication promise is made here.

## What the operator sees

These commands are **illustrative proposals**, not commands to run against the released CLI. I run them as the role owner, using its existing protected administrator credential through normal CLI resolution. The desktop helper never reads or retains that credential.

```bash
# I create the private destination as the desktop user.
install -d -m 700 /home/me/.config/capyctl-agent

# I run this once as the role owner; --key-file prints metadata, not the key.
capyctl inference keys create pi-client \
  --deployment coding-model --api chat --expires-in 90d \
  --key-file /home/me/.config/capyctl-agent/inference.key --json

capyctl inference keys list
capyctl inference keys rename pi-client coding-agent
capyctl inference keys revoke ik_01M5E0M1C4VQT1DXDZNMJ75NRN
```

`pi-client` is an example of the helper's `pi-<host>` naming pattern; choose a client label before creation. Revocation uses the returned ID, shown below as an illustrative value. A typical metadata result is:

```json
{"id":"ik_01M5E0M1C4VQT1DXDZNMJ75NRN","name":"pi-client","created_at_ms":1800000000000,"last_used_at_ms":null,"expires_at_ms":1807776000000,"expired":false,"origin":"issued","deployment_ids":["01M5E0MPXN61STKHGZ6BTEFVM3"],"api_kinds":["chat"]}
```

The Omarchy **Configure agent** helper asks the owner to run that one credentialed creation command, just as grant issuance already requires an owner action. It proposes a validated `pi-<host>` label, the chosen deployment and chat API, and a desktop-user private key-file destination. It configures the agent with the inference base URL and that file, and records the returned key ID in private integration metadata. It must not copy `default`, request an administrator token from the desktop grant or put a secret in command arguments. For a service running as another user, the owner arranges deliberate private delivery/ownership as for grants, without weakening the administrator file or adding broad sudo access.

On **Unconfigure**, the helper asks the owner to revoke the recorded ID through the CLI or signed-in Keys page, then removes its own agent configuration and private key copy. Neither the inference key nor the desktop grant can revoke it automatically. If the role is offline or the owner has not authorized revocation, unconfigure must say **key revocation pending** and retain the non-secret ID needed to finish; deleting a local file is not reported as revocation. A repeated owner revocation can be checked by listing: an already absent ID is no longer active. Helper implementation and desktop qualification are outside this design PR.

## Consequences

I can remove one client's future inference access without changing every other client. Stable IDs separate attribution from labels, and restrictions follow deployments rather than recycled names. The existing key continues unchanged for upgraded clients, but becomes unrecoverable from the role after plaintext cleanup. New installations need an explicit key-creation step.

The cost is a schema/credential migration, a shared verifier with a precisely ordered revocation boundary, new caller metadata, administrative UI/CLI/API work and documented backup recovery. No host replication, gateway or engine-key changes are needed. Keys provide revocation and scope, not per-client fairness, automatic cache isolation, management access or termination of already accepted work. A restored backup can restore access that had been revoked.

## Alternatives

- **Per-client keys in the configuration file only.** This could avoid a management page, but would keep recoverable secrets in configuration/backups and require editing/reloading role configuration for every client. It gives a desktop helper no safe one-time delivery or immediate revoke boundary. I choose the hash-only store as the sole source of truth.
- **Reuse desktop grants for inference.** A grant is a local status/lifecycle permission with different routes, peer restrictions, budgets and stream-revocation behavior. Adding inference would broaden an existing credential and give it an unrelated resource-consumption path. I keep these credential types separate.
- **An external gateway.** It can supply stronger quotas, identity providers and TLS today, but adds another service and does not give CapyCTL's owner a built-in per-client lifecycle or attribution. It remains useful for public or multi-user deployments; it is not a prerequisite for this personal-installation feature.
- **Keep the single key or add a rotate convenience first.** Shared-key rotation still disrupts unrelated clients. A rotation convenience cannot safely change an agent's stored copy; explicit create, install and revoke expresses that boundary without another operation type.

## Implementation acceptance (after approval)

A later implementation must cite its governing requirement inline and tag tests with the existing acceptance-matrix IDs, following AGENTS.md and SPEC §20. No new matrix numbers are reserved by this design.

| Matrix | Required evidence |
|---|---|
| T03, T37 — private state and credential boundaries | Prefix/entropy and independent IDs; hash-only storage; private exclusive file delivery including failure cleanup; all terminal/JSON secrecy paths; duplicate headers; admin/session/grant/launch-key separation; no secret in logs, traces, events, desktop projection or engine/host requests; count/name/restriction validation. |
| T02, T03, T37 — migration and compatibility | Server and standalone unchanged legacy value; no reimport after revoke; both migration crash boundaries and removal failure; post-migration credential readers; empty fresh installation; no config secret precedence; old schema refusal; backup restore resurrection and revoke-all recovery; administrator rotation keeps keys valid. |
| T17, T19, T37 — request authorization and accounting | Every endpoint and keep-alive request checks current scope/expiry; restricted discovery; hidden and unknown models share refusal; System One kind resolution does not leak schemas; no activation on refusal; immediate new-request revocation during concurrent load; accepted queued work and streams finish; request lease cleanup and null old caller IDs; shared limits remain shared. |
| T37 — UI, integration and retention | One-time create/copy, rename/revoke and no persisted browser secret; session origin checks; desktop grants cannot manage keys; Configure/unconfigure ID and pending-revocation handling; bounded metadata writes/series/events and documented retention; skew refuses rather than falling back to shared/admin secrets. |

A bounded authentication micro-benchmark should cover 1 and 64 keys, valid and invalid presentations, and create/revoke contention without store reads on the authentication path. A later server/standalone integration check must capture the forwarding headers to show that hosts still see only gate credentials. CPU and Fake-engine tests are not native-engine or desktop-integration qualification; this proposal performs neither.

## Owner approval questions

1. Do I keep the first version free of per-key quotas, with optional deployment/API restrictions and expiry but shared inference limits?
2. Do I allow browser sessions as well as the local administrator to manage keys, while keeping desktop grants excluded and requiring owner-assisted Configure/unconfigure?
3. Do I approve plaintext legacy-key removal and explicit first-key creation for fresh installations, with backup-based rollback in the next minor release?
4. Do I keep accepted requests and streams running after revocation, and keep inference keys valid across administrator-token rotation?
5. Are 64 keys, the name rules, rename without scope changes, and create/install/revoke instead of a rotate command the right operator contract?
