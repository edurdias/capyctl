# Status: Engine environment approvals — 2026-12-01 (branch `stack/0.2.0`)

Recorded the owner's 2026-12-01 host A environment approvals and creation dates in the approved-environment list: llama.cpp v1.1.0, vLLM 0.34.0, TensorFold 1.3.7 and separate LMCache 0.5.8 copies for SGLang 0.5.23 and vLLM 0.33.0. Existing environments remain unchanged. The vLLM 0.34.0/LMCache environment was deliberately not made because their OpenTelemetry API bounds do not overlap and no override was approved.

The 0.2.0 targets are the newest stable releases, audited and then qualified separately (ADR 0018 A5, ADR 0029 A2, ADR 0034 A4 and ADR 0039 A2). LMCache 0.5.8 qualification pairs with vLLM 0.33.0 and SGLang 0.5.23; vLLM 0.34.0 qualification excludes LMCache. These approvals and build, import and version checks are not live results. CPU and Fake-engine tests are not qualification; the documented native rows remain required.

# Release note: none
