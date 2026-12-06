# Status: Fix capyctl-cli integration tests under umask 002 — 2026-12-05 (branch `fix/cli-tests-umask-002`)

Fixed pre-existing `umask 002` failures in `capyctl-cli` integration tests:

- `crates/capyctl-cli/tests/support/mod.rs`: `safe_state_dir()` now explicitly sets mode `0o700` on the created `TempDir` (matching `isolated_home()`), so the controller lock ancestor check does not reject group-writable (`0o775`) temp directories on Linux hosts with default `umask 0002`.
- `crates/capyctl-cli/tests/startup_ownership.rs`:
  - `legacy_registration_pair_is_copied_only_by_the_owner` now creates `state/legacy/capyctl` via `fs::DirBuilder::new().recursive(true).mode(0o700)` instead of `fs::create_dir_all`, keeping `state` owner-only under `umask 002`.
  - `start_command` now passes `--json` so `capyctl start standalone` emits the `"role":"standalone"` JSON readiness line that the helper waits for (under ADR 0021 default text output, omitting `--json` caused a 10 s timeout).

Verified under explicit `umask 002` with `TMPDIR=/var/tmp`:
- `cargo test -p capyctl-cli --test startup_ownership --locked -- --test-threads=2`: 11 passed, 0 failed.
- `cargo test -p capyctl-cli --test site_quickstart --test host_admin_removal --locked -- --test-threads=2`: 2 passed, 0 failed.
- `cargo clippy -p capyctl-cli --tests --locked -- -D warnings` and `cargo fmt --check`: passed.

CPU and Fake-engine tests are not qualification; no live qualification check is needed for this test-only change.

# Release note: none
