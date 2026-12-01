# Status: vLLM 0.34.0 source audit and SGLang verified evidence — 2026-12-01 (branch `audit/vllm-0.34.0`)

ADR 0018 amendment A5 records the option-by-option comparison against 0.33.0
and 0.32.0, changed defaults, protected imports, metrics, cache and telemetry
surfaces and dependency constraints. Reserve the new frontend handshake,
extensible-KV allocator and checkpoint-on-startup controls. Scheduler admission
and safetensors read-order tuning remain ordinary. Rust and runtime fixtures
cover owned options and Boolean aliases. Issue #239's
`draft_lm_head_quantization` is admitted under named speculative-config approval:
0.33.0 and 0.34.0 accept its drafter-only fp8/nvfp4 choice; 0.32.0 does not.
The installation guide records OpenTelemetry >= 1.45.1, which constrains LMCache.

SGLang VERIFIED gains 0.5.22, citing the runbook's 2026-10-20 container chat
and deep-park run and 2026-10-17 routed decisions, corroborated by release
notes 0.1.5 and 0.1.9. The former set was 0.5.20/0.5.21. vLLM remains
0.29.0–0.32.0; neither 0.33.0 nor 0.34.0 is promoted. Detection/listing and
registration custom-version warnings consume the table; deep-park defaults use
the engine kind and capability probe, while decisions and embeddings retain
independent predicates. No embeddings live evidence is fabricated: the runbook
explicitly still requires EM1–EM9.

Verification: workspace build, the exact `scripts/ci-local.sh --only runtime`
step (425 tests), the requested five-package all-target Rust tests (3,179
distinct passing tests, two ignored; excludes the nested owned-state child
summary), workspace all-target clippy with warnings denied, and formatting
passed. The detection test first failed on its obsolete custom-0.5.22 assertion;
the updated assertion passes. The build target directory was removed.

CPU and Fake-engine tests are not qualification. Native vLLM 0.34.0 startup,
chat, key/loopback protection, measured grants, park/wake canaries, metrics,
telemetry, #239 prefix-cache/head quantization and cache isolation/cleanup
remain owed. Embeddings and decisions require their own live rows before new
certification claims. The exact evidence checklist is in ADR 0018 amendment A5.

# Release note: Fixes

- **New vLLM launch controls stay protected.** vLLM 0.34.0 is source-audited,
  not live-qualified. Drafter head quantization in speculative configuration
  is allowed with the existing host approval. SGLang 0.5.22 no longer shows
  a custom-version warning, based on recorded live runs.
