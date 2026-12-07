# Status: The deep local gate runs each package's tests once — 2026-12-06 (branch `ci/local-deep-no-duplicate-core`)

`scripts/ci-local.sh --deep` ran the five core packages (`capyctl-adapters`,
`capyctl-store`, `capyctl-controller`, `capyctl-management`, `harness`) twice:
in the `core` step with four test threads, and again in the `workspace` step.
On a 32-core machine a clean deep run took about 59 minutes, of which `core`
was 1,067 s and `workspace` 1,801 s; the 116 core test binaries took about
1,000 s of test time in `core`, and ran again among the `workspace` step's
303. The `workspace` step now excludes the core packages, so the two
deep steps together run every package's tests once. `AGENTS.md` states the new
command. `--only workspace` alone no longer covers the core packages.

The core packages' tests now run only with four test threads. One of them
failed under the unthrottled `workspace` step on wall-clock timing (issue
#416) and passed in `core` in the same run.

A package's features are resolved for the packages selected together, so the
core packages are no longer also tested under whole-workspace feature
unification; the fast gate's `cargo test --workspace --lib --bins` and
workspace clippy still build them that way.

CPU and Fake-engine tests are not qualification; this change needs no live
check.

# Release note: none
