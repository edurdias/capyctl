# Status: Proposed held start and admission query — 2026-12-02 (branch `docs/adr-boot-fence-and-admission-query`)

I propose [ADR 0047](../design/adr/0047-held-standalone-start.md) and [ADR 0048](../design/adr/0048-start-admission-query.md) for owner approval in the next minor release. The first specifies an opt-in standalone start that recovers ownership and accounting but waits for administrator authorization before new execution, source work or dispatch. The second specifies a non-mutating admission check using the same decision logic as Start, with raw estimates, named refusals and qualified eviction projections. Neither decision is accepted or implemented by this pull request; current recovery and admission behavior are unchanged.

I follow the pull-request change-file rule in AGENTS.md §Documentation rules; the runbook and release notes are unchanged. The records name the SPEC requirements and acceptance-matrix IDs that a later implementation must verify. These are design documents, so there is no failing-before/passing-after runtime claim. The site page list does not publish ADRs; proposed commands remain illustrative rather than claims about the released CLI. CPU and Fake-engine tests are not qualification. No engine or live-host qualification is performed or authorized by these proposals.

I checked the three documents' local links and required proposal sections. I ran the full site check (`cd site && npm ci && npm run check`): 55 tests passed, 953 same-site links resolved, all 208 documented commands matched the released CLI, and the hero, size and voice gates passed. The optional local name denylist was absent; the standard voice gate still ran. ADRs are not in the site's published page list.

# Release note: none
