# Status: Reconcile exited engine-installation charges before generated-policy migration — 2026-12-08 (branch `fix/policy-migration-install-charge`)

Fixes the standalone startup interaction between generated resource-policy migration (ADR 0019) and retained engine-installation charges (ADR 0044 §4, SPEC §13.2).

Previously, standalone ran `policy_migration::migrate` before `StandaloneAdmin::resume_installations` started. If the machine restarted or rebooted with a changed memory shape while a previous engine installation still held a store charge whose worker had already exited, `policy_migration::migrate` refused startup immediately without reconciling the host's installation record, leaving the operator unable to start the role to inspect or cancel that operation.

- Added `capyctl_management::engine_install_dispatch::reconcile_charged_once`, which queries the host installer service once per memory-charged operation and settles only charges whose worker exit the host proves (`charged: false`); still-running or unverifiable (`outcome_unknown`) workers retain their charges untouched.
- Extended `policy_migration::migrate_with_installer_reconcile` (wired in `crates/capyctl-cli/src/roles.rs`) to run that verified host reconciliation once when `migrate_generated_resource_policy` reports a retained installer charge, then re-check the store. If any installer charge still remains after reconciliation, startup still refuses policy replacement without releasing any memory.
- Added regression tests covering both settled exited charges and retained live/uncertain charges (`reconcile_charged_once_settles_exited_build_and_retains_live_build`).

CPU and Fake-engine tests are not native engine or hardware qualification.

# Release note: Fixes

- **Hardware-shape migration reconciles exited engine installations.** If a standalone machine restarts or reboots with a changed GPU/memory layout after an interrupted engine installation, CapyCTL now verifies whether that installation worker has exited and settles proven-exited charges before migrating the generated resource policy, while still refusing to replace the policy if an installation worker is running or unverifiable.
