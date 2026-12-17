# Make a request

Keystone serves the OpenAI chat API on port 8443 of the machine that runs it (the
server, with several machines), on every interface, with an API key. On that
machine the endpoint is `http://127.0.0.1:8443/v1`. Send the deployment's
`name` as `model`. A decision model answers
[decision requests](#decision-requests) on the same port instead of chat,
an embedding model answers [embedding requests](#embedding-requests), and
an extraction model answers [extraction requests](#extraction-requests).

## The API key

The first start wrote the initial `default` key to the credentials file:

```bash
KEY=$(sed -n 's/^api_key: //p' ~/.local/state/keystone/identity/credentials)
```

On several machines the key is on the server machine, in
`~/.local/state/keystone/identity/server-credentials.json`:

```bash
KEY=$(sed -n 's/.*"api_key": *"\([^"]*\)".*/\1/p' ~/.local/state/keystone/identity/server-credentials.json)
```

For a new client I run `keystone inference keys create notebook` on the machine running the router, or use **Inference keys** in the signed-in web UI. I copy the secret before leaving the page; listing keys reveals only names, IDs and creation times. To remove access I run `keystone inference keys revoke notebook`. Existing requests finish. For private file delivery, limits and replacing the default, see [Named keys](../operations/network-access.md#named-keys).

## List models

```bash
curl -s http://127.0.0.1:8443/v1/models -H "Authorization: Bearer $KEY"
```

```text
{"data":[{"keystone":{"api":"chat"},"id":"my-model","object":"model"}],"object":"list"}
```

Listing never wakes a model. A request without the key, or with a wrong one,
is answered `401`. `keystone.api` is the endpoint the model answers: `chat`
for `/v1/chat/completions`, `decisions` or `extractions` for `/v1/systemone`,
and `embeddings` for `/v1/embeddings`.

## Chat

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "Hello"}]}'
```

```text
{"id":"chatcmpl-1","object":"chat.completion","created":1790466091,"model":"my-model","choices":[{"index":0,"message":{"content":"Hello! How can I help you today?","role":"assistant"},"finish_reason":"stop"}],"keystone":{"metrics":{"ttft_ms":{"source":"router","value":212.4}}}}
```

The answer text comes from your model; this one is an example. `keystone`
holds the request's [metrics](#per-request-metrics). Keystone reads the
engine's stream and collects it into this answer; what the engine reported
(`id`, `created`, each token's log probabilities, `usage` and the engine's
own statistics) keeps the engine's key order and its numbers exactly as the
engine wrote them, and only `model` is set to the name you sent.

### Request fields

Keystone validates top-level chat request fields before routing or waking a model:

- **Forwarded:** standard OpenAI chat fields (`model`, `messages`, `stream`, `stream_options`, `temperature`, `top_p`, `max_tokens`, `max_completion_tokens`, `stop`, `presence_penalty`, `frequency_penalty`, `logit_bias`, `logprobs`, `top_logprobs`, `user`, `seed`, `tools`, `tool_choice`, `parallel_tool_calls`, `response_format`, `reasoning_effort`, `modalities`, `metadata`, `n: 1`), common sampling/templating/structured-output/reasoning extensions, and `cache_salt` (see [Keep tenants' prompt caches apart](#keep-tenants-prompt-caches-apart)).
- **Accepted as a no-op:** `store: false` and `store: null`. Keystone stores nothing server-side for retrieval and strips `store` before forwarding to the engine.
- **Refused (`400 unsupported_parameter`):** `store: true`, `n` other than `1`, and the deprecated `functions` / `function_call` parameters (use `tools`).
- **Refused (`400 invalid_request`):** unknown or engine-internal fields (such as `rid`), malformed values (such as a non-boolean `store`), or duplicated JSON keys at any depth.

## Streaming

Add `"stream": true`:

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "Hello"}], "stream": true}'
```

```text
data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":"Hello!"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" How"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" can"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" I"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" help"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" you"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{"content":" today?"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1790466091,"model":"my-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

: x-keystone-metrics {"ttft_ms":{"source":"router","value":212.4}}

data: [DONE]
```

### Streamed fields

Keystone relays each chunk unchanged except `model`, and checks it first: a
`delta` key not in this table ends the stream as unverified, so an untested
field never reaches a client. Fields beside `delta` in a
choice, and `usage` with its details, are relayed as the engine sent them.
A relayed chunk is the engine's own bytes: its keys keep the engine's order
and its numbers, log probabilities included, the engine's digits.

| Field | Where | vLLM 0.29–0.31 | SGLang 0.5.18–0.5.21 | TensorFold 0.6.x | TensorFold native 1.0.0 | llama.cpp v0.6.0 |
|---|---|---|---|---|---|---|
| `role` | delta | yes | yes (may be `null`) | yes | yes (opening chunk when the request sends no tools) | yes (opening chunk) |
| `content` | delta | yes | yes | yes | yes | yes (`null` on the opening chunk) |
| `reasoning` | delta | yes | — | — | — | — |
| `reasoning_content` | delta | — | yes | yes | yes | yes |
| `tool_calls` | delta | yes | yes | yes | yes | yes |
| `index`, `finish_reason`, `logprobs` | choice | yes | yes | `index`, `finish_reason` | `index`, `finish_reason` | yes |
| `stop_reason`, `token_ids` | choice | yes | — | — | — | — |
| `matched_stop` | choice | — | yes | — | — | — |
| `prompt_tokens`, `completion_tokens`, `total_tokens` | usage | yes | yes | yes | yes | yes |
| `prompt_tokens_details.cached_tokens` | usage | yes (`--enable-prompt-tokens-details`) | yes (when any were cached) | yes | yes | yes |
| `completion_tokens_details.reasoning_tokens` | usage | yes | — | yes | yes | — |
| `reasoning_tokens` | usage | — | yes | — | — | — |
| `metrics` | chunk | yes (usage chunk) | — | — | — | — |
| `exact_mode`, `tensorfold`, `speculative` | chunk | — | — | yes (finish chunk) | yes (finish chunk) | — |
| `system_fingerprint`, `timings` | chunk | — | — | — | — | yes (`timings` on the last chunk) |

Not relayed: SGLang's `hidden_states` delta (sent only for
`return_hidden_states`, a request field Keystone refuses) and vLLM's `citations`
delta (its Cohere endpoint only). The table was read from the vLLM 0.29.0,
SGLang 0.5.20 and TensorFold 0.6.0 and 0.6.3 sources, and from TensorFold
native 1.0.0's source (`zig/src/server/openai.zig`, `chat.zig` and
`tool_streaming.zig` at tag `v1.0.0`). TensorFold native 1.0.0 puts usage on
the finish chunk, or in its own chunk with empty `choices` when the request
sets `stream_options.include_usage`, and adds `stop_sequence` to the finish
chunk when a stop sequence ended the answer. vLLM 0.30's `reasoning`
was confirmed live, vLLM 0.31.0's streamed answers were relayed live, and the
other listed versions, TensorFold native 1.0.0 among them, are assumed to
match until run against them.

