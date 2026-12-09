# Status: `main` moves to 0.4.0-dev — 2026-12-09 (branch `build/0.4.0-dev`)

0.3.0 was published on 2026-12-09 from commit `75da757c`, and `release/0.3`
starts at that tag. `main` still built as `0.3.0`, so a development build was
indistinguishable from the release by its version.

- **Version.** The workspace version in `Cargo.toml`, `Cargo.lock`,
  `web/package.json` and `web/package-lock.json` is now `0.4.0-dev`.
  `capyctl version` on a build from `main` prints the prerelease line and
  reports `"prerelease": true`.
- **Working agreement.** The "Current phase" paragraph of `AGENTS.md` names
  0.3.0 as the latest release, `release/0.3` as its branch and 0.4.0 as the
  work on `main`.

No behavior changes. CPU and Fake-engine tests are not qualification.

# Release note: none
