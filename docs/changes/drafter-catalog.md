# Status: Advisory drafter catalogs and explicit plain generation — 2026-11-26 (branch `feat/drafter-catalog`)

Issue #273 A and B, owner decision of 2026-11-26, implemented under
[ADR 0042](../design/adr/0042-drafter-catalog.md) and SPEC §§1.2, 8.1–8.2,
10, 15.2–15.3, 17 (T51). CapyCTL owns the catalog schema and validates
recipe-local `drafters.yaml` data, immutable pins, evidenced lineage, supported
methods and explicit no-drafter alternatives. Local commands show and validate
catalogs, compare exact measured scopes and generate an ordinary deployment only
after ordinary host-policy validation. Measured-only alternatives retain their
evidence but cannot be generated. No automatic selection, deployment submission,
activation or download occurs.

`speculation: off` is explicit durable intent, rejects declared drafts and
host-fixed or deployment speculation, and leaves existing undeclared behavior and
fingerprints unchanged. TensorFold's explicit-off path uses `--no-drafts`; the
existing absent-intent `--drafter none` default remains unchanged. Comparisons
preserve absent baselines as unknown and slower drafts as slower. Every
observation retains its source, cache conditions, uncertainty and separate
quality evidence; performance never implies quality approval.

New regression coverage exercises catalog pins, methods, lineage, missing or
mismatched baselines, exact-scope filtering, slower drafts and the quality boundary;
ordinary host validation on generated YAML; conflicting fixed arguments; frozen
revision identity; and offline commands without state creation. No pre-change red
run was performed. CPU and Fake-engine tests are not qualification. The companion
recipes change imports already merged GB10 comparisons; no new live measurements
were run. Live qualification still requires plain generation versus every
candidate at short and long contexts and several concurrency levels, reporting
TTFT, decode throughput, peak memory and prefix-cache behavior with separate
quality checks.

Verification on resume: the affected config, CLI and adapter all-target suite
ran 138 targets (1,876 passed, two fixture failures). Both failures were fixed:
the TensorFold fixture now budgets KV within its declared phases, and generation
tests an actual KV/request contradiction rather than expecting offline validation
to perform scheduler admission. The two complete failing targets then passed
(10 config tests and five CLI tests). The catalog unit suite passed all 12 tests,
including custom measured-only evidence and unpaired native launch settings.
`cargo fmt --all` and affected-crate all-target Clippy with warnings denied passed.
The companion recipe validation passed all deployment documents, 71 benchmark
tests, and seven catalogs containing 1482 source-checked numeric metrics.

Resume corrections retain the Qwen3.6 native utilization/static-fraction launches
as measured-only, correct the SGLang cookbook engine identity without inventing
its installed build, and link 23 exact GPT-OSS-20B controls after separating draft
block tuning from common scopes. Published target/drafter pins were checked
against the companion repository's `origin/main` deployment documents. Native
TensorFold disable semantics are cited to upstream source in ADR 0042.

# Release note: Models

- **Choose a drafter explicitly from recipe evidence.** Read and validate a local
  `drafters.yaml`, compare only its measured scopes, and generate an ordinary
  deployment from a named entry after host-policy checks. `speculation: off`
  declares real plain generation and rejects conflicting speculation settings.
  Missing baselines remain unknown; a speed gain never grants quality approval.
