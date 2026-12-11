# Status: SGLang 1.0.0 verified — 2026-12-10 (branch `live/certify-sglang100`)

Owner decision 2026-12-10: SGLang 1.0.0 enters `VERIFIED` for chat with deep
and host-backed parking (ADR 0018 amendment A9).

**Live, one discrete-GPU machine (NVIDIA GeForce RTX 4090 Laptop GPU, 16 GiB,
64 GiB RAM, driver 620.70.10), standalone, Qwen3-4B at 32,768 tokens, SGLang
1.0.0 without LMCache, on the published 0.3.0 binary (`75da757c`):**

- `P3-sglang100`: **pass** (register, ready, collected and streamed chat, deep
  park and wake with a passing canary, verified stop).
- `P3-cycles-sglang100-deep`: **pass**. Three park and wake cycles on one
  launch, the engine process unchanged, a correct answer and a passing canary
  after each wake (park 1.1 s, wake 3.1 s). Requests to the engine listener
  without keys got HTTP 401 on six routes, the memory controls included.
  Resolved arguments: `allow_local_media_files=False`, `kda_dwdp_size=None`.
- `P3-cycles-sglang100-host-backed`: **pass**, the same checks with
  host-backed parking (park 5.2 s, wake 3.1 s). The parked limit was raised to
  20 GiB for this row; the default (25 % of RAM, 15.3 GiB) is below this
  model's host-backed parked charge (#456).

**Changed:**

- `VERIFIED` gains SGLang 1.0.0; the engines and install guides list it as
  verified.
- Live harness (`scripts/live/v020/rows/engines.py`): rows
  `P3-cycles-sglang100-deep` and `P3-cycles-sglang100-host-backed`. They find
  the engine listener from the owned processes' sockets and never read keys.

Still owed for SGLang 1.0.0: W8 gauges, OTLP tracing OT1–OT11, EM1–EM9,
`P3-decisions-sglang100`, LMCache rows and unified-memory `aarch64`. CPU and
Fake-engine tests are not qualification.

# Release note: Engines

- **SGLang 1.0.0 is verified.** It passed live chat with deep and host-backed parking, three park and wake cycles on one launch, and key refusal on the engine's own listener, on one 16 GiB discrete GPU. `engine list` no longer marks it `CUSTOM yes`. Tracing, embeddings, decisions, LMCache and unified-memory hosts have not been checked live with it.
