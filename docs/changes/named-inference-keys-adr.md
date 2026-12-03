# Status: Proposed named inference keys — 2026-12-03 (branch `docs/adr-named-inference-keys`)

I propose [ADR 0050](../design/adr/0050-named-inference-keys.md) for owner approval in the next minor release, following the owner's decision of 2026-12-03. It specifies independently revocable inference credentials, optional deployment/API restrictions and expiry, one-time private delivery, hash-only storage, unchanged legacy client credentials through a durable migration, and caller attribution with bounded retention. I keep key management with the administrator or a signed-in browser, never a desktop grant. No runtime behavior changes in this pull request, and none of these commands is available through this proposal alone.

I follow AGENTS.md §Documentation rules: this pull request adds one change file and does not edit the runbook or release notes. The record cites SPEC §§10, 13.3, 14 and 16.5 and identifies T02/T03/T17/T19/T37 evidence required of a later implementation. This design has no failing-before/passing-after runtime claim. The site does not publish ADRs; the commands are illustrative, not additions to the released CLI reference. CPU and Fake-engine tests are not qualification. No engine, host or desktop-integration qualification is performed by this documentation change.

# Release note: none
