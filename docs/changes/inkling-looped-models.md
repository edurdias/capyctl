# Status: Inkling2 looped model accounting — 2026-11-29 (branch `feat/inkling-looped-models`)

Issue #262, except its fixed-share implementation (ADR 0014 A25), adds
ADR 0014 A26 and SPEC T53. SGLang now has an explicit looped layout from
the pinned checkpoint configuration: context limit 1048576, 24 physical
weight layers, 48 visits, eight global and forty local caches, a 1024-token
window, BF16 convolution state and a bundled three-layer DSpark draft.
Byte-grant fitting accounts for KV padding and state separately; unsupported
shapes, overrides or precision refuse rather than using dense accounting.
The fixed-share looped-layout integration below is prepared but not wired
on this branch; no native capacity claim is made by this implementation.

Explicit `inkling` reasoning and `inkling2` tool parsers work without
checkpoint-template guessing. Checkpoint-selected readiness/wake probes use
`reasoning_effort: "none"`. The family defaults to `restart_only` and
refuses both parking tiers, including deferred host-local inspection and
resident-weight parking.

T53 CPU fixtures use the real config and retained native pool-log values.
Targeted config/agent libraries, parsers, metadata and SGLang probe/render
tests passed (78 tests). No behavior-level pre-change failure was measured.
Formatting and all-target clippy passed for the three affected crates
before the prepared, unwired native-layout helper was added.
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

## Fixed-share integration resume point

Rebase this branch onto the completed A25 fixed-share commit first.
`engine_sized_pool` in
`crates/capyctl-config/src/context_fit/sglang_pool/inkling.rs` is prepared
but has no production caller yet. It validates the known looped shape and
launch options, then returns a `SglangPool` with `looped.layout` populated,
`looped.allocation: None`, no derived token/request/state overrides, and
reason `fixed memory share: Inkling native KV/state capacity is unknown
until startup`. Its answer is **engine-sized**, not a context admitted by
an observed pool. The declared context is retained as a requirement only.

Wire it at A25's early `memory.share.is_some()` branch in
`sglang_sizing_for_launch`, in `context_fit/sglang_pool.rs`, before that
branch returns `sglang_sizing::fixed_share(settings)`. Read the checkpoint
and combined arguments before that return; dispatch looped configurations
to `inkling::engine_sized_pool` rather than the generic share result.
Carry its facts into the fixed-share breakdown while keeping A25's
declared context and unknown actual KV/state quantities. The new
`SglangBreakdown.looped` field must also be initialized in A25's constructor.
Any lower public pool-sizing share shortcut must preserve the same
looped validation/facts instead of bypassing them. Do not route this case
through byte-grant token derivation or label its context fitted.

Still to write: a real-config fixed-share fixture with declared context
262144 and DSpark eight/page 128; known 48-visit facts but unknown
allocation/token/slot/state bytes; unchanged native fraction and no derived
pool flags in frozen rendering; preservation of a typed explicit token cap
without claiming observed capacity; refusals of unaccounted loop shapes,
precision and overrides even under a share; and invariance when the
physical share ceiling changes. After rebase, re-run the five Inkling
accounting tests, new share cases, managed renderer and probe suites,
A25's existing-layout share tests, affected-crate all-target clippy and
formatting. The prepared helper is intentionally unwired in this handoff;
the preceding clippy result does not cover that added helper.

# Release note: Memory

- **Inkling2 looped models get explicit SGLang accounting.** Context fitting
  distinguishes physical layers from visit caches, includes sliding-window
  KV, convolution state and the bundled draft, and refuses layouts it cannot
  account for. Use explicit Inkling parsers and restart-only residency;
  fixed-share pool capacity stays visibly unknown until observed. The pinned
  PR build still needs protected runtime API compatibility and live checks.