### When a request is cut short

The deadline runs from when Keystone receives the request, including time
waiting for a slot or for a model to start or wake. Its result depends on
where the request got to:

| When the deadline passes | Client result |
|---|---|
| Waiting for a running-request slot, not sent to an engine | HTTP 429 `queue_full`, `retryable: true` |
| Waiting for activation, not sent to an engine | HTTP 503 `unavailable`, `retryable: true`; the activation continues |
| Forwarded chat with no first output, or a decision or extraction without its complete answer | HTTP 504 `deadline_exceeded`, `retryable: false` |
| Forwarded chat stream with no first output | HTTP 200 has already started; an SSE `data:` error with `error.code: "deadline_exceeded"` and `error.retryable: false`, then no `[DONE]` |
| Embeddings before any answer bytes | HTTP 504 `deadline_exceeded`, `retryable: false`; the engine answer is still read to its end |

On an enrolled host, ingress separately bounds the engine response head at
900 seconds. If no engine headers arrive within that bound before the
request deadline fires, ingress returns 502; before client headers the router
reports HTTP 500 `engine_error` (`backend completion unverified`) with
uncertain request ownership, not 504 with cancellation in progress. An already-open chat
stream carries `engine_error` in an SSE event instead. This pre-existing
bound also applies when `queue.request_deadline` is longer than 900 seconds.

A role-only opening chunk and response headers are not chat output. After
first output, `queue.stream_idle_timeout` bounds gaps instead; the request
deadline is not a total generation-time limit. Once an embedding answer has
started, an idle cut leaves HTTP 200 with incomplete JSON, not a new status
or an SSE event. HTTP status cannot change after headers are sent.

`deadline_exceeded` means the request's deadline passed, not that the engine
did no work or stopped. Its work is being cancelled or settled; retrying
immediately may queue behind it. Keystone never replays accepted work.
Do not automatically retry: disable SDK or proxy retries for this answer.
No `Retry-After` header is sent. Cancellation and memory accounting still
follow the rules below. Unlike a management `504 deadline_exceeded`, this
inference answer is not an instruction to retry with an idempotency key.

