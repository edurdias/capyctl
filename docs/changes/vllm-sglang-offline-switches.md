# Status: Pin offline switches for vLLM and SGLang and check local sources — 2026-12-05 (branch `fix/vllm-sglang-offline-switches`)

For issue #371 and SPEC §13.3, vLLM and SGLang now always launch with `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` pinned (matching custom engines and Python TensorFold, alongside `HF_HUB_OFFLINE=1` for native TensorFold and `--offline` for llama.cpp). Before launching vLLM or SGLang against a local checkpoint directory, CapyCTL checks that `config.json` and at least one tokenizer file are present and refuses by name if either is missing, catching incomplete local directories and partial `model.source.huggingface.files` recipes before the engine starts.

CPU and Fake-engine tests are not qualification; live verification on native vLLM and SGLang with outbound networking denied and with incomplete sources remains required.

# Release note: Fixes

- vLLM and SGLang now always launch with `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` pinned, and refuse a local checkpoint directory lacking `config.json` or a tokenizer file by name before launch.
