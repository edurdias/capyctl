# Status: Installation recovery no longer fails when the build leader exits mid-check — 2026-12-06 (branch `fix/install-reconcile-leader-exit-race`)

For issue #417 (ADR 0044 §4, T57). Reconciling an interrupted engine
installation checks that the recorded build leader is still the same process
and then signals its process group. The signalling step repeats the check, so
a leader that exited between the two was reported as
`process_ownership_unknown` and the whole reconciliation returned that
refusal, instead of going on to decide from the remaining process group
whether the work has ended. Reconciliation now treats that refusal as
"nothing was signalled" and continues: the installation is recorded as
failed and released only when no process of the group remains, and otherwise
stays `outcome_unknown` with its charge retained, as ADR 0044 §4 requires
when the leader is gone. Any other error from the signal still ends the
reconciliation.

`crash_then_reconcile_retains_uncertain_charges` failed on this race
intermittently in `scripts/ci-local.sh --deep` (seen twice on unrelated
branches); the test already accepted both outcomes.

CPU and Fake-engine tests are not qualification; this change needs no live
check.

# Release note: Fixes

- **Recovering an interrupted engine installation no longer fails with `process_ownership_unknown` when its build process exits at the same moment.** The recovery now decides from the processes that remain, and keeps the installation's charge until they are gone.
