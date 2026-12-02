# Status: LMCache 0.5.8 source audit — 2026-12-01 (branch `audit/lmcache-0.5.8`)

ADR 0033 and ADR 0034: audited the tagged LMCache 0.5.8 sources against 0.5.7
and 0.5.6 without installing or executing them. The launch-time check follows
the relocated IPC key source and checks the grouped salt conversion as well as
the identity-backed salt and SGLang factory. Real-source fixtures include stable
vLLM 0.34.0's preserving sleep chain. vLLM 0.33.0 remains refused for sleep
parking; stable vLLM 0.34.0 and SGLang 0.5.23 retain source-recognized
preserving interfaces, without weakening the pending-store or checkpoint guards.

The ADR amendment records the owned configuration envelope and each relevant
configuration and environment delta, storage and cleanup surfaces, telemetry,
ABI and build requirements. LMCache 0.5.8 still caps opentelemetry-api at 1.40.0,
so its ordinary dependency resolution conflicts with vLLM 0.34.0's minimum
1.45.1. Owner decision 2026-12-01 qualifies vLLM 0.34.0 without LMCache
and pairs LMCache 0.5.8 only with vLLM 0.33.0 and SGLang 0.5.23.
The historical test-only dependency exception does not apply. vLLM 0.33.0
retains its guard/refusal protocol; preserving vLLM rows stay blocked rather
than losing their criteria. The audited stock build torch pin is 2.14.0,
not 2.13.0. The guide separates source acceptance from installation and qualification.

T45 covers 0.5.8 registration and source acceptance for both engines and transfer
modes, missing canonical source, dropped salts in the relocated factory and both
server conversions, and preserving versus clearing sleep. CPU and Fake-engine
tests are not qualification. No certified or verified row was added. LC13–LC16
and LC17 still owe the exact correctness, isolation, race, memory, latency,
enrollment, cleanup and sizing evidence listed in the ADR amendment; LC18 remains
a separate restart-only cutover gate.

# Release note: Memory

- **LMCache 0.5.8 source recognition.** Recognizes the release's relocated salted
  IPC key without relaxing the salt or sleep guards. The installation guide
  explains its dependency conflict with vLLM 0.34.0. This audit certifies no
  engine combination.
