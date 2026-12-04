# Status: Accepted held starts across roles and admission query — 2026-12-04 (branch `docs/adr-boot-fence-and-admission-query`)

The owner accepted [ADR 0047](../design/adr/0047-held-standalone-start.md) as written on 2026-12-04: `--hold` on standalone, server and host roles, explicit all-or-nothing `capyctl resume` with an optional snapshot check, administrator or signed-in browser authority, and no desktop-grant or inference authority. During a hold, surviving engines stay loaded and refuse new requests until `capyctl resume`; accepted requests may finish. [ADR 0048](../design/adr/0048-start-admission-query.md) was accepted on 2026-12-03 (independent one-deployment answers, visible estimates, declared resources rather than imported measurements). On 2026-12-04 the owner moved both features from 0.3.0 to 0.4.0. Neither is implemented, and no command here exists in 0.2.x.

I follow the pull-request change-file rule in AGENTS.md §Documentation rules; the runbook and release notes are unchanged. The records name the SPEC requirements and acceptance-matrix IDs that a later implementation must verify. These are design documents, so there is no failing-before/passing-after runtime claim. The site page list does not publish ADRs. CPU and Fake-engine tests are not qualification. No engine or live-host qualification is performed or authorized by these records.

# Release note: none
