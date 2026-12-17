# Status: `main` moves to 0.5.0-dev — 2026-12-15 (branch `build/0.5.0-dev`)

0.4.0 was published on 2026-12-15 from commit `a92bbb67`, and `release/0.4`
starts at that tag. `main` still built as `0.4.0`, so a development build was
indistinguishable from the release by its version.

- **Version.** The workspace version in `Cargo.toml`, `Cargo.lock`,
  `web/package.json` and `web/package-lock.json` is now `0.5.0-dev`.
  `keystone version` on a build from `main` prints the prerelease line and
  reports `"prerelease": true`.
- **Working agreement.** The "Current phase" paragraph of `AGENTS.md` names
  0.4.0 as the latest release, `release/0.4` as its branch and 0.5.0 as the
  work on `main`.

No behavior changes. CPU and Fake-engine tests are not qualification.

# Release note: none
