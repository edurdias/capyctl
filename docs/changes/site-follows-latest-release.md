# Status: Documentation follows the installed release — 2026-12-04 (branch `fix/site-follows-latest-release`)

For #383 I separated the published guides from development on `main`. The default site uses GitHub's latest release tag, including its CLI reference, landing page and installer. The Next link opens the unreleased documentation. Both editions name the published tag in install commands. I checked the two site builds separately, using the published 0.2.2 CLI for the release command check. The remaining live check is the Pages deployment after merge. CPU and Fake-engine tests are not qualification; this change makes no engine claim.

# Release note: Fixes

- **Documentation matches the release.** The site opens the latest release's guides. Choose **Next (unreleased)** to read about changes on `main`. Install commands in both editions use the latest published release.
