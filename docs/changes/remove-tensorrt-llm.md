# Status: Removed engine and saved profile recovery — 2026-12-04 (branch `feat/remove-tensorrt-llm`)

For SPEC R01/T68 and the 2026-12-03 amendment to ADR 0038, I removed the built-in TensorRT-LLM engine from 0.3.0. There is no installation, registration, launch or qualification path. I kept the saved profile discriminator so an existing store can open, list other engines, and identify the profile to remove without opening its executable. CPU and Fake-engine tests are not qualification.

# Release note: Changes

- TensorRT-LLM is no longer a built-in engine. Standalone and server can open a store with saved TensorRT-LLM deployments and run other deployments. Starting, switching to or activating a retired revision reports `engine_unavailable_in_release:tensorrt_llm` (CLI exit 5). Use the registered profile name in the diagnostic to remove it, or edit the host document if the profile was declared there. If the revision predates saved profile names, `capyctl engine list` identifies the registered profiles. Select a supported profile before starting the deployment again.
