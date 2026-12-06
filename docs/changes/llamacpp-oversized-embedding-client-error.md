# Status: Map llama.cpp oversized embedding HTTP 500 refusal to client error (#350) — 2026-12-05 (branch `fix/llamacpp-oversized-embedding-client-error`)

Owner decision on issue #350 (ADR 0036 §4, SPEC §10): managed llama.cpp embeddings previously surfaced HTTP 502 `engine_error` when native llama.cpp rejected an input exceeding its physical batch size with HTTP 500 (`{"error":{"code":500,"message":"input (<N> tokens) is too large to process. increase the physical batch size (current batch size: <M>)","type":"server_error"}}`, observed at 513/512 for E5 and 8,193/8,192 for BGE-M3).

- Added `capyctl_adapters::forward::oversized_embedding_rejection` to match llama.cpp's exact oversized physical-batch embedding HTTP 500 refusal (and its older-ingress relayed `engine_error` form) and map it to `AdapterError::Rejected { status: 400, message }` on embeddings forwards, which the router surfaces as HTTP 400 `engine_rejected` (`retryable: false`) with a completed lease.
- Updated `capyctl-agent` host ingress (`crates/capyctl-agent/src/ingress.rs`) to remap the same recognized embedding HTTP 500 refusal to HTTP 400 `engine_rejected` on `/v1/embeddings`.
- Preserved all unrelated HTTP 500 `server_error` responses as HTTP 502 `engine_error` and malformed or non-JSON 500 responses as unverified server errors.
- Added unit and integration tests in `capyctl-adapters`, `capyctl-agent`, and `capyctl-router` covering 513/512 and 8,193/8,192 refusals, unrelated 500 `server_error` responses, and non-JSON/malformed 500 responses.
- CPU and Fake-engine tests are not qualification; live verification against managed llama.cpp embeddings on hardware remains pending.

# Release note: Fixes

- **Oversized llama.cpp embedding inputs now return a client error.** When managed llama.cpp rejects an embedding input that exceeds its physical batch size, CapyCTL now returns HTTP 400 `engine_rejected` instead of HTTP 502 `engine_error`, while keeping unrelated engine 500 failures as server errors.
