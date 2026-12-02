# Status: Explain checkpoint sizing refusals — 2026-12-02 (branch `fix/332-checkpoint-sizing`)

Checkpoint sizing in this release counts exactly what it counted before: every recognized weight file in the checkpoint tree, plus the existing drafter accounting. The source digest, disk charge, admission inputs, derived KV, layout and table facts are unchanged. There is no schema migration or change to existing revision records. The reported source in #332 still needs an explicit file selection to avoid counting alternative-format copies.

A non-positive derived-KV `checkpoint_unusable` refusal prints the request, `weight_bytes` (the weights this instance is sized with), margin and result. Optional diagnostics describe files outside the root safetensors index without claiming that an engine ignores them; their count and bytes are explicitly for the whole source, not the instance. The message names up to three large, safely displayed relative paths. Hugging Face sources get `model.source.huggingface.files` guidance; local and HTTP sources get advice to remove copies the engine does not load from the model directory or adjust memory limits. The guide link precedes the remedy.

Diagnostic reads use confined checkpoint descriptors and a 32 MiB index bound. The parser retains only unique shard values, ignoring tensor keys. Diagnostics and deployment-named notices are produced only by control-plane measurement/sizing, never launch, wake or park verification. Missing or invalid diagnostics cannot reject a measurement. The displayed path list is limited to ASCII letters, digits and `._-/+=@`; other paths remain counted without being listed. The guide examples are checked by the configuration parser.

### Follow-up: exact narrowing

Narrowing is not part of 0.2.0. The review establishes the starting rule: exclude a file only after proving it is a copy of the indexed set; for safetensors, that requires inspecting its tensor names against the index, not just recognizing a suffix. Never narrow when a consolidated file or weight-affecting options are present. Any future option policy must be a closed allow-list matched by the existing policy parser, including abbreviations. Weight totals, layout and table facts must use one proven file set, and auxiliary weights such as `mtp.safetensors` must remain counted. The issue stays open for that design work.

Further non-blocking follow-ups are to share the diagnostic shape and limits across crates, persist the optional hint atomically with the unusable measurement, and pin the guide link to a release version. This fix returns before writing an empty diagnostic; it does not redesign the store measurement API for those larger changes.

Regression coverage includes whole-source accounting, large values-only indexes, unsafe names and traversal, source-specific remedies, instance-weight terminology, parser-validated guide examples and concise web guidance.

Focused verification passed: 150 Rust tests, including both parser-validated guide examples, touched-crate clippy with warnings denied, and all 104 vocabulary tests. The existing throughput benchmark remained ignored.

The locked CI-shaped gate passed all nine steps: fmt, name, workspace clippy, unit, runtime, shellcheck, installer, changes and web. No deep suite was run in this task.

CPU and Fake-engine tests are not qualification. The live check still owed is the issue's published recipe, with the source fetched by CapyCTL, showing the diagnostic and then starting and serving with an explicit file selection that matches the engine's needs.

# Release note: Fixes

- **Checkpoint sizing refusal explained, with a documented remedy (#332).** Refusals print the memory operands and, when a safe root index is available, identify weight files outside its named shards. The configuration guide explains how `model.source.huggingface.files` selects the files an engine needs. Weight counting is unchanged; automatic narrowing remains a follow-up.
