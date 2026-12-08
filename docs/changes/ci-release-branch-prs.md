# Status: Run CI workflow on release/** branches — 2026-12-05 (branch `ci/release-branch-prs-0.2`)

Backported the `release/**` branch filter to `.github/workflows/ci.yml` on
`release/0.2` (companion to #408 on `main`). Both `pull_request` and `push`
triggers now include `'release/**'` alongside `main` so pull requests targeting
`release/0.2` run CI automatically.

Validated with `scripts/check-name.sh`.
CPU and Fake-engine tests are not native engine recipe qualification.

# Release note: none
