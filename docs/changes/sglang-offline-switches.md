# Status: Role offline switches reach SGLang — 2026-12-04 (branch `fix/sglang-offline-switches`)

For issue #371 and SPEC §13.3, I made SGLang and vLLM pass the two model-hub offline switches from the launching role. Previously SGLang dropped both. T67 covers absent and independently set values at the renderer, with the existing fixed settings for custom engines and TensorFold preserved (ADR 0031 and ADR 0039).

A complete local snapshot previously reached Ready and served a chat with outbound networking denied on one GPU, with SGLang 0.5.21 and vLLM 0.32.0. The SGLang engine did not receive the switches on either arm. That observation does not establish behavior with an incomplete source or effective SGLang switches. CPU and Fake-engine tests are not qualification.

# Release note: Fixes

- SGLang now receives `HF_HUB_OFFLINE` and `TRANSFORMERS_OFFLINE` from the role that launches it, as vLLM already did. Both names remain reserved in engine profiles and deployments.