If your client hangs up, or a request runs past its deadline (no answer
within `queue.request_deadline`, or a stream that goes quiet for
`queue.stream_idle_timeout`), Keystone closes the engine connection, which
asks the engine to stop. That holds for streamed and non-streamed chat
requests and for decision requests alike, and for a model served on a host,
whose ingress closes its own engine connection when Keystone's goes away.
Embedding requests are the exception: Keystone lets them run to their end
([Embedding requests](#embedding-requests)).
(Before 0.1.7, a non-streamed request whose client hung up ran on to its
end, and a stream whose client hung up before its first token kept its
engine connection until the engine produced that token.) Closing a
connection does not prove the engine stopped, so the request
stays counted against its model's memory until Keystone sees the engine stop:

- If the engine had already answered (it produced part of the answer, or
  answered with an error), Keystone counts the request finished the first time
  the engine reports no running and no waiting requests afterwards.
- If it had not (the cut came before the engine's first token, streamed or
  not; a chunk that only names the assistant role does not count, and a
  decision request has no tokens before its whole answer), the engine may not
  have started the request yet and could still run it after reporting itself
  idle. The request stays counted until the engine's next stop or restart.
  Stopping or switching does not wait for it, and a model that would park
  stops instead.

On SGLang 0.5.22 started with one tokenizer worker (the default), Keystone
does more for a chat request. It sends the engine its own request ID, the
`X-Keystone-Request-Id` value (never your `X-Request-Id`), as SGLang's `rid`,
so the answer's `id` is that same ID. When the request is cut, Keystone asks
SGLang to abort that ID and keeps reading the engine's answer, which no
longer reaches you, until SGLang ends it. That end shows the engine finished
the request, so Keystone stops counting it at once, whatever else the engine
is running, instead of waiting for the engine to read idle or for its next
stop. If the end does not come within `queue.stream_idle_timeout` of the
abort, the rules above apply. A model on a host works the same way: its
ingress gives the engine the ID, and the host's agent sends the abort on the
host. Decision requests are not covered: SGLang's decision endpoint takes no
request ID.

Requests that wait for the engine's next stop can add up. When they are the
only requests a model holds and fill its configured running-request bound,
Keystone restarts the
instance holding them instead of answering new requests `429 queue_full`:
the restart's stop settles them, the journal records
`instance_restarted_for_held_requests` with the number of requests it
settled, and requests waiting for a place wait through the restart as they
would through a start. A request Keystone could not account for (`backend
completion unverified`) keeps this from happening, since nothing shows the
engine finished it.

`keystone status deployment <name>` shows, under the instance table, how many
cancelled requests each instance still counts and how each will be settled.

#### How quickly each engine stops

Measured on an NVIDIA GB10 on 2026-10-22, through Keystone built from `main`
at `466b6fa8`: four long generations at once (`max_tokens` 4096, a prompt
that keeps the model counting), all four clients killed once the engine
reported four running requests (and, for a stream, once each client had read
generated text), then the engine's own count of running and waiting requests
read every 100 ms until both were 0. Each row is three repeats; the figures
are seconds from the hang-up to the first reading of 0, median and maximum.
At one reading every 100 ms, 0.1 s is the smallest figure this can show.

| Engine | Model | Streamed | Non-streamed | Count read |
|---|---|---|---|---|
| SGLang 0.5.22 | Qwen3-4B-Instruct-2507, BF16 | 0.22 / 0.22 | 0.10 / 0.10 | `sglang:num_running_reqs`, `sglang:num_queue_reqs` |
| vLLM 0.32.0 | Qwen3-4B-Instruct-2507, BF16 | 0.10 / 0.10 | 0.10 / 0.10 | `vllm:num_requests_running`, `vllm:num_requests_waiting` |
| llama.cpp v0.7.0 | Qwen3-4B, Q4_K_M GGUF | 0.10 / 0.10 | 0.10 / 0.10 | `llamacpp:requests_processing`, `llamacpp:requests_deferred` |
| TensorFold 0.6.6 | FrogNano-4B-2609, NVFP4 | 0.10 / 0.10 | 0.10 / 0.10 | `/health`: `requests_running`, `busy` |
| TensorFold native 1.0.0 | Nemotron 3.5 Lightning 30B-A3B, MLX 4-bit | not measured yet (TF6) | not measured yet (TF6) | `/metrics`: `tensorfold:requests_running`, `tensorfold:requests_waiting` |
| TensorFold native 1.1.5 | Nemotron 3.5 Lightning 30B-A3B, MLX 4-bit | not measured yet (TF14) | not measured yet (TF14) | `/metrics`: `tensorfold:requests_running`, `tensorfold:requests_waiting` |

All four requests stopped together on every engine; none started again
within 5 s. Keystone asks the engine for a stream even when your client did
not, and collects the answer itself, so a non-streamed request is stopped the
way a stream is. That matters for llama.cpp: asked directly, without a
stream, llama.cpp v0.7.0 does not stop when its client goes away, and the
four requests ran on until their count reached 0 after 65 s (three
repeats, 64.6 to 65.9 s). Asked directly with a stream, it stopped within
0.1 s, as TensorFold did both ways. SGLang and vLLM answer only Keystone,
so they were measured only through it.

Decision requests behaved differently on SGLang 0.5.22 (Clef-Flash, four
decisions with an input of about 15,600 tokens each). Its count read 0 for
the first 4 s, while it answered the first of them. It then worked on one at
a time, and closing their connections did not stop the ones it already had:
the three left ran to their ends, about 3.4 s each, and its count read 0
only 10.3 s after the hang-up. In a run where the clients hung up 1.5 s
after sending (about 12,500 tokens each), the count read 0 at the hang-up;
two of those decisions then showed in SGLang's queue and ran within the next
7 s. This is the case the rule above is for: a cancelled decision stays
counted until the engine's next stop or restart. On SGLang 0.5.22 an
abandoned decision therefore still uses the engine until it ends: its
decision endpoint neither stops on a closed connection nor takes a request
ID Keystone could cancel
([sgl-project/sglang#45842](https://github.com/sgl-project/sglang/issues/45842)).

## Per-request metrics

Every completed chat answer carries the engine's figures for that request,
under the same names whichever engine serves the model. A non-streaming
answer has them in its body under `keystone.metrics`; here from vLLM:

```text
"keystone":{"metrics":{"decode_tokens_per_second":{"source":"engine","value":100.0},"prefill_ms":{"source":"engine","value":41.5},"queue_ms":{"source":"engine","value":0.75},"ttft_ms":{"source":"engine","value":42.25}}}
```

A stream carries them as one comment line just before `data: [DONE]`, here
from SGLang:

```text
: x-keystone-metrics {"cached_tokens":{"source":"engine","value":8},"decode_tokens_per_second":{"source":"router","value":61.7},"ttft_ms":{"source":"router","value":63.1}}
```

Streaming clients, the `openai` package among them, skip comment lines. To
see it, read the raw stream, for example with
`curl -sN ... | grep '^: x-keystone-metrics'`.

| Figure | What it measures |
|---|---|
| `ttft_ms` | Time to the first generated token, in milliseconds |
| `queue_ms` | Time the request waited in the engine's queue |
| `prefill_ms` | Time the engine spent on the prompt |
| `decode_tokens_per_second` | Generation speed after the first token |
| `cached_tokens` | Prompt tokens the engine took from its prefix cache |

Each figure is `{"value": ..., "source": ...}`. The source is `engine` when
the engine measured it, and `router` when the engine did not and Keystone
measured it on its own clock. A router `ttft_ms` runs from when Keystone
sent the request to the engine to the first chunk with generated text (an
answer or reasoning), so it includes the network hop, the engine's queue and
the prompt. A router `decode_tokens_per_second` is the completion tokens
after the first, over the time from that first text to the last chunk. A
figure nobody measured is left out, never shown as zero.

| Figure | vLLM 0.30, 0.31 | SGLang 0.5.21 | TensorFold 0.6.x | TensorFold native 1.0.0 | llama.cpp v0.6.0 |
|---|---|---|---|---|---|
| `ttft_ms` | engine: queue plus prompt | router | engine, from when it received the request; router on CUDA Qwen models | engine (`time_to_first_token`), from when it received the request; router when it sent none | router |
| `queue_ms` | engine | — | — | — | — |
| `prefill_ms` | engine, from when it scheduled the request | — | engine, from when it queued the request (CUDA Qwen models: `prefill_s`, from when it started the request) | engine (`prefill_seconds`) when it timed the prompt; absent when it sent `null` | engine (`timings.prompt_ms`, from when a slot took the request) |
| `decode_tokens_per_second` | engine, from its mean time between tokens | router | engine; router when it timed no decode, and on CUDA Qwen models | engine (`tokens_per_second`: tokens after the first, over the time from the end of the prompt to the end); router when it sent 0 | engine (`timings.predicted_per_second`); router when it timed no decode |
| `cached_tokens` | engine, only with `--enable-prompt-tokens-details` | engine, only when some were cached | engine | engine | engine |

The TensorFold native 1.0.0 column is read from its source (`chat.zig` at tag
`v1.0.0`) and from how Keystone reads the `tensorfold` object, which is the
same for both TensorFold lines; it is not yet confirmed live (TF7).

Keystone starts vLLM with `--enable-per-request-metrics` and SGLang with
`--enable-cache-report`, and a deployment cannot turn either off (see
[Engine options](engine-flags.md)). The engine's own fields stay as the
engine sent them: vLLM's `metrics` object, TensorFold's `tensorfold` object
and llama.cpp's `timings` object reach you unchanged. llama.cpp puts `timings`
on a stream's last chunk: the usage chunk when the request asked for usage,
else the finish chunk.

For a non-streaming answer Keystone asks the engine for usage itself. A
stream from vLLM or SGLang carries usage, vLLM's `metrics` and the cached
count only when the request sets `"stream_options": {"include_usage": true}`.
Without it the comment has the router's `ttft_ms` and little else. TensorFold
sends its statistics and usage on every stream.

## Python

With the `openai` package (`pip install openai`):

```python title="client.py"
from openai import OpenAI
from pathlib import Path

key = next(line.split(": ", 1)[1] for line in
           (Path.home() / ".local/state/keystone/identity/credentials").read_text().splitlines()
           if line.startswith("api_key: "))
client = OpenAI(base_url="http://127.0.0.1:8443/v1", api_key=key)

reply = client.chat.completions.create(
    model="my-model",
    messages=[{"role": "user", "content": "Hello"}],
)
print(reply.choices[0].message.content)

for chunk in client.chat.completions.create(
    model="my-model",
    messages=[{"role": "user", "content": "Hello"}],
    stream=True,
):
    print(chunk.choices[0].delta.content or "", end="", flush=True)
print()
```

```text
Hello! How can I help you today?
Hello! How can I help you today?
```

Any OpenAI-compatible client works the same way: set its base URL to the
endpoint and its API key to `$KEY`.

## Keep tenants' prompt caches apart

vLLM and SGLang reuse the cached start of an earlier prompt when a new one
begins the same way, and so does a deployment's
[LMCache](engines.md#lmcache) server, which keeps those prefixes in host RAM
across a park or a restart. When several tenants share one model, give each
its own `cache_salt`: a request then reuses cached prefixes, in the engine and
in LMCache, only from requests that carry the same salt.

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-model", "cache_salt": "tenant-a",
       "messages": [{"role": "user", "content": "Hello"}]}'
```

The salt must be a non-empty string of at most 1024 bytes; anything else is
refused with `400 invalid_request`. Keystone does not pass it on unchanged: it
sends vLLM and SGLang the effective salt, a 64-character SHA-256 digest of
the deployment, the revision serving the request and your salt, and the engine
passes the same value to LMCache. So:

- the same salt shares a cache only within one deployment and revision; a
  new revision, or another deployment, starts apart;
- different salts never share;
- a request without `cache_salt` is sent without one, and shares the cache
  with every other unsalted request to that deployment;
- a salt partitions a cache; it authorizes nothing. Anyone with the API key
  may send any salt.

Keystone never logs or stores the effective salt.

TensorFold (0.6 and the native line) and llama.cpp do not partition their
prefix cache by the field, so a request with a `cache_salt` for a model that
runs on any of them is refused rather than served without the isolation it
asks for. The answer is `400` with code `cache_salt_unsupported` (on a
stream, an error event with that code), and nothing reaches the engine. The
same request without `cache_salt` is served.

```text
{"code":"cache_salt_unsupported","message":"this deployment's engine does not partition its prefix cache by cache_salt"}
```

## Decision requests

A deployment with `api: decisions` ([Decision models](deploy.md#decision-models))
answers typed questions about an input instead of generating text, on
`POST /v1/systemone` (the System One API). It answers nothing else, and a chat
model does not answer it.

```bash
curl -s http://127.0.0.1:8443/v1/systemone \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-decider",
       "state": "I was charged twice for my order last week.",
       "questions": {
         "route": {"type": "choice", "instructions": "Which team should handle this?",
                   "criteria": {"billing": "payments and refunds", "shipping": null, "technical": null}},
         "angry": {"type": "noul", "instructions": "Is the customer angry?"},
         "urgency": {"type": "score", "instructions": "How urgent is this?",
                     "criteria": ["can wait", "this week", "today"]}}}'
```

```text
{"model":"my-decider","answers":{"route":{"type":"choice","choice":"billing","probabilities":{"billing":0.9503,"shipping":0.0157,"technical":0.0339},"confidence":0.9255},"angry":{"type":"noul","noul":0.6226},"urgency":{"type":"score","score":1.1224,"legend":{"0":"can wait","1":"this week","2":"today"},"probabilities":{"0":0.08,"1":0.71,"2":0.21},"confidence":0.48}},"usage":{"input_tokens":87,"output_tokens":0},"keystone":{"metrics":{"input_tokens":{"source":"engine","value":87},"time_to_response_ms":{"source":"router","value":41.2},"total_ms":{"source":"router","value":43.9}}}}
```

The probabilities come from your model; these are an example, and they can
move slightly between identical requests. The request takes these fields and
no others:

- `model`: the deployment's name.
- `state`: the input, as text, a JSON object, or an array of chat messages.
- `questions`: one or more questions, keyed by an id you choose. Each has a
  `type` (`noul` for yes or no, `choice` for one of named options, `score`
  for an ordered scale), `instructions`, and `criteria`: for `choice` an
  object of option to description, for `noul` optional `true` and `false`
  descriptions, for `score` a list of levels from low to high.
- `images`, `files`: lists of strings (data URIs), for models that take them.
  With several machines the whole body must fit in 8 MiB.

Any other field (an engine's own extension included) is answered
`400 invalid_request` before the model is woken; the engine judges the rest
(how many questions or options, required `instructions`) and its refusal comes
back as `engine_rejected` with its status. A decision is never streamed. The
answer is the engine's own bytes, with `model` set to the name you sent, plus
the request's figures in `keystone.metrics`
(see [Request IDs and metrics](#request-ids-and-metrics)); everything else,
`usage` and every probability, keeps the engine's key order and digits, so it
is identical to what the engine itself answers. A parked or stopped
decision model wakes or starts for the request, as a chat model does.

A decision request carries no `cache_salt`. On SGLang a decision model runs
without [LMCache](engines.md#lmcache) for now, and SGLang keeps no prefix
cache for it either (it disables its radix cache for these models), so a
repeated state is computed again
([sgl-project/sglang#45929](https://github.com/sgl-project/sglang/issues/45929)).

Sent to the other endpoint, a request is answered `400 api_mismatch` without
waking anything; the message names the endpoint to use:

```text
{"code":"api_mismatch","message":"model my-decider serves the decisions API, which /v1/chat/completions does not answer; send its requests to POST /v1/systemone"}
```

## Extraction requests

A deployment with `api: extractions`
([Extraction models](deploy.md#extraction-models)) answers typed `fields` on
`POST /v1/systemone`. The deployment's API selects the contract, not the body.

```bash
curl -s http://127.0.0.1:8443/v1/systemone \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{
    "model": "extractor",
    "state": "Order A-88412 cost 649.00 USD and arrived on 2026-09-28.",
    "reference_date": "2026-10-09",
    "fields": {
      "order_id": {"type": "text", "instructions": "The order number"},
      "amount": {"type": "number", "unit": "USD", "decimals": 2},
      "delivered_on": {"type": "date", "instructions": "The delivery date"}
    }
  }'
```

On `/v1/systemone`, Keystone authenticates, checks `X-Request-Id`, reads the
body under the bound and reads `model`, then looks up the deployment before
validating the contract. An unknown model is therefore `unknown_model`
before a malformed contract, for decisions too. API mismatches are checked
next, then the body and declared types, before waiting, activation,
admission and leasing. The API and types come from the current frozen revision.

### The closed request contract

Only these top-level members are accepted:

| Member | Rule |
|---|---|
| `model` | Required non-empty string. |
| `state` | Optional string; absent or empty only with non-empty `images` or a PDF asset. With PDF input, a non-empty value must be the sole asset key, not source text. |
| `fields` | Required object with at least one member. Each name matches `^[A-Za-z_][A-Za-z0-9_.\-]{0,63}$`; each value is a field spec. |
| `images` | Optional array of at most four items: a string beginning `data:` (any case), or an object with exactly `content_type` and `base64`, both strings. Keystone does not decode them; their bytes count toward the body bound. |
| `assets` | Optional map containing exactly one non-empty key and a PDF object with `format: "pdf"`, non-empty canonical standard-base64 `data_base64`, and optional `type: "document"`. No other members or formats; no non-empty text or images alongside PDF. |
| `reference_date` | Optional ISO calendar date string, `YYYY-MM-DD`. |
| `options` | Optional object containing only boolean `include_quantiles` and `return_state_text`. |

Every field spec requires `type`, one of `text`, `number`, `date`, `time`,
`datetime`, `duration`, `list`, `estimate`, `forecast`. Except for the scalar-only
`null_threshold`, every type accepts any setting below; the router checks its
shape, not whether it makes sense for that type or agrees with another setting:

| Setting | Rule |
|---|---|
| `instructions` | String. |
| `null_threshold` | Scalar types (`text` through `duration`) only; number, `0 < x ≤ 1`. Rejected on `list`, `estimate` and `forecast` with 400 `invalid_request`. |
| `unit` | String. |
| `integer` | Boolean. |
| `decimals` | Integer 0–6. |
| `items` | `text`, `number` or `date`; required on a `list`. |
| `min`, `max` | Each a finite number or ISO date `YYYY-MM-DD`; both required on an `estimate` or `forecast`. |
| `step` | Positive finite number, or `month` or `year`. A number with date bounds counts days; Keystone does not interpret it. |
| `scale` | `linear` or `log`. |
| `horizon` | Integer 1–64; optional. |
| `interval` | `step`, `minute`, `hour`, `day`, `week`, `month`, `quarter` or `year`. |

An unknown setting or a value outside its shape is refused before activation.
Except for `null_threshold`, a setting on a type it means nothing for is forwarded;
cross-setting semantics belong to the engine and can return as `engine_rejected`. The router reads
supported types from the frozen custom profile, never the engine. There is
no field-count limit or image-size limit beyond the body bound; the image
count is at most four, and an engine's own limits return as rejections.

### Answers

The engine returns an `answers` object keyed by field name. Scalars (`text`
through `duration`) carry `type`, `value`, `guess`, `p_null` and `confidence`.
`value` is null when `p_null >= null_threshold` (the engine's default applies
when omitted), otherwise it equals `guess`. Text carries `span: [start, end]`,
a half-open interval in Unicode code points of `state` (or returned `state_text`
for a PDF), not bytes or UTF-16 code units. A list's `value` can be null or an
array; text lists have
corresponding `spans`, in the engine's order. Estimates carry `value`,
`median`, `p10`, `p90`, `p_below` and `p_above`. Forecasts have two published
forms: arrays for `value`, `median`, `p10` and `p90`, or a `steps` array of
estimate objects, one entry per future step. The median and 10th–90th
percentiles describe an 80% interval. Extra engine members are preserved.

With `options.include_quantiles`, an estimate's `quantiles` is a 99-element
array for percentiles 1 through 99; a forecast has one such array per step.
`options.return_state_text` echoes the input as `state_text` in the response.
PDF answers always include `state_text`, even when this option is absent or false.
There are no public `mode` or `computation` response members.

### Input support

The custom manifest's `field_types` declares output types; `inputs` separately
declares accepted source kinds. Omitting `inputs` defaults to `text`, `image`,
and `pdf` for backward compatibility. An explicit set must be non-empty, distinct,
and contain only those names; it is stored in that order and frozen with the
custom profile.

A non-empty `state` requires `text`, except when it names the sole PDF asset:
that key is not source text. Non-empty `images` requires `image`; a PDF asset
requires `pdf`. Mixed text and images requires both kinds. Empty media does not
require a capability. An undeclared kind gets HTTP 400 `input_unsupported`,
naming the kind, before waiting or activation.

PDF input uses the named `assets` map with one PDF containing `format: "pdf"`
and non-empty canonical standard-base64 `data_base64`; optional `type` must be
`"document"`. With a PDF, `state` is absent, empty, or the asset key; non-empty
text and images cannot accompany it. The engine, not Keystone, decodes the PDF.
The returned `state_text` is required and supplies the source for text spans;
text spans in mixed text/image requests still refer to textual `state`.
Decoded-size and page limits, context length and truncation depend on the engine
and checkpoint; the HTTP body bound includes base64 overhead.

Readiness prefers text when declared, otherwise a fixed image or PDF source
using only a declared kind. It does not qualify every declared input kind or
establish extraction quality.

### Response forwarding and completion

Keystone forwards the body with the engine's served model name and returns
the whole answer with the public name. Completion evidence follows decisions:
a whole JSON object whose `answers` is a non-empty object of objects each
naming a string `type`. The response is read whole up to 16 MiB; a longer
answer is uncertain, never replayed and held until the instance stops.
Ingress follows the router's effective `max_buffered_bytes_total`: the smallest
bound across hosts' current durable `resource_policy.queue.max_buffered_bytes_total`
policies (`host.resource_policy.queue.max_buffered_bytes_total` in standalone),
default 64 MiB, hard ceiling 512 MiB.
A transport refusal is HTTP 413 `request_too_large`, naming the actual
limit, not `engine_rejected`. With an older host, a new server preflights above
the host's 8 MiB limit without forwarding; a new host with an older server keeps
8 MiB. Both peers need `inference_body_limits` to synchronize live bounds over
their authenticated mTLS session, with host application acknowledged before a
higher bound is usable. At most 64 requests across all kinds share the
original-body budget; bounded wire rewriting adds at most 256 KiB in aggregate.
Parsing and serialization add O(B) working memory, not a total-RSS guarantee.
The four-image or one-PDF shape caps and engine-specific
decoded-media limits still apply; content retention is unchanged.
For PDF input, `state_text` is mandatory, text spans must match that source in
Unicode code points, and optional `page`/parallel `pages` use positive one-based
page numbers or null when no single page applies. Invalid PDF evidence leaves
the exchange uncertain. Other individual answers are not judged on the request
path. The stricter typed checks of the readiness extraction
([The readiness extraction](deploy.md#the-readiness-extraction))
apply only to the fixed readiness probe. It accepts time zone suffixes
`Z` or `±HH:MM`, durations with no fractional part, null lists, and either
published forecast form (every form present must be well-formed).

### Errors, discovery and metrics

- `api_mismatch` (400): wrong endpoint, `questions` sent to an extraction
  deployment, or `fields` sent to a decision deployment, whatever that
  member's value (including null). A body with both keys is refused too.
  Nothing waits or wakes; the message names what the model answers.
- `invalid_request` (400): a body outside the closed contract, naming the
  member or the field and setting.
- `field_type_unsupported` (400): a field's type is not in the deployment's
  declared types, naming the field and type before waiting or activation.
- `input_unsupported` (400): a source kind is not in the deployment's declared
  inputs, naming the kind before waiting or activation.
- `engine_rejected`: a complete JSON engine rejection (HTTP 400, 413 or 422),
  including the engine's own limits.

`GET /v1/models` shows `keystone.api: "extractions"`, `keystone.field_types`,
and effective `keystone.inputs`, in canonical order, without waking the model.
Answers carry `keystone.metrics.total_ms`, `time_to_response_ms` and
`input_tokens` from engine usage, as decisions do; there is no generated-text
figure. Request IDs, trace context, waiting, admission, instance selection
and request accounting are the same as for decisions. A request cut by a hang-up or
deadline before its whole answer settles only at the next verified stop;
the restart for held requests applies. A complete engine error leaves the
request `cancelling`, settled on the manifest's idle signal when present,
otherwise at the next verified stop
([Cancelled requests](engines.md#cancelled-requests)).

## Embedding requests

A deployment with `api: embeddings` ([Embedding models](deploy.md#embedding-models))
turns text into vectors, on `POST /v1/embeddings` (OpenAI's Embeddings API).
It answers nothing else, and a chat or decision model does not answer it.

```bash
curl -s http://127.0.0.1:8443/v1/embeddings \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "my-embedder", "input": ["a quiet library", "tall shelves of old books"]}'
```

```text
{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.0213,-0.0087,0.0441]},{"object":"embedding","index":1,"embedding":[0.0179,-0.0122,0.0398]}],"model":"my-embedder","usage":{"prompt_tokens":9,"total_tokens":9},"keystone":{"metrics":{"inputs":{"source":"router","value":2},"input_tokens":{"source":"engine","value":9},"time_to_response_ms":{"source":"router","value":18.6},"total_ms":{"source":"router","value":20.1}}}}
```

The vectors come from your model; these are shortened to three numbers, and a
real one has the model's dimension (2,560 for Qwen3-Embedding-4B). The request
takes these fields and no others:

- `model`: the deployment's name.
- `input`: a non-empty string, an array of 1 to 2048 non-empty strings, an
  array of token IDs, or an array of 1 to 2048 non-empty arrays of token IDs.
  A token ID is a whole number from 0 to 2147483647. An array of strings and
  token arrays mixed together is refused.
- `encoding_format`: `float` (the default) or `base64`. With `base64` each
  vector is a string of little-endian float32 values; the OpenAI Python
  client asks for it when you name no format and decodes it for you.
- `dimensions`: a positive whole number, for a model that can shorten its
  vectors. vLLM and SGLang judge it against the model; llama.cpp always
  answers the full vector, so on llama.cpp Keystone refuses any `dimensions`
  other than the model's own.
- `user`: a string, passed to the engine.

Any other field is answered `400 invalid_request` naming it, before the model
is woken: `stream`, `cache_salt`, and each engine's own extensions (vLLM's
`messages` or `truncate_prompt_tokens`, SGLang's `rid`, llama.cpp's
`content` or `embd_normalize`, images). For example:

```text
{"code":"invalid_request","message":"embeddings request field `stream` is not accepted"}
{"code":"invalid_request","message":"malformed embeddings request: input holds more than 2048 inputs"}
{"code":"invalid_request","message":"dimensions must be 2560: llama.cpp returns full vectors of the model's native dimension"}
```

Keystone does not tokenize, truncate or normalize your inputs. The engine
judges length and unsupported dimensions. Client rejections return as
`engine_rejected` with the engine's status. The captured SGLang 0.5.23
example answered HTTP 400 for 8193 tokens against an 8192-token context.
llama.cpp 1.1.0+1715275 instead answered HTTP 500 for 513 tokens against a
512-token physical batch: "input (513 tokens) is too large to process.
increase the physical batch size (current batch size: 512)". From 0.3.0
Keystone returns that refusal as HTTP 400 `engine_rejected` with the engine's
message (0.2.x returned HTTP 502 `engine_error`). Shorten the input rather
than retrying it unchanged
([issue 350](https://github.com/shardiolabs/keystone/issues/350)).
Any other engine HTTP 500 is still answered as HTTP 502 `engine_error`, with
`retryable: false`.
A parked or stopped embedding model wakes or starts for the request, as a
chat model does.

An embedding request carries no `cache_salt`. Where the engine keeps a prefix
cache for an embedding model, every caller of that deployment shares it.

Sent to another endpoint, a request is answered `400 api_mismatch` without
waking anything; the message names the endpoint to use:

```text
{"code":"api_mismatch","message":"model my-embedder serves the embeddings API, which /v1/chat/completions does not answer; send its requests to POST /v1/embeddings"}
```

### The answer arrives as it is made

A batch of 2048 long vectors can be hundreds of megabytes of JSON, so Keystone
does not wait for the whole answer and sets no limit on its size. It sends
the engine's answer on to you as it arrives, without a `Content-Length`, and
checks it on the way: one entry per input, each index once, every vector the
same length (and the length you asked for in `dimensions`), only finite
numbers, and well-formed `base64`. It replaces the `model` the engine wrote
with the name you sent; nothing else is changed, so vLLM's `id` and
`created` stay and the other engines' answers have neither. The answer's
closing brace, after `keystone.metrics`, is written only once the last check
has passed.

So a complete JSON document always means an answer that passed. If the
engine's answer turns out malformed, or the engine closes the connection
before it ends, Keystone stops sending and ends the response there: you have
already received `200` and part of the body, and the body is incomplete JSON
that no JSON parser accepts. Treat that as a failed request. Keystone never
sends it again on its own, since the engine may have run it. An engine that
refuses the request before answering is the ordinary `engine_rejected` or
`engine_error`, with no partial body.

### When an embedding request is cut short

An embedding request is short and bounded, so a cut one is not stopped. If
your client hangs up, or the request runs past its deadline, Keystone keeps
the engine connection open, lets the engine finish, and reads and checks the
rest of the answer without sending it anywhere. The request counts against
its model's memory and running-request bound until then, and is finished as soon as
a complete answer has been read. If the engine answers with a complete error
instead, the request is finished once the engine next reports itself idle.
Only a cut request whose answer never
completes (the engine closes the connection, the answer is malformed, or the
instance stops first) waits for the instance's next stop, as described in
[When a request is cut short](#when-a-request-is-cut-short), including the
restart when such requests fill the model's running-request bound. Keystone never sends
its own request ID to the engine for an embedding request, on any engine.

## Video requests

A deployment with `api: videos` ([Video models](deploy.md#video-models)) runs
asynchronous video generation jobs on `/v1/videos`. Clients submit a job, poll
its status until `completed`, and download the MP4 from `/v1/videos/{id}/content`.
Other APIs do not answer `/v1/videos`, and video models refuse
`/v1/chat/completions`, `/v1/systemone` and `/v1/embeddings` with HTTP 400
`api_mismatch` before activation.

### Submit a job

Send `POST /v1/videos` with either `application/json` or `multipart/form-data`:

```bash
curl -s http://127.0.0.1:8443/v1/videos \
  -H "Authorization: Bearer $KEY" \
  -F model=my-video-model \
  -F prompt="A presenter speaking calmly to the camera" \
  -F duration=4.0 \
  -F image=@presenter.png \
  -F audio=@voice.wav
