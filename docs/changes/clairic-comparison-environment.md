# Status: Pinned extraction comparison environment approved — 2026-11-29 (branch `docs/clairic-comparison-env-20261129`)

The owner approved an isolated Python 3.12 environment on host B for comparing
Clairic-flash with an extraction engine on the same GB10. The model and bundled
runtime are pinned together at `36ad68b999560f56b57ef16a22180f8cb83c6d77`;
the snapshot's requirements, resolved dependency lock and wheel hashes define
the installation. Required ARM wheels must be available: missing wheels stop
the comparison until the owner approves a revised proposal. No source build,
substituted dependency pin, other environment, driver, CUDA or system-package
change is authorized.

This records permission, not a completed installation, measured comparison or
qualified native recipe. CPU and Fake-engine tests are not qualification.
Native comparison and any later controller lifecycle qualification require
separate observed evidence. No runtime code or existing result changes.

# Release note: none
