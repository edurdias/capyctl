# Status: TensorRT-LLM support wording — 2026-12-03 (branch `fix/tensorrt-wording`)

I applied the owner's 2026-12-03 decision to the refusal messages, web vocabulary, guide and retained design references (SPEC R01/T49 and ADR 0038): TensorRT-LLM is not supported and will be removed in the next minor release. I kept the refusal code, exit statuses, saved-profile removal instruction and retained implementation unchanged. Wording assertions now check the unsupported message; contract assertions still check the refusal code. CPU and Fake-engine tests are not qualification; this wording-only change needs no live engine check.

# Release note: Fixes

- TensorRT-LLM refusal messages and documentation now say it is not supported and will be removed in the next minor release instead of promising a return in 0.2.x.
