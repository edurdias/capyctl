# Status: 0.3.1 is published; its notes and runbook entries are on `main` — 2026-12-09 (branch `docs/release-notes-0.3.1-to-main`)

0.3.1, a documentation patch for the 0.3 line, was published on 2026-12-09
from `release/0.3` (tag `v0.3.1`, commit `b61440da`). It carries the guides
for the 0.3.0 features (#451, backported as #453) so that the published
guides, which are built from a release's tag, show them.

- **On `main`.** The 0.3.1 notes
  ([release-notes-0.3.1.md](../operations/release-notes-0.3.1.md)) and the
  runbook entries below are taken from the release branch unchanged. The two
  change files they came from, `feature-guides-0.3.0.md` and
  `opencode-live-check.md`, are removed from `main`, so assembling the next
  minor does not present them as new or repeat their entries. `AGENTS.md`
  names 0.3.1 as the latest release, and the guide index, the sample output
  that names a version, the upgrade example and the installer's usage comment
  show 0.3.1.
- **Build and packaging.** The Release build workflow built both
  architectures from `b61440da`. `CAPYCTL_VERIFY_STRICT=1
  scripts/verify-packaging.sh` passed on an `x86_64` machine and on an
  `aarch64` GB10 host (CPU only), each with 26 checks, no `FAIL` and no
  `SKIP`, 120 installer checks, and a glibc floor of 2.34 in `BUILDINFO`.
- **Release install check (`releasing.md` step 5).** The 0.3.1 runbook entry
  below was written before this check and says it was still to run. It ran on
  the draft: on one `aarch64` GB10 unified-memory host, the draft's archive
  (`sha256:95061c81…78ca`) was installed with `install.sh` into a private
  prefix with its own state and model directory. The host's existing
  llama.cpp build (`0.7.0+620d222`) was registered with `capyctl engine add`;
  no engine environment was created or changed. A Qwen3-4B Q4_K_M deployment
  (GGUF, `sha256:7485fe6f…fdf5`, 40,960 tokens of context) reached Ready
  (startup 17.2 GiB) and an authenticated `/v1/chat/completions` request
  returned the expected word with finish reason `stop` (request
  `01M9EVPPJXH2W50S9VTMFG5JBE`). The owner authorized stopping that host's
  serving software for the check; it was stopped once, for about five
  minutes, and was serving again afterwards. The run directory was removed.
  This is one request on one engine, one model and one host. The `x86_64`
  0.3.1 archive has its packaging checks and an install from the public
  installer, but no native-engine request of its own.
- **Site.** After publishing, the site workflow ran from `main`; the
  published tag is `v0.3.1` and the released guides show the new sections.

This change is documentation only: no code, version, tag or release changes
on `main`. CPU and Fake-engine tests are not qualification.

# Release note: Documentation

- **Already shipped in 0.3.1.** The guides and examples for engine installation, named inference keys, desktop grants, harness set-up and upgrading to 0.3.0 were released in [0.3.1](../operations/release-notes-0.3.1.md) and are not new in this release.
