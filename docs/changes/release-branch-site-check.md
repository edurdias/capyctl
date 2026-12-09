# Status: Site checks on release-branch pull requests — 2026-12-04 (branch `ci/site-on-release-branch`)

I backported the site workflow and build tools from `main` for #383. A pull request into `release/0.2` that changes a site input checks the proposed guides as well as the latest published tag. Neither a pull request nor a release-branch run uploads or deploys to Pages. The default site still comes from the latest published release. CPU and Fake-engine tests are not qualification; no engine behavior changed.

# Release note: none
