# Parking and switching

A GPU holds one or two models at a time. CapyCTL keeps the others parked: the
engine stays up but gives back its GPU memory. A request for a parked model
wakes it. The time depends on the engine, model and parking tier.

A deployment parks unless it says `residency: restart_only`, as long as its
engine supports parking: `capyctl engine list` shows `DEEP PARK enabled`.
[How it works](how-it-works.md#ready-parked-stopped) shows where the memory
goes in each state.

## How a model parks

CapyCTL picks the way from your hardware:

- On a discrete card, a parked model's weights are copied to host RAM, and a
  wake copies them back in seconds. When the copy does not fit in host RAM,
  the model parks deep instead.
- On unified memory, a model parks deep: its weights are dropped, and a wake
  reloads them from disk.
- SGLang with speculative decoding (`--speculative-algorithm`) parks with its
  weights in memory: only the KV cache is given back, and a wake reloads
  nothing. SGLang would otherwise drop the draft model's weights and reload
  the target's checkpoint into it. `residency: host_backed` is refused for it.

To choose yourself, set `residency: host_backed` (host RAM, discrete cards
only), `residency: deep` or `residency: restart_only` in the deployment.

Some models cannot be woken correctly by their engine, so CapyCTL refuses to
park them (`capability_missing:deep_park`); declare `residency: restart_only`
for them:

- gpt-oss on vLLM and SGLang;
- NVFP4 (ModelOpt) checkpoints on SGLang, unless SGLang keeps the weights in
  memory (above);
- Nemotron 3.5 Super VL on vLLM: after a park and a wake, vLLM 0.31.0 answers
  wrongly.

TensorRT-LLM is unavailable in 0.2.0 and returns in 0.2.x (ADR 0038
accepted amendment; SPEC R01, T49). The following describes retained
implementation, not a bypass for `engine_unavailable_in_release:tensorrt_llm`.

TensorRT-LLM never parks: its deployments are `restart_only`.
`residency: deep` or `host_backed` is refused
(`capability_missing:deep_park`), and so is `--deep-park enabled` when you add
it. Parking a TensorRT-LLM model stops `trtllm-serve` and waits until its
process group has exited; waking it starts the same pinned launch again; `capyctl park
deployment` does that stop. CapyCTL never turns on the engine's own sleep, on
any version, the 1.4 pre-release's included.

### A model on several GPUs

A model spread over several GPUs of one machine
([One model on several GPUs](deploy.md#one-model-on-several-gpus)) can park
with vLLM or SGLang: `deep` drops the weights, and `host_backed` keeps a copy
in host RAM. Both modes passed on two RTX A6000 cards with vLLM 0.32.0 and
SGLang 0.5.22. CapyCTL settles a park or wake only after every chosen GPU's
evidence agrees; a missing reading keeps the operation uncertain and its
memory reserved. `topology: auto` can choose several GPUs with either tier.
The engine and model restrictions above still apply. llama.cpp stops, on
one GPU or several. LMCache stays off for a model on several GPUs under
`lmcache: auto` (`multi_gpu_unqualified`): no run has qualified it. Under
`lmcache: required` it runs, its GPUs connected to one LMCache server, as an
uncertified setup.

Switching works on whole models: to make room for a model on GPUs 0 and 1,
CapyCTL parks or stops whatever is on either card, and a model on two GPUs
that has to make room for another is parked or stopped on both.

## Park and wake

```bash
capyctl park deployment my-model
capyctl list deployments
```

Parking runs in the background. The first status query may show `parking`;
run `capyctl list deployments` again until it shows `parked`:

```text
NAME       STATE    READY   REVISION   HOSTS
my-model   parked   0/1     1          gpu-box
```

Send a request for `my-model` ([Make a request](requests.md)). CapyCTL wakes the
model and answers; the first answer takes longer. Afterwards:

```text
NAME       STATE   READY   REVISION   HOSTS
my-model   ready   1/1     1          gpu-box
```

Before a woken vLLM or SGLang model serves again, CapyCTL asks it a fixed
prompt and compares the answer with the one it gave when it first became
ready. A different answer means its weights did not come back intact: the
wake fails with `wake_mismatch` and CapyCTL stops the model instead of serving
wrong answers ([Errors](errors.md)). A wake whose weight reload fails
(`wake_reload_failed`) or that does not finish within the wake window
(`wake_uncertain`) stops the model the same way; the next request loads it
fresh.

A [decision model](deploy.md#decision-models) is checked the same way with its
fixed decision instead of a prompt: the wake passes when it picks the same
option with every probability within 0.05 of the first answer, and fails with
`wake_mismatch` otherwise. A decision model without LMCache restarts instead of
parking, and every restart records a new first answer, so the check has
nothing to compare; with LMCache it parks as `restart_only` below, and the
engine started at the wake is compared with the first answer of the launch.

### Parking with LMCache

A deployment that uses [LMCache](engines.md#lmcache) keeps its LMCache server,
and the server's pool of host RAM stays reserved, while the model is parked;
the server stops when the model stops.

- **`restart_only`** is for models that cannot park deep (decision models,
  machines with deep parking turned off, and the models
  [above](#how-a-model-parks) that only restart): for them LMCache keeps a
  warm cache across the restart, which is never slower than the stop they
  would get without it. A model that can park deep wakes sooner parked deep
  without LMCache than restarted with it, so declaring `restart_only` to get
  LMCache does not pay. Parking stops the engine and keeps the LMCache
  server; waking starts the engine again on the same server, so the first
  request after the wake can be answered from the cache. The wake is a
  start, so unless the deployment states `timeouts.wake` it may take as long
  as a start (`timeouts.initialize`, or the window CapyCTL derives for a
  start). Without LMCache such a model stops instead of parking, as before.
  While it is parked, the memory set aside for it also counts the engine's KV
  cache: the server keeps the stopped engine's KV memory mapped. It can still
  hold it after the wake (measured on a GB10), so the KV cache stays counted
  after the wake too, until a reading of the server's GPU memory shows it
  released. Where no reading of the server's GPU memory is available, it stays
  counted until the model stops. The memory set aside for the server is never
  less than what its GPU memory reads.
- **Parked again before the old KV is released**: the server would keep one
  more engine's KV for every park, so instead of parking, the model stops
  together with its LMCache server, and the next request starts it fresh
  with a new server. The first request after that start is not answered from
  the cache. A model parked and woken repeatedly therefore alternates between
  a park and a stop when its server does not release the old KV.
- **`deep` and `host_backed`** use LMCache with engine-driven transfer: the
  engine copies each piece of KV to the LMCache server itself, so the server
  never holds the engine's GPU memory and a park releases all of it. By
  default they use LMCache only on a certified combination: an engine
  version, model type and GPU listed in the [qualified table](engines.md#lmcache),
  `deep` on the GB10 and `host_backed` on the one discrete GPU qualified for
  it. This release lists none yet: the live rows that add them have not
  run. On any other combination the deployment keeps parking and runs
  without LMCache, and status says "LMCache off: not qualified with deep
  park on <engine version> / <model type> / <GPU>". Parking wins: CapyCTL
  never switches it to `restart_only` for you. A model that can park deep
  should; it gets LMCache once its combination is certified.
- **`lmcache: required` outside the table** runs LMCache anyway, with the
  same rendering, as an uncertified setup: `deploy --wait` warns, status shows
  "LMCache on (uncertified: <engine version> / <model type> / <GPU> /
  <residency> is not in the qualified table)" and JSON `certified: false`.
  It is never refused for being uncertified. If the engine then fails to
  start with LMCache (a model type the transfer does not handle, for
  example), the launch fails `lmcache_unavailable:engine_start_failed` and
  nothing is left running.
- **Sleep must preserve the external cache.** CapyCTL checks the installed
  source, not just its version. On vLLM's recognized preserving path
  (introduced in 0.34.0rc1), active LMCache adds `reset_connector=false` to
  the sleep query; pending stores finish before GPU KV is discarded.
  SGLang's recognized non-clearing reset (0.5.23) ends sessions without
  clearing the store. These paths still need live qualification before
  they enter the certified table. Older, unrecognized or clearing paths
  keep `sleep_clears_cache`: under `auto`, parking is kept and LMCache
  is off; under `required`, the launch is refused with
  `lmcache_unavailable:sleep_clears_cache`. vLLM 0.32 and 0.33 keep this
  guard. It is a compatibility failure, not a refusal for being
  uncertified. CapyCTL verifies unchanged checkpoint weights before wake;
  cached KV cannot safely be reused after a weight change. Restart-only
  parking is unaffected because it does not call sleep.

## Switch between models

When a model needs memory that another one holds, CapyCTL parks the idle one.
Starting a second model with `--evict` allows that and names what it parked:

```bash
capyctl deploy model --file other-model.yaml
capyctl start deployment other-model --evict --wait
```

`--wait` waits for the checkpoint measurement, then for the model to be ready.
Without it, a newly deployed checkpoint can still be awaiting measurement and
the start is refused. When the start releases another model, its receipt includes
`victims` (the deployment and instance IDs) and `switch_id`.

After the start succeeds, check the states. When there is room to keep the first
model parked, the result looks like this:

```bash
capyctl list deployments
```

```text
NAME          STATE    READY   REVISION   HOSTS
my-model      parked   0/1     1          gpu-box
other-model   ready    1/1     1          gpu-box
```

Without `--evict`, a start never parks anything; it waits for memory instead.

A request switches the same way. Ask for `my-model` now and CapyCTL parks
`other-model`, wakes `my-model` and answers:

```text
NAME          STATE    READY   REVISION   HOSTS
my-model      ready    1/1     1          gpu-box
other-model   parked   0/1     1          gpu-box
```

CapyCTL waits for requests in progress to finish before it parks a model; it
never cuts an answer off. When a client hangs up in the middle of an answer,
streamed or not, CapyCTL stops the engine's work on it instead of letting it
run to the end, and waits until the engine reports no running or waiting
requests before it parks or switches. Two more cases end a streamed answer the
same way: a client that reads nothing for 10 seconds, and a single piece of
the answer larger than 64 KiB. A request cut before the engine produced any
of its answer is different: the engine may not have started it yet, so its
reading of no running requests proves nothing about it. CapyCTL then stops
the model rather than park it, and the stop settles the request (see
[When a request is cut short](requests.md#when-a-request-is-cut-short)). On
SGLang 0.5.22, CapyCTL instead asks the engine to abort a cut chat request by
its ID and counts it finished as soon as the engine ends it. When
there is no room to keep a parked copy, CapyCTL stops the idle model instead
and says so: `released: stopped (no room to park)`.

## How requests wait and models switch

Requests are routed by the `model` name only. CapyCTL does not pin sessions
or guess which requests belong together. When the GPU holds one model and
requests arrive for another, this is what happens:

1. A request for a model that is not ready waits. Every request waiting for
   that model joins the same start or wake; there is one switch per wave of
   waiting requests, not one per request. A client that hangs up while it
   waits gives up its own place only; the switch goes on.
2. The loaded model keeps taking new requests for the admission window
   (2 s by default), counted from the moment the switch began. Its own
   traffic does not extend the window. The window closes early once the
   loaded model has gone one window length with no request starting or
   finishing and has none running, so an idle model yields at once. A model
   that still has another ready instance elsewhere has no window.
3. Then the loaded model takes no new requests, and the ones it is running
   finish (the drain, up to 30 s by default). Nothing is cut off. If the
   drain does not finish in time, the switch fails, the loaded model keeps
   serving, and the waiting requests get a retryable error.
4. The loaded model parks, or stops when it does not park
   (`residency: restart_only`, TensorFold, or no room for a parked copy).
   The waiting model wakes or starts.
5. All its waiting requests are released together and run at the same time,
   up to `engine_config.max_concurrent_requests` per model (32 when unset).
   Requests beyond that bound wait for a free slot, first come first served.

When several models wait, the one whose requests have waited longest goes
next; a model with waiting requests is never the one parked to make room.
There is no minimum time a model stays loaded: if two apps keep asking for
two models in turn, the GPU switches on every turn, each costing the window,
the drain and the wake or start.

### Example: two apps, one GPU

An illustration with the default settings, not captured output. The GPU fits
`chat-a` or `chat-b`, not both. App 1 is streaming answers from `chat-a`.

| Time | What happens |
|---|---|
| 0 s | App 2 sends three requests for `chat-b`. They wait; one switch begins. |
| 0 to 2 s | `chat-a` still takes App 1's new requests (the admission window). |
| 2 s | `chat-a` takes no new requests and finishes the ones it is running. |
| after the drain | `chat-a` parks; `chat-b` wakes, or starts if it was stopped. |
| `chat-b` ready | App 2's three requests, and any more that arrived for `chat-b`, run together. |
| next | App 1's next request for `chat-a` waits and begins the switch back, under the same rules. |

App 1's requests that arrive after 2 s, while `chat-a` finishes its work, are
answered `503` (`dispatch to deployment <deployment id> is closed; retry
shortly`). Once `chat-a` has begun parking, they wait instead and become the
next switch.

### Settings

| What | Standalone | Server and hosts |
|---|---|---|
| Admission window | `host.resource_policy.queue.admission_window`, default 2 s | host: `resource_policy.queue.admission_window`, default 2 s, 1 ms to 30 s, not above the request deadline |
| Drain bound | `server.switching.drain_timeout`, default 30 s, 1 s to 600 s | server: `switching.drain_timeout`, default 30 s, 1 s to 600 s |
| How long a request may wait for its first output, the switch and the prompt's prefill included | `host.resource_policy.queue.request_deadline`, default 1800 s | host: `resource_policy.queue.request_deadline`, default 600 s, up to 3600 s |
| Longest silence in a reply after its first output | `host.resource_policy.queue.stream_idle_timeout`, default 120 s | host: `resource_policy.queue.stream_idle_timeout`, default 120 s, 1 s to 3600 s |
| Waiting requests per model | `host.resource_policy.queue.max_pending_per_deployment`, default 64, 0 to 4096 | host: `resource_policy.queue.max_pending_per_deployment`, default 64, 0 to 4096 |
| Waiting requests in total | `host.resource_policy.queue.max_pending_total`, default 256 | host: `resource_policy.queue.max_pending_total`, default 256 |
| Bodies of waiting requests, in total | `host.resource_policy.queue.max_buffered_bytes_total`, default 64 MiB | host: `resource_policy.queue.max_buffered_bytes_total`, default 64 MiB |
| Requests running at once per model | `engine_config.max_concurrent_requests`, 32 when unset | `engine_config.max_concurrent_requests`, 32 when unset |

The standalone bounds have the host ranges. A reply's opening chunk, which
only names the assistant role, is not output: TensorFold sends it before it
reads the prompt, so a long prompt is bounded by the request deadline, not by
the silence bound.

The admission window that applies is the one of the host where the switch
happens. With several hosts, the waiting limits and the request deadline are
the tightest any host sets. Each setting that is not fixed can also be given
with `--set` or a `CAPYCTL_SET__…` variable
([Settings](../operations/configuration.md)):

```yaml
# standalone.yaml: allow up to an hour before a reply's first output.
host:
  resource_policy:
    queue:
      request_deadline: "3600s"
```

### Errors while waiting

Each is an HTTP error with a JSON body holding `code`, `message` and
`"retryable": true`. `<deployment id>` is the deployment's ID.

| Status | Code | Message | Why |
|---|---|---|---|
| 503 | `unavailable` | `deployment <deployment id> did not become servable within the queue deadline; retry shortly` | The request waited the whole request deadline. |
| 503 | `unavailable` | `switch to <deployment id> failed: drain timeout after 30000 ms with <n> request(s) still charged; the victims serve again; retry shortly` | The loaded model did not finish its running requests within the drain bound. |
| 503 | `unavailable` | `dispatch to deployment <deployment id> is closed; retry shortly` | The model is finishing its work before it parks. |
| 429 | `queue_full` | `too many requests are waiting for deployment <deployment id>` | A waiting-request limit is reached. |
| 429 | `queue_full` | `waiting requests exceed the buffered-bytes bound` | The waiting bodies would pass the byte limit. |
| 429 | `queue_full` | `deployment <deployment id> stayed at its in-flight bound for the queue deadline` | The configured running-request bound stayed full for the whole request deadline. |
| 429 | `queue_full` | `deployment <deployment id> is at its in-flight bound and lets no request wait; retry shortly` | The configured running-request bound is full and the waiting limit per model is 0. |
| 429 | `queue_full` | `deployment <deployment id> is not servable now and lets no request wait; retry shortly` | The model is parked, stopped or switching and the waiting limit per model is 0. Its wake or start has been asked for. A model an operator stopped, or one whose activation is explicit, is answered 409 instead (`deployment_stopped`, `deployment_inactive`). |

Every 429 carries `Retry-After: 1`.

### No waiting

A client that balances across several servers may rather be refused at once
than wait: set the waiting limit per model to 0. A request then never waits in
CapyCTL: one beyond the model's running-request bound, or one for a model that is not
loaded, is answered 429 `queue_full` with `Retry-After` straight away. A
request for a model that is parked or stopped still wakes or starts it, so a
retry after the hint finds it loaded; a model an operator stopped, or one
whose activation is explicit, is answered 409 instead, since a retry would
not help. The running-request bound follows `engine_config.max_concurrent_requests`
(32 when unset); requests above what the engine itself runs at once wait in the
engine (its waiting count is in the load read below).

```yaml
# host.yaml (standalone: under host:)
resource_policy:
  queue:
    max_pending_per_deployment: 0
```

Or for one run, `--set resource_policy.queue.max_pending_per_deployment=0`
(standalone: `--set host.resource_policy.queue.max_pending_per_deployment=0`)
or `CAPYCTL_SET__RESOURCE_POLICY__QUEUE__MAX_PENDING_PER_DEPLOYMENT=0`
(standalone: `CAPYCTL_SET__HOST__RESOURCE_POLICY__QUEUE__MAX_PENDING_PER_DEPLOYMENT=0`);
`--set` wins over the variable, and both over the document. With several
hosts the tightest limit applies, so one host at 0 makes it 0 for the server.

### Reading load

`GET /management/v1/metrics/load` on the management listener, with the admin
token, reports the live conditions of every model; `?deployment=<id>` reports
one, and an ID that names no model is answered 404 `not_found`. It reads only
what CapyCTL holds in memory, so it is cheap enough to poll every second.

```bash
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" \
  "http://127.0.0.1:7443/management/v1/metrics/load?deployment=$ID"
```

```json
{
  "observed_at_ms": 1791460000000,
  "stale_after_ms": 3000,
  "deployments": [{
    "deployment_id": "01K…",
    "name": "chat-a",
    "router": {"in_flight": 3, "in_flight_limit": 32, "waiting": 0, "waiting_limit": 0},
    "max_running": {"count": 8, "source": "state_cache"},
    "instances": [{
      "index": 0, "host_id": "gpu-box", "generation": 7, "observed_state": "ready",
      "router_in_flight": 3,
      "max_running": {"count": 8, "source": "engine"},
      "sample": {
        "sampled_at_ms": 1791459999600, "age_ms": 400, "fresh": true,
        "ingress_in_flight": 3,
        "engine": {"running": 3, "waiting": 0, "kv_usage_ppm": 121000}
      }
    }]
  }]
}
```

- `router`: requests CapyCTL is forwarding to the model now and its bound
  (`engine_config.max_concurrent_requests`, 32 when unset), and requests waiting
  in CapyCTL for it (to load, or for a free place) and the waiting limit.
- `max_running`: how many requests the engine runs at once. Per instance
  `source: engine` is the engine's own figure (SGLang reports it); otherwise it
  is what CapyCTL passed or expects, by source: `declared`
  (`max_concurrent_requests`), `default` (CapyCTL's default: 32 for vLLM, 8
  for TensorFold), `state_cache` (a hybrid model's state holds fewer),
  `extra_args` or `host_fixed` (the option is in those arguments),
  `engine_default` (the engine chooses at start and has not said) or `on_host`
  (the host sizes it at launch). `count` is absent when it is not known.
- `sample`: the latest load the host reported for the instance, about once a
  second: when it was taken, its age and whether it is `fresh` (under
  `stale_after_ms`). A stale sample is kept for 30 seconds, then dropped.
  `engine` is the engine's running and waiting requests and its KV-cache use
  in parts per million; it is `null` when the host could not read the engine's
  metrics (SGLang reports them only with metrics on), and `sample` is `null`
  when no sample is held (the instance is not loaded, or the server restarted
  less than a second ago). Absent figures are unknown, never zero.

Standalone reads the same figures from its own engine, about once a second,
so its instances carry a `sample` and, for SGLang, `max_running` with
`source: engine`, exactly as on a server with hosts. `ingress_in_flight` is
then the requests CapyCTL is forwarding to the instance, since standalone
forwards to its engine directly.

### Tuning

- A longer admission window lets the loaded model take more of its own
  requests before it yields, and lets more requests pile up for the other
  model, so each switch serves more and switches happen less often. The
  other model's requests wait longer for it.
- A longer drain bound helps when answers are long: fewer switches fail.
  It costs nothing when answers finish sooner; a switch waits only as long
  as the drain takes.
- When both apps are busy at the same time, a GPU that holds one model spends
  much of its time switching. Point both apps at one model, use models small
  enough to fit together, or give each model its own GPU.
- Give clients a timeout that covers a switch: the window, the drain, the
  wake or start, then the answer. A shorter one gives up while its request
  still waits.

## Idle models

CapyCTL stops or parks an idle model only when
`lifecycle_defaults.ready_idle_timeout` (or `parked_idle_timeout` for parked
ones) is set; both are off by default. In a server document:

```yaml
lifecycle_defaults:
  ready_idle_timeout: "5m"
  parked_idle_timeout: "30m"
```

In a standalone document the same block sits under `server`:

```yaml
server:
  lifecycle_defaults:
    ready_idle_timeout: "5m"
    parked_idle_timeout: "30m"
```

## Only on your command

With `lifecycle.activation: explicit`, CapyCTL starts, stops, parks and wakes
a model only when you tell it to: `start`, `stop`, `park`, `preinitialize`,
`delete` or a host drain. Requests and memory pressure never move it. Set it
on one deployment:

```yaml title="my-model.yaml"
name: my-model
engine: vllm
model: Qwen3-4B
lifecycle:
  activation: explicit
```

or for every model a host may run, in its host document (a standalone
document puts it under `host:`):

```yaml
lifecycle:
  activation: explicit
```

The host setting also takes `--set lifecycle.activation=explicit` or
`CAPYCTL_SET__LIFECYCLE__ACTIVATION=explicit` on `capyctl start host`
(`host.lifecycle.activation` and `CAPYCTL_SET__HOST__LIFECYCLE__ACTIVATION`
on `capyctl start standalone`). A model is explicit when its deployment or any
host it may run on says so; a deployment cannot opt out of its host's policy.

Such a model:

- is never started or woken by a request. A request while it is stopped or
  parked gets `409` at once, with nothing queued or started:

  ```text
  {"code":"deployment_inactive","message":"deployment 01M3R7A6YJW402N962HH17A66W is not running and its activation is explicit (lifecycle.activation: explicit); inference does not start or wake it; start it with `capyctl start deployment 01M3R7A6YJW402N962HH17A66W`"}
  ```

  While it is starting or waking because you asked, a request waits for it as
  usual. After your `stop`, the answer is `deployment_stopped` as for any
  model.
- is never parked or stopped to make room for another model, by a request or
  by `start --evict`. A model that needs its memory is refused for capacity
  instead.
- is never parked or stopped by the idle timers, and never stopped to make
  room in the parked set: a park that needs that room is refused
  (`parked_capacity`) and that model serves again.

`capyctl status deployment my-model --json` shows `"activation": "explicit"`.
`lifecycle.warm: true` keeps a model loaded the same way, but requests still
start or wake it; the two can be set together. A request does not restart an
explicit model whose engine exited either; start it again.

## Park or stop

| | Parked in host RAM | Parked, deep | Stopped |
|---|---|---|---|
| GPU memory | freed | freed | freed |
| Host RAM | engine and a copy of the weights | engine | none |
| A request | wakes it (refused under `activation: explicit`) | wakes it (refused under `activation: explicit`) | starts it after a pressure stop; refused after an operator stop or under `activation: explicit` |
| Back to ready | seconds | a reload from disk | a full start |

`capyctl stop deployment other-model` stops it; `capyctl start deployment other-model --wait`
starts it again.
