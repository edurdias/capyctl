# Status: Check installation consent before reserving resources — 2026-12-04 (branch `fix/install-stale-before-accounting`)

I fixed #397 so a changed description, patch or lock file requires a new preview even on a host with no room for the build (SPEC §14; ADR 0044 §§3–4). Before the fix, both a stale confirmation on a low-memory host and a valid confirmation with too little disk returned `engine_install_accounting`. T57/T58 now distinguish those cases: the stale request never reaches a capacity check or starts a job, and a shortage reports the requested bytes and the bytes the installer can use. Uncertain replies still retain their charges until the host confirms the outcome. CPU and Fake-engine tests are not qualification; native engine builds still need live qualification.

If the host's last capacity check refuses the build, the operator can free that resource and confirm the same preview again. I kept the stricter confirmation check for mixed development builds: update the CLI, management role and agents together. Older unreleased agents reject the new input fields, and older unreleased CLIs do not classify the capacity refusal as exit 4. Management does not retry without the input identities.

I also fixed the crash-recovery race exposed by T57. A reaped or zombie build leader no longer prevents cleanup when its group is empty. A surviving group member or unverifiable process identity still keeps the reservation.

# Release note: Fixes

- **Engine installation distinguishes changed inputs from a busy host.** Confirming changed files returns `confirmation_stale` (exit 2) without starting or charging a build. If the confirmed build does not fit, the CLI identifies the resource and shows requested and available bytes (exit 4).