```

```text
{"id":"vid_01M9W1FEZ5SXK26WQZYKZV2AXT","object":"video","model":"my-video-model","status":"queued","progress":0,"created_at":1797311132,"keystone":{"deployment_id":"01M9W1ETDFSQPBWGK3K5A5W3S0"}}
```

Keystone checks the declared input kinds from the deployment's manifest before
activating the engine:

- `text`: `prompt`
- `image`: `image`, `input_reference`, `first_frame`, `last_frame`
- `audio`: `audio`, `input_audio`
- `video`: `video`, `input_video`

Any undeclared input kind returns HTTP 400 `input_unsupported` immediately.
If the server's staged artifact quota is full, submission returns HTTP 507
`video_storage_full` before activation.

### Poll status and download the video

Poll `GET /v1/videos/{id}` with the same inference key that submitted the job:

```bash
curl -s http://127.0.0.1:8443/v1/videos/vid_01M9W1FEZ5SXK26WQZYKZV2AXT \
  -H "Authorization: Bearer $KEY"
```

Status moves through `queued`, `in_progress`, and one terminal state:
`completed`, `failed`, `cancelled`, or `expired` (after the artifact is deleted
or its retention window passes). While the job is `completed`, `keystone` includes
`size_bytes`, `sha256`, and `expires_at`.

Download the MP4 from `GET /v1/videos/{id}/content`:

```bash
curl -sS http://127.0.0.1:8443/v1/videos/vid_01M9W1FEZ5SXK26WQZYKZV2AXT/content \
  -H "Authorization: Bearer $KEY" \
  -o output.mp4
