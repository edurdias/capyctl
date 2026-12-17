# Deploy a model

A deployment tells Keystone which model to run, with which engine, and the name
clients ask for. You write it once as a YAML file.

## The deployment file

Three fields are enough:

```yaml title="my-model.yaml"
name: my-model
engine: vllm
model: Qwen3-4B
```

- `name`: the name clients send as `model` in their requests.
- `engine`: the engine profile, as `keystone engine list` shows it
  ([Add an engine](engines.md)).
- `model`: where the weights are. A directory under your models directory
  (`~/models` unless you set another), an absolute path (a Hugging Face cache
  snapshot works; its directory must not be writable by other users), or a
  Hugging Face repository:

```yaml title="qwen3-4b.yaml"
name: qwen3-4b
engine: vllm
model: {hf: Qwen/Qwen3-4B-Instruct-2507}
```

Keystone pins a Hugging Face repository to the commit it points at when you
deploy (write `Qwen/Qwen3-4B-Instruct-2507@<commit>` to pick one yourself),
then downloads it into `~/models/sources` on the machine that runs it. It
checks free disk space first, and all downloads together are capped at
500 GiB. See [settings](../operations/configuration.md#models-and-downloads)
to change the cap or turn downloads off.

Keystone fills in the rest: the GPU, the memory the engine may use (sized from
the checkpoint and the GPU), and how the model parks. To see what it fills
in:

```bash
keystone validate config --file my-model.yaml
```

`validate` works offline, so it refuses an `hf:` reference without a commit;
`deploy` pins it for you. Without `--host` it checks the document, its
timeouts, a declared `memory.startup` and a declared `resources` block, and
lists what needs a host:

```text
my-model.yaml is a valid deployment document

Not checked
  resolution against a host: pass --host <host.yaml> to check the runtime profile, placement, the host's devices and capacity, and timeouts, and to see the host's defaults; a TensorFold profile under another name than tensorfold is recognised only there
  whether each allowed host is enrolled, online and has published (host_unpublished)
  which runtime profiles the host's role accepted and published after measuring each installation (profile_not_published)
  the host's current resource policy as the server stores it (resource_policy_unavailable)
  route and deployment-name conflicts with existing deployments (route_conflict)
  a new checkpoint's digest, measured on the host after acceptance (checkpoint_digest_pending)
```

Add a field to choose something yourself, for example:

- `residency: restart_only` to stop the model instead of parking it, or
  `deep` to drop its weights when parked
  ([Parking and switching](parking.md)).
- `devices: [{id: gpu1}]` to pin a GPU on a machine with several.
- `topology: {tensor_parallel: 2}` to spread one model over two GPUs of the
  machine, or `topology: auto` to let Keystone choose
  ([One model on several GPUs](#one-model-on-several-gpus)).
- `host: gpu-box` to choose the machine, with
  [several machines](several-machines.md).
- `engine_config: {memory: {request: 16GiB}}` to set the GPU memory it may
  use: weights, KV cache and a margin for the engine's own memory. On a
  unified-memory machine such as a GB10 the margin is 8 GiB, or the weights
  x 0.15 plus 4 GiB for checkpoints above 26.7 GiB; on a discrete GPU it is
  the weights x 0.10. On a discrete GPU vLLM is told exactly this request's
  share of the card; without it, Keystone sizes a vLLM request at 75 % of the
  card or more, which leaves little room for a second model on a large card
  ([discrete GPUs](../operations/install.md#discrete-nvidia-gpus)).
- `engine_config: {cuda_graphs: false}` on SGLang to turn its CUDA graphs off.
  They are on by default; on a 16 GB card FrogNano-4B decoded 61 tokens/s with
  them and 35 without, and kept about 0.7 GiB more of the card while parked.
  After the first park Keystone charges a parked model what it measured it
  holding (`parked` in `keystone status deployment <name> --json`).
- `lmcache: off` to run without [LMCache](engines.md#lmcache), the private
  KV cache in host RAM that every vLLM 0.32.0+ and SGLang 0.5.22+ deployment
  gets by default (decision deployments on SGLang excepted, for now), or
  `lmcache: required` to refuse to start without it (outside the certified
  table, or on several GPUs, it runs uncertified, and `deploy --wait` says so).
  `lmcache_pool` is `auto` by default: a RAM pool that holds one full context
  of the model after LMCache's eviction, at least 4 GiB and within the
  machine's `host_kv_limit` (a tenth of the memory standalone observes at
  each start, and settable), with a warning when one context does not fit.
  `lmcache_pool: 8GiB` states a size instead (a whole number of GiB, at least
  1 GiB); it is refused beside `lmcache: off`.
- `retention: zero` to keep this deployment's engine output in memory, start
  it with no core dumps and never give it LMCache
  ([zero data retention](../operations/data-retention.md#zero-data-retention)).

Every other field is in [Configuration files](configuration.md).

## Choose a drafter explicitly

[Keystone recipes](https://github.com/shardiolabs/recipes) keep an advisory
`drafters.yaml` beside each model's recipe. Download or check out that catalog
yourself, then read its pinned sources, lineage and measured alternatives:

```bash
keystone show drafters --file drafters.yaml
keystone validate drafters --file drafters.yaml
keystone compare drafters --file drafters.yaml
```

Comparisons are observations, not recommendations. Each names its target,
drafter, engine build, device, context, concurrency, launch settings, cache
conditions, uncertainty and source file. A missing no-drafter baseline is
`unknown`; a drafter can be slower than plain generation. Quality evidence is
separate: faster does not mean approved. To filter, copy one measurement's
`scope` mapping into a local YAML file and pass `--scope scope.yaml`; only exact
matches are shown, with no extrapolation to another workload or device.

Select an entry yourself and generate an ordinary deployment:

```bash
keystone generate deployment --catalog drafters.yaml --entry ENTRY --host policy.yaml
```

The command prints YAML only after the ordinary memory and security checks
against the supplied policy succeed. Save its stdout to a deployment file
and use `keystone deploy model --file` as usual. With `--json`, the result
contains `deployment` and the ordinary `validation` report, including anything
offline validation cannot establish. Measured-only entries cannot be generated.
These catalog commands never contact a server, create state, download weights,
submit a deployment or start an engine.

Every available target has an explicit no-drafter alternative. Its
`speculation: off` is stronger than leaving out `model.draft`: it refuses
built-in MTP or speculation enabled in fixed engine arguments, rather than
silently overriding them. You can also state `speculation: off` in a deployment
you write yourself. Existing deployments without this field keep their behavior.
Catalog validation and generation are not engine or quality qualification.

## One model on several GPUs

A model too large for one card can run on several identical cards of one
machine. Say how many with `topology`:

```yaml title="qwen3-30b.yaml"
name: qwen3-30b
engine: vllm
model: {hf: Qwen/Qwen3-30B-A3B}
topology: {tensor_parallel: 2}
```

Keystone picks two GPUs of the same product and memory, gives each one rank of
the model, and starts the engine on both: vLLM with `--tensor-parallel-size 2`,
SGLang with `tp_size` 2, llama.cpp with `--split-mode layer` (each card holds
part of the layers). Those options are Keystone's; a deployment cannot set them
itself. It is still one model and one route, on one machine: no second machine,
no group.

- **Which GPUs.** Keystone picks the cards with the most room. To choose them,
  name exactly as many as `tensor_parallel` says:
  `devices: [{id: gpu0}, {id: gpu1}]`. Two `devices` without a `topology` are
  refused, with a hint to add one.
- **Let Keystone choose the number.** `topology: auto` takes the smallest number
  of GPUs whose share of the model fits each card's memory limit:

  ```yaml
  name: qwen3-30b
  engine: sglang
  model: {hf: Qwen/Qwen3-30B-A3B}
  topology: auto
  ```

  On a machine with two 48 GB cards, Qwen3-4B gets one GPU and Qwen3-30B-A3B
  (about 61 GB of weights) gets two. The choice is made from the cards' limits,
  not from what is free at the moment, so the same model on the same machine
  always gets the same number; a busy card is made free by parking or stopping
  what is on it, as for one GPU. The number is chosen when the model starts and
  kept until it stops, parks and wakes included. `keystone status deployment`
  shows `TP auto (2)`. `auto` cannot be combined with `devices`, `resources`,
  `memory.request` or `memory.startup`, which are per-GPU figures; a
  `memory.kv_cache` is per GPU and holds for every size.
- **What it costs.** Each card is charged its share of the weights, its KV
  cache, a margin, 1.25 GiB for the CUDA context and 1 GiB for the traffic
  between the cards; host RAM is charged 4 GiB plus 3 GiB for each card after
  the first. `keystone validate config --file qwen3-30b.yaml --host host.yaml`
  prints the charge per GPU, and for `auto` the charge at every size and the
  size the machine would take now. Those two allowances are estimates until
  measured on a two-GPU machine.
- **Which numbers work.** For vLLM and SGLang the number must divide the model's
  attention heads (`num_attention_heads` in its `config.json`; 32 for the Qwen3
  models above, so 1, 2, 4 or 8 work). llama.cpp takes any number.
- **Refused.** Cards of different products or memory, a machine with one
  unified-memory GPU (such as a GB10), TensorFold, custom engines, decision
  models and `pipeline_parallel` on one machine. More GPUs than the machine has
  is `insufficient_gpus`; a model that does not fit is
  `insufficient_device_memory`, and both name the `tensor_parallel` that would
  fit ([errors](errors.md)).
- **Parking.** vLLM and SGLang support `deep` and `host_backed` on several
  GPUs, qualified at TP 2 on two RTX A6000 cards. Every chosen GPU must
  confirm a park or wake. `topology: auto` can choose several GPUs with either
  tier. llama.cpp stops instead of parking ([Parking and switching](parking.md)).
- **Security.** The engine's ranks talk to each other over listeners on
  `127.0.0.1` only, without authentication, and status shows
  `collectives: loopback`. Another user logged in to the same machine could
  reach them, as with any engine's own API on loopback. Keystone checks after
  every start that none of the engine's processes listens on any other address,
  and stops the model if one does (`engine_listener_exposed`).

If one rank exits, the whole model stops and reads `failed`; if one hangs, a
request that gets no first output within the stall timeout (120 s,
`groups.stall_timeout`) makes Keystone probe the model once and stop it when
the probe fails too (`tp_stalled`).

## Decision models

A decision model answers typed questions about an input with a probability
for every option, instead of generating text. It is served at
`POST /v1/systemone` rather than at chat completions. Say so with `api`:

```yaml title="decider.yaml"
name: decider
engine: llamacpp
model: Clef-Flash-GGUF
api: decisions
resources: {gpu: 16GiB, ram: 2GiB}
engine_config:
  context_length: 16384
  llamacpp: {gguf_file: Clef-Flash-Q8_0.gguf}
  accept_extra_args: true
  extra_args: [--batch-size, "16384", --ubatch-size, "16384"]
```

llama.cpp reads a decision request's whole input in one batch, so set both
batch sizes to the context. With llama.cpp's defaults (2,048 and 512 tokens) a
longer input is refused with `502 engine_error` and llama.cpp's message,
"increase the physical batch size". The batch costs memory: state it in
`resources`, as above, from the peak Keystone measures
(`keystone status deployment decider --json`, `startup.measured`).
[Keystone's recipes](https://github.com/shardiolabs/recipes) have measured
files for Clef-Flash, Clef, Kev-4B and Julia-1 on llama.cpp and Clef-Flash and
Clef on SGLang, and a comparison of six decision models on one GB10.

`api` is `chat` when you leave it out. It is part of the deployment's
revision: the same weights served as `chat` and as `decisions` are two
revisions. In this release a `decisions` deployment:

- needs llama.cpp 0.7.0 or newer, or SGLang 0.5.22 or newer, registered with
  `keystone engine add` (which records the engine's version), or a
  [custom engine](engines.md#custom-engines) whose manifest says
  `api: decisions`. vLLM and TensorFold are refused with
  `capability_missing:decisions` ([Exit codes and errors](errors.md)). vLLM
  0.32.0 serves `POST /v1/systemone`, but it answers Clef and Clef-Flash from
  their text output instead of their decision head: questions with more than
  26 options are refused and accuracy and calibration fall well below SGLang's
  and llama.cpp's. Keystone admits vLLM once a release uses these models'
  decision heads;
- runs on one machine: a `topology` is refused;
- restarts instead of parking: `residency` is `restart_only`, and `deep` or
  `host_backed` is refused;
- has no tool-call or reasoning parser: `tool_call_parser`,
  `reasoning_parser` and those options in `extra_args` are refused;
- runs only on machines whose Keystone serves decision models; an older one is
  never chosen, and naming it is refused with
  `host_capability_missing:decisions`.

`keystone status deployment <name>` shows an `API` line for it (`"api":
"decisions"` with `--json`); a chat deployment has neither.

A decision model generates no text, so Keystone proves it ready with a decision
instead: it asks one fixed question (which team handles a ticket about a
double charge, with three options) and waits for a complete answer, a
probability for every option that sums to 1. It does not have to pick the
obvious team; it has to answer. A model that answers malformed, or not at all,
never becomes ready, and Keystone never sends it a chat request in place of the
decision. The same check runs when a machine reconnects or Keystone restarts
with the model still running. The first answer is recorded for the wake check
([Parking](parking.md#park-and-wake)).

### The readiness question

This is the exact request Keystone sends, with `model` set to the name the
engine serves the model under:

```json
{
  "model": "<the engine's served model name>",
  "state": "The ticket says: my card was charged twice.",
  "questions": {
    "route": {
      "type": "choice",
      "instructions": "Which team should handle this ticket?",
      "criteria": {
        "billing": "payments, charges and refunds",
        "shipping": "deliveries, parcels and tracking",
        "technical": "errors, crashes and sign-in problems"
      }
    }
  }
}
```

The model is ready when it answers `route` as a `choice` with a probability
for each of the three options and no other, each between 0 and 1, summing to
1 within 0.001, and picks one of the three. Any answer that meets this counts,
whichever team it picks. Any change to the request is a new version of the
check, and a wake reference recorded with an older version is never compared
with the new answers.

## Extraction models

Extraction is an engine capability: an engine returns typed values for `fields`
on `POST /v1/systemone`, rather than a decision model's `questions`
([Extraction requests](requests.md#extraction-requests)). The checkpoint must
support the engine's extraction implementation; this is not a model-specific
server integration.

The current built-in engine paths refuse `api: extractions` with
`capability_missing:extractions`. Native support requires a qualified amendment;
choosing a newer version or renaming a built-in profile does not enable it.
A patched or custom variant of vLLM, SGLang, llama.cpp or
TensorFold can instead use the existing [custom-engine registration](engines.md#example-a-patched-extraction-engine),
provided it serves the `fields` contract. The manifest declares the types it
actually answers. For a patched vLLM executable, for example:

```yaml title="vllm-extraction.yaml"
kind: custom_engine
schema_version: 1
api: extractions
field_types: [text, number, date, time, datetime, duration, list, estimate, forecast]
inputs: [text, image, pdf]
args: [serve, "{model_dir}", --host, "{host}", --port, "{port}", --served-model-name, "{served_name}", --max-model-len, "{context_length}"]
health: /health
```

For a registered profile named `vllm-extraction`, a deployment might be:

```yaml title="extractor.yaml"
name: extractor
engine: vllm-extraction
model: example/extractor
api: extractions
resources: {gpu: 16GiB, ram: 8GiB}
engine_config: {context_length: 8192}
```

The model names a local checkpoint under your models directory. The context
length and resource figures illustrate the document shape, not measured limits
or requirements. Set them for your engine and checkpoint, measuring peak memory
before relying on the deployment.
`api` is part of the frozen revision. `field_types` must be non-empty,
distinct and drawn from the nine names above; it is stored in that order.
Changing the set changes the manifest digest and creates a new profile.
Other APIs must not declare `field_types`.

`inputs` declares accepted source kinds independently of the output `field_types`.
It is optional: omitting it keeps support for all three kinds and preserves the
existing manifest digest. An explicit declaration is a non-empty, distinct subset
of `text`, `image`, `pdf`, stored in that order. Unknown kinds and declarations
on other APIs are refused. Changing the declared set changes the digest; the
declaration is frozen with the deployment.

Keystone refuses undeclared input kinds with HTTP 400 `input_unsupported` before
waiting or activation. `GET /v1/models` advertises the effective set as
`keystone.inputs`. These declarations do not qualify an engine's input handling.

`engine add --custom` shows field types and effective inputs beside the API for
confirmation.
**Before downgrading** to a release without extraction support, remove every
extraction engine with `keystone engine remove`. Older releases refuse all of
`custom-engines.yaml` when a manifest contains `field_types`, so their role
will not start.

An extraction deployment:

- runs on one machine and refuses a `topology`, including several GPUs;
- resolves `restart_only`; `deep` and `host_backed` are refused;
- refuses tool-call and reasoning parsers; Keystone does no extraction readout;
- has LMCache off, as every custom engine does;
- requires both `custom_engines` and `extractions` on the host. A host without
  the latter is never selected (`host_capability_missing:extractions`).

### The readiness extraction

After the port and optional health path answer, Keystone sends a fixed
readiness extraction
to the launch's own loopback endpoint, with its served name and its own key
when present. It contains one field per declared type and uses only a declared
input kind: text when available, otherwise a fixed image or PDF source.
Readiness requires exactly those answers, matching types and well-formed values;
it does not check factual accuracy or qualify every declared input kind.
Null scalar and list values are allowed; list order
is the engine's. The probe accepts times with `Z` or `±HH:MM`, durations
with no fractional part, and either forecast form (arrays or `steps`
objects); every form present must be well-formed. `/health` and
`/v1/models` alone are not readiness.

The first answer becomes the launch's wake reference, with probe version and
declared types. The wake check
compares scalar guesses (and text spans), not scalar value nullness; lists
must repeat items and spans in order or be null in both. Estimates and
forecasts have an inclusive one-step tolerance, probabilities an inclusive
0.05 tolerance; a probability present in only one answer fails. A mismatch
stops the instance. With restart-only residency and no LMCache, a restart
records a new reference.

CPU and fake-engine tests do not qualify a patched engine, its checkpoint or its
supported inputs. Live qualification must cover the actual engine installation
and extraction contract; this example makes no quality or release claim.

## Video models

Video generation runs asynchronously: a client submits a job at `POST /v1/videos`,
polls `GET /v1/videos/{id}`, and downloads the finished MP4 from
`GET /v1/videos/{id}/content` ([Video requests](requests.md#video-requests)).
Once the engine finishes rendering, Keystone copies the MP4 into a private
server-side staging directory and releases the GPU immediately, so another
model can take the GPU while clients are still downloading the video.

Built-in engines refuse `api: videos` with `capability_missing:videos`. Register
your video runtime as a [custom engine](engines.md#example-a-custom-video-engine)
with `api: videos`, a non-empty `inputs` list from `text`, `image`, `audio` and
`video`, and a required `health` path:

```yaml title="video-engine.yaml"
kind: custom_engine
schema_version: 1
api: videos
inputs: [text, image, audio]
max_concurrent_jobs: 1
args: [--host, "{host}", --port, "{port}", --model-dir, "{model_dir}", --model, "{served_name}"]
health: /health
idle:
  url: /idle
  json: [busy, active_jobs]
env:
  VIDEO_API_KEY: "{api_key}"
```

For a registered profile named `my-video-engine`, a deployment looks like:

```yaml title="video-avatar.yaml"
name: video-avatar
runtime_profile: my-video-engine
routes: [my-video-model]
model: example/my-video-model
api: videos
request_deadline: 600s
devices:
  - id: gpu0
    sharing: shared
resources:
  cold:
    allocations: [{domain: unified, bytes: 34GiB, host_kv_bytes: 0B}]
    devices: [{id: gpu0, sharing: shared}]
  ready:
    allocations: [{domain: unified, bytes: 32GiB, host_kv_bytes: 0B}]
    devices: [{id: gpu0, sharing: shared}]
  parking:
    allocations: [{domain: unified, bytes: 32GiB, host_kv_bytes: 0B}]
    devices: [{id: gpu0, sharing: shared}]
  parked:
    allocations: [{domain: unified, bytes: 0B, host_kv_bytes: 0B}]
    devices: []
  wake:
    allocations: [{domain: unified, bytes: 34GiB, host_kv_bytes: 0B}]
    devices: [{id: gpu0, sharing: shared}]
```

The resource figures illustrate the document shape, not measured limits for your
checkpoint; use `domain: gpu` (with a host RAM allocation if needed) on a
discrete GPU, and measure peak memory before relying on the deployment.

- `inputs` is required and non-empty for `api: videos`, drawn from `text`,
  `image`, `audio`, `video` and stored in that canonical order. Requests carrying
  any undeclared input kind are refused with HTTP 400 `input_unsupported` before
  activation. `GET /v1/models` advertises the declared set as `keystone.inputs`.
- `max_concurrent_jobs` bounds how many video jobs Keystone runs at once on one
  deployment (`1` to `16`, default `1`).
- `health` is required on a video manifest; `field_types` is refused.
- **Before downgrading** to a release before 0.4.0, remove every video custom
  engine with `keystone engine remove`: older releases refuse all of
  `custom-engines.yaml` when any manifest carries `max_concurrent_jobs` or
  `api: videos`.

A video deployment:

- runs on one machine and refuses a `topology`;
- resolves `restart_only`; `deep` and `host_backed` are refused;
- refuses tool-call and reasoning parsers and runs with LMCache off;
- checks readiness with TCP connect, the manifest's `health` endpoint (HTTP 200),
  and the loopback listener check — there is no synthetic video render during
  startup;
- requires both `custom_engines` and `videos_v1` on the host. A host without
  `videos_v1` is never selected (`host_capability_missing:videos_v1`).

## Embedding models

An embedding model turns text into a vector of numbers, for search,
retrieval and finding near-duplicates. It is served at `POST /v1/embeddings`
([Embedding requests](requests.md#embedding-requests)) rather than at chat
completions. Say so with `api`:

```yaml title="embedder.yaml"
name: embedder
engine: vllm
model: Qwen/Qwen3-Embedding-4B
api: embeddings
```

`api: embeddings` is part of the deployment's revision, as `decisions` is.
Keystone starts the engine as an embedding server: vLLM with
`--runner pooling`, SGLang with `--is-embedding`, llama.cpp with
`--embeddings` and batch sizes that fit any input
([Embedding models on each engine](engines.md#embedding-models)). In this
release an `embeddings` deployment:

- runs on vLLM, SGLang, llama.cpp or a
  [custom engine](engines.md#custom-engines) whose manifest says
  `api: embeddings`. TensorFold has no embeddings endpoint
  and is refused with `capability_missing:embeddings`
  ([Exit codes and errors](errors.md));
- runs on one GPU of one machine: a `topology` is refused;
- parks `deep` on vLLM and SGLang when it states no `residency` (on a
  discrete GPU too, unless the engine profile turned deep parking off), and
  restarts on llama.cpp and custom engines. `host_backed` is refused
  everywhere, and `deep` is refused on llama.cpp and custom engines with
  `capability_missing:deep_park`;
- runs without [LMCache](engines.md#lmcache): status shows it off with the
  reason `embeddings_unsupported`, and `lmcache: required` is refused;
- has no tool-call or reasoning parser: `tool_call_parser`,
  `reasoning_parser` and those options in `extra_args` are refused;
- runs only on machines whose Keystone serves embedding models; an older one
  is never chosen, and naming it is refused with
  `host_capability_missing:embeddings`.

### Memory for an embedding model

The sizing issue remains open ([issue 349](https://github.com/shardiolabs/keystone/issues/349)):
Keystone currently sizes embeddings like chat. On unified memory, when deriving the KV
remainder from `engine_config.memory.request`, subtract the measured weights
and the margin from the request; the result must be strictly positive.
For small models the margin is 8 GiB, so the smallest request that passes
the positivity check is the weight size plus 8 GiB plus one byte, not just
the model's measured use. For example, for exactly 256 MiB of weights,
8.25 GiB leaves zero and is refused; `memory.request: 9GiB` leaves 768 MiB
and passes this check. A near-zero remainder is not a usable cache:
llama.cpp also needs it to hold the fixed cache for the context and slots.
For larger models the margin is the larger of 8 GiB and 15% of the weights
plus 4 GiB. This memory budget is larger than an embedding model's actual use.

An explicitly sized discrete device instead subtracts the weights and a 10%
weight margin (computed as whole bytes divided by 100, then multiplied by
10), not the unified-memory 8 GiB floor; the derived remainder must still
be positive. Device and host overhead are charged separately.
A non-positive derived remainder reports `invalid_config`
at `engine_config.memory.kv_cache` ([errors](errors.md#resource-control-validation)).

### Checks and live rows

`keystone status deployment <name>` shows `API     embeddings`, without a
certified or uncertified status. Nothing is refused or treated differently
by engine version. Every deployment gets the same
[request checks](requests.md#embedding-requests): accepted fields and input
shapes before dispatch, then one response vector per input, unique indexes,
consistent dimensions and finite numbers. The fixed readiness embedding must
be finite and nonzero; every wake or restart compares it with the saved
reference ([below](#the-readiness-check)).

The 0.2.0 embedding live rows run on vLLM 0.34.0, SGLang 0.5.23 and
llama.cpp 1.1.0. Rows have begun; no model has passed all its rows yet.
The guide will name each model and engine pair once its rows pass.
The [engine table](engines.md#live-row-versions-and-models) describes source
audited at vLLM 0.32.0, SGLang 0.5.22 and llama.cpp 0.7.0, not passed live
results. CPU and Fake-engine tests are not qualification.

### Chat checkpoints served as embeddings

A generative checkpoint can be served as embeddings too. vLLM converts it
itself (it pools the last token's hidden state), and SGLang serves
decoder-style models with `--is-embedding`. The same weights served as `chat`
and as `embeddings` are two revisions, two deployments with their own names,
and each runs with the same checks. Whether the vectors are any good for
retrieval depends on the model: a checkpoint trained for embeddings usually
does far better.

### The readiness check

An embedding model generates no text, so Keystone proves it ready with an
embedding instead. It sends this exact request, with `model` set to the name
the engine serves the model under, straight to the engine on its private
port:

```json
{
  "model": "<the engine's served model name>",
  "input": "Keystone readiness check: a quiet library with tall shelves of old books.",
  "encoding_format": "float"
}
```

The model is ready when it answers one vector of finite numbers that is not
all zeros (its length above 1e-6); it does not have to be of length 1. The
vector's length is recorded as the model's dimension, which llama.cpp
deployments use to check `dimensions`. A model that answers malformed, or not
at all, never becomes ready, and Keystone never sends it a chat request in
place of the embedding. The same check runs after a restart, after every
wake, and when a machine reconnects or Keystone restarts with the model still
running.

The first answer is kept as the reference for the wake check
([Parking](parking.md#park-and-wake)). After every wake and every restart
Keystone sends the same request again and compares the new vector with the
reference: the same length, and a relative distance (`‖v − r‖ / ‖r‖`) within
a tolerance. A model that fails is stopped with `wake_mismatch`. The
tolerance is 0.02 for now (for vectors of length 1, a cosine similarity of
0.9998); it is provisional, and a live measurement still to be made sets the
final figure. Any change to
the request is a new version of the check, and a reference recorded with
another version is never compared with the new answers.

## Deploy and start

```bash
keystone deploy model --file my-model.yaml --activate --wait
```

```text
Request identity: 01M3R78B47ANFBFVFY40HATPYJ (reuse --request-id 01M3R78B47ANFBFVFY40HATPYJ to recover this command)
Waiting for the checkpoint digest of my-model to be measured (at most 900s)
Deployed my-model: ready

  Revision    1
  Hosts       gpu-box
  Ready       1/1
  Startup     28.5 GiB
  Context     26752 tokens
  Operation   initialize succeeded
```

This saves the deployment, starts it and returns when the model answers. The
first time Keystone sees a checkpoint it reads the files once to fingerprint
them, so the first start takes longer.

Without `--activate`, `deploy` only saves it. For a second model,
`other-model.yaml`:

```bash
keystone deploy model --file other-model.yaml
```

```text
Request identity: 01M3R7A6Y7JQV9A5X404JZC93X (reuse --request-id 01M3R7A6Y7JQV9A5X404JZC93X to recover this command)
Deployment other-model created (revision 1)

  Deployment ID       01M3R7A6YJW402N962HH17A66W
  Operation           01M3R7A6YJFV3HDFWQNZTWQTN0
  Checkpoint digest   being measured
the checkpoint digest of other-model is being measured; `keystone start deployment other-model --wait` waits for it and starts the deployment
```

Then start it when you want it:

```bash
keystone start deployment other-model --wait
```

## Check on it

```bash
keystone list deployments
```

```text
NAME       STATE   READY   REVISION   HOSTS
my-model   ready   1/1     1          gpu-box
```

```bash
keystone status deployment my-model
```

```text
NAME       STATE   READY   REVISION   STARTUP    INITIALIZE   LAST OPERATION
my-model   ready   1/1     1          28.5 GiB   210s         initialize succeeded

INSTANCE   HOST      STATE   LIFECYCLE   DEVICES   LAST ERROR
0          gpu-box   ready   active      gpu0      -
```

To take a model off the GPU without stopping it, park it. The deployment shows
`parking` and then `parked` while its memory is freed:

```bash
keystone park deployment my-model
```

```text
Request identity: 01M3R7ADN3J81JRNH2RDCVD12W (reuse --request-id 01M3R7ADN3J81JRNH2RDCVD12W to recover this command)
Park requested for my-model

  Operation   01M3R7ADNMD6JTTDDFJ9DKFXVQ
```

```bash
keystone status deployment my-model
```

```text
NAME       STATE    READY   REVISION   STARTUP    INITIALIZE   LAST OPERATION
my-model   parked   0/1     1          28.5 GiB   210s         park succeeded

INSTANCE   HOST      STATE    LIFECYCLE   DEVICES   LAST ERROR
0          gpu-box   parked   active      gpu0      -
```

`STARTUP` is the memory Keystone set aside to start the model. On a discrete GPU
it is the card's memory, with the host RAM the engine process takes beside it.
A first start measures the peak (on a discrete GPU the card and host RAM
apart) and later starts set that aside instead of the estimate; `--json` says
where each figure came from (`startup.provenance`, and on a discrete GPU
`startup.device_provenance` and `startup.host_provenance`: `measured`, or
`default` for the estimate). Before a first start has measured it, a model
whose estimated startup peak is above a unified-memory machine's managed limit
shows that limit: its first start runs alone on the machine and sets aside all
of it (`--json` names this `whole_host`). On a discrete GPU the estimate is the
card's Ready figure (the memory request and 1.25 GiB for the engine's CUDA
context), or `memory.startup` and the same 1.25 GiB when you state it. A card
has no first start that runs alone, so a model whose figure is above the
card's managed limit cannot start on that card: status says so under the
table, and `keystone validate config --host` says so before you deploy, for
the card the deployment was resolved on (another, larger card may still take
it):

```text
Startup     a start on gpu0 of host gpu-box needs 15.2 GiB, above the 14.7 GiB it manages, so it cannot start there; on a card the start is charged engine_config.memory.startup (the request when unset) plus the engine's CUDA context
```

When a start fails, `LAST OPERATION` says so and the instance's `LAST ERROR`
gives the reason:

```text
NAME           STATE    READY   REVISION   STARTUP                   INITIALIZE   LAST OPERATION
broken-model   failed   0/1     1          13.2 GiB (+4.0 GiB RAM)   130s         initialize failed (launch_failed)

INSTANCE   HOST      STATE    LIFECYCLE   DEVICES   LAST ERROR
0          gpu-box   failed   active      gpu0      launch_failed: launch failed: engine launch failed: the engine exited before readiness
```

[Exit codes and errors](errors.md#troubleshooting) says where to look next. While parking is
on, these commands also print a warning that the engine runs with its sleep
controls enabled. Those controls listen on loopback only. Add
`--json` to any list or status command for the full record.

## Stop, start, delete

```bash
keystone stop deployment my-model               # stops the engine, keeps the deployment
keystone start deployment my-model --wait       # starts it again
keystone delete deployment my-model --stop      # stops it and removes it
```

```text
Request identity: 01M3R7BZ886JYFSRCB9K915YSJ (reuse --request-id 01M3R7BZ886JYFSRCB9K915YSJ to recover this command)
Stop requested for my-model

  Operation   01M3R7BZ8SSE6F0WGNSV09WNHV
```

`stop` returns once the stop is accepted, not once the engine has exited.
It immediately sets the desired state to `stopped` and disables automatic
activation, including when the engine is still loading. Once Keystone has a
recorded process identity and verifies that it still owns the process group,
it starts the usual graceful stop and escalation without waiting for the
model to answer. The initialization must not become ready after that stop.
Memory charges and runtime ownership stay in place until Keystone verifies
that the owned workers and their descendants have exited.

If the process identity is not recorded yet, or ownership cannot be verified,
the accepted stop stays pending as `administrative_stop_deferred`. The CLI
explains the deferral, and `keystone status deployment my-model` shows it
alongside the observed state and the stopped desired state. This waits for
verifiable ownership, not for model readiness. Older host versions that
cannot stop a launch in progress retain their existing deferral until
initialization settles; the explanation calls out that limitation. A pending
receipt is not proof that memory is free, and unknown ownership never permits
killing an unrelated process.

A `start` right after `stop` is refused, exit status 25, and nothing is started:

```text
$ keystone start deployment my-model
Request identity: 01M3R7BZ98AKHFBBTZXBCCX1BC (reuse --request-id 01M3R7BZ98AKHFBBTZXBCCX1BC to recover this command)
error [still_stopping]: my-model is still stopping; nothing was started. Retry in a moment, or run `keystone start deployment my-model --wait`, which waits for the stop to finish and then starts
```

With `--wait`, `start` waits for the stop to finish, starts the model and
returns when it answers:

```text
$ keystone start deployment my-model --wait
Request identity: 01M3R7BZA67CC0V5C8F8BFF7BR (reuse --request-id 01M3R7BZA67CC0V5C8F8BFF7BR to recover this command)
Waiting for the stop of my-model to finish (at most 160s)
Started my-model: ready

  Ready       1/1
  Hosts       gpu-box
  Operation   initialize succeeded
```

A request for a stopped deployment is refused; it does not start it:

```text
{"code":"deployment_stopped","message":"deployment 01M3R7A6YJW402N962HH17A66W was stopped by an operator; inference does not start it; start it with `keystone start deployment 01M3R7A6YJW402N962HH17A66W`"}
```

A plain `delete deployment` right after `stop` is refused the same way
(`delete_requires_cleanup`) until the stop finishes; `delete deployment --stop`
waits for it. Deleting never touches the model files.

To change a deployment, edit the file and deploy it again with its current
revision, the `REVISION` column of `keystone list deployments`:

```bash
keystone deploy model --file my-model.yaml --revision 1
```

```text
Request identity: 01M3R7DDQH4E287PVNR4CBR38Y (reuse --request-id 01M3R7DDQH4E287PVNR4CBR38Y to recover this command)
Deployment my-model updated (revision 2)

  Deployment ID       01M3R7A6YJW402N962HH17A66W
  Operation           01M3R7DDR0S1GTBW8DGQ55SPMG
  Checkpoint digest   being measured
```

A change restarts the model's engine; changing only the instance count does
not. Afterwards:

```text
NAME       STATE   READY   REVISION   HOSTS
my-model   ready   1/1     2          gpu-box
```

Next: [Make a request](requests.md).
