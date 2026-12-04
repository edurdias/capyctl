# Status: Named inference keys — 2026-12-04 (branch `feat/named-inference-keys`)

I implemented [ADR 0050](../design/adr/0050-named-inference-keys.md), SPEC §§10 and 13.3. Migration 69 follows desktop grants. The server and standalone routers import the existing key as `default` without rewriting its file. The CLI, signed-in web UI and desktop `manage` grants create, list and revoke keys. `read` and `operate` grants cannot list or change them. Administrator activity names the issuing or revoking desktop grant. T62–T64 cover import, private delivery, authority and revocation while accepted work finishes. CPU and Fake-engine tests are not qualification; a real installation upgrade and a desktop grant against the integrated role still need checking.

When I sign out of a browser session or revoke a desktop grant, it can no longer create or revoke inference keys, even if a request was already waiting. Keys it already created still work.

# Release note: Requests

- **Give clients separate inference keys.** Create, list and revoke up to 16 named keys with `capyctl inference keys` or the web UI. The existing key keeps working as `default`. Revocation stops new requests, not requests already accepted. Back up role state before upgrading.
