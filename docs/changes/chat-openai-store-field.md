# Status: Chat endpoint accepts OpenAI `store: false` as a no-op — 2026-12-05 (branch `fix/chat-openai-store-field`)

Resolves issue #405: `POST /v1/chat/completions` now accepts the OpenAI `store`
field when `false` (or `null`) as a no-op and strips it before forwarding to
the engine, so common OpenAI-compatible clients that send `store: false` are
not refused with HTTP 400. Sending `store: true` is refused before routing with
HTTP 400 `unsupported_parameter` and a message naming `store` (CapyCTL does not
store completions for retrieval), and non-boolean `store` values are refused
with HTTP 400 `invalid_request`. Documented accepted, ignored and refused chat
request fields in [Make a request](../guide/requests.md#request-fields).

Tests added in `capyctl-adapters` (`request.rs`, `forward.rs`) and
`capyctl-router` (`chat.rs`), and verified with `scripts/ci-local.sh`. CPU and
Fake-engine tests are not native engine qualification; live verification against
native engines remains separate.

# Release note: Fixes

- **OpenAI `store: false` on chat requests.** `POST /v1/chat/completions` now
  accepts `store: false` (and `store: null`) as a no-op and strips it before
  forwarding to the engine, while continuing to refuse `store: true` with a
  named `400 unsupported_parameter` error.
