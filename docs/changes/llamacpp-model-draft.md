# Status: Support `model.draft` and `engine_config.llamacpp.draft_gguf_file` for llama.cpp — 2026-12-11 (branch `feat/issue-474-llamacpp-model-draft`)

Implements issue #474 so standalone llama.cpp deployments can declare pinned
Hugging Face or local GGUF drafters via `model.draft` instead of hardcoding
operator-local `--model-draft` paths under `security.approved_paths`.

- **Policy and configuration.** `engine_policy::declared_draft_admitted` now
  admits `model.draft` on `engine: llamacpp` while rejecting conflicting
  `--model-draft`, `--spec-draft-model`, and `-md` arguments in host-fixed or
  `extra_args`. Added optional `engine_config.llamacpp.draft_gguf_file` across
  `capyctl-domain`, `capyctl-config` schema/effective/snapshot resolution, and
  `schemas/drafters.schema.json` (included in `declared_engine_config` only
  when set so existing llama.cpp command fingerprints stay unchanged).
- **Confined draft GGUF selection and sizing.** Added
  `checkpoint_layout::pick_draft_gguf_confined`, walking only confined entries
  (skipping dot-prefixed entries, rejecting directory symlinks and escaping
  symlinks, allowing in-store Hugging Face blob links and nested relative paths
  up to depth 16). `context_fit::llamacpp::measure` and
  `NativeHostExecution::digest_checkpoint` count declared draft GGUF weight and
  total bytes in sizing and wire evidence (`sized` and `computed`), matching
  `--model-draft`'s explicit memory budget rule for draft KV caches.
- **Launch rendering.** `llamacpp::frozen::plan_from_effective` resolves
  `model.draft` through `pick_draft_gguf_confined` and
  `llamacpp::args::render_command` renders `--model-draft <resolved-path>`
  while keeping existing approval checks for raw `--model-draft` when
  `model.draft` is unset. Updated [engines.md](../guide/engines.md) and
  [configuration.md](../operations/configuration.md).

Tests:
`capyctl-config/tests/llamacpp.rs::llamacpp_accepts_model_draft_and_draft_gguf_file_and_rejects_conflicts`,
`capyctl-config/tests/llamacpp_sizing.rs::llamacpp_declared_model_draft_sizing_and_refusals`,
`capyctl-adapters/tests/llamacpp_args.rs::model_draft_renders_model_draft_and_rejects_conflicts`,
`capyctl-controller::checkpoint_digests::tests::the_embedded_gate_counts_declared_llamacpp_draft_weights_and_refuses_grown_draft`,
and `capyctl-agent::native_execution::tests::digest_checkpoint_llamacpp_with_model_draft_passes_wire_validation`.
CPU and Fake-engine tests are not qualification; live llama.cpp speculative
decoding qualification remains separate.

# Release note: Engines

- **`model.draft` for llama.cpp.** `engine: llamacpp` deployments now support `model.draft` (`type: huggingface` or `type: local`) and optional `engine_config.llamacpp.draft_gguf_file`, counting draft GGUF weights in sizing and rendering `--model-draft` automatically without requiring `security.approved_paths`.
