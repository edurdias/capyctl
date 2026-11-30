# Status: Pinned extraction comparison environment on host B — 2026-11-29 (branches `docs/clairic-comparison-env-20261129`, `docs/clairic-comparison-flashinfer`, `docs/clairic-comparison-newer-pins`)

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

The runtime in that snapshot imports FlashInfer when it loads, so it could
not load without those x86_64-only requirements. The owner then approved, the
same day, adding the published aarch64 and universal binaries of the same
pinned versions to this environment only: FlashInfer 0.6.17 (the Python
package, the cubin package and the CUDA 13.0 JIT cache) and CUTLASS DSL 4.6.2
with their dependency closure. That is 21 binary wheels, 2,978,035,479 bytes,
each hash-checked and installed from the local set; `pip check` is clean and
the original 76 distributions are unchanged. The extended lock (SHA-256
`b0f5d9b863d54e31ac0375de904c16026f9e16ca7bdff6bde62870beb9fa0f56`) is kept
beside the original.

With the addition the runtime gets past the FlashInfer import and then fails
while loading: its pinned DeepGEMM compiles kernels at load with the system
`nvcc`, one kernel compiled, and the SM120 BF16 kernel failed a static
assertion. Nothing was patched or substituted, the files that attempt wrote
outside the environment were removed, and no comparison has been measured.

On 2026-11-30 the owner authorized trying a newer DeepGEMM in the same
environment, as a stated departure from the pinned snapshot. The newest
published aarch64 binary, `sgl-deep-gemm` 0.2.9 (wheel SHA-256
`ba65a3aff2539650ed5fa5c8f7e0d325d3964c78f47eb5e1b399ec64489baf46`), was
installed and then removed: its extension fails import with an undefined
torch symbol under the environment's torch 2.13.0. The publisher's build
workflow pins torch 2.14.1. The previous wheel was restored from the retained
wheelhouse and all 98 installed distributions are byte-identical to their
state before the attempt. Of the 24 newer published aarch64 wheels, the 12
that import share the original SM120 BF16 header; the other 12 fail import.
The host selector source for six importing prereleases could not be verified.
No replacement was evidenced to fix the failing path; none was tested on GPU.
The GPU was not used and the owner's service was never stopped. The
environment is as it was after the FlashInfer addition, and the runtime still
does not load on GB10.

This records an environment, not a qualified native recipe: the environment
is a comparison baseline and is never registered as an engine. CPU and
Fake-engine tests are not qualification. No runtime code or existing result
changes.

# Release note: none
