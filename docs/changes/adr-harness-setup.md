# Status: Accepted built-in harness set-up — 2026-12-04 (branch `docs/adr-harness-setup`)

The owner accepted [ADR 0052](../design/adr/0052-harness-setup.md) on 2026-12-04, for 0.3.0. The short form `capyctl <harness>` is kept. Scope is as many coding agents as can be made to work: Pi first, then omp (added by the owner), then OpenCode, others only where the protocol CapyCTL serves is enough, each claimed only after a real request through a real engine. Claude Code and Codex are expected to be impossible today because they need protocols CapyCTL does not serve. Conflicts: the user's edits are never overwritten by default, and `--force` replaces conflicting entries after saving a backup. Each registration has its own named key under the simplified ADR 0050, and plain HTTP is allowed with one "not encrypted" line. The record is rewritten shorter and states what I verified about omp's `models.yml` from its documentation, and what stays unverified. No command exists yet and no harness is qualified.

I ran `scripts/test-assemble-changes.sh` and `scripts/assemble-changes.sh --dry-run 0.3.0` for this change. CPU and Fake-engine tests are not qualification. T62–T66 are provisional acceptance IDs, not reservations in the product specification.

# Release note: none
