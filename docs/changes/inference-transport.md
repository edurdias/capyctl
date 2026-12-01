# Status: Inference transport without stale sockets or hidden deadlines — 2026-11-30 (branch `port/inference-transport`)

I ported the fresh-connection fix under SPEC §10 and ADR 0036 §§4, 10. Both
inference hops keep their cached HTTP client but open a new connection per
request: router or server to host ingress, and host ingress to engine (or a
direct local engine). This connection setup cost on both hops is intentional.
Uncertain requests are never replayed; connection, response-head, request,
stream-idle and body bounds stay unchanged. Control-plane clients are unchanged.
Chat, decisions, extraction requests and embeddings share these clients.

The older live check completed 16 same-sized embeddings requests before the
seventeenth was reset before its response head, with a supplied 10,486,312-byte
body and no received-body bytes. An expired idle keep-alive can reset the next
upload before the application reads it. I retained the barrier-driven socket
regressions: before this fix the direct forward became uncertain and ingress
returned 502. The tests require two connections, two parsed requests and zero
reset attempts, so replay cannot disguise the failure.

I also ported the explicit disabling of the HTTP client's implicit 30-second
TCP user timeout, only on the two inference clients. A busy engine may stop
reading an upload without losing the connection. Existing request, head and
idle bounds still govern that wait. Both Linux backpressure regressions failed
before the fix (direct uncertainty at 30.68 seconds, ingress 502 at 30.47
seconds); they require success when the peer resumes reading after 35 seconds.

I ported the structured `inference_forward_failed` role-log event under SPEC
§§10, 13.3 and ADR 0036 §4. Send/connect failures on every inference API,
including extraction, report a closed category, phase, elapsed and wall-clock
time, supplied body length and received bytes. Embeddings additionally report
unexpected heads, transfer failures and incremental/final validation failures.
I adapted validation reasons to a closed enum rather than recording parser
text. Sent bytes and socket reuse remain unknown (`null`); send failures cannot
distinguish upload from waiting for the head. Successful forwards allocate no
diagnostic payload. I reused the send timer for embeddings body diagnostics.

I kept the newer streaming error handling, extraction contract and lease
settlement unchanged. These are role-log events only: the management/web event
projection explicitly excludes them, with a regression test. Nothing is
written to the event store or journal, and no migration is needed. The fixed
endpoint path, categories, timings and counts contain no headers, upstream URL,
arbitrary error text or request/response content, including under zero
retention. Socket tests cover peer closure, timeout and private-field exclusion;
a schema test permits only the closed content-free fields.

All four added socket regressions and all three diagnostic unit tests pass.
I also verified the management projection regression, including the explicit
exclusion of this role-log event.

CPU socket and Fake-engine tests are not native-engine qualification. I still
need a live 17-request sequence with the same 10 MB bodies and idle gaps: every
accepted request should arrive exactly once, use a fresh connection on each
hop, and complete without a stale-socket reset. The router's default body bound
is 64 MiB, but host ingress retains its separate 8 MiB bound (ADR 0036 §10,
ADR 0041 §3). Therefore the historical 10,486,312-byte sequence can exercise a
direct engine, not ingress: ingress refuses it before engine forwarding. This
port does not change that existing mismatch or claim that live row passed.

# Release note: Fixes

- Inference requests use a new connection per request on both forwarding hops,
  avoiding expired idle sockets without replaying uncertain work. This adds
  connection setup cost on both hops; configured bounds remain unchanged.
- Large inference uploads no longer hit an implicit 30-second TCP deadline
  while an engine temporarily stops reading. Explicit bounds are unchanged.
- Failed inference sends record content-free transport diagnostics; embeddings
  failures also identify answer-transfer and validation phases. Diagnostics
  stay in role logs, not the web event stream, and remain content-free under
  zero retention.
