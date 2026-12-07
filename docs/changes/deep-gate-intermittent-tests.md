# Status: Two more intermittent test failures in the deep gate removed — 2026-12-06 (branch `fix/deep-gate-intermittent-tests`)

Both failed `scripts/ci-local.sh --deep` on unrelated changes on 2026-12-06,
once each, on a loaded 32-core machine. No product code changed.

- Issue #423: the preflight test helper that starts a `server` role moved only
  the control listener to a free port. The bootstrap listener stayed on the
  template's `127.0.0.1:7444`, and the start failed to listen when another
  server held that address. The helper now gives both listeners a free port.
- `capyctl-agent --test engine_install`: two tests waited four seconds for the
  fixture build to start (`cancellation_and_reconnect_do_not_duplicate_builds`
  and the durable-cancel test) and asserted on it. The wait is now ten seconds.

CPU and Fake-engine tests are not qualification; this change needs no live
check.

# Release note: none
