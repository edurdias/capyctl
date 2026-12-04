# Status: Removed engine and saved profile recovery — 2026-12-04 (branch `feat/remove-tensorrt-llm`)

For SPEC R01/T68 and the 2026-12-03 amendment to ADR 0038, I removed the built-in TensorRT-LLM engine from 0.3.0. There is no installation, registration, launch or qualification path. I kept the saved profile discriminator so an existing store can open, list other engines, and identify the profile to remove without opening its executable. CPU and Fake-engine tests are not qualification.

# Release note: Changes

- TensorRT-LLM is no longer a built-in engine. Starting a saved deployment that uses it reports `engine_unavailable_in_release:tensorrt_llm` (exit 5) without starting the engine. Use `capyctl engine remove <name>` to remove a registered profile, or remove an inline profile from the host document. Select a supported profile before starting that deployment.
