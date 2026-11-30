# Status: Inkling2 looped model accounting — 2026-11-29 (branch `feat/inkling-looped-models`)

Issue #262 builds on fixed engine memory shares (ADR 0014 A25) and adds
ADR 0014 A26 and SPEC T53. SGLang now has an explicit looped layout from
the pinned checkpoint configuration: context limit 1048576, 24 physical
weight layers, 48 visits, eight global and forty local caches, a 1024-token
window, BF16 convolution state and a bundled three-layer DSpark draft.
Byte-grant fitting accounts for KV padding and state separately; unsupported
shapes, overrides or precision refuse rather than using dense accounting.
Fixed-share launches validate the same looped layout and retain its facts,
but leave native capacity unknown until startup.

Explicit `inkling` reasoning and `inkling2` tool parsers work without
checkpoint-template guessing. Checkpoint-selected readiness/wake probes use
`reasoning_effort: "none"`. The family defaults to `restart_only` and
refuses both parking tiers, including deferred host-local inspection and
resident-weight parking.

T53 CPU fixtures use the real config and retained native pool-log values.
Focused accounting, parser, installation, metadata and SGLang render/probe
tests passed (161 tests), including existing-layout fixed-share coverage.
Formatting and all-target clippy with warnings denied passed for the three
affected crates. No behavior-level pre-change failure was measured.
The formulas and planned/measured table are in A26.
CPU and Fake-engine tests are not qualification. GB10 still needs managed
protected startup, actual target/draft KV and convolution allocation and
requested-context admission, exact-OK readiness, parser behavior, measured
startup peak, repeated restart-only wake and verified cleanup/reservations.
The 262144-context candidate is not equivalent to the native measurement
without a context override (1048576 model limit).

The noneditable PR build reports `0.0.0.dev1+g92e894ef9`; metadata detection
accepts it as uncertified SGLang. Editable installs still refuse. Its loader
patch must reach installed package files before registration. Registration
with parking disabled does not enforce core compatibility: static source
inspection found three mandatory protected-wrapper fields removed by this
PR. Protected startup remains blocked pending the separate runtime API
mapping migration; no detection exception or weakened core check is added.

## Fixed-share behavior

Fixed-share sizing reads the checkpoint and combined launch arguments before
returning an engine-sized result. Both launch assessment and public pool
sizing validate looped shapes, precision and overrides. Known visit and draft
facts remain visible; allocation, token capacity, state slots and state bytes
remain unknown. The declared 262144 context is a requirement, not fitted
capacity. An explicit token cap survives unchanged without becoming a
capacity claim.

Real-config CPU fixtures cover DSpark eight/page 128, unchanged share
rendering, no derived pool flags, unsupported-layout refusals and unchanged
layout facts when the physical share ceiling changes. The reservation ceiling
matches ordinary fixed-share accounting. Dense, hybrid and ReplaySSM launches
retain their existing fixed-share behavior.

# Release note: Memory

- **Inkling2 looped models get explicit SGLang accounting.** Context fitting
  distinguishes physical layers from visit caches, includes sliding-window
  KV, convolution state and the bundled draft, and refuses layouts it cannot
  account for. Use explicit Inkling parsers and restart-only residency;
  fixed-share pool capacity stays visibly unknown until observed. The pinned
  PR build still needs protected runtime API compatibility and live checks.
