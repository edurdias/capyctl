# Status: Development version string on main and prerelease marker in capyctl version — 2026-12-08 (branch `feat/dev-version-string`)

Closes the code half of issue #383 (owner decision 2026-12-08; the site half merged in #393).

- Bumped workspace version in `Cargo.toml` (and `Cargo.lock`, `web/package.json`, `web/package-lock.json`) from `0.2.1` to `0.3.0-dev` so builds from `main` never impersonate a published 0.2.x binary while carrying newer store migrations (stamp 67–70). After 0.3.0 cuts, `main` moves to `0.4.0-dev`.
- Added `"prerelease": bool` to `capyctl version --json` (`build_info::json`) and a third text line `build: prerelease (not a published release)` in `capyctl version` whenever the package version carries a SemVer prerelease suffix, preserving line 1 (`capyctl <version>`, matching `--version`) and line 2 (`commit: <commit>`, verified by `scripts/verify-packaging.sh`).
- Updated hardcoded N-1 version-skew fixtures in `crates/capyctl-controller/tests/version_skew.rs` and `crates/capyctl-controller/tests/live_profiles.rs` to derive `N-1` from `BINARY_VERSION` so future minor bumps do not stale them.

Verification: `scripts/ci-local.sh --deep`. CPU and Fake-engine tests are not native engine qualification.

# Release note: CLI

- **Development and prerelease builds identify themselves.** `capyctl version` now reports `"prerelease": true` in JSON and adds a `build: prerelease (not a published release)` line in text output on development and release-candidate builds, while `main` carries `0.3.0-dev` between releases so development binaries are clearly distinguished from published 0.2.x releases.
