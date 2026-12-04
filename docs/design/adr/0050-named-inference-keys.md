# ADR 0050 — Named inference keys

**Status:** Accepted (owner decision, 2026-12-04; 0.3.0).
**Amends:** SPEC §§10, 13.3, 14 and 16.5; ADR 0019's single inference key; ADR 0040's management actions; ADR 0046's `manage` scope (see §5).
**Related:** [Issue 356](https://github.com/edurdias/capyctl/issues/356), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0040](0040-web-ui.md); ADR 0046 on `feat/desktop-status` (pull request 329); ADR 0052 (pull request 388).

## Context

Every client of one server or standalone role shares one inference key today. Removing a client's copy does not revoke its access, and replacing the shared key disrupts everyone. The owner's decision on 2026-12-04 was: "We have named keys, that is it. And you have a default one." This record is that decision and nothing more. It is a design, not a claim that the commands below exist in 0.2.x.

What exists today, and stays true: a generated 256-bit inference key is stored next to a different `admin_token` in the protected credentials file (`<state root>/identity/credentials` for standalone; `server-credentials.json` for a server). The router accepts only that key on the public inference routes, compares it in constant time and checks it on every request, including `GET /v1/models`. The administrator token is never an inference credential. A server's router alone checks the client key; hosts never receive it, only the per-launch gate credentials. `listeners.inference.authentication: api_key|none` chooses whether a key is required.

## Decision

### 1. Named keys and one default key

An inference key has a **name**, a stable **ID** (`ik_` and a ULID, independent of the secret) and a creation time. It authorizes the public inference surface and nothing else: all deployments, all request kinds, no expiry, no limit of its own. Deployment, queue and deadline bounds stay shared across keys.

Every role has a **default key**, named `default`:

- On a **fresh installation** it is created automatically at first start and written to the credentials file as `api_key`, exactly where the shared key lives today.
- On **upgrade** the existing shared key becomes the default key: its fingerprint is imported once, under the same exclusive role ownership and before serving, with a durable marker. It keeps working and no client changes. I leave its file untouched: there is no clean-up step and no rewrite of the credentials file. The old value stays where it is, as exposed as before; after a revocation it no longer works, and the leftover `api_key` field is never imported again.

### 2. Commands, and the same actions in the web UI and the desktop app

| Command | Meaning |
|---|---|
| `capyctl inference keys create NAME [--key-file PATH]` | Create a key and show the secret once. |
| `capyctl inference keys list` | Show names, IDs and creation times; never secrets. |
| `capyctl inference keys revoke NAME_OR_ID` | Revoke one key. |

The management routes are `POST` and `GET /management/v1/inference/keys` and `POST /management/v1/inference/keys/{name-or-id}/revoke`. The web UI has one **Inference keys** page: list, create (the secret is shown once for copying and kept only in transient page memory), and revoke with a confirmation that names the key. The desktop app offers the same three actions through the same routes. The experience is the same on all three surfaces.

There is **no rotate command**. To replace a key, I create a new one, install it in the client, then revoke the old one. There is no rename; the name is fixed at creation.

### 3. Who may manage keys

The administrator credential, a signed-in browser session (with every cookie, header and origin check from ADR 0040), and a desktop grant with the `manage` scope may create, list and revoke keys. The owner is a single user and wants a smooth desktop experience, so I do not require the administrator token for these actions. `read` and `operate` grants cannot see or change keys. An inference key can never manage keys, itself included. All key responses carry `Cache-Control: no-store`.

### 4. Secrets and revocation

A new secret is `inference_` and 64 lowercase hexadecimal characters: 256 random bits from the operating system. The role stores only its SHA-256 **fingerprint**. The raw secret exists in the creation response and in whatever the caller does with it; no later list or error recovers it. A lost secret means revoke and create again.

- **Delivery.** `--key-file` writes the secret to a new private file (owner-owned 0700 parent, exclusive 0600 regular single-link file, no symlink or overwrite) and prints metadata only. Without it the CLI prints the secret to a terminal and refuses a non-terminal standard output before creating anything. If delivery fails after creation, the CLI revokes the new ID and removes only the file it created. The secret never appears in arguments, role logs, events, traces or a URL. Credential redaction learns the `inference_` prefix before this ships.
- **Revoking** stops **new requests** with that key at once, including new requests on connections that are already open. A request already accepted, including one waiting for an engine to start and an open stream, finishes. To end accepted work, the administrator uses Stop.
- **The key table** is loaded into memory at start and compared by fingerprint in constant time (a dummy comparison on a miss); authentication never reads the database. A create or revoke commits, publishes the new table, and only then returns. A failed write leaves the old table; a failure to publish closes inference until the table reloads, so a revoked key is never accepted.
- **The default key** can be revoked only while **another key exists**. I chose this over "never revocable" because a stolen default key must be revocable, and over "always revocable" because revoking the last key would leave the role refusing every request until an owner creates one. After revoking the default key, `capyctl inference keys create default` makes a new one. Revoking any other key is always allowed. I read "a default key always exists" as: one is created automatically, and the role never has zero keys.
- **Count and names.** A role has at most **16** keys, default included; revoking frees a slot. A name is 1 to 32 characters from lowercase letters, digits, `-`, `_` and `.`, starting with a letter or digit, and unique among current keys. Names are plain text, and a revoked name may be used again, which is why scripts should use the ID. The `ik_` prefix is reserved for IDs. Do not put secrets or personal data in names.
- **With `authentication: none`** nobody is authenticated, whatever key they present: revocation means nothing there. The existing non-loopback warning also says that keys are inactive.
- **Rotating the administrator token** does not affect inference keys.

### 5. Reconciliation with ADR 0046 (desktop grants)

ADR 0046 defines desktop grants and its `manage` scope as "operate plus delete an existing deployment, nothing else". This record widens it: **the `manage` scope now also includes inference key management** (create, list, revoke). Its other scopes are unchanged, and no grant can resume a held start or use inference. Pull request 329 carries ADR 0046 and the desktop grant code, so **pull request 329 must follow this record** before it merges: its scope definition, the warning printed when a `manage` grant is issued (it can now also create and revoke inference keys), its route allowlist and its tests are updated to say so. The desktop status projection still exposes nothing about keys; key actions go through the key routes above, not the status stream.

### 6. Security statements that still apply

- A stolen key can discover and call every model, can wake or switch models through ordinary inference policy, and can consume available capacity until it is revoked. Naming a key does not bind it to a person, machine or program.
- It cannot manage keys or deployments, stop engines, register code, enroll hosts or use a desktop grant. A hash-only store limits exposure from a read-only database leak, not from a compromised role, root, or a client holding the plaintext. The default key's old plaintext file is a separate, existing exposure that I leave alone on upgrade.
- Plain HTTP sends bearer keys, prompts and answers in the clear. Use a private encrypted network or a TLS proxy for anything beyond one machine. Keys do not stop connection floods or prove a server's identity.
- Restoring a backup taken before a revocation brings that key back. After a restore, revoke the keys you do not want and create replacements before reopening network access.
- An older server or CLI reports an unsupported command. A helper must stop there, never copy `default` or use an administrator token for inference.
- Create and revoke write a bounded management audit event (key ID, name, time, actor: administrator, browser session or desktop grant). The key table is part of the role's durable store, so the schema change is a minor-release migration: back up the role state before upgrading; replacing only the binary is not a rollback.

## Owner decisions, 2026-12-04

1. Named keys that can be created and revoked, and a default key that always exists: created automatically on a fresh installation; the existing shared key becomes the default key on upgrade and keeps working.
2. One experience from the command line, the web UI and the desktop app. A desktop `manage` permission may manage keys.
3. No per-key quotas, model lists, request kinds or expiry.
4. Remaining details, in the simplest form: revocation stops new requests while accepted ones finish; no rotate command; a new key is shown once and stored as a fingerprint; the default key's existing file is left as it is on upgrade; at most 16 keys; simple name rules; the default key can be revoked only while another key exists.

## Implementation acceptance

An implementation cites SPEC §§10 and 13.3 inline and tags tests with existing matrix IDs: T03 and T37 for hash-only storage, private delivery, redaction, management authority (administrator, session, `manage` grant allowed; `read` and `operate` grants and inference keys refused) and the default-key rule; T02 for the upgrade import (the old value keeps working, no reimport after revoke, both crash boundaries, file untouched) and for the fresh-installation default key; T17 and T19 for revocation (new requests refused at once, accepted and streaming requests finish). CPU and Fake-engine tests are not qualification.
