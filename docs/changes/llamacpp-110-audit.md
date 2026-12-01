# Status: llama.cpp 1.0.0 and 1.1.0 source audit — 2026-12-01 (branch `audit/llamacpp-1.1.0`)

The 0.2.0 engine-version decision targets llama.cpp v1.1.0 (`17152752`).
[ADR 0029's amendment](../design/adr/0029-llamacpp-engine.md#amendment-a2-of-2026-12-01-v100-and-v110-source-audit)
records the source-only comparison of v0.9.0 (`cd959ba`), v1.0.0
(`b1b770d9`) and v1.1.0. Both new release commits and dev-tag builds are
recognized, and hyphenated semantic prereleases parse numerically across
the major boundary. Decisions keep their minimum-version check; 1.x
embeddings remain uncertified. No verified or certified table changes.

The audit reserves extra shards (`--ple`/`--shard`), unauthenticated tools,
private-URL media/proxy bypasses and browser agent mode. It also closes the
previously approved dynamic lookup-cache path: upstream saves generated
request state on destruction, outside the supported disk retention and
accounting contract. Static lookup caches retain path approval. MoE CPU
miss share and the newly exposed language/voice selectors remain ordinary.
The exact typed `f8_e4m3` cache name uses one byte per scalar in sizing;
model/backend compatibility is still upstream's and is not qualified.
The build helper accepts both new pinned tags without changing its default.

Source inventories, literal help definitions, ready/loading health bodies
and model/props/metrics constructors accompany T42/T14/T21/T43/T47/T51
coverage. Before the fixes, the major-version regression failed on a dev
fingerprint, the ownership regression admitted `--ple`, and FP8 sizing
returned unknown instead of the source-defined byte count. The guides
explain the removed `--defrag-thold`, tighter 1.0 CORS and media policy,
1.1 reasoning-effort changes, the disabled Llama Chat UI, and the distinction
between in-memory prefix reuse and request state written to disk.

The environment audit records 128 source entries in 23 decision groups.
It closes MoE trace and benchmark inputs, embedding/request diagnostic
writers, hidden HF cache/source/proxy/router inputs and secondary-backend
device/library/cache/plugin overrides; ordinary approved kernel tuning is
preserved. The ABI-major change and shallow-clone UI-asset resolution are
documented without claiming a reproducible or qualified native build.

CPU and Fake-engine tests are not qualification. Full live response bodies,
CUDA loading/offload and memory/release evidence, chat/stream/tool/reasoning,
choice decisions, embeddings/canaries, cancellation/drain and idle metrics
remain owed separately for both tags on aarch64 unified memory and x86_64
discrete memory. The amendment lists the exact evidence and fixtures owed;
no source-only fixture pretends to be a captured native-engine response.

# Release note: Fixes

- **llama.cpp 1.x compatibility audit.** Recognizes v1.0.0 and v1.1.0 builds, fixes dev-version comparisons, supports the exact FP8 KV-cache type, and refuses shard, tool/proxy and persistent-cache options that bypass CapyCTL's ownership boundaries. Native qualification remains pending.
