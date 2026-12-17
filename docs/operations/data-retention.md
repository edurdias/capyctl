# Data retention

This page lists what Keystone keeps about the requests it serves, where it keeps
it and for how long. Keystone never writes prompt or response bodies to its own
database, journal or role logs. The one place request content can reach disk is
the engine's own output, and only if the engine prints it; see
[Engine logs](#engine-logs). Besides the engine's own GPU caches, the one place
request-derived data outlives a request is the host RAM of a deployment's
LMCache server; see [LMCache](#lmcache). The engines Keystone launches report
nothing about their use off the host unless the host allows it; see
[Nothing reported off the host](#nothing-reported-off-the-host). Trace spans
leave the machine only when you name a collector; see [Traces](#traces).

Extraction requests carry `state`, `fields` and optional images in the request
body. The same rule covers these, including image data URLs and base64
content: Keystone does not write them to its database, journal or role logs.
It forwards images without decoding them, under the request body bound.
An extraction engine is a custom engine, so what its own output contains
depends on that program; review its logging settings as described below.
Extraction deployments have LMCache off.

## Summary

| What | Contents | Where | How long | Turn off or reduce |
|---|---|---|---|---|
| Request records | IDs only: request, deployment, revision, generation, session, in flight or uncertain | Server or standalone database | Deleted when the request completes, fails or its launch is cleaned up | Cannot be turned off; it is how a drain knows a request is still running |
| Cancellation records | The request ID, the time it was cancelled, and whether the engine had answered it by then | Server or standalone database | Deleted together with the request's record | Cannot be turned off |
| Management events | Lifecycle events (operations, state changes, errors); no request bodies | Server or standalone database | 7 days, at most 100,000 rows and 64 MiB; older rows are pruned every time an event is written | Cannot be turned off |
| Journal | Lifecycle commands and their evidence; no request bodies, engine log tails or probe text | Server, standalone and host databases | Never pruned | Cannot be turned off |
| Latency and load figures | Per-request timings and engine load samples | Memory only | Until the role restarts | Nothing to turn off; never written to disk |
| Role logs | What each role does; no request bodies | The role's log (journald under systemd) | Your log system's retention | Set by your log system |
| Traces | Span names, timings, Keystone's identifiers, codes and token counts; no request or response content | Memory only in Keystone (a queue of at most 2048 spans), then the collector you name | In Keystone until sent, normally within 5 seconds; at the collector, its own retention | Off by default: without `observability.tracing.endpoint` nothing is recorded |
| Engine logs | The engine's own output, with credentials removed | A file per launch, or memory only | `files`: never deleted by Keystone. `memory`: 60 seconds after the engine exits | `engine_logs: memory` or `retention: zero` |
| Engine caches | Prefix and KV cache of recent requests | GPU memory of the running engine | While the engine runs; discarded when it parks or stops | Partition with `cache_salt`; not covered by `retention: zero` |
| LMCache | KV of recent request prefixes, keyed by a digest of the deployment, its revision and the request's salt | Host RAM of the instance's private loopback LMCache server | While the model runs or is parked; gone when it stops | `lmcache: off` on the deployment or the host, or `retention: zero` |
| Wake canary references | A fixed probe prompt and the engine's answer to it | Server or standalone database | Replaced by the next launch of the same instance, except the original comparable embedding vector is retained across restarts | Cannot be turned off |
| Web UI sessions and sign-in links | A SHA-256 digest of each session token and sign-in link token; a session's id, browser name (from its user agent), creation and last-use times | Server or standalone database | A sign-in link: works once, within 10 minutes; deleted when the next link is issued after that. A session: until signed out or revoked, or the admin token is replaced and the role restarted | Revoke sessions in the UI's Settings |
| Inference keys | Stable ID, name, SHA-256 fingerprint, creation and revocation times | Server or standalone database; the original default secret also remains in the protected credentials file | Rows are retained after revocation; only active keys authenticate | Revoke a key to stop new requests. Revoke again after restoring a backup taken before revocation. |
| Video jobs and staged artifacts | Job metadata (job ID, deployment, model, owner key ID, status, artifact size, SHA-256, expiry) and completed MP4 files (`0700` directory, `0600` files); no prompts or uploaded inputs | Server or standalone database (`video_jobs`) and `<server state>/video_artifacts/` | Until `DELETE /v1/videos/{id}` or the artifact TTL expires (default 1 hour; default cap 2 GiB per artifact, 20 GiB total) | Delete artifacts after download with `DELETE /v1/videos/{id}` |

## Request records

While a request runs, Keystone keeps a record of it against the engine
instance serving it. The record holds only identifiers: the request ID (the
`X-Keystone-Request-Id` an answer carries), the deployment, its revision and
generation, the router session and whether the request is in flight or
uncertain (after a restart). The record is deleted when the request completes
or fails, or when its launch is cleaned up. A drain or park waits until no
records of in-flight requests remain.

A cancelled request also gets a cancellation record: its request ID, the
cancellation time, and whether the engine had answered it before the
cancellation (no content: only yes or no). It is deleted with the request's
record: when the engine reports itself idle afterwards if it had answered,
otherwise when the engine next stops or restarts
([When a request is cut short](../guide/requests.md#when-a-request-is-cut-short)).
A record written by 0.1.6 or earlier reads as not answered.

## Management events

The event log behind `keystone events` and the management API keeps the last
7 days, and within that at most 100,000 rows and 64 MiB of payload. Each write
prunes everything outside those bounds, so the log never grows past them.
Events describe operations and state changes, not requests.
Key creation and revocation events record the key ID, name, time and actor (administrator, browser session or desktop grant), never the secret or fingerprint.

Embedding restart checks record a pass or fail verdict, dimensions, distance,
tolerance and launch identifiers. These events contain neither the reference
vector nor the fixed input text.

## Journal

The journal records lifecycle commands (start, park, wake, stop and their
steps) and the evidence each produced, so a restarted role can finish or
undo work it had started. It holds no inference bodies. The host journal does
not record engine log tails or probe text. Completed command payloads are
cleared, but the rows themselves are never pruned.

## Web UI sessions and sign-in links

`keystone open ui` stores a sign-in link, and signing a browser in stores a
session. The database holds only a SHA-256 digest of each token, never the
token itself: the link token exists only in the printed link, and the
session token only in the browser's `keystone_session` cookie. A session row
also holds a random id, a label taken from the browser's user agent, when it
was created and when it was last used, and a fingerprint of the admin token it
was issued under.

A sign-in link signs in one browser, within 10 minutes of being issued; a
used or expired link is refused. Links are deleted once their 10 minutes have
passed, when the next link is issued. A session lasts across restarts until
you sign it out or revoke it in the UI's **Settings**; revoking deletes its
row. Replacing the admin token in the role's credentials file and restarting
the role deletes every session and every link, because their fingerprint no
longer matches.

Restoring a backup of the role's state brings back every session and link the
backup holds, including sessions revoked after it was taken. After a restore,
select **Revoke all sessions** in **Settings**, then sign in again with
`keystone open ui`.

## Latency and load figures

The router's per-request timings and the engine load samples it scrapes are
kept in memory only, and are lost when the role restarts.

## Role logs

The server, host and standalone roles log what they do: operations, state
changes, errors. They do not log request or response bodies. Where those logs
end up, and for how long, is up to your log system (journald under the
packaged systemd units).

Failed inference sends record an `inference_forward_failed` role-log event:
the fixed inference endpoint path, a closed failure category, observed phase,
timings, supplied request-body length and received-body byte count. Embeddings
also record answer-transfer and validation failures. These events never include
headers, upstream URLs, error messages or request/response content. Sent bytes
and socket reuse are unknown, not inferred from the body length. These
diagnostics are not written to the management event store or journal, are
excluded from the web event stream, and remain content-free under zero retention.

## Traces

With an `observability.tracing.endpoint`
([settings](configuration.md#tracing)), Keystone records spans for each
request it serves and for each model start, wake or switch, and sends them to
that collector and nowhere else. Without one, nothing is recorded.

A span holds its name, its start and end times, and a fixed list of
attributes: Keystone's request ID (`X-Keystone-Request-Id`), the endpoint
(`chat`, `decisions`), the deployment, revision, instance and host names, the
generation and attempt numbers, the engine and its version, whether the
request streamed, its outcome and Keystone error code, the cancellation cause,
the activation kind and park tier, the HTTP method, route and status, the
engine's input and output token counts and its finish reasons. The resource
names the service (`keystone-server`, `keystone-host` or `keystone-standalone`),
its version and its role, with no machine ID or address.

A span never holds any part of a request or response body (messages, system
prompts, tools and their arguments, reasoning, completions, extraction state,
fields or images), the `model`
string as the caller wrote it, `cache_salt` or its digest, the caller's
`X-Request-Id`, a key or `Authorization` value, the client's address or user
agent, an engine's error text or log line. Your deployment, instance and host
names do reach the collector.

Inside Keystone, spans wait in memory, in a queue of at most 2048, and are
sent every 5 seconds; a full queue drops them, and a restart loses what was
queued. How long the collector, and whatever it forwards to, keeps them is
its own setting.

**Engine spans.** With a host's `observability.tracing.engines: on`, vLLM and
SGLang send their own spans to the host's collector, which must be on
loopback. They carry token counts, sampling parameters, the served model
name, finish reasons and the engine's request ID, and no prompt or output
text. SGLang's spans also carry the machine's `/etc/machine-id` as `host_id`,
in full, and its first 8 characters in some span names; the machine-id manual
says that ID should not leave the machine. A collector rule that removes it:
[Engine tracing](../guide/engines.md#engine-tracing).

**Zero retention.** `retention: zero` turns engine tracing off for the
deployment, because engine spans come from code Keystone does not control.
Keystone's own spans for its requests are kept, as role logs are: they hold
identifiers, timings and codes, not content.

## Engine logs

Each launch's output (standard output and standard error) passes through a
redacting writer before Keystone stores it. The redactor removes credentials:
the launch's own keys, matched by value, and text shaped like tokens or keys.
It does not remove prompts or completions. Whatever the engine prints, minus
credentials, is kept.

The host setting `engine_logs` decides where the output goes
(see [settings](configuration.md#engine-logs)):

- `files` (default): one file per launch in the role's state directory, rotated
  at 16 MiB with two rotated files kept, so at most 48 MiB per launch. Keystone
  never deletes these files; remove them yourself or with your own rotation.
- `memory`: the writer keeps the last 4 MiB of each launch's output in memory
  and writes no file. The management engine-log read and Keystone's
  startup-failure reasons read from that buffer. The buffer is dropped 60
  seconds after the engine exits, and is gone if the machine restarts.
  `--debug-engine-logs` is refused with `engine_logs: memory`.

Set it in the host document (`engine_logs: memory`), with
`--set engine_logs=memory` or `KEYSTONE_SET__ENGINE_LOGS=memory` on a host, and
with `host.engine_logs: memory` or `--set host.engine_logs=memory` in a
standalone document.

What each engine prints by default:

- **vLLM**: Keystone turns request and output logging off for every supported
  version, so prompts and completions are not printed.
- **SGLang**: Keystone runs SGLang at its default `info` level with request
  logging and crash dumps off. SGLang prints prompts and completions only with
  request logging on. `--debug-engine-logs` raises the level to `debug`.
- **llama.cpp**: Keystone starts `llama-server` at its default verbosity, which
  does not print prompt or completion text.
- **TensorFold**: Keystone passes no logging options; the output is whatever
  TensorFold prints by default.
- **A custom engine**: Keystone runs the command its manifest gives and checks
  none of its options, so the output is whatever that command prints; keep
  options that log or save requests out of the manifest
  ([custom engines](../guide/engines.md#what-keystone-cannot-promise)).

If you need no request content on disk at all, use `engine_logs: memory`, or
`retention: zero` ([Zero data retention](#zero-data-retention)).

## Engine caches

Engines keep a prefix cache and a KV cache of recent requests in GPU memory
while they run, so a repeated prompt prefix is not recomputed. Keystone does not
copy these caches anywhere. Parking discards the KV cache (vLLM sleep, SGLang
memory release) and stopping discards everything; a parked vLLM engine keeps
only its weights in host memory. Keystone also starts llama.cpp with its host
RAM prompt cache off. Zero data retention does not turn these caches off: they
are written nowhere and die with the engine process.

On TensorFold's native line (1.x), Keystone never carries request logs,
reply logs or journals (`TENSORFOLD_REQUEST_LOG`,
`TENSORFOLD_REQUEST_LOG_REPLIES`, `TENSORFOLD_REQUEST_JOURNAL`) or
content-bearing draft/learning traces, even when environment approval
names them. Its compaction and disk options are never rendered by default:
`--compact-at`, `--compact-keep`, `--compact-memory`, `--record`, `--learn*`,
`--recall*`, `--prompt-cache-disk`, `--spill-gib`, `--slide`, `--slide-graph`,
`--fsr-route-trace` and `--manage-voices` run only when explicitly requested,
and never under zero retention. Folded memory can save weights and delta
journals; managed voices can retain reference audio and transcripts.
Native 1.3.7's `--confidential` is reserved, not a replacement for this
contract: it refuses Keystone's mandatory memory-cap environment.

To stop requests from different users sharing cached prefixes, send a
`cache_salt` field with each request. Keystone does not send the salt itself:
it sends an engine that honours salts (vLLM, SGLang) a SHA-256 digest of the
deployment, the revision serving the request and the salt (up to 1024 bytes),
and the engine passes that digest on to LMCache. It refuses the request on an
engine that would ignore the salt, rather than serve it from a shared cache. A
request without a salt is sent without one and shares the cache with every
other unsalted request to that deployment. Keystone does not set a salt on its
own, and never logs or stores the digest. A salt partitions a cache; it
authorizes nothing.

## LMCache

A deployment on vLLM 0.32.0 or newer or SGLang 0.5.22 or newer uses LMCache
by default ([engines](../guide/engines.md#lmcache)): each instance gets its own
LMCache server, a Keystone-owned process listening only on loopback, that keeps
the KV cache of recent request prefixes in a pool of host RAM (4 GiB by
default), so a model that parks and wakes, or restarts, answers a repeated
prefix from that pool instead of recomputing it. Entries are keyed by the
digest above, so different salts never share them.

- **Where:** host RAM only. Keystone configures no disk, remote or peer tier,
  so nothing LMCache holds reaches disk (the operating system may still page
  any process out to swap).
- **How long:** while the model runs or is parked. The server stops, and its
  RAM is released, when the instance stops (an operator stop, an idle stop, a
  switch, deletion) and with a new revision.
- **Shared-memory cleanup:** CPU KV IPC uses
  `/dev/shm/lmcache_kv_<pid>_<counter>` in LMCache 0.5.6, 0.5.7 and 0.5.8.
  Finalizers and normal exit unlink these segments; a forced stop may not.
  Keystone removes only regular files with that exact name form, owned by
  the launch UID, whose PID is a recorded process-group member verified gone.
  LMCache 0.5.8 also uses `/dev/shm/lmcache_fd_<request-port>.sock` for its
  LMCache-driven FD channel. Cleanup requires a socket owned by the launch
  UID, the exact allocated LMCache request port and no alive owning process.
  Missing or ambiguous evidence leaves an artifact untouched; matching a
  prefix alone never permits deletion, and symlinks are not followed.
- **Who can reach it:** any process on the machine can reach the server's
  loopback ports, as it can reach a llama.cpp engine: it can read the
  configuration, list cached keys, clear the cache and store or look up KV
  under any salt. On a machine with untrusted local users, turn LMCache off.
  In 0.5.8 the LMCache-driven FD socket is also mode 0666 and unauthenticated.
  It accepts FDs through `SCM_RIGHTS` under 16-byte export IDs and acknowledges
  delivery; it does not send cached data or FDs back. A sender knowing an
  export ID can replace its pending FD, and connections and pending deliveries
  can exhaust threads, sockets and descriptors. This is not evidence that
  the FD channel itself grants read access to KV. Disable LMCache-driven mode
  or, preferably, LMCache entirely with untrusted local users; engine-driven
  mode still leaves the loopback APIs unauthenticated.
- **Logs:** the server's output goes to its own log beside the engine's, through
  the same redacting writer and the same `engine_logs` mode. Its lookup-hash and
  event logs stay off.
- **Nothing leaves the host:** LMCache's own usage telemetry (which by default
  reports to `stats.lmcache.ai` over plain HTTP) is turned off, in the server
  and in the engine, whose connector loads LMCache: both start with
  `LMCACHE_TRACK_USAGE=false`, whatever the host's `engine_telemetry` says,
  and under its default `off` also with `DO_NOT_TRACK=1`.
- **Turn it off:** `lmcache: off` on the deployment, `lmcache: off` on the host
  (every deployment there), or `retention: zero`.

## Zero data retention

`retention: zero` on a host (`--set retention=zero` or
`KEYSTONE_SET__RETENTION=zero`; standalone: `host.retention: zero` or
`--set host.retention=zero`), or on a deployment for a host that does not set
it:

- keeps engine logs in memory (`engine_logs: memory`); a host document that
  states `engine_logs: files` with `retention: zero` refuses the start, and
  `--debug-engine-logs` is refused;
- never starts LMCache: a deployment runs without it (reason `retention_zero`),
  and `lmcache: required` is refused `retention_zero:lmcache`;
- starts engine and LMCache processes with no core dumps (`RLIMIT_CORE` 0), so
  a crash writes no dump of request data.
- turns engine tracing off for the deployment
  (`engine tracing: off (retention_zero)`), and no trace header reaches its
  engine.
- on TensorFold's native line, refuses a deployment whose own or engine
  arguments carry `--compact-at`, `--compact-keep` or `--compact-memory`
  (`retention_zero:compaction`), or an option that writes request state to
  disk, `--record`, `--learn*`, `--recall*`, `--prompt-cache-disk`,
  `--spill-gib`, `--slide`, `--slide-graph`, `--fsr-route-trace` or
  `--manage-voices` (`retention_zero:engine_disk`):
  at deploy for the deployment's `retention: zero`, at placement for the
  host's. The option is refused, never silently dropped.

Turning it on for a host stops the LMCache servers already running there: each
instance using one is drained, stopped with its server, and started again
without LMCache; a parked one is released like an idle stop. The servers held
RAM only, so nothing is left on disk to purge.

What zero retention does not cover:

- the engine's own prefix and KV cache in GPU memory (above): kept for the life
  of the engine process, written nowhere, partitioned by salt;
- whatever a custom engine's manifest makes it write;
- swap: the operating system may page any process's memory out; whether the
  machine has swap is yours to decide.
- Keystone's own trace spans for the deployment's requests, which hold no
  content ([Traces](#traces)).

A host from before 0.1.7 cannot honour a deployment's `retention: zero`, so
such a deployment is not placed there (`host_capability_missing:retention`).

## Wake canary references

When a launch first becomes ready, Keystone sends it a fixed probe (the prompt
"Say ready." at temperature 0, or a fixed multiple-choice probe) and stores the
prompt and the engine's answer as a reference. Each wake repeats the probe and
compares the answer, to catch an engine that came back wrong. The reference
contains no user data. Only the latest launch's reference is kept per instance.
Chat, decision and extraction references are replaced when the instance launches
again. Embedding restarts compare a fresh answer before becoming ready and carry
the original comparable vector forward, rather than replacing it with the new
answer. A changed probe version starts a new reference without comparing versions.

## Nothing reported off the host

The engines Keystone launches report nothing about their use off the host
unless the host allows it. By default (`engine_telemetry: off`) every engine
starts with `DO_NOT_TRACK=1`, and vLLM also with `VLLM_DO_NOT_TRACK=1` and
`VLLM_NO_USAGE_STATS=1`, so vLLM does not post its usage report (the platform,
the model architecture and the engine settings, sent to `stats.vllm.ai` at
start, and a short report every ten minutes after). SGLang, llama.cpp, and TensorFold have no usage
reporting of their own; `DO_NOT_TRACK=1` also turns off the Hugging Face Hub
library's telemetry, and TensorFold's release check is off on every launch.
A custom engine is a program Keystone does not know: it gets `DO_NOT_TRACK=1`,
and whether it honours it is up to the program.

A deployment or an engine profile cannot change this. Only the host can, with
`engine_telemetry: allow` ([settings](configuration.md#engine-usage-reporting)),
which leaves each engine's own default. LMCache, when it runs, reports nothing
either way ([LMCache](#lmcache)).
