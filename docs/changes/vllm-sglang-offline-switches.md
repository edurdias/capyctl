# Status: Pin offline switches for vLLM and SGLang — 2026-12-06 (branch `fix/vllm-sglang-offline-switches`)

For issue #371 and SPEC §13.3 (T67), vLLM and SGLang now always launch with `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` pinned, matching custom engines and Python TensorFold, alongside `HF_HUB_OFFLINE=1` for native TensorFold and `--offline` for llama.cpp. They no longer follow the launching role's environment. This is the libraries' offline mode for sources that are already complete, not a network boundary.

The pre-launch check of a local checkpoint directory for a config and a tokenizer file, which this branch first carried, is held back for a separate change: a launch it refused sent the controller no result on an agent-managed host, and its fixed list of tokenizer file names refused a complete checkpoint.

CPU and Fake-engine tests are not qualification; live verification on native vLLM and SGLang with outbound networking denied remains required.

# Release note: Fixes

- **vLLM and SGLang always start in offline model-loading mode.** `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` are now set on every launch instead of following the environment of the role that starts the engine. The local source must already hold every file the model needs; the setting is not a network sandbox.