```

- Before the job finishes, `/content` returns HTTP 409 `video_not_ready`.
- When ready, `/content` streams `video/mp4` with `Cache-Control: no-store`,
  `X-Content-Type-Options: nosniff`, and `ETag: "<sha256>"`.
- Keystone stages the MP4 privately on the server and releases the GPU as soon
  as the engine finishes, so `/content` keeps working even after the video
  deployment stops and another model takes the GPU.
- After `DELETE /v1/videos/{id}` or TTL expiry, `/content` returns HTTP 410
  `video_expired`.
- Named inference keys are isolated: another key querying, downloading or
  deleting someone else's job receives HTTP 404 `video_not_found`.

### Cancel a job or delete its artifact

```bash
curl -s -X DELETE http://127.0.0.1:8443/v1/videos/vid_01M9W1FEZ5SXK26WQZYKZV2AXT \
  -H "Authorization: Bearer $KEY"
```

- On a `queued` or `in_progress` job, `DELETE` signals cancellation, forwards
  `DELETE /v1/videos/{engine_job_id}` to the custom engine, and frees the GPU
  slot once the engine settles.
- On a `completed` job, `DELETE` unlinks the staged MP4 immediately and marks
  the job `expired`, freeing its disk quota right away.

### Completion callbacks and discovery

Optional webhook callbacks (`callback_url` on `POST /v1/videos`) are disabled
by default; sending one when disabled returns HTTP 400
`video_callback_disabled` before activation. When enabled in server policy,
callbacks allow HTTPS hosts on an explicit allowlist, block private and
loopback addresses after DNS resolution, sign payloads with HMAC-SHA256 when a
signing secret is configured, and run asynchronously after the GPU is already
free.

`GET /v1/models` lists video deployments with `keystone.api: "videos"` and
`keystone.inputs` in canonical order without waking the deployment.

## Request IDs and metrics

Every answer from `/v1/chat/completions`, `/v1/systemone`, `/v1/embeddings`
and `/v1/videos`, success or error, carries Keystone's ID for the request in
the `X-Keystone-Request-Id`
header. It is the ID of the record Keystone keeps of the request while an
engine works on it, so it is the ID to quote when you look
for the request in Keystone's logs. A request refused before it got that far
(a bad key, an invalid body, an unknown model, a full queue) gets a fresh
one instead, so every answer has one.

You can send your own ID in `X-Request-Id` and Keystone hands it back on the
answer, in the response headers of a stream too:

```bash
curl -si http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -H 'X-Request-Id: checkout-7f3a' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "hi"}]}' \
  | grep -i 'request-id'
