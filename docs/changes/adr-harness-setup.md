# Status: Built-in harness set-up proposal — 2026-12-04 (branch `docs/adr-harness-setup`)

I record the owner's 2026-12-04 direction in proposed [ADR 0052](../design/adr/0052-harness-setup.md), targeting 0.3.0 rather than a 0.2.x patch. I recommend `capyctl pi` with explicit refresh, status and removal flags, Pi as the first adapter, explicit model refresh, private per-user ownership and conditional inverse edits. Named-key creation and revocation follow proposed ADR 0050's administrator boundary; desktop grants gain no key authority. I document legacy and remote key delivery, pending revocation, primary-source findings for other harnesses, and unconfigure-first migration from the separate script.

This proposal implements no command and claims no harness or engine qualification. I ran `scripts/test-assemble-changes.sh`: all 20 cases passed. I leave the docs-site check out because its explicit page list does not index ADRs or change files. CPU and Fake-engine tests are not qualification; implementation still needs one real Pi request through CapyCTL and a real engine, followed by its inverse check. T62–T66 are provisional acceptance IDs, not reservations in the product specification.

# Release note: none
