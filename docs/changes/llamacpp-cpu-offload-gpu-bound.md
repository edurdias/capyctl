# Status: llama.cpp CPU-offloaded discrete layouts bounded by combined GPU and RAM allocation — 2026-12-05 (branch `fix/llamacpp-cpu-offload-gpu-bound`)

Addresses issue #337 ([ADR 0029 §9](../design/adr/0029-llamacpp-engine.md)).

Previously, an explicitly declared discrete-GPU llama.cpp deployment with CPU weight offload (such as a 17 GiB GGUF with `resources: {gpu: 7GiB, ram: 12GiB}` and `--override-tensor exps=CPU`, `--cpu-moe`, non-zero `--n-cpu-moe` / `--n-cpu-ffn`, or a numeric `n_gpu_layers`) was refused after checkpoint measurement because the weight bound checked complete checkpoint bytes against the GPU-only Ready allocation.

Changed `crates/capyctl-config` so that only explicitly budgeted, CPU-weight-offloaded discrete llama.cpp layouts bound checkpoint weights (and weights plus KV cache) against the combined GPU + host-RAM Ready allocation instead of GPU alone:
- Added `context_fit::llamacpp::weights_leave_gpu` and `llamacpp::offloads_weights` (`--no-kv-offload` alone moves only the KV cache and does not relax the weight bound).
- Preserved genuine calculable KV cache bounds (`--fit off`), GPU-only KV upper bounds, impossible combined GPU + RAM refusals, non-offloaded GPU-only refusals, automatic derivation refusals for unknown placement, and complete checkpoint identity/loader facts. No tensor bytes are estimated from layer counts or percentages.
- Updated existing split-memory tests and added regression coverage in `crates/capyctl-config/tests/llamacpp_sizing.rs`.

`capyctl check` follows the same bound: for a CPU-offloaded layout whose source directory fits the GPU and RAM budget together it now answers `fits` (estimated) where it answered `unknown`, and still answers `unknown` when the directory total exceeds that budget, because a directory may hold other quantizations.

CPU and Fake-engine tests are not native GPU qualification; live discrete-GPU verification of an actual offloaded llama.cpp run remains needed before calling CPU offload qualified on hardware.

# Release note: Fixes

- **llama.cpp CPU offload on discrete GPUs.** Explicitly budgeted discrete-GPU llama.cpp deployments with CPU weight offload (`resources.gpu` and `resources.ram` declared alongside `--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn`, or numeric `n_gpu_layers`) now check checkpoint weights against the combined GPU and host-RAM Ready allocation instead of refusing them against GPU memory alone, while still enforcing calculable KV cache bounds and refusing impossible combined budgets.
