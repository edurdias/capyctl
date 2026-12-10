# Status: vLLM 0.35.0 verified; LMCache 0.6.x transport fixed; first 0.6.0rc1 live row failed — 2026-12-09 (branch `live/certify-vllm035-lmcache060rc1`)

Owner decisions 2026-12-09: vLLM 0.35.0 enters `VERIFIED` on the passing
`P3-vllm035` row (ADR 0018 amendment A8); the LMCache rows on the 16 GiB
laptop run with a KV grant below 5 GiB (ADR 0034 amendment A6).

**Live, one discrete-GPU machine (NVIDIA GeForce RTX 4090 Laptop GPU, 16 GiB,
64 GiB RAM, driver 620.70.10), standalone, Qwen3-4B at 32,768 tokens:**

- `P3-vllm035` (vLLM 0.35.0, LMCache off): **pass**, twice: on a 0.2
  release-branch build (`93ddce55`) and on the published 0.3.0 binary
  (`75da757c`). Register, ready, collected and streamed chat, deep park and
  wake with a passing canary, verified stop.
- LC13 (vLLM 0.35.0 with LMCache 0.6.0rc1, `host_backed`, KV grant 4,800 MiB,
  on a build of this change): **fail**. Answers matched the LMCache-off
  reference, each of five wakes hit all 32,000 stored tokens, salts stayed
  apart and wake took 2.13 s against 2.11 s. First token after a wake with a
  32,000-token hit took 33.6 s against 7.7 s without LMCache (bound: 0.25
  times), the server's resident memory reached 9.31 GiB against a 9.25 GiB
  charge, and the parked engine held 13.6 to 19.8 GiB against 11.5 GiB
  without LMCache. LC14, LC15 and LC16 did not run to a verdict.

**Changed:**

- `VERIFIED` gains vLLM 0.35.0. `RECORDED_FAILURES` gains vLLM 0.35.0 /
  `qwen3` / NVIDIA GeForce RTX 4090 Laptop GPU / `host_backed`.
  `QUALIFIED_PARKING` stays empty.
- LMCache 0.6.x offers only the gRPC request transport; CapyCTL rendered
  `--transport zmq` for every server, so every 0.6.x launch failed at server
  start (0.3.0 has this fault; the 0.6.0rc1 audit of amendment A5 missed it).
  `server_transport` now gives `zmq` for 0.5.x, with unchanged bytes, and
  `grpc` for 0.6.x; the server plan carries it from the registered version,
  and the source-shape check, which runs when engines are listed and before
  each launch, refuses an installation whose `--transport` choices lack it or
  whose installed LMCache has moved to the other line since registration.
- For the gRPC line the vLLM connector configuration states
  `"lmcache.mp.use_vmm_api": false` whenever the launch states explicit KV
  bytes. Without it vLLM 0.35.0 refuses the connector beside that grant. A
  fraction-only launch keeps LMCache's default.
- Live harness (`scripts/live/v020`): optional `KV_CACHE_GRANT`,
  `SYSTEM_MANAGED_LIMIT`, `SYSTEM_FREE_RESERVE` and `SYSTEM_PARKED_LIMIT` in
  the engines file, with or without setup, each recorded in evidence (the KV
  grant replaces only the default, never a grant a row states); a refused park fails its row at
  once instead of spending the row's budget; `remote.sh` no longer stops on an
  unbound variable when it cleans up after a refused preflight; the
  startup smoke helper (`release_pins.verify_lmcache_startup`) picks gRPC for
  a 0.6.x environment, though `setup.sh` itself provisions and smokes only
  0.5.8.

**Tests:** `lmcache_server_transport_follows_the_release_line`, the server
argument and connector configuration tests in
`crates/capyctl-adapters/tests/lmcache.rs`, the `--transport` choice
mutations in `crates/capyctl-agent/tests/lmcache_install.rs`, the table tests
in `crates/capyctl-config`, and the 178 harness unit tests under
`scripts/live/v020`.

**Not changed here, found live (ADR 0034 amendment A6 lists them):** an
unmeasured whole-host first start cannot be admitted with LMCache on; the
derived `parked_limit` cannot hold one `host_backed` 8 GB checkpoint with the
default pool on a 64 GiB host, and its refusal names no domain or limit; a
card-limit refusal does not name LMCache's device allowance; a KV grant too
small for one context is accepted and fails in the engine. Filed as #456
(limits), #457 (refusal texts) and #458 (KV grant); #459 tracks the failed
LMCache 0.6.0rc1 row.

CPU and Fake-engine tests are not qualification. One row on one discrete GPU
is the basis for the vLLM 0.35.0 `VERIFIED` entry; the rest of the ADR 0018 A6
checklist is owed. LMCache 0.6.x has no certified combination; LC14–LC18, the
SGLang arm and every unified-memory row are owed, and the slow hit after a
wake is not explained.

# Release note: Fixes

- **LMCache 0.6.x starts.** LMCache 0.6.x serves requests over gRPC only, and
  CapyCTL 0.3.0 started every LMCache server with ZMQ, so a deployment with
  LMCache 0.6.0rc1 failed with `lmcache_unavailable:server_start_failed`.
  CapyCTL now picks the transport from the registered LMCache version and
  refuses, before launch, an installation it could not start. vLLM 0.35.0
  now shows as verified (`CUSTOM no`) after its live chat and deep-park row.
  LMCache 0.6.0rc1 is still uncertified: its first live parking row answered
  correctly but was slower after a wake than running without LMCache.