```

```text
x-keystone-request-id: 01K7ZQ3M4X9V2B8N6C5D1F0G7H
x-request-id: checkout-7f3a
```

Your ID must be 1 to 128 characters of printable ASCII with no spaces;
anything else, or the header given twice, is answered `400 invalid_request`
before the model is woken. Keystone writes it beside its own ID in its logs
for the request and nowhere else: it is never sent to the engine, and never
stored in Keystone's database or events. The same holds when the model runs on
another machine behind its host's ingress. In the default text output a
router line reads

```text
14:02:11 request 01K7ZQ3M4X9V2B8N6C5D1F0G7H (caller checkout-7f3a) 01K7ZPXQ2M8A -> gpu-box instance 0
```

and in JSON output the `router_selection` and `router_failover` events carry
`keystone_request_id` and `caller_request_id`.
A request without your ID shows only Keystone's.

A decision's answer carries its figures in `keystone.metrics`, in the same
`{"value": ..., "source": ...}` form as a chat answer's
([Per-request metrics](#per-request-metrics)):

| Figure | What it measures |
|---|---|
| `total_ms` | router: from when Keystone received the request to the whole answer, waiting and waking included |
| `time_to_response_ms` | router: from when Keystone sent the request to the engine to the whole answer |
| `input_tokens` | engine: the answer's `usage.input_tokens` |
| `queue_ms`, `prefill_ms`, `cached_tokens` | engine, when the engine reported them, read as for chat |

A decision generates no text, so it has no `ttft_ms` or
`decode_tokens_per_second`. A figure nobody measured is left out.

An embedding answer carries its figures in `keystone.metrics` too, just
before its closing brace:

| Figure | What it measures |
|---|---|
| `total_ms` | router: from when Keystone received the request to the whole answer, waiting and waking included |
| `time_to_response_ms` | router: from when Keystone sent the request to the engine to the whole answer |
| `input_tokens` | engine: the answer's `usage.prompt_tokens`, when the engine sent it |
| `inputs` | router: the number of inputs in the request |

An embedding generates no text, so it has no `ttft_ms`, decode speed,
`queue_ms`, `prefill_ms` or `cached_tokens`. An answer that failed its checks
has no `keystone.metrics`, since it never reaches its closing brace.

### Trace context

If the operator has turned tracing on
([Tracing](../operations/configuration.md#tracing)), Keystone joins your
distributed trace. Send the W3C `traceparent` header (and `tracestate` if you
have one) as your OpenTelemetry SDK already does:

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -H 'traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01' \
  -d '{"model": "my-model", "messages": [{"role": "user", "content": "hi"}]}'
```

