# ADR 0042 — Advisory drafter catalogs and measured comparisons

**Status:** Accepted (owner decision, 2026-11-26; issue #273 A and B).
**Amends:** SPEC §§14, 15.1, 17, 20 (T51); ADR 0008's declared-drafter amendment; ADR 0014's parameter ownership; ADR 0029 §8's operator-owned speculation.
**Related:** ADR 0011 (recipe validation is not qualification), ADR 0023 §5 (TensorFold drafting), ADR 0029 §8 (llama.cpp speculation).

## Context

A drafter can accelerate short prompts yet lose to plain generation at longer inputs or another concurrency. Compatibility, a measured speed gain, and quality approval are different claims. Omitting `model.draft` does not turn off built-in MTP or speculation configured in a runtime profile.

Engines own drafting policy and token generation (SPEC §1.2). CapyCTL owns explicit deployment intent and the evidence shown to an operator. It must not choose a drafter automatically, switch one per request, infer lineage from tensor shapes, or fetch weights that a deployment did not declare.

## Decision

### 1. Catalogs live beside recipes

The data lives in `capyctl-recipes`, as `drafters.yaml` beside each model's recipe. CapyCTL owns the versioned schema, `schemas/drafters.schema.json`, and the authoritative Rust validator in `capyctl-config::drafters`. The JSON schema describes the document shape; the Rust validator additionally checks relationships, engine methods, declared sources and baseline identity.

Each entry records an ID, engine family and exact recorded build, method, immutable target and drafter sources, and a pinned base with published lineage evidence. Evidence is supplied, not manufactured from a compatible shape. An available entry embeds an ordinary explicit deployment. External draft weights must be declared as `model.draft`, never smuggled through an engine option. Built-in MTP needs no external download. Engine methods are limited to what the existing ordinary deployment path can render and validate; this change adds no adapter method.

A measured but nondeployable choice remains `availability: measured_only`, with an `unavailable_reason`. Its evidence is readable, but deployment generation refuses it. This preserves comparisons such as external GGUF drafters without pretending CapyCTL can launch them.

### 2. No speculation is explicit, durable intent

An ordinary deployment may declare `speculation: off`. Only `off` is accepted; omission preserves existing deployments and their fingerprints. The declared intent survives resolution and frozen revisions. Resolution refuses a declared draft, built-in MTP configuration, or host-fixed or deployment arguments that enable speculation. It does not remove arguments or silently override host policy. Unsupported engines refuse the guarantee.

Explicit off renders `--spec-type none` for llama.cpp and `--no-drafts` for TensorFold, without duplicating an already disabling option. Otherwise `--spec-type` remains operator-owned (ADR 0029 §8). A fixed TensorFold `--drafter none` conflicts with off: it avoids an external drafter but does not disable checkpoint MTP, and is not silently replaced. Omission preserves the existing defaults: the Python line renders `--drafter none` only when neither `--drafter` nor `--no-drafts` is supplied (ADR 0023 §5); the native line renders no draft option and leaves checkpoint MTP enabled unless explicitly disabled, and refuses `--drafter` (ADR 0039 §§4, 6). The supported native option table includes `--no-drafts`.

Upstream native evidence at TensorFold commit `84e0d56`: [`zig/src/server/cli.zig:79`](https://github.com/ashhart/TensorFold/blob/84e0d56/zig/src/server/cli.zig#L79) admits `--no-drafts` as a native boolean switch; [`zig/src/server/serve.zig:169–172`](https://github.com/ashhart/TensorFold/blob/84e0d56/zig/src/server/serve.zig#L169-L172) sets `use_drafts = !args.no_drafts`. This disables checkpoint MTP rather than merely avoiding an external drafter.

### 3. Commands read local files and produce ordinary intent

```text
capyctl show drafters --file drafters.yaml
capyctl validate drafters --file drafters.yaml
capyctl compare drafters --file drafters.yaml [--scope scope.yaml]
capyctl generate deployment --catalog drafters.yaml --entry ENTRY --host policy.yaml
```

These commands are offline and read-only: no server connection, state initialization, reference resolution, downloads, deployment submission or activation. Selection always names an entry. Generation requires a host policy and uses the same validation as `validate config --host`, including placement, memory and security. It emits the selected ordinary deployment as YAML; `--json` returns that document with the validation report. Ordinary deploy repeats its normal checks and admission, including requirements that offline validation cannot establish. Generation is not engine or quality qualification.

### 4. Comparisons never outrun their measurements

Unpaired `measured_only` observations may retain a native command's full launch settings, including draft tuning. Such scopes cannot be used as common comparison scopes: adding a baseline requires removing draft-specific settings into a deployable entry contract first. Custom EXL3 observations are accepted only as measured-only `none`/`dflash` evidence; they add no ordinary adapter capability.

Every observation names its entry, immutable source file, workload and quality evidence separately. Its scope records engine build, device, context, concurrency, common launch settings, cache conditions and uncertainty. The target and draft pins and draft-specific launch tuning come from the referenced entry. Metrics include decode and aggregate throughput, TTFT and peak memory; absent observations remain unknown, not zero.

A drafter observation names its no-drafter baseline explicitly. The baseline must be a plain-generation entry for the same target and exact measured scope. A missing baseline yields `unknown`, not an inferred comparison. Comparisons can report a drafter slower than plain generation. Scope filtering is exact, not nearest-context matching, interpolation, cross-build substitution or a device-family recommendation. Without a filter the command lists observations, not one globally preferred entry. Cache and uncertainty descriptions remain visible.

Pairing also compares the entries' `engine_config` settings and non-speculative `extra_args`. Speculation arguments are excluded because they are the intended launch difference; `accept_extra_args` is excluded because it grants approval rather than changing the engine launch. Different remaining settings yield `unknown` with a reason, never faster or slower.

Performance output never confers quality approval. Quality failures and unmeasured quality remain separate evidence even when throughput improves. The initial GB10 data is imported from merged comparison files with immutable source links, not from the motivational figures in the issue.

## Consequences and verification

No catalog is required to run an existing deployment. Updating catalog data cannot mutate deployed intent, host policy or active engines. Catalog IDs are local data identifiers, not new durable control-plane objects. There is no runtime selection or new database table.

T51 covers pins, lineage and methods; explicit off and host-fixed conflicts; ordinary validation on generated deployments; exact-scope comparisons, unknown baselines, slower drafts and the quality boundary. T01, T03, T14, T21 and T23 continue to cover the relevant existing boundaries. CPU and Fake-engine tests are not qualification. Live qualification remains plain generation versus each candidate at short and long contexts and several concurrency levels, with TTFT, decode throughput, peak memory and prefix-cache behavior, plus separate quality checks.
