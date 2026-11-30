# Status: Fixed-share unified memory uses physical capacity — 2026-11-30 (branch `fix/fixed-share-unified-memory`)

SPEC §§7.2 and 8.2, T52 and [ADR 0014 A25](../design/adr/0014-deployment-engine-configuration.md#amendment-a25-a-fixed-engine-memory-share-264): unified `engine_config.memory.share` reserves against the published physical memory capacity, not `managed_limit + free_reserve` or startup availability. Managed limits, the free reserve and live availability remain separate fit checks. Discrete cards retain their existing policy ceiling (`managed_limit + free_reserve`), validated against each selected card's observed total, including conservative overcharging. Host and standalone launches and the protected SGLang runtime refuse an engine-visible total above the ceiling with `fixed_share_total_exceeds_ceiling`; the host-wide integrated-device profilers cannot safely use a tighter cgroup capacity while retaining the declared numeric share.

Source inspection covers SGLang v0.5.22 and pinned `92e894ef904bfdb5c0cf2f2a541cbd4eec023573`, plus vLLM v0.32.0 and v0.33.0; A25 links the formulas and integrated-device helpers. The engine-options guide and configuration reference distinguish capacity, policy and availability, including the tighter-cgroup refusal.

Characterization of the original code reproduced the failure for both engines
on a 121 GiB unified fixture with no device memory counter: the native sizing
gate returned “the GPU memory total was not observed or exceeds the fixed-share
admission ceiling.” Standalone binding construction returned that service
error; the server/host path retained an accepted claim without launching a
usable model or publishing a specific refusal. Discrete controls with observed
card totals succeeded. The standalone regression uses the production binding
builder and the role's empty integrated-device totals, substituting only the
Fake adapter so invented test card totals cannot mask this failure.

CPU regression evidence: the two existing protected-share checks passed before production edits. Four focused T52 checks then reproduced seven failures: a larger physical total hidden by lower availability was accepted; five missing/malformed host-total cases were accepted; and a larger observed card total was accepted when injected availability was lower. After the runtime fix, `PYTHONPATH=runtime/tests:. python3 -m unittest test_sglang_server_args test_sglang_entry` passed all 115 tests. No GPU, SSH or native launch was used. CPU and Fake-engine tests are not qualification. Native managed-launch checks still need to establish the resolved share, actual pool and footprint, reserve preservation and owned overrun termination on unified and discrete memory.

Rust regression checks pass for observed-capacity resolution and snapshot
retention, missing/stale evidence, both managed launch paths with both Fake
engines, discrete card controls, tighter-cgroup refusal and capacity transport.
The configuration crate's 729 tests, the 21 managed-configuration store tests,
68 scoped protocol tests and the protected runtime's 415-test CI step passed.
Formatting and warning-free all-target clippy passed for the eight affected
Rust crates. Native vLLM qualification must additionally compare its actual
accelerator total with the admitted unified capacity.

Owner decision 2026-11-30 (ADR 0014 A25, T52): with both `memory.share` and
`memory.startup` declared, the measured declaration is the cold and Ready
charge plus the fixed device and applicable communication allowances. No
derived request, unified margin or loader placeholder is added, and a peak
below the old steady estimate is allowed. On a discrete card the peak is the
card's part; host RAM keeps its separate accounting. Named refusals reject a
peak below checkpoint weights or above domain/card capacity. Stored successful
measurements never replace the declared charge; an observed overrun fails
before Ready and stops the owned engine. Without a declaration the conservative
accounting is unchanged.

Four new T52 configuration tests first failed on the old below-steady refusal.
Coverage adds the two published 121 GiB shapes, both native engines and memory
shapes, sanity refusals, fingerprints, snapshots and declared-charge retention.
The affected configuration and controller crates' all-target tests passed
(1,441 tests); the final focused T52 suite passed all 13 tests, including
unchanged conservative cold/Ready charges. All-target Clippy with warnings
denied passed for both crates, and Rust formatting completed. No runtime Python
files changed for the declared-peak rule.
CPU and Fake-engine tests are not qualification. Live checks must confirm the
actual native footprint stays within the declared charge, the same charge is
kept after restart, host RAM remains separate on a discrete card, and an overrun
fails before Ready with owned termination.

# Release note: Fixes

- **Fixed memory shares use physical unified-memory capacity.** Lower unified managed limits no longer shrink the basis of `engine_config.memory.share`. Startup availability remains a fit check, not the share's denominator. A tighter cgroup that the engine's host-wide memory profiler cannot safely honour is refused with `fixed_share_total_exceeds_ceiling`; discrete card accounting is unchanged.
- **Declare a measured peak for a fixed share.** With `memory.share` and `memory.startup`, CapyCTL charges the measured peak plus device/communication allowances in both startup and Ready, without stacking conservative estimates on top. It holds the engine to that charge, refuses impossible declarations and stops a startup that exceeds it. Undeclared peaks keep their existing conservative accounting.