Keystone reads the headers only after your key is accepted, on
`/v1/chat/completions` and `/v1/systemone`. By default its `keystone.request`
span becomes a child of your span, with spans under it for admission, the
wait for a free slot (`keystone.queue_wait`), the wait for a model to start or
wake (`keystone.activation_wait`), each dispatch and forward to the engine, and
the request's settlement. The forward span has a `first_progress` event at
the first output, so the trace shows time to first token. A model start, wake
or switch is its own trace (`keystone.activation`), linked from the
`activation_wait` of every request that waited for it. The operator can make
Keystone link to your trace instead of joining it, or ignore your headers.

A `traceparent` that is malformed, given twice, or has an all-zero ID is
ignored, not refused: the request is answered as usual and starts a new
trace, and `tracestate` is then dropped too. A `tracestate` over 512 bytes or
32 entries is dropped. Your sampled flag decides whether the request is
recorded.

The answer carries no trace header. To find a request's spans, search the
collector for `keystone.request_id` equal to the answer's
`X-Keystone-Request-Id`. On an SGLang model with engine tracing
([Engine tracing](engines.md#engine-tracing)), SGLang's own span carries the
same ID as `gen_ai.request.id` when SGLang runs one tokenizer worker.
Your `X-Request-Id` is never put in a span. Spans hold no prompt or answer
text ([Traces](../operations/data-retention.md#traces)).

Without tracing on, the headers are not read and change nothing; they never
reach the engine.

## When the model is parked

A request for a parked model waits while Keystone wakes it, then answers. It
takes longer than usual; nothing else changes for the client. See
[How requests wait and models switch](parking.md#how-requests-wait-and-models-switch).

## The first request after a new engine install

The first request an engine serves after it is installed or upgraded can take
a minute or more, even when the deployment is `ready`. SGLang, in particular,
compiles some GPU kernels the first time they run (one laptop RTX 4090 took
97 s for its first request, then under 0.3 s). The engine caches the build, so
later requests and later launches are fast. Use a client timeout of a few
minutes for that first request.

## From another machine

Use the machine's name, LAN address or Tailscale address instead of
`127.0.0.1`, with the same key:

```bash
curl -s http://gpu-box:8443/v1/models -H "Authorization: Bearer $KEY"
```

In an OpenAI client, set the base URL to `http://gpu-box:8443/v1`.

To keep the endpoint on the machine itself, start Keystone with
`--listen 127.0.0.1:8443`; to limit it to your tailnet, use the machine's
Tailscale address there. The endpoint is plain HTTP: for the internet, put a
TLS reverse proxy in front. [Network access](../operations/network-access.md)
covers each of these.
