# Status: Run CI on release branch pull requests and pushes — 2026-12-05 (branch `ci/release-branch-prs`)

Updated `.github/workflows/ci.yml` so both `pull_request` and `push` triggers include `release/**` alongside `main`, matching the release-branch workflow, and aligned `.github/workflows/site.yml`'s `pull_request` branch glob from `release/*` to `release/**` (while keeping `push` scoped to `main` for Pages publication). Validated locally with `scripts/check-name.sh`, `scripts/test-assemble-changes.sh`, and `scripts/assemble-changes.sh --dry-run 0.3.0`. CPU and Fake-engine tests are not qualification; this change makes no engine claim.

# Release note: none
