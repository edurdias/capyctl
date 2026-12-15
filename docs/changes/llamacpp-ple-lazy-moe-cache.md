# Status: Native llama.cpp `ple_file`, `--lazy-mode on` disk tables, and `--moe-cache-mib` sizing — 2026-12-15 (branch `feat/llamacpp-ple-lazy-moe-cache`)

Extended `engine: llamacpp` (ADR 0029, ADR 0014 amendment A20) so models with external
per-layer embedding / Engram shards (`--ple`), lazy disk-streamed PLE tables
(`--lazy-mode on`), and bounded GPU MoE LRU caching (`--cpu-moe --moe-cache-mib <N> --no-host`)
run natively without a `custom_engine` manifest.

What changed:
- Added optional `engine_config.llamacpp.ple_file` across schema (`schema.rs`,
  `schemas/drafters.schema.json`), effective resolution, snapshot round-trip, and conditional
  command fingerprinting (preserving legacy fingerprints when unset or `null`). Validates
  checkpoint-local `.gguf` and `.gguf_file` paths, renders `--ple <checkpoint>/<ple_file>`,
  excludes `ple_file` from model candidates, and permits split models with `ple_file` to omit
  replaced non-first shard(s) (matching llama.cpp PR #31185) while keeping raw `--ple`/`--shard`
  in `extra_args` refused (pointing to `llamacpp.ple_file`).
- Added bounded GGUF tensor-info header inspection (`gguf::read_tensor_summary_file`, never
  reading tensor data) to measure `per_layer_token_embd.weight` lazy table bytes/count into
  `CheckpointTables` and routed MoE expert tensor bytes (`\.ffn_(up|down|gate|gate_up)_(ch)?exps`).
- Extended `disk_table_cache_bytes` for `Engine::Llamacpp` when `--lazy-mode on` is set
  (`LLAMACPP_TABLE_CACHE_BYTES = 1 GiB` per table), subtracting disk-streamed PLE tables from
  resident weight sizing while keeping whole-checkpoint bytes intact for verification and snapshots.
- Bounded resident routed-MoE weights in `context_fit::llamacpp::measure` to
  `min(moe_expert_bytes, moe_cache_mib * 1 MiB)` when `--cpu-moe`, `--moe-cache-mib > 0`,
  `--no-host`, and not `--load-mode dio` are all active.
- Updated [Engines](../guide/engines.md#llamacpp), [Engine flags](../guide/engine-flags.md),
  and [Configuration](../operations/configuration.md).

Tests:
- `capyctl-domain::disk_tables::tests::gguf_lazy_table_and_moe_expert_predicates_match_llamacpp`,
  `capyctl-config::tests::disk_tables::the_engine_options_are_recognized`,
  `capyctl-config::tests::llamacpp::llamacpp_accepts_ple_file_and_moe_cache_budget_rules`,
  `capyctl-config::tests::llamacpp_sizing::llamacpp_ple_file_lazy_tables_and_moe_cache_sizing`,
  and `capyctl-adapters::tests::llamacpp_args::ple_file_renders_ple_option_and_allows_replaced_split_shard`.
- CPU and Fake-engine tests are not native engine recipe qualification; live GB10 qualification
  of DeepSeek-V4.1-Flash-1214 (both 110 GiB GPU-resident and 64 GiB MoE-cache profiles) under
  native `engine: llamacpp` is pending.

# Release note: Engines

- **Native llama.cpp `--ple`, lazy Engram tables, and bounded MoE LRU caching.** Set
  `engine_config.llamacpp.ple_file` to attach a checkpoint-local per-layer embedding / Engram
  shard (`--ple`), pass `--lazy-mode on` to exclude disk-streamed `per_layer_token_embd.weight`
  tables from resident weight sizing, and combine `--cpu-moe --moe-cache-mib <N> --no-host`
  (without `--load-mode dio`) to bound routed MoE expert weights to the GPU LRU cache budget.
