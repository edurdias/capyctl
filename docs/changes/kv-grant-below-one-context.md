# Status: A vLLM KV cache grant below one full context is refused or named — 2026-12-10 (branch `fix/kv-grant-below-one-context`)

Fixes [#458](https://github.com/edurdias/capyctl/issues/458): with vLLM 0.35.0
and a declared 32,768-token context, a deployment with a 4 GiB
`engine_config.memory.kv_cache` was accepted, placed and launched; vLLM then
exited at start with `4.5 GiB KV cache is needed, which is larger than the
available KV cache memory (3.99 GiB)`, and CapyCTL reported a generic start
failure (ADR 0014 §5).

- **Refused before launch (standalone, `capyctl-config`,
  `capyctl-controller`).** `context_fit::vllm_one_context_refusal` computes
  what one declared context needs from the checkpoint's `config.json`
  (layers, KV heads, head dimension, KV element width) and refuses the
  embedded vLLM launch with the new closed code `kv_cache_below_one_context`
  when the grant certainly cannot hold it. It judges only a single-GPU launch
  of a listed dense family (Llama, Mistral, Mixtral, Qwen2, Qwen3 and their
  MoE variants, Phi-3) whose shape reads as plain full attention, at a known
  element width. Sliding-window, hybrid, multi-head latent attention and
  unlisted families are not judged. Nor are quantized checkpoints whose KV
  dtype is left to the engine, or launches whose arguments change the KV
  layout, its length or the configuration vLLM reads. The draft model's KV is
  left out, so the bound stays a lower bound. The message names the size one
  context needs and `engine_config.memory.kv_cache`.
- **The start failure names `kv_cache` (`capyctl-adapters`,
  `capyctl-domain`).** When vLLM's own refusal ends a start (an enrolled host,
  or a geometry CapyCTL does not judge), the launch failure summary quotes
  vLLM's two sizes and names `engine_config.memory.kv_cache`
  under the same closed code, which status classifies with its hint. The line
  is also found when vLLM's traceback pushes it out of the 20-line tail. Only
  the two numbers are taken from the engine's line. SGLang and llama.cpp
  equivalents are not covered.
- **Documentation.** The [error codes reference](../guide/errors.md) lists
  `kv_cache_below_one_context`.

Tests, each failing before the change and passing after:

- `a_kv_grant_below_one_declared_context_is_refused_for_vllm` and
  `an_uncertain_kv_geometry_is_never_refused` in
  `crates/capyctl-adapters/tests/context_fit.rs` (Qwen3-4B geometry: 4 GiB
  refused, 4800 MiB and an fp8 KV cache not; sliding-window, hybrid, latent,
  unlisted and quantized configurations, host-fixed `--kv-cache-dtype` and
  `--hf-overrides`, and an undeclared context never refused);
- `a_kv_grant_below_one_declared_context_is_refused_before_launch` in
  `crates/capyctl-controller/src/engine_bindings/tests.rs` (the embedded vLLM
  spec is refused with the closed code, and builds at 4800 MiB);
- `a_vllm_kv_shortfall_names_kv_cache` in
  `crates/capyctl-adapters/src/launch_failure.rs` (vLLM 0.35.0's line quoted
  by its sizes, kept when summarized again by a host, found beyond the tail,
  and unrecognized sizes never quoted).

CPU and Fake-engine tests are not qualification. Live check still owed: on a
16 GiB discrete GPU with vLLM 0.35.0 and Qwen3-4B at `context_length: 32768`,
start with `kv_cache: 4GiB` (standalone: refused before the engine runs; an
enrolled host: the start failure names `kv_cache`), then with `4800MiB`, which
must start and serve a request.

# Release note: Fixes

- **A vLLM KV cache too small for one full context is named.** A deployment
  whose `engine_config.memory.kv_cache` cannot hold one request of its
  declared `context_length` used to start vLLM, which then exited with a
  generic start failure. On standalone, for common dense models, CapyCTL now
  refuses the start before the engine runs with `kv_cache_below_one_context`
  and the size one context needs. Otherwise the start failure quotes vLLM's
  sizes and names `kv_cache` as the setting to raise
  ([error codes](../guide/errors.md)).
