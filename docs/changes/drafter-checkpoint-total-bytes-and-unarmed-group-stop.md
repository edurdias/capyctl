# Status: External drafter checkpoint sizing wire totals and unarmed group stop — 2026-12-11 (branch `fix/issue-473-tp2-drafter-session`)

Fixes issue #473. Remote deployments referencing an external drafter (via
`model.draft` or `--speculative-config` `"model"`) dropped host control
sessions with `host session authorization failed` immediately after checkpoint
sizing, and an operator Stop issued while a multi-node group activation was
still unarmed could not interrupt it or release pre-arm reservations.

- **Drafter total bytes in wire evidence.** `CheckpointVerifier::drafter_size`
  and `NativeHostExecution::digest_checkpoint` now include the drafter's
  `total_bytes` alongside its `weights_bytes` for both `size_only` and full
  measurements, preserving `weights_bytes + excluded_weight_bytes <=
  total_bytes` in `capyctl_protocol::execution::validate_checkpoint`.
- **Unarmed group stop across digest and Prepare.** `group_loading_stop` now
  observes `unarmed_stop_for_predecessor` so an operator Stop cancels
  `activate_group` immediately before arming. `unarmed_stop` and
  `expiry::no_effects_with_successor` admit an exact undispatched group plan
  (`dispatched = 0` for every member of that generation) while preserving the
  fence on any dispatched member, and settle any undispatched group plan via
  `release_undispatched_group_if_present` / `release_undispatched_group_in_tx`
  without discarding real release errors.

Tests, failing before the fix and passing after:
`capyctl_agent::native_execution::tests::digest_checkpoint_with_external_drafter_passes_wire_validation`,
`capyctl_controller::coordinator::worker::tests::tests_groups::an_operator_stop_interrupts_an_unarmed_group_during_checkpoint_digest`,
`capyctl_controller::coordinator::worker::tests::tests_groups::an_operator_stop_during_prepare_releases_undispatched_group_and_allows_delete`,
and `capyctl_store` `tests/groups.rs` `release_undispatched_group_if_present`
coverage. CPU and Fake-engine tests are not qualification; live multi-node
vLLM drafter qualification remains separate.

# Release note: Fixes

- **External drafter checkpoint sizing on remote hosts.** Remote `DigestCheckpoint` responses now include external drafter `total_bytes` alongside `weights_bytes`, preventing host control sessions from being rejected with `host session authorization failed` after sizing.
- **Stopping an unarmed multi-node deployment.** `capyctl stop deployment` now cancels a multi-node group activation immediately during checkpoint sizing or `Prepare`, releasing member reservations and ports so `delete` does not wedge.
