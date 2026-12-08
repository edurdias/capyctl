# Engine options

Engines take many options. CapyCTL treats each one in one of four ways:

- **typed**: a field of `engine_config` says it. The same option in
  `extra_args` is refused, because the field is the one way to set it.
- **extra**: pass it in `engine_config.extra_args` (with
  `accept_extra_args: true`). CapyCTL checks its shape, not its meaning.
- **approval**: pass it in `extra_args` only if the installation lists it in
  `security.approved_options`. Options that take a path also need the path to
  be inside `security.approved_paths`. These options load code, read files, or
  open connections.
- **reserved**: CapyCTL sets it, or keeps it off, and refuses it in any
  spelling, abbreviations included. The table names the setting to use
  instead.

These rules cover vLLM, SGLang, TensorFold, llama.cpp and TensorRT-LLM. A
[custom engine](engines.md#custom-engines) takes its options from its
manifest, and CapyCTL checks none of them; a deployment on it cannot add any.

The rules come from `crates/capyctl-config/src/engine_policy.rs` and the typed fields from the `engine_config`
schema (`crates/capyctl-config/src/schema.rs`). A test
(`crates/capyctl-config/tests/engine_flag_table.rs`) runs every option in the
tables below through CapyCTL's checks and fails if a row's class is wrong,
or if a typed field is missing from its table. Options not listed follow the
same rules: try `capyctl validate config` to see how one is treated, or print
the full table with `capyctl engine flags`.

An option that is not typed reaches the engine as written, subject to
configuration and sizing checks. Include its memory use in the declared
budget. For built-in llama.cpp, placement settings require
`engine_config.memory.request`, `engine_config.memory.kv_cache` or
`resources`; without any of these, they are refused before checkpoint work.
With a budget, unified memory uses the shared pool, while discrete-GPU
sizing still reserves the whole model on the card and counts the CPU part
only through `resources.ram`. If that whole-model bound fails, the new
deployment is refused after its first checkpoint measurement, not before
hashing. Raise the GPU budget so it holds the whole model, or use a
[custom engine](engines.md#example-llamacpp-cpu-offload) for a real split
on a discrete card.

## The ownership table

`capyctl engine flags <family>` prints every option and environment name the
checks know for an engine family (`vllm`, `sglang`, `tensorfold`, `llamacpp`
or `tensorrt-llm`), with its class and the reason. It is built from the same tables
the checks read, so it cannot drift from them. It prints text by default;
`--format json` (or `--json`) prints one object. `--version V` records the
engine version in the output; the policy is the same for every version of a
family this release supports.

```sh
capyctl engine flags sglang --version 0.5.22 --format json
```

```json
{
  "engine": "sglang",
  "version": "0.5.22",
  "flags": [
    {"name": "--watermark-config", "match": "name", "class": "reserved", "reason": "..."},
    {"name": "--debug-tensor-dump-", "match": "prefix", "class": "reserved", "reason": "..."},
    {"name": "--port", "match": "name", "class": "owned", "reason": "..."},
    {"name": "--chat-template", "match": "name", "class": "sensitive", "approval": "path_or_checkpoint", "reason": "..."},
    {"name": "--reasoning-parser", "match": "name", "class": "ordinary", "reason": "..."}
  ],
  "env": [
    {"name": "DUMPER_", "match": "prefix", "class": "reserved", "reason": "..."}
  ],
  "unlisted": {"flags": "...", "env": "..."}
}
```

The classes in the output:

- **owned**: CapyCTL renders or closes the setting, or a typed field says it
  (the **typed** and **reserved** rows of the tables below). Refused.
- **reserved**: nobody may set it, whatever the host approves: a
  configuration file, and options or variables that write requests, tensors
  or debug data to disk. Refused.
- **sensitive**: needs the host's named approval; `approval` names the kind
  (`code`, `path`, `path_or_checkpoint`, `listener_or_egress`, `config`,
  `speculative_config`).
- **ordinary**: passes unchanged.

`match` is `name` for one option (every engine but llama.cpp also refuses
its abbreviations, `_` spellings, `--no-` negations and `=value` forms) or
`prefix` for every option starting with the name. Environment names are
compared upper-cased, so `dumper_enable` is refused like `DUMPER_ENABLE`, with
`engine_env_reserved:<name>`.

Every `LMCACHE_*` variable is reserved on every engine: LMCache's
vLLM helper reads its configuration from the environment after any file, and
CapyCTL renders LMCache's settings itself.

The engines' tracing variables are reserved on every engine too: `OTEL_*`,
which the OpenTelemetry SDK reads for its endpoint, headers, sampler and
resource, `SGLANG_TRACE_*`, `SGLANG_OTLP_*`, and `TRACEPARENT` and
`TRACESTATE` (vLLM reads a `traceparent` from its environment as the parent
of every request). CapyCTL renders engine tracing from the host's
`observability.tracing.engines` ([Engine tracing](engines.md#engine-tracing)).

## vLLM 0.30 and 0.31

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Speculative decoding: EAGLE, EAGLE3, MTP, n-gram, a draft model | `--speculative-config` | approval | A JSON object. Only the keys `method`, `model`, `num_speculative_tokens`, `draft_tensor_parallel_size`, `prompt_lookup_max`, `prompt_lookup_min`, `draft_sample_method` and `moe_backend` are accepted. `method` is one of vLLM's names (`eagle`, `eagle3`, `mtp`, `ngram`, `draft_model`, ...). `model`, the draft directory, must be inside `security.approved_paths`. |
| Reasoning parser | `--reasoning-parser` | extra | Usually set with `engine_config.vllm.reasoning_parser` (`auto` picks one by model family). Use the field or the option, not both. |
| Tool-call parser | `--tool-call-parser`, `--enable-auto-tool-choice` | extra | Usually set with `engine_config.vllm.tool_call_parser`, which also adds `--enable-auto-tool-choice`. Use the field or the options, not both. |
| Parser plugins | `--tool-parser-plugin`, `--reasoning-parser-plugin` | approval | They load code. |
| Context length | `--max-model-len` | typed | `engine_config.context_length` |
| Max running requests | `--max-num-seqs` | typed | `engine_config.max_concurrent_requests` |
| Batched tokens per step | `--max-num-batched-tokens` | typed | `engine_config.vllm.max_num_batched_tokens` |
| Mamba / state cache | `--mamba-cache-dtype`, `--mamba-ssm-cache-dtype`, `--mamba-block-size` | extra | vLLM has no state slot count; it takes the state from the KV cache budget (`memory.kv_cache`). Upstream removed `--mamba-cache-mode` in 0.35.0. |
| GPU memory fraction | `--gpu-memory-utilization` | typed | `engine_config.memory.share` fixes it exactly; otherwise CapyCTL derives it from the byte grant. |
| KV cache size | `--kv-cache-memory-bytes` | reserved | `engine_config.memory.kv_cache` |
| Parallel sizes, executor | `--tensor-parallel-size`, `--pipeline-parallel-size`, `--data-parallel-size`, `--distributed-executor-backend` | reserved | `topology`. On one machine CapyCTL renders `--tensor-parallel-size N --distributed-executor-backend mp` ([One model on several GPUs](deploy.md#one-model-on-several-gpus)); across machines, the group's settings. |
| CPU weight offload, swap | `--cpu-offload-gb`, `--swap-space` | reserved | Not supported: CapyCTL owns where the weights live and counts them in `memory.request`. |
| Sleep mode | `--enable-sleep-mode` | reserved | `residency` (parking) |
| Runner, conversion | `--runner`, `--convert` | reserved | `api: embeddings`: CapyCTL renders `--runner pooling` for an embedding deployment and nothing for a chat one ([Embedding models](engines.md#embedding-models)). |
| KV cache dtype | `--kv-cache-dtype` | typed | `engine_config.kv_cache_dtype` |
| KV block size | `--block-size` | typed | `engine_config.vllm.block_size_tokens` |
| Chunked prefill | `--enable-chunked-prefill` | extra | |
| CUDA graphs | `--enforce-eager` | typed | `engine_config.cuda_graphs` |
| Weight dtype | `--dtype` | typed | `engine_config.dtype` |
| Quantization | `--quantization` | typed | `engine_config.quantization` |
| Weight loading | `--safetensors-load-strategy` | typed | `engine_config.vllm.safetensors_load_strategy` (`eager` or `lazy`; `eager` while parking when not set) |
| Text only | `--language-model-only` | typed | `engine_config.language_model_only` |
| Remote code | `--trust-remote-code` | typed | `engine_config.trust_remote_code` (the installation must allow it: `capyctl engine add --allow-remote-code`) |
| Log level | `--uvicorn-log-level`, `--log-level`, `--log-config-file`, `--logging-config` | reserved | CapyCTL owns the server's logging. vLLM's own level is the `VLLM_LOGGING_LEVEL` variable: set it in `engine_config.env` once the installation lists it in `security.approved_env`. 0.31 moved its logging options under `--logging-config` and 0.35 removed `--log-config-file`; every spelling stays reserved. |
| Request and stats logging | `--enable-log-requests`, `--disable-log-requests`, `--enable-log-outputs`, `--disable-log-stats` | reserved | CapyCTL starts vLLM with request and output logging off (`--no-enable-log-requests`, `--no-enable-log-outputs`), so prompts and completions never reach the engine log. It logs requests itself and reads the engine's stats for load reports. |
| Per-request metrics | `--enable-per-request-metrics` | reserved | Always on: each answer carries vLLM's timings for the request, which CapyCTL adds to its [per-request metrics](requests.md#per-request-metrics). |
| Cached-token count | `--enable-prompt-tokens-details` | extra | Off unless you pass it. With it, usage reports `prompt_tokens_details.cached_tokens` and the per-request metrics show `cached_tokens`. |
| KV offload, other connectors | `--kv-transfer-config` | approval | Any KV connector other than LMCache's. It can reach off the host. A deployment that passes one runs without LMCache (`kv_transfer_config_set`), since the engine takes one connector configuration. A value naming an LMCache connector (`LMCacheConnectorV1`, `LMCacheMPConnector`, a `kv_connector_module_path` under `lmcache.`, or either inside a `MultiConnector`) is refused in every spelling, whatever the host approves: CapyCTL renders LMCache's connector itself on vLLM 0.32.0 or newer, from the deployment's `lmcache` ([LMCache](engines.md#lmcache)); `capyctl engine flags` lists it as owned. |
| CPU KV offload | `--kv-offloading-backend`, `--kv-offloading-size` | extra | Uses host memory that CapyCTL does not count. |
| Plugins | `--io-processor-plugin`, `--worker-extension-cls`, `--logits-processors` | approval | They load code. `VLLM_PLUGINS` is set by CapyCTL and cannot be changed. |
| Compilation settings | `--compilation-config` | approval | A JSON value that no check reads. |
| Tracing | `--otlp-traces-endpoint`, `--collect-detailed-traces` | reserved | CapyCTL renders `--otlp-traces-endpoint` on vLLM 0.31.0 or newer when the host sets `observability.tracing.engines: on`, and never `--collect-detailed-traces` ([Engine tracing](engines.md#engine-tracing)). Refused whatever the host approves, including an earlier approval of `--otlp-traces-endpoint`; `capyctl engine flags` lists them as owned. |

## SGLang 0.5.21

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Speculative algorithm | `--speculative-algorithm` | extra | SGLang's names: `EAGLE`, `EAGLE3`, `NEXTN`, `STANDALONE`, `NGRAM`, `DFLASH`, `DSPARK`, `UNO`. A checkpoint's own MTP heads use `NEXTN` or `EAGLE`; SGLang has no `MTP` name. |
| Draft model | `--speculative-draft-model-path`, `--speculative-draft-model` | approval | The draft directory must be inside `security.approved_paths`. |
| Draft steps and tokens | `--speculative-num-steps`, `--speculative-eagle-topk`, `--speculative-num-draft-tokens` | extra | |
| Linear-attention spec verify | `--enable-linear-replayssm-spec` | extra | See the note below the table. |
| Reasoning parser | `--reasoning-parser` | extra | Usually set with `engine_config.sglang.reasoning_parser` (`auto` picks one by model family). Use the field or the option, not both. |
| Tool-call parser | `--tool-call-parser` | extra | Usually set with `engine_config.sglang.tool_call_parser`. Use the field or the option, not both. |
| Context length | `--context-length` | typed | `engine_config.context_length` |
| Max running requests | `--max-running-requests` | typed | `engine_config.max_concurrent_requests` |
| KV pool in tokens | `--max-total-tokens` | typed | `engine_config.sglang.max_total_tokens`. Without it CapyCTL computes it from `memory.kv_cache`. |
| Mamba / state cache | `--max-mamba-cache-size`, `--mamba-full-memory-ratio`, `--mamba-ssm-dtype` | extra | On a gated-delta-net hybrid CapyCTL sets `--max-mamba-cache-size` itself from `max_concurrent_requests`. If you pass either of the first two, it leaves the state pool to you, and `memory.request` must hold it. A stated `memory.request` that cannot hold the state `--max-mamba-cache-size` fixes, with the weights, the KV cache, SGLang's own allocations and the margin, is refused before the start, naming the request that does. |
| Static memory fraction | `--mem-fraction-static` | typed | `engine_config.memory.share` fixes it exactly; otherwise CapyCTL derives it from byte grants. See [Reproducing a fixed memory share](#reproducing-a-fixed-memory-share). |
| Parallel sizes, GPU choice | `--tp-size`, `--pp-size`, `--dp-size`, `--ep-size`, `--enable-dp-attention`, `--base-gpu-id`, `--gpu-id-step` | reserved | `topology`. On one machine CapyCTL sets `tp_size` N with `base_gpu_id` 0 and `gpu_id_step` 1 ([One model on several GPUs](deploy.md#one-model-on-several-gpus)); data parallel, expert parallel and DP attention are not supported. |
| CPU offload, weight backup | `--cpu-offload-gb`, `--enable-weights-cpu-backup` | reserved | `residency`: CapyCTL chooses how weights come back after parking. |
| Memory saver | `--enable-memory-saver` | reserved | `residency` (parking) |
| Embedding server | `--is-embedding` | reserved | `api: embeddings`: CapyCTL sets it for an embedding deployment only ([Embedding models](engines.md#embedding-models)). |
| KV cache dtype | `--kv-cache-dtype` | typed | `engine_config.kv_cache_dtype` |
| Chunked prefill | `--chunked-prefill-size` | typed | `engine_config.sglang.chunked_prefill_size` (`-1` turns it off) |
| Mixed chunks | `--enable-mixed-chunk` | extra | |
| CUDA graphs | `--disable-cuda-graph`, `--disable-prefill-cuda-graph`, `--disable-decode-cuda-graph`, `--cuda-graph-backend-prefill`, `--cuda-graph-backend-decode` | typed | `engine_config.cuda_graphs` |
| CUDA graph batch size | `--cuda-graph-max-bs` | extra | |
| Weight dtype | `--dtype` | typed | `engine_config.dtype` |
| Quantization | `--quantization` | typed | `engine_config.quantization` |
| Quantize at load | `--quantize-and-serve`, `--modelopt-quant` | reserved | Not supported. Serve a quantized checkpoint instead. |
| Tokenizer workers | `--tokenizer-worker-num` | typed | `engine_config.sglang.tokenizer_workers` |
| Text only | `--language-model-only` | typed | `engine_config.language_model_only` |
| Remote code | `--trust-remote-code` | typed | `engine_config.trust_remote_code` (the installation must allow it: `capyctl engine add --allow-remote-code`) |
| Log level | `--log-level`, `--log-level-http` | reserved | CapyCTL sets them and reads the engine's log. |
| Request logging | `--log-requests`, `--log-requests-target` | reserved | CapyCTL logs requests itself. |
| Metrics | `--enable-metrics` | reserved | Always on: CapyCTL reads them for load reports. |
| Cached-token report | `--enable-cache-report` | reserved | Always on: usage reports `prompt_tokens_details.cached_tokens`, which the [per-request metrics](requests.md#per-request-metrics) show. |
| LMCache | `--enable-lmcache`, `--lmcache-config-file`, every `--lmcache-*` option | reserved | CapyCTL renders them itself on SGLang 0.5.22 or newer, from the deployment's `lmcache` ([LMCache](engines.md#lmcache)); `capyctl engine flags` lists them as owned. |
| KV offload | `--enable-hierarchical-cache`, `--hicache-storage-backend`, `--enable-flexkv` | reserved | Not supported: these caches hold memory and files outside CapyCTL's accounting. Every `--hicache-storage-*` and `--flexkv-*` option is reserved too. |
| Plugins, custom code | `--custom-weight-loader`, `--enable-custom-logit-processor` | approval | They load code. `SGLANG_PLUGINS` is set by CapyCTL and cannot be changed: SGLang loads no plugin. |
| Loader settings | `--model-loader-extra-config` | approval | A JSON value that no check reads. |
| Dumps to disk, watermark key | `--watermark-config`, `--debug-tensor-dump-output-folder`, `--debug-tensor-dump-layers`, `--debug-tensor-dump-input-file`, `--msprobe-dump-config`, `--export-metrics-to-file`, `--export-metrics-to-file-dir`, `--spec-trace-dir` | reserved | Not supported, whatever the host approves. They write requests, tensors or debug data to disk, or (0.5.22) read the key that marks every answer. Every `--debug-tensor-dump-*` option is reserved too, and so are the `DUMPER_*`, `SGLANG_DUMP*`, `SGLANG_KERNEL_API_*` and `SGLANG_CUDA_COREDUMP*` variables and `SGLANG_DSPARK_DEBUG_DUMP`, `SGLANG_DSPARK_ENABLE_SPS_RECORD`, `SGLANG_EXPERT_DISTRIBUTION_RECORDER_DIR` and `SGLANG_TORCH_PROFILER_DIR`. |
| Tracing | `--enable-trace`, `--otlp-traces-endpoint`, `--otlp-service-name`, `--trace-modules` | reserved | CapyCTL renders the first three on SGLang 0.5.22 or newer when the host sets `observability.tracing.engines: on`; `--trace-modules` keeps SGLang's default ([Engine tracing](engines.md#engine-tracing)). Refused whatever the host approves, including an earlier approval of `--otlp-traces-endpoint`; `capyctl engine flags` lists them as owned. |

**`--enable-linear-replayssm-spec`.** This option exists in SGLang 0.5.21.
It was checked in the published wheel
(`sglang-0.5.21-cp312-cp312-manylinux_2_34_x86_64.whl`, SHA-256
`ac300998eb6b1afcb2971b31317b66ef12891003bdf9d1a5c7e34f9d4e3dcf0d`):
`sglang/srt/arg_groups/fields/exec_.py` declares `enable_linear_replayssm_spec`
(default off), `field_order.py` lists it, and `attention_hook.py` checks it. It
is not one of the speculative options. It changes how a gated-delta-net or
KDA hybrid checks draft tokens, works only with a linear draft chain
(`--speculative-eagle-topk` unset or 1), and cannot be combined with
`--enable-linear-replayssm`. CapyCTL passes it as an ordinary extra argument.
An engine built from other sources may differ; `<engine python> -m
sglang.launch_server --help` lists what an installation accepts.

The speculative options in that wheel (`arg_groups/fields/spec.py`) are
`--speculative-algorithm`, `--speculative-draft-model-path` (alias
`--speculative-draft-model`), `--speculative-draft-model-revision`,
`--speculative-draft-load-format`, `--speculative-num-steps`,
`--speculative-eagle-topk`, `--speculative-num-draft-tokens`,
`--speculative-accept-threshold-single`, `--speculative-accept-threshold-acc`,
`--speculative-use-rejection-sampling`, `--speculative-token-map`,
`--speculative-attention-mode`, `--speculative-draft-attention-backend`,
`--speculative-draft-kv-cache-dtype`, `--speculative-draft-window-size`,
`--speculative-draft-sink-size`, `--speculative-moe-runner-backend`,
`--speculative-draft-model-quantization`, `--speculative-skip-dp-mlp-sync`,
`--enable-multi-layer-eagle`, `--speculative-adaptive`,
`--speculative-adaptive-config`, `--spec-trace-dir`, the
`--speculative-dflash-*`, `--speculative-dspark-*` and
`--speculative-ngram-*` families, and `--uno-lora-path`. Options ending in
`-path`, `-dir` or `-config` need approval, like the draft model path;
`--spec-trace-dir` is reserved, because it writes traces to disk.

## TensorFold 0.6.6

The options of `tensorfold serve` (`tensorfold/cli_args.py` at v0.6.6).
TensorFold has no option for a tool-call parser, quantization, CUDA graphs, a
log level, request logging, KV offload to another store, or plugins: it
chooses parsers by model family and takes the quantization from the
checkpoint.

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Speculative decoding: a draft model | `--drafter` | approval | The draft directory must be inside `security.approved_paths`. Without `--drafter` or `--no-drafts`, CapyCTL passes `--drafter none`, so TensorFold never picks one itself. |
| No drafts | `--no-drafts` | extra | |
| Draft settings | `--drafter-bits` | extra | |
| MTP drafts | `--mtp-drafts`, `--mtp-confidence` | extra | |
| Reasoning | `--thinking` | typed | `engine_config.tensorfold.thinking` |
| Reasoning budget | `--thinking-budget`, `--reasoning-effort` | extra | |
| Context length | `--context` | reserved | `engine_config.context_length`. CapyCTL always renders it. |
| Max tokens a reply | `--max-tokens` | typed | `engine_config.tensorfold.max_tokens` |
| Max running requests | `--parallel` | extra | Or `engine_config.max_concurrent_requests`, which renders it. Not both. |
| KV cache dtype | `--kv-dtype` | typed | `engine_config.kv_cache_dtype` |
| Prefix caches | `--prompt-cache-gib`, `--checkpoint-slots`, `--spill-gib`, `--max-snapshots` | extra | `--spill-gib` writes to disk. Count the memory in the deployment's `resources`. |
| Snapshot directory | `--snapshot-dir` | reserved | A directory outside CapyCTL's control. |
| Memory limit | none | — | CapyCTL sets `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` to the declared Ready memory (`resources`). The variable cannot be changed. |
| Prefill precision | `--prefill-fp8`, `--precision` | extra | |
| Custom kernels | `--lane-kernels` | approval | It loads code. |
| Vision from URLs | `--vision-urls` | approval | It reaches off the host. |
| Two-GPU groups | `--tp`, `--rank`, `--master`, `--master-port` | reserved | `topology`. CapyCTL renders them for each group member. |
| Background priority by served name | `--name-priority` | extra | 0.6.6 and later, CUDA only: `ID=background`, where `ID` is the served name or an alias. CapyCTL passes no `--name` to the follower of a two-GPU group, so the option may fail there. |
| Authentication | `--api-key`, `--api-key-file`, `--metrics-open` | reserved | CapyCTL owns authentication. The `TENSORFOLD_API_KEY` variable is reserved too. |

## TensorFold native 1.0.0 and 1.1.5

The options of `tensorfold-native serve` (`zig/src/server/cli.zig` at v1.0.0
and v1.1.5), TensorFold's native line ([TensorFold](engines.md#tensorfold)).
The native parser matches option names exactly and expands no abbreviation,
so CapyCTL compares exact names too: a reserved option is refused as written
and as `--name=value`, and an abbreviation is not refused by CapyCTL (the
engine refuses it, as it refuses any flag this release does not serve: the
start fails and the launch failure names the flag). These refusals apply to
every native version, certified or not.

The [1.3.7 audit](../design/adr/0039-tensorfold-1.md#amendment-a2-2026-12-01-native-137-compatibility-not-certification)
extends these rules without certifying the compiled release. CPU and
Fake-engine tests are not qualification.

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Served name and listener | `--host`, `--port`, `--name`, `--alias`, `--unix-socket`, `--listen-fd` | reserved | CapyCTL renders the served name and loopback TCP listener; no Unix or inherited listener. |
| Native config (1.3.7) | `--config` | reserved | A TOML file can redirect models, keys, listeners and persistence outside the frozen plan. |
| Confidential mode (1.3.7) | `--confidential` | reserved | It refuses the mandatory cap/reserve environment; use CapyCTL's retention setting. |
| Backend | `--backend` | reserved | CapyCTL renders `cuda`. |
| Context length | `--context` | reserved | `engine_config.context_length`. CapyCTL always renders it. |
| Snapshots | `--snapshot-dir`, `--max-snapshots` | reserved | CapyCTL renders `--snapshot-dir none`. |
| Release check | `--no-update-check` | reserved | CapyCTL always renders it; 1.0 and 1.1.5 have no release check. |
| GPU | `--device` | reserved | CapyCTL pins the GPU with `CUDA_VISIBLE_DEVICES`; the engine's ordinal 0 is that GPU. |
| Authentication | `--api-key`, `--api-key-file`, `--metrics-open` | reserved | CapyCTL owns authentication. The `TENSORFOLD_API_KEY` variable is refused too. |
| Two-Mac pairing and the dashboard | `--speed-up`, `--dashboard` | reserved | A topology CapyCTL does not run, and an extra page on the engine's port. |
| Idle unloading (1.1.5) | `--idle-unload` | reserved | The idle policy is CapyCTL's (`ready_idle_timeout`); CapyCTL renders nothing and the engine's default `0` stays. |
| Host, origin and route admission | `--allowed-host`, `--allowed-origin`, `--cors-origin`, `--trusted-proxy`, `--allowed-controls` | reserved | CapyCTL is the engine's only client, at `127.0.0.1`; no proxy or control-policy override. |
| Web search (1.1.5) | `--cortheon` | reserved | It makes web requests from the engine. `BRAVE_SEARCH_API_KEY` is refused too. |
| Groups and pipeline parallelism | `--tp`, `--pp`, `--rank`, `--master`, `--master-port` | reserved | Upstream's newer TP/PP shapes do not change CapyCTL's single-GPU, no-group native policy. |
| Draft model | `--drafter` | reserved | Refused `capability_missing`: the native engine drafts with the checkpoint's own MTP head, and CapyCTL renders no drafter. |
| No drafts | `--no-drafts` | extra | |
| Reasoning | `--thinking`, `--no-thinking` | typed | `engine_config.tensorfold.thinking` |
| Reasoning budget | `--thinking-budget`, `--reasoning-effort` | extra | |
| Max tokens a reply | `--max-tokens` | typed | `engine_config.tensorfold.max_tokens` |
| Max running requests | `--parallel` | extra | Or `engine_config.max_concurrent_requests`, which renders it (8 when neither says). Not both. With a number the engine refuses to start rather than serve fewer streams. |
| Sampling defaults | `--temperature`, `--top-p`, `--top-k`, `--min-p` | extra | |
| Loop guard | `--loop-guard` | extra | |
| Prompt chunks a call | `--segments` | extra | The `TF_CUDA_SEGMENTS` variable is refused; use the option. |
| Context compaction | `--compact-at`, `--compact-keep`, `--compact-memory` | extra | Refused `retention_zero:compaction` under `retention: zero`. |
| Recording, learning, recall and disk caches | `--record`, `--learn*`, `--recall*`, `--prompt-cache-disk`, `--spill-gib`, `--slide`, `--slide-graph`, `--fsr-route-trace`, `--manage-voices` | extra | Request-derived state, folded-memory journals, traces or voice catalogs: refused `retention_zero:engine_disk` under zero retention. |
| In-memory cache | `--prompt-cache-gib`, `--prompt-cache-over-cap` | extra | Include its allocations in `resources`; newer CUDA families also use the prompt cache. |
| Keep warm | `--keep-warm` | extra | Backend-dependent. It does not grant CapyCTL parking support. |
| KV cache dtype | `--kv-cache` on newer releases | extra | The engine judges support. Typed `engine_config.kv_cache_dtype` remains refused: CapyCTL has no native mapping. |
| New ordinary controls (1.3.7) | `--log-json`, `--cache-salt-per-key`, `--tool-think-close`, `--execution-witness`, `--request-voices`, `--vision-image-share`, `--max-connections`, `--max-connections-per-address` | extra | No extra listener or persisted request content. The engine checks values and feature availability. |
| Memory limit | none | — | CapyCTL sets `TENSORFOLD_CUDA_MEMORY_LIMIT_GB` to the declared Ready memory and `TENSORFOLD_MEMORY_RESERVE_GIB` to 2. Neither can be changed. |

The native environment refuses request journals and reply logs
(`TENSORFOLD_REQUEST_JOURNAL`, `TENSORFOLD_REQUEST_LOG_REPLIES`), tool-id
key-file overrides, content-bearing draft/learning traces, external
library/capture/model paths, rank aliases and `TF_Q27_IDLE_RELEASE`, even
with `TF_*` or `TENSORFOLD_*` approval. Non-path tuning remains approvable.
The complete names and reasons are in
`crates/capyctl-config/src/tensorfold_native.rs`; the native policy is
separate from the Python-line ownership table.

## llama.cpp v0.6.0

The options of `llama-server` from v0.6.0 through the v1.1.0 source audit
([source audit](../design/adr/0029-llamacpp-engine.md#amendment-a2-of-2026-12-01-v100-and-v110-source-audit)).
The historical heading is retained for existing links. llama-server
matches option names exactly, so CapyCTL does too: every long spelling of an
option (its aliases, its `--no-` form and `_` in place of `-`) is the same
option, and `--name=value` is refused because llama-server takes only
`--name value`. Short options are refused for every engine.

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Context length | `--ctx-size` | typed | `engine_config.context_length`, each request's window. CapyCTL renders the window times the slots. |
| Max running requests | `--parallel` | typed | `engine_config.max_concurrent_requests`, 4 when not set. It sizes the KV cache, so it has one source. |
| KV cache dtype | `--cache-type-k`, `--cache-type-v` | typed | `engine_config.kv_cache_dtype`, both caches. |
| Layers on the GPU | `--gpu-layers`, `--n-gpu-layers` | typed | `engine_config.llamacpp.n_gpu_layers`, `all` when not set. Any numeric count requires a declared budget; zero is CPU-only and still claims a device. |
| The model file | `--model` | typed | `engine_config.llamacpp.gguf_file`, a GGUF file inside the model directory. |
| Vision projector | `--mmproj` | typed | `engine_config.llamacpp.mmproj_file`. |
| Flash attention | `--flash-attn` | extra | |
| Batch sizes | `--batch-size`, `--ubatch-size` | extra | |
| Threads | `--threads`, `--threads-batch` | extra | |
| Prompt cache reuse | `--cache-reuse` | extra | |
| Reasoning | `--reasoning-budget`, `--reasoning-format` | extra | |
| Sampling defaults | `--temp`, `--top-p`, `--top-k` | extra | |
| CPU weights or KV placement | `--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn`, `--no-kv-offload` | extra | Require `engine_config.memory.request`, `engine_config.memory.kv_cache` or `resources`, even if the value or model would move nothing. A budget passes offline validation; the usual sizing bounds still apply ([CPU-offloaded weights and cache](engines.md#cpu-offloaded-weights-and-cache)). |
| Speculative decoding: settings | `--spec-type`, `--draft-max`, `--draft-min` | extra | A draft context (`--spec-type draft-*`) needs `engine_config.memory.kv_cache` or `resources`. |
| Speculative decoding: a draft model | `--model-draft` | approval | The file must be inside `security.approved_paths`. Its weights are counted. |
| Adapters | `--lora`, `--lora-scaled`, `--control-vector`, `--control-vector-scaled` | approval | Each path must be inside `security.approved_paths`. |
| Templates and grammars from files | `--chat-template-file`, `--grammar-file`, `--json-schema-file` | approval | The file must be inside `security.approved_paths`. |
| Video decoding | `--video-ffmpeg-dir` | approval | It names programs llama-server runs. |
| Extra model shards | `--ple`, `--shard` | reserved | They add GGUF files outside the pinned checkpoint and its measured weights. |
| MoE cache miss CPU share | `--moe-cache-cpu-share` | extra | 1.0.0+, range 0 to 1; does not enable a cache by itself. Include offloading in declared resources. |
| Speech generation defaults | `--tts-lang`, `--tts-voice` | extra | Server options from 1.0.0. `--tts-speaker-file` and `--tts-speaker-text` are not server options. |
| Dynamic lookup cache | `--lookup-cache-dynamic` | reserved | Writes generated request state to disk; no supported retention/accounting contract, even with path approval. |
| Static lookup cache | `--lookup-cache-static` | approval | Read-only, inside approved paths. |
| Removed defragmentation setting | `--defrag-thold` | extra | A no-op in 0.9.0, removed and rejected by the server in 1.0.0; remove it when upgrading. |
| Listener | `--host`, `--port`, `--reuse-port`, `--path`, `--api-prefix`, `--ssl-key-file`, `--ssl-cert-file` | reserved | CapyCTL listens for the engine on loopback. |
| Authentication | `--api-key`, `--api-key-file` | reserved | CapyCTL owns authentication. |
| Served name | `--alias` | reserved | The deployment's name. |
| Slot layout and self-sizing | `--kv-unified`, `--fit`, `--fit-target`, `--fit-ctx`, `--cache-ram` | reserved | CapyCTL renders `--no-kv-unified`, `--fit off` and `--cache-ram 0` so the memory matches what it derived. |
| Context shift | `--context-shift` | reserved | Rendered off: a request never silently drops its start. |
| Status pages | `--metrics`, `--slots`, `--props` | reserved | CapyCTL turns `/metrics` and `/slots` on and reads them. |
| Web UI and CORS | `--webui`, `--cors-origins`, `--cors-credentials` | reserved | Off. |
| Idle unload, router mode | `--sleep-idle-seconds`, `--models-dir`, `--models-preset`, `--models-max` | reserved | CapyCTL stops and starts the model itself. |
| Downloads | `--offline`, `--hf-repo`, `--hf-file`, `--model-url` | reserved | CapyCTL fetches models. |
| Saved slots, RPC | `--slot-save-path`, `--rpc` | reserved | They write files or open connections. |
| Logs | `--log-file`, `--verbose`, `--log-verbosity` | reserved | CapyCTL owns the engine log. |
| Devices | `--device`, `--split-mode`, `--tensor-split`, `--main-gpu` | reserved | `devices` and `topology`. On several GPUs CapyCTL renders `--split-mode layer`, `--tensor-split` and `--main-gpu 0`; `row` and `tensor` are not supported. |
| Built-in tools and agent | `--tools`, `--agent`, `--allow-unauthenticated-tools`, `--ui-agent`, `--ui-mcp-proxy`, `--ui-mcp-proxy-allow-private-urls` | reserved | No server tools, browser agent or proxy and no authentication/private-network bypass. |
| Embeddings and reranking | `--embedding`, `--embeddings`, `--rerank` | reserved | `api: embeddings`: CapyCTL renders `--embeddings` for an embedding deployment ([Embedding models](engines.md#embedding-models)). Reranking is not supported. |
| Pooling | `--pooling` | reserved | Reserved on chat and decision deployments. An embedding deployment may pass one `--pooling <type>` in its extra arguments; `none` is refused, since llama.cpp serves no embeddings without pooling. |
| Private-address media URLs | `--media-allow-private-urls` | reserved | Preserve upstream's 1.0.0+ default refusal of media fetches into the local network. |

The 1.x audit also refuses `LLAMA_MOE_CACHE_TRACE`, invalid-output MoE
benchmark inputs, request/embedding diagnostic writers, HF cache/endpoint
and HTTP proxy overrides, router child commands, backend library/device
and cache-path overrides, and `GGML_OPENVINO_*`. An `approved_env` entry
cannot admit them. Ordinary kernel/scheduling tuning still needs host
approval. The source decision fixture and full name-by-name comparison are
recorded in the [source audit](../design/adr/0029-llamacpp-engine.md#amendment-a2-of-2026-12-01-v100-and-v110-source-audit).

## TensorRT-LLM 1.2.1, 1.3.0rc29 and 1.4.0rc1

TensorRT-LLM is not supported by CapyCTL.
Registration, configuration and launch
refuse `engine_unavailable_in_release:tensorrt_llm`. The tables below
document retained code, not an available engine or a release-gate bypass.
TensorRT-LLM will be removed in the next minor release.

The options of `trtllm-serve serve` and the fields of its LLM API
configuration, read from three tags: v1.2.1, v1.3.0rc29 and v1.4.0rc1
(`crates/capyctl-config/src/tensorrt_llm.rs`). An option or key
reserved on any of the three is refused on all three; `trtllm-serve` refuses
an option its version lacks anyway. A version outside the three uses the
tables of the qualified version of its minor line, else 1.2.1's.

`trtllm-serve` matches option names exactly, so CapyCTL does too: no
abbreviation stands for an option, `_` and `-` are the same, every alias is
the same option, and `--name=value` is compared by its name. Short options and
positional arguments (a model path, a subcommand other than `serve`) are
refused.

| Need | Option | Class | CapyCTL |
|---|---|---|---|
| Context length | `--max_seq_len` | typed | `engine_config.context_length` |
| Max running requests | `--max_batch_size` | typed | `engine_config.max_concurrent_requests`, 32 when not set. |
| KV cache dtype | `--kv_cache_dtype` | typed | `engine_config.kv_cache_dtype` (`auto` or `fp8`), rendered as `kv_cache_config.dtype`. The option exists on 1.3 and 1.4. |
| Remote code | `--trust_remote_code` | typed | `engine_config.trust_remote_code` (the installation must allow it). |
| Reasoning parser | `--reasoning_parser` | typed | `engine_config.tensorrt-llm.reasoning_parser`. The model family picks one when not set ([Tool calls and reasoning](engines.md#tool-calls-and-reasoning)). |
| Tool-call parser | `--tool_parser` | typed | `engine_config.tensorrt-llm.tool_call_parser`. The model family picks one when not set. |
| Weight dtype | none | — | `engine_config.dtype`, rendered as `dtype` in the configuration file, `auto` when not set. |
| CUDA graphs | none | — | `engine_config.cuda_graphs`: `false` renders `cuda_graph_config: null`. Not set, `cuda_graph_config` is an ordinary key of `llm_api_options`. |
| Quantization, text only | none | — | `engine_config.quantization` and `engine_config.language_model_only` are refused on a TensorRT-LLM profile: the checkpoint carries its quantization, and 1.2.1 has no text-only switch. |
| Batched tokens per step | `--max_num_tokens` | extra | |
| Chunked prefill | `--enable_chunked_prefill` | extra | |
| Attention window check | `--fail_fast_on_attention_window_too_large` | extra | |
| Media loading | `--media_io_kwargs` | extra | |
| Generation defaults | `--generation-config` | extra | 1.3 and later. It takes `auto` or `trtllm`, not a file. |
| Chat template | `--chat_template` | approval | A file value must be inside `security.approved_paths`. |
| Listener | `--host`, `--port` | reserved | CapyCTL listens for the engine on `127.0.0.1` and a leased port. |
| Backend | `--backend` | reserved | CapyCTL renders `--backend pytorch`. |
| Parallel sizes | `--tensor_parallel_size`, `--tp_size`, `--pipeline_parallel_size`, `--pp_size`, `--gpus_per_node`, `--context_parallel_size`, `--cp_size`, `--moe_expert_parallel_size`, `--ep_size`, `--moe_cluster_parallel_size`, `--cluster_size`, `--enable_attention_dp` | reserved | One GPU: CapyCTL renders `--tp_size 1 --pp_size 1 --gpus_per_node 1`. A deployment with `topology` is refused `multi_gpu_unsupported`. |
| GPU memory fraction | `--free_gpu_memory_fraction`, `--kv_cache_free_gpu_memory_fraction` | reserved | Rendered at 0.9, a ceiling only. The KV pool is `kv_cache_config.max_tokens`, from `engine_config.memory` ([Memory](#the-configuration-file)). |
| Configuration file | `--config`, `--extra_llm_api_options`, `--set` | reserved | CapyCTL writes the only configuration file the engine reads. Use `engine_config.tensorrt-llm.llm_api_options`. `--set` is 1.4's. |
| Log level | `--log_level` | reserved | Rendered `info`. |
| Beam search | `--max_beam_width` | reserved | CapyCTL's chat contract has no beam search. |
| Tokenizers and code | `--tokenizer`, `--custom_tokenizer`, `--custom_module_dirs`, `--post_processor_hook`, `--middleware` | reserved | They load code or another tokenizer than the checkpoint's. |
| Revision | `--revision`, `--hf_revision` | reserved | The checkpoint is local. |
| Served name | `--served_model_name` | reserved | CapyCTL links the checkpoint under the served name, which the engine then lists. |
| Disaggregated serving, tracing | `--metadata_server_config_file`, `--server_role`, `--disagg_cluster_uri`, `--otlp_traces_endpoint` | reserved | Out of scope. |
| Post-processing, frontends | `--num_postprocess_workers`, `--num_serve_frontends` | reserved | More processes CapyCTL does not own. |
| Usage reporting | `--telemetry`, `--no-telemetry` | reserved | The host's `engine_telemetry` decides (1.3 and later). |
| Other listeners | `--grpc`, `--grpc-protocol`, `--openengine-enable-load-metrics`, `--report_addr` | reserved | 1.3 and later. CapyCTL owns the one listener. |
| Visual generation, agent scheduling | `--enable_visual_gen`, `--visual_gen_args`, `--agent_percentage`, `--agent_types` | reserved | 1.3 and later. Out of scope; the agent scheduler reaches the search services it names. |
| Client chat templates | `--allow_request_chat_template` | reserved | 1.3 and later. |
| Sleep | `--enable_sleep_mode` | reserved | 1.4. TensorRT-LLM is restart-only ([Parking](parking.md)). |

### The configuration file

CapyCTL writes `llm_api_options.yaml` (mode 0600) into a private directory for
each launch and passes it with `--config`. The file overrides the command
line, so CapyCTL owns it whole:

```yaml
kv_cache_config:
  max_tokens: <from the grant>
  free_gpu_memory_fraction: 0.9
  dtype: <kv_cache_dtype, or auto>
enable_iter_perf_stats: true
iter_stats_max_iterations: 1000
return_perf_metrics: false
enable_sleep: false            # 1.2 only; 1.3 and 1.4 removed the field
dtype: <dtype, or auto>
# cuda_graph_config: null      when cuda_graphs: false
```

`max_tokens` is `memory.kv_cache` divided by the bytes of KV one token takes,
`2 × layers × KV heads × head dimension × bytes of the KV dtype`, from the
checkpoint's `config.json`. A model whose KV CapyCTL cannot size this way
(sliding or per-layer attention windows, multi-head latent attention,
recurrent or hybrid layers, encoder-decoder models) is refused
`kv_geometry_unsupported`.

A deployment adds LLM API arguments as
`engine_config.tensorrt-llm.llm_api_options`, a mapping of at most 64 KiB as
JSON whose keys are lower-case field names. CapyCTL merges it under its own
keys (one level deep for `kv_cache_config`) and refuses, at deploy time and
again when it writes the file, a mapping that names a reserved key, nested
keys included. Keys it does not reserve reach the engine, whose strict models
refuse unknown ones at start.

| Keys | Class | Why |
|---|---|---|
| `model`, `backend`, `max_seq_len`, `max_batch_size`, `tensor_parallel_size`, `pipeline_parallel_size`, `gpus_per_node`, `kv_cache_config.max_tokens`, `kv_cache_config.free_gpu_memory_fraction`, `kv_cache_config.dtype`, `enable_iter_perf_stats`, `enable_iter_req_stats`, `iter_stats_max_iterations`, `return_perf_metrics`, `perf_metrics_max_requests`, `enable_sleep`, `dtype`, `trust_remote_code`, `reasoning_parser` | reserved | CapyCTL renders them, or a typed field does. |
| `cuda_graph_config` | reserved when `engine_config.cuda_graphs` is set | The typed field renders it. |
| `kv_cache_config.host_cache_size`, `kv_cache_config.max_gpu_total_bytes`, `kv_cache_config.use_uvm`, `kv_cache_config.disk_cache_path`, `kv_cache_config.disk_cache_size`, `kv_cache_config.disk_prefetch_num_reqs`, `kv_cache_config.cross_kv_cache_fraction`, `kv_cache_config.iteration_stats_interval`, `kv_cache_config.max_attention_window`, `kv_cache_config.sink_token_length` | reserved | They move the pool off the GPU or change the geometry CapyCTL sized it from. |
| `context_parallel_size`, `cp_config`, `moe_expert_parallel_size`, `moe_cluster_parallel_size`, `moe_tensor_parallel_size`, `enable_lm_head_tp_in_adp`, `attention_dp_config`, `enable_attention_dp`, `pp_partition`, `orchestrator_type`, `mpi_session`, every `ray_*` key | reserved | One GPU, one process. |
| `kv_connector_config`, `cache_transceiver_config`, every `disagg*` key | reserved | LMCache is off; disaggregated serving is out of scope. |
| `max_beam_width`, `speculative_config`, `lora_config`, `enable_lora`, `peft_cache_config`, `mm_encoder_only`, `encode_only` | reserved | Out of scope in this release. |
| `tokenizer`, `custom_tokenizer`, `tokenizer_revision`, `revision`, `skip_tokenizer_init`, `load_format`, `checkpoint_format`, `checkpoint_loader`, `model_kwargs` | reserved | The checkpoint is the verified local one; `load_format: dummy` serves random weights. |
| `env_overrides`, `post_processor_hook`, `num_serve_frontends`, `num_postprocess_workers`, `postprocess_tokenizer_dir` | reserved | They set the engine's environment, load code or start processes. |
| `otlp_traces_endpoint`, `telemetry_config`, `prometheus_metrics_config`, `perf_metrics_output_dir`, `iter_perf_stats_interval`, `mx_config`, `gms_config`, `dwdp_config`, `sleep_config` | reserved | Connections, files, the statistics CapyCTL reads, or sleep. |
| Everything else, such as `enable_chunked_prefill`, `max_num_tokens`, `kv_cache_config.enable_block_reuse`, `kv_cache_config.tokens_per_block`, `scheduler_config`, `sampler_type`, `attn_backend`, `moe_config`, `guided_decoding_backend`, `torch_compile_config`, `enable_autotuner`, `stream_interval` | ordinary | Passed unchanged. |

The engine's environment is closed too: a profile or deployment `env` may not
name a `TLLM_`, `TRTLLM_`, `TRT_LLM_`, `OMPI_`, `PMIX_`, `PRTE_`, `UCX_`,
`NCCL_`, `MPI4PY_`, `HF_`, `TRANSFORMERS_`, `FLASHINFER_`, `RAY_` or `SLURM_`
variable, nor `CUDA_VISIBLE_DEVICES`, `NVIDIA_VISIBLE_DEVICES`,
`DISABLE_TORCH_DEVICE_SET`, `CUDA_MPS_PIPE_DIRECTORY`, `TMPDIR`, `HOME`,
`RANK`, `LOCAL_RANK`, `WORLD_SIZE`, `MASTER_ADDR`, `MASTER_PORT`,
`PROMETHEUS_MULTIPROC_DIR`, `DG_JIT_CACHE_DIR`, `MX_TRANSFER_LOG_DIR`,
`MODEL_EXPRESS_URL`, `TELEMETRY_DISABLED` or `DO_NOT_TRACK`, even when
`security.approved_env` lists it (`engine_env_reserved:<name>`).

## Reproducing a fixed memory share

Use the typed setting, not the raw reserved flag:

```yaml
engine_config:
  context_length: 32768
  memory:
    share: 0.80
```

vLLM receives `--gpu-memory-utilization 0.8000000000`; SGLang receives
`mem_fraction_static=0.8`. These are numerically the declared share, regardless
of startup free memory. Numbers from 0.01 through 0.99 with at most ten decimal
places are accepted. Trailing zeroes do not change identity.

The share cannot coexist with `memory.request`, `memory.kv_cache` or explicit
`resources`. CapyCTL still owns both flags and refuses them in `extra_args`,
including aliases and abbreviations. TensorFold, llama.cpp, TensorRT-LLM and
custom engines refuse the typed field. With the field absent, byte grants and
their existing fingerprints are unchanged.

For a measured recipe, declare its measured peak alongside the share:

```yaml
engine_config:
  context_length: 32768
  memory:
    share: 0.78
    startup: 94572367872B
```

**Declare a measured peak; CapyCTL holds you to it.** Both cold and Ready charge
that peak plus the fixed 1.25 GiB device allowance and any communication
allowance. No derived request, unified margin or loader placeholder is added,
even when the declaration is below the old steady estimate. On unified memory
the peak covers the engine's shared-pool use. On a discrete card it covers the
card only; host RAM retains its separate overhead and weights-copy accounting.
CapyCTL refuses a peak below the checkpoint's weights
(`fixed_share_startup_below_weights`) or above the domain/card capacity
(`fixed_share_startup_exceeds_capacity`). A stored measurement never replaces
the declared charge on later starts.

Without `startup`, accounting is unchanged: CapyCTL reserves
`ceil(share × physical_total_ceiling)`, not startup free memory, plus the
existing allowances. On unified memory, the ceiling is the domain's published
physical capacity: system total bounded by an effective cgroup-v2 memory limit,
**not** `managed_limit + free_reserve`. A smaller unified managed limit does not
reduce this basis. Discrete cards retain the policy ceiling
(`managed_limit + free_reserve`), checked against each observed card total.
Unified memory retains its unified margin and loader/graph placeholders;
discrete memory retains device/communication allowances and separate host RAM.
Measurements replace only derived cold placeholders, as before.

In either mode, the full charge must fit the managed limit and current
availability with the free reserve kept. Missing or stale capacity refuses launch.
At standalone role startup, a changed unified total rematerializes the stored
document as a new revision and repeats admission; an unchanged total leaves its
revision and fingerprint alone. You do not need to edit or deploy again after a
reboot. The accepted-configuration event records both totals.

For a deployment accepted earlier by a separate server, changed observed capacity
in either direction refuses before admission with `fixed_share_memory_total_changed`
and both totals. Deploy it again to resolve against the current machine. The
charge is never silently resized or launched stale.

The inspected engines use host-wide memory readings on integrated devices,
not a tighter cgroup pool. Where the launching role proves the current physical
total exceeds its current cgroup ceiling, launch refuses
`fixed_share_total_exceeds_ceiling`; a changed frozen total alone does not prove
that cause. CapyCTL cannot shrink the engine's allocation basis while preserving
the requested numeric share. Lower availability alone is not a total-memory
error; normal admission still checks that the full charge and reserve fit.

An explicit `context_length` is required. It is a requested window, not a
guarantee from an unmeasured native pool. Fixed-share mode derives no KV token
cap, state slot count or concurrency reduction; explicit typed pool limits
remain explicit. Inspection names native capacity as unknown until startup.

The two engines do not allocate identically. vLLM uses the share as a budget
against device total and profiles the room left for KV; an explicit KV-byte
option would bypass it, so CapyCTL does not render one here. SGLang keeps
runtime slack outside the static pool, based on its pre-load available memory.
On integrated devices that reading is system `available`, while discrete
devices use CUDA free memory. The same fixed share can therefore yield
different native pools at different startups. It does not promise the same
KV pool as a byte grant.

Source checked in SGLang
[v0.5.22](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/mem_cache/kv_cache_configurator.py#L2662-L2732)
and the pinned
[`92e894ef` build](https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/mem_cache/kv_cache_configurator.py#L3286-L3357):
pool memory is available after load minus available before load times
`(1 − share)`, minus memory set aside for other uses. [INFERENCE] Static memory is about
`share × available_before_load`, at most `share × physical_total` unless
other memory is released between samples. A release during loading can let
the engine take **more than the charge**. vLLM's budget against total is
verified in `request_memory`
[v0.32.0](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/v1/worker/utils.py#L710-L766)
and [v0.33.0](https://github.com/vllm-project/vllm/blob/v0.33.0/vllm/v1/worker/utils.py#L710-L766).

[INFERENCE] The accelerator total is expected to represent the shared physical
pool on unified hardware; source inspection does not prove its equality with
Linux system total on a particular device. A live managed vLLM check must record
that total and establish that it does not exceed the admitted unified ceiling.

A sampled startup peak above the charged ceiling fails before Ready with
`fixed_share_peak_exceeds_charge`; the owned engine is stopped through normal
failed-launch settlement, never silently charged more. Sampling can miss short
spikes; unified availability-drop evidence can be masked or confounded by
unrelated activity. The existing gate serializes SGLang starts, but not another
managed engine's stop or park; unmanaged releases are outside CapyCTL's control.
Release/profiling coordination is tracked in
[#283](https://github.com/edurdias/capyctl/issues/283).
The source inspection establishes these formulas, not native qualification
of either build or a checkpoint.

See the [fixed-share memory analysis](../design/adr/0014-deployment-engine-configuration.md#amendment-a25-a-fixed-engine-memory-share-264)
for the inspected engine-source statements, accounting assumptions and live
checks still required. CPU and Fake-engine tests are not qualification.
