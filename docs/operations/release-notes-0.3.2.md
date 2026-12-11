# CapyCTL 0.3.2

CapyCTL 0.3.2 is a fix release for the 0.3 line. LMCache 0.6.x servers start
again, vLLM 0.35.0 and SGLang 1.0.0 join the verified engines, and several
memory and KV cache refusals now say what to change.

Upgrade from 0.3.0 or 0.3.1 is a binary replacement. The store schema and
migration sequence (stamp 70) are unchanged: 0.3.2 adds no migration, so a
store opened or created by 0.3.2 can be opened by 0.3.0 or 0.3.1 again.
Coming from 0.2.x, the [0.3.0 release notes](release-notes-0.3.0.md) and
[Upgrading to 0.3.0](install.md#upgrading-to-030) still apply in full, the
backup before the one-way store migration included. Do not open 0.3.x state
with a development build from `main`: a later minor release may migrate it
beyond what any 0.3.x binary can read.

## Remarks for people upgrading

- **Some starts are now refused earlier.** On standalone, a vLLM deployment
  of a common dense model whose `engine_config.memory.kv_cache` cannot hold
  one full `context_length` is refused before vLLM runs, with
  `kv_cache_below_one_context`. Such a deployment never served in 0.3.1; it
  failed inside the engine. An LMCache installation that declares its
  transport or transfer-mode option under a condition is refused at
  admission; no released LMCache does this.
- **Default memory limits are unchanged.** A first start with LMCache on is
  now admitted on default limits, but parking a `host_backed` model with
  LMCache can still exceed the default `parked_limit` (a quarter of system
  memory) on a 64 GiB host. The refusal now names the value to set.
- **What was checked live.** On one machine with a 16 GiB NVIDIA RTX 4090
  Laptop GPU and 64 GiB of memory, Qwen3-4B at 32,768 tokens: vLLM 0.35.0
  chat with deep park and wake; SGLang 1.0.0 chat with deep and host-backed
  parking, three park and wake cycles on one launch, and 401 on six engine
  routes without the key; LMCache 0.6.0rc1 starting over gRPC and serving;
  a 4 GiB KV grant refused before launch and a 4,800 MiB grant serving; a
  first start with LMCache admitted on default limits and its park refused
  with the new text. These are discrete-GPU checks only.
- **Not verified.** LMCache 0.6.0rc1 parking is not certified: its first
  live row answered correctly but its first token after a wake was more than
  four times slower than without LMCache. SGLang 1.0.0 was not checked on an
  ARM64 or unified-memory host, or with LMCache, tracing, embeddings or
  decisions. The refusal texts for a host of several and for a card limit
  were not produced live. CPU and Fake-engine tests are not qualification.

## Fixes

- **LMCache 0.6.x starts.** LMCache 0.6.x serves requests over gRPC only, and
  CapyCTL 0.3.0 started every LMCache server with ZMQ, so a deployment with
  LMCache 0.6.0rc1 failed with `lmcache_unavailable:server_start_failed`.
  CapyCTL now picks the transport from the registered LMCache version and
  refuses, before launch, an installation it could not start. vLLM 0.35.0
  now shows as verified (`CUSTOM no`) after its live chat and deep-park row.
  LMCache 0.6.0rc1 is still uncertified: its first live parking row answered
  correctly but was slower after a wake than running without LMCache.
- **LMCache admission refuses an option it cannot show is offered.** When the installed LMCache declares its request transport or transfer-mode option inside a condition, CapyCTL now refuses the launch at admission (`check_failed`) instead of starting a server that may not accept the option. Released LMCache 0.5.6 through 0.6.0rc1 are unaffected.
- **A model with LMCache now starts for the first time on default memory
  limits.** A first start that runs alone because its startup peak is not yet
  measured used to reserve the whole managed limit and LMCache's memory on
  top, so it was always refused; it now leaves LMCache's share inside the
  limit. Memory refusals now say which host and memory, how much is needed,
  the limit, and the setting to change: a park refused by the parked limit
  names `parked_limit` and the value that holds it, a capacity refusal says
  how much of the need is LMCache's, and a host of several names its memory
  as `system` rather than an internal key.
- **A vLLM KV cache too small for one full context is named.** A deployment
  whose `engine_config.memory.kv_cache` cannot hold one request of its
  declared `context_length` used to start vLLM, which then exited with a
  generic start failure. On standalone, for common dense models, CapyCTL now
  refuses the start before the engine runs with `kv_cache_below_one_context`
  and the size one context needs. Otherwise the start failure quotes vLLM's
  sizes and names `kv_cache` as the setting to raise
  ([error codes](../guide/errors.md)).

## Engines

- **SGLang 1.0.0 is verified.** It passed live chat with deep and host-backed parking, three park and wake cycles on one launch, and key refusal on the engine's own listener, on one 16 GiB discrete GPU. `engine list` no longer marks it `CUSTOM yes`. Tracing, embeddings, decisions, LMCache and unified-memory hosts have not been checked live with it.
