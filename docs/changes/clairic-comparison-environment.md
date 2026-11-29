# Status: Pinned extraction comparison environment on host B — 2026-11-29 (branch `docs/clairic-comparison-env-20261129`)

The owner approved an isolated Python 3.12 environment on host B for comparing
Clairic-flash with an extraction engine on the same GB10, with the model and
its bundled runtime pinned together at
`36ad68b999560f56b57ef16a22180f8cb83c6d77`. It was made the same day as
`~/clairic-flash-comparison-venv` (Python 3.12.3) and is now in the working
agreement's environment list.

The snapshot's requirements were resolved once to 76 aarch64 binary wheels,
each downloaded and hash-checked before installing from that local set; `pip check`
reports no broken requirements. The lock (SHA-256
`6565a86063df9539634c896fca823a2ca96b7cf54f3f04bd36363944b79e2c59`) and the
wheel hashes are kept inside the environment. The snapshot's x86_64-only
requirements carry platform markers and do not apply on aarch64. The 94
snapshot files were checked against the published sizes and hashes. No source
build, substituted pin, other environment, driver, CUDA or system-package
change was made.

This records an environment, not a qualified native recipe: the environment
is a comparison baseline and is never registered as an engine. CPU and
Fake-engine tests are not qualification. No runtime code or existing result
changes.

# Release note: none
