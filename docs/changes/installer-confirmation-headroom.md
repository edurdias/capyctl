# Status: Check installation consent before reserving resources — 2026-12-04 (branch `fix/install-stale-before-accounting`)

I fixed #397 so a changed description, patch or lock file requires a new preview even on a host with no room for the build (SPEC §14; ADR 0044 §§3–4). Before the fix, both a stale confirmation on a low-memory host and a valid confirmation with too little disk returned `engine_install_accounting`. T57/T58 now distinguish those cases: the stale request never reaches a capacity check or starts a job, and a shortage reports the requested bytes and the bytes the installer can use. Uncertain replies still retain their charges until the host confirms the outcome. CPU and Fake-engine tests are not qualification; native engine builds still need live qualification.

# Release note: Fixes

- **Engine installation distinguishes changed inputs from a busy host.** Confirming changed files returns `confirmation_stale` (exit 2) without starting or charging a build. If the confirmed build does not fit, the CLI identifies the resource and shows requested and available bytes (exit 4).
