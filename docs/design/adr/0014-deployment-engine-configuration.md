# ADR 0014 — Deployment engine configuration and checkpoint identity

**Status:** Accepted (owner decisions E1 and P2, 2026-09-22). Owner answers the same day
confirm the text as written: Q9 the checkpoint re-verification of §7 (open issue 1), Q10
extra arguments allowed unless the host denies them with sensitive options always needing
named approval (§6, §8), and Q11 the protected vLLM entry `runtime/vllm_entry.py` (§6).
The SPEC amendments below are applied to `SPEC.md` §8.2 and §16.3.
**Amends:** `SPEC.md` §8.2 (parameter ownership) and §16.3 (single-host example). It
implements ADR 0008's "a deployment owns its `engine_config`" and applies ADR 0011's rule
that mllm validates a recipe's shape and capacity while the user owns whether it works.
**Amended by:** Amendment A3 below (owner decision 2026-09-25): vLLM
`--speculative-config` is approved key by key (§8).
**Unit:** WE of `docs/plans/2026-09-22-two-host-control-plane-plan.md`.

## Context

Owner decision E1: every engine must be able to serve any model. The host declares its
engine installations; the deployment chooses the model, the installation and its
parameters. Deployments carry typed common parameters plus ordinary engine arguments that
pass through under SPEC §8.2 and §13.3 operator policy, behind an explicit flag. Settings
mllm owns are always reserved. Security-sensitive options need host-policy approval.
Checkpoint identity is a digest recorded at deploy time and re-verified at launch. The
single-checkpoint SGLang recipe pin and the narrow vLLM flag list are over-restrictions to
remove.

What the code does today:

- **Tuning lives on the host.** Engine tuning is in the host profile's
  `launch_settings` (`crates/mllm-config/src/schema.rs`, `LAUNCH_SETTINGS`), not in the
  deployment, which contradicts ADR 0008.
- **SGLang serves one checkpoint.** `normalize_launch`
  (`crates/mllm-config/src/effective.rs`, around lines 824–966) refuses any recipe but
  `qwen3_4b_instruct2507_tp1_dp1_bf16_disk_reload_v1` and pins dtype, context (4096),
  running requests (8), total tokens (4096) and nine feature switches. The same pin is
  repeated in `crates/mllm-adapters/src/sglang/args.rs` (`validate_settings` and a
  Qwen3-4B geometry KV lower bound), `sglang/frozen.rs` (recipe, source and checkpoint
  revision constants from `effective/sglang.rs`), `runtime/sglang_entry.py` (`_SETTINGS`,
  `_RECIPE`, `_SOURCE`, `_CHECKPOINT`, `_MINIMUM_KV`) and `runtime/sglang_server_args.py`
  (`_FIXED`, about 110 ServerArgs fields with exact values and types).
- **The checkpoint is one pinned manifest.** `runtime/checkpoint_manifest.py` compiles in
  ten SHA-256 values and the Qwen3-4B geometry; `runtime/checkpoint_preflight.py` checks
  config fields, tensor names, shapes and storage against it.
- **The SGLang build is one pinned source tree.** `runtime/sglang_source_preflight.py`
  compiles in revision `94602c9c…` and an 86-file source inventory.
- **vLLM accepts seven flags.** `engine_policy.rs:41-49` allowlists `--max-model-len`,
  `--trust-remote-code`, `--dtype`, `--enforce-eager`, `--max-num-seqs`,
  `--max-num-batched-tokens` and `--tokenizer-mode`, from the host profile's `args` only;
  SGLang profiles may carry no arguments at all.
- **Checkpoint identity is declared, not measured.** `model.content_fingerprint` is a
  string the agent compares with the plan (`crates/mllm-agent/src/native_execution.rs`
  around line 144); standalone writes `sha256:<name>`.

## Decision

### 1. Ownership split

| Where | What |
|---|---|
| Host installation (profile) | Executable, runtime type, build fingerprint, environment, security policy (deep park, trust remote code, approved sensitive options and paths, extra-argument policy), host-fixed arguments. |
| Deployment `engine_config` | Typed common parameters, engine-specific typed parameters, memory request, extra arguments and the flag that accepts them. |
| mllm (reserved) | Everything in §3, rendered from the grant, placement and binding. |

The profile's tuning fields (`kv_cache_dtype`, `block_size_tokens`, `cpu_offload_bytes`,
`requested_budget`, `recipe` and every SGLang recipe field) move to the deployment. A host
document still naming them is refused with an error naming the new location (SPEC §15.3
strictness). Standalone templates and live fixtures move in the same unit.

### 2. Typed parameters

```yaml
engine_config:
  dtype: bfloat16                 # auto | bfloat16 | float16 | float32
  quantization: modelopt_fp4      # engine's own name; omitted = checkpoint default
  kv_cache_dtype: fp8_e4m3        # omitted = engine default
  context_length: 32768
  max_concurrent_requests: 16
  cuda_graphs: true               # omitted = mllm safe default (§4)
  language_model_only: true       # serve a multimodal checkpoint as text-only
  trust_remote_code: false        # needs host approval (§3)
  memory:
    request: 40GiB                # per instance (P2); see §5
    kv_cache: 8GiB
  vllm: {block_size_tokens: 16, max_num_batched_tokens: 8192}
  sglang: {max_total_tokens: 65536, chunked_prefill_size: 4096}
  accept_extra_args: true
  extra_args: ["--reasoning-parser", "qwen3"]
```

| Typed field | vLLM rendering | SGLang ServerArgs field |
|---|---|---|
| `dtype` | `--dtype` | `dtype` |
| `quantization` | `--quantization` | `quantization` |
| `kv_cache_dtype` | `--kv-cache-dtype` | `kv_cache_dtype` |
| `context_length` | `--max-model-len` | `context_length` |
| `max_concurrent_requests` | `--max-num-seqs` | `max_running_requests` |
| `cuda_graphs: false` | `--enforce-eager` | `disable_cuda_graph` (prefill and decode) |
| `language_model_only` | the installation's text-only switch | the installation's text-only switch |
| `trust_remote_code` | `--trust-remote-code` | `trust_remote_code` |
| `memory.kv_cache` | `--kv-cache-memory` bytes (reserved rendering) | `max_total_tokens` derived from geometry (open issue 2) |

Values are passed through as the engine spells them; mllm validates type and range, not
whether the engine supports a value on this checkpoint (ADR 0011). `language_model_only`
maps to whichever switch the installed build accepts; a build that has none refuses the
field at launch with a named error. A typed field and its native spelling in `extra_args`
together are a duplicate and refused.

Owner decision 2026-11-09 (#236, 0.2.0): SGLang also accepts
`cuda_graphs: {prefill: bool, decode: bool}`, with both keys required.
A false phase renders SGLang 0.5.22's `--disable-prefill-cuda-graph` or
`--disable-decode-cuda-graph` and its disabled backend; a true phase leaves
the native policy unchanged. Scalar booleans keep their existing encoding
and behavior. Other engines refuse the object. An enrolled host must declare
`cuda_graph_phases` before receiving it (ADR 0017); old scalar launches
remain compatible. Legacy independent phase settings migrate exactly.

### 3. Reserved settings (always refused, rendered by mllm)

**vLLM** keeps `VLLM_RESERVED_FLAGS` (`engine_policy.rs:13-40`: host, port, model,
served model name, device, tensor and pipeline parallel size, GPU memory utilization, CPU
offload, swap space, KV cache bytes and memory, sleep mode, API key, middleware, request
and stats logging, log config, uvicorn log level and access log) and adds:
`--safetensors-load-strategy` while sleep mode is on, `--data-parallel-size`,
`--data-parallel-address`, `--data-parallel-rpc-port`, `--distributed-executor-backend`,
`--headless`, `--api-server-count`, `--uds`, `--root-path`, `--ssl-keyfile`,
`--ssl-certfile`, `--ssl-ca-certs`, `--revision`, `--code-revision`, `--config` (a
configuration file would hide values, SPEC §8.2) and `--disable-log-stats` (W8 needs the
metrics). `--kv-cache-dtype` and `--block-size` leave the reserved list and become typed.

**SGLang** reserves this subset of today's `_FIXED` plus the fields
`construct_server_args` sets: `host`, `port`, `api_key`, `admin_api_key`, `model_path`,
`tokenizer_path`, `served_model_name`, `revision`, `device`, `base_gpu_id`,
`gpu_id_step`, `tp_size`, `dp_size`, `pp_size`, `ep_size`, `dcp_size`, `attn_cp_size`,
`moe_dp_size`, `nnodes`, `node_rank`, `dist_init_addr`, `use_ray`, `enable_dp_attention`,
`mem_fraction_static` (rendered from the grant), `cpu_offload_gb`,
`enable_memory_saver`, `enable_weights_cpu_backup` and
`enable_draft_weights_cpu_backup` (derived from residency, ADR 0010), `grpc_port`,
`grpc_mode`, `smg_grpc_mode`, `sidecar`, `sidecar_args`, `smg_http_sidecar_port`,
`fastapi_root_path`, `enable_http2`, every `ssl_*` field and `enable_ssl_refresh`,
`log_level`, `log_level_http`, `log_requests`, `log_requests_target`,
`crash_dump_folder`, `enable_metrics` (on, owned by mllm for W8), `skip_server_warmup`,
`disaggregation_mode`, `enable_hierarchical_cache`, `hicache_storage_backend` and its
extra config, `enable_lmcache`, `lmcache_config_file`, `enable_flexkv`,
`flexkv_config_file` (cache integrations are owned under SPEC §12 until designed), and
`quantize_and_serve` with the `modelopt_*_path` fields (quantization is out of scope,
SPEC §1.2).

The reserved lists are checked twice: at deploy time in Rust (normalized names, exact
match or any unambiguous prefix of a reserved name, since both engines' argument parsers
accept abbreviations), and at launch by the engine's own parser (§6).

### 4. mllm safe defaults

Some of today's pins encode live findings rather than a checkpoint. They become defaults
the deployment may override, shown with provenance `mllm default` in the effective
configuration (T14): SGLang CUDA graphs off while the memory saver is on (until A13), SGLang
tokenizer and detokenizer workers 1, vLLM's safetensors loader whenever sleep mode is on
(reserved there; the deployment chooses it with the typed `vllm.safetensors_load_strategy`,
see the note on §4 of 2026-10-07 and amendment A21 with its note of 2026-10-15: `eager` on
every memory shape, `lazy` only when declared). Every other `_FIXED` value is dropped and the engine's own default
applies.

### 5. Memory request (P2)

`engine_config.memory.request` is the per-instance reservation. When omitted it is
derived: weights bytes (sum of weight-file sizes in the checkpoint manifest, §7) plus
`memory.kv_cache` plus the engine family's overhead margin. When `kv_cache` is omitted it
is derived as request minus weights minus margin and must be positive. At least one of
the two is required: an engine's own default takes all free memory, which SPEC §7.1
forbids. Initial margins are conservative placeholders (proposed 8 GiB per family) until
M16 measures peak minus weights minus KV for each model and engine; matrix budgets are
then recomputed from those measurements (amendment A18, 2026-10-07: on unified memory the
margin is `max(8 GiB, weights × 0.15 + 4 GiB)`; ADR 0019 §3: a discrete GPU's is the
weights × 0.10). Derived phases: cold, ready, parking and wake
equal the request; parked equals the engine's residual floor, also measured. An explicit
`resources:` phase block still overrides derivation. Reservations always use the declared
or derived request, never a sampled value (SPEC §7.3).

### 6. Extra arguments

`extra_args` is an ordered token list of long options and their values. It is accepted
only when the deployment sets `accept_extra_args: true` and the installation's policy is
not `security.extra_args: denied` (default `allowed`). Deploy-time checks refuse short
options, positional tokens that do not follow an option, reserved names and their
prefixes, duplicates, typed-field duplicates, configuration-file options, and
security-sensitive options the host has not approved (§8). mllm does not check arity or
meaning; the engine's parser does.

At launch the engine's own parser sees the complete argument set and mllm compares the
resolved reserved fields with the values it rendered; any difference is a closed
`effective_args_mismatch` failure before the engine starts serving:

- **SGLang.** `sglang_server_args.py` parses `extra_args` with the installed
  `ServerArgs` CLI parser, merges typed and extra values under the reserved ones, runs
  `resolve_once`, and revalidates only the reserved subset (today's `revalidate`, narrowed
  from `_FIXED`).
- **vLLM.** A new protected entry `runtime/vllm_entry.py` parses the argument vector with
  the installed vLLM parser, checks the reserved fields, and starts the server in-process
  with mllm's key guard as today.

### 7. Checkpoint identity

The checkpoint digest is `sha256:` over a canonical manifest: every regular file under
the model directory, sorted by relative path, with size and SHA-256. Symbolic links, and chains of up to 8 links (A5), are
followed only when every hop resolves inside the host's model store (Hugging Face snapshot
layout). The manifest also supplies weights bytes for §5.

- **Recorded at deploy.** A declared `model.content_fingerprint` is the expectation.
  Otherwise the deploy is accepted durably with the condition
  `checkpoint_digest_pending` (R12), a host holding the checkpoint computes the digest,
  and the server records it on the deployment revision. Activation waits for it.
- **Per host.** Before a host first receives an instance, its agent computes the digest
  and must match the recorded one; the result is cached with each file's stat identity
  (device, inode, size, modification and change time).
- **Re-verified at launch and wake.** The agent checks every file's stat identity against
  its cache and rehashes the small files (configuration, tokenizer, index); any change
  forces a full rehash, and a mismatch refuses the launch with the reservation released
  on evidence that nothing started. Wake is included because deep parking reloads weights
  from disk (SPEC §9.1); a checkpoint changed under a parked engine is silent model
  substitution (SPEC §10).

Remote hosts need a new `DigestCheckpoint` member action and result, a protocol
addition after W3.

### 8. Security-sensitive options (host approval)

Refused unless the installation lists the option in `security.approved_options`, and
for path values the path is inside `security.approved_paths`:

- remote or custom code: `trust_remote_code`; vLLM `--worker-cls`,
  `--worker-extension-cls`, `--logits-processors`, `--tool-parser-plugin`; SGLang
  `enable_custom_logit_processor`;
- paths: download and cache directories, a tokenizer or chat-template file outside the
  checkpoint, LoRA and draft-model paths, generation-config directories, allowed local
  media paths;
- listeners and egress: any extra port or socket, tracing endpoints, remote load formats,
  media URL fetching domains, tokens for remote hubs.

`trust_remote_code` keeps its existing host switch (`security.trust_remote_code`).
Options not on any list are ordinary. vLLM `--speculative-config` has its own rule
(Amendment A3).

### 9. What stays and what goes

| Artifact | Decision |
|---|---|
| Installation build fingerprint | Stays; recorded per host and shown per instance. |
| `sglang_source_preflight.py` | Retired (ADR 0008 amendment, owner decision 2026-09-23), with `saver_source_preflight.py`. No installation file is compared to hashes and no permission rule applies to installation files. Registration records an installation fingerprint (package version and a digest over its files) and later drift is flagged; the internals the entry depends on are probed by shape at launch (`runtime/engine_capabilities.py`). An SGLang upgrade or custom build needs neither a code change nor a new manifest. |
| `effective/sglang.rs` constants | Removed; frozen metadata carries build fingerprint and checkpoint digest instead. |
| `normalize_launch` SGLang recipe check and pins | Removed; residency-derived memory saver, CPU weight backup and weight restore stay. |
| vLLM approved-flag list | Removed; reserved and sensitive lists plus §6 replace it. |
| `sglang/args.rs` `validate_settings`, Qwen3-4B KV bound | Removed; a geometry bound is computed from the checkpoint's configuration when derivable. |
| `sglang_entry.py` `_SETTINGS`, `_RECIPE`, `_SOURCE`, `_CHECKPOINT`, `_MINIMUM_KV` | Removed; public settings are validated against the typed schema and reserved subset. |
| `sglang_server_args.py` `_FIXED` | Split into reserved (§3) and safe defaults (§4); the rest is dropped. |
| `checkpoint_manifest.py` | Removed. |
| `checkpoint_preflight.py` | Retired. The agent verifies the digest in Rust for both engines (§7), porting its descriptor-based open chain so no path component is re-resolved between check and hash; exact configuration, geometry and tensor checks go (ADR 0011). The SGLang entry stops calling it. |

## SPEC amendments (exact text)

- **§8.2**, append: "A deployment's `engine_config` carries typed common parameters per
  engine family and, only when the deployment sets `accept_extra_args: true` and host
  policy allows it, ordinary engine arguments passed through unchanged. Reserved settings
  are refused at deployment and verified again after the engine's own parser resolves
  them. Code-loading, path, listener and egress options require the host installation
  to approve them by name. A checkpoint is identified by a content digest recorded when
  the deployment is accepted and re-verified before every launch and wake (ADR 0014)."
- **§16.3**, replace the `engine_args:` block with:
  ```yaml
  engine_config:
    context_length: 65536
    memory:
      kv_cache: "8GiB"
  ```
  and append to the paragraph after the example: "`engine_config` is validated for shape;
  whether the engine supports the combination on this checkpoint is the user's
  responsibility (ADR 0011)."

## Consequences

- The four D5 models, including the NVFP4 anchor, become deployable on either engine
  without code changes; whether each engine build serves each one is found by live runs.
- A recipe that does not work fails as launch attempts and ends terminal `Failed` after
  the ADR 0011 budget; mllm no longer prevents it in advance.
- Launch time grows by stat checks on every launch and a full hash on first placement per
  host (roughly 30–60 s for a 60 GB checkpoint at 1–2 GB/s; to be measured).

## Open issues

1. **Re-verification cost.** Resolved by owner decision Q9: a full hash on first
   placement on a host and whenever any file's size, modification time or inode changes;
   every launch and wake re-checks that metadata and rehashes the small files. This
   trusts the filesystem's change time; a full rehash on every launch would be stronger
   but costs about a minute per large model.
2. **SGLang KV bytes.** SGLang sizes KV by `mem_fraction_static` and `max_total_tokens`,
   not bytes. `max_total_tokens` can be derived from configuration geometry for standard
   attention; hybrid and MLA architectures (the qwen3.8 anchor is hybrid) need an explicit
   `sglang.max_total_tokens` together with `memory.request`. `mem_fraction_static` from
   the grant on unified memory is unverified live.
3. **Time-of-check gap.** Files can change between verification and the engine's read.
   The mitigation is a model store not writable by other users; it is not closed.
4. **Parser drift.** Reserved ServerArgs field names and vLLM flag names change between
   engine versions. The launch check fails closed when a reserved name is missing, which
   makes drift visible, not silent.
5. **Sensitive-option lists are initial.** New engine versions add options; an unlisted
   dangerous option passes as ordinary until the list is updated. The launch-time reserved
   check does not cover it.
6. **Evidence.** None of this is qualified; each model and engine pair needs a live run.

## Amendment A1 — deployment timeouts (owner decision 2026-09-22, open issue 1)

A deployment may declare how long its Initialize and its wake may take. This replaces
the fixed 900 s window the CLI gave every start and stop.

```yaml
request_deadline: 30m
timeouts:
  initialize: 20m   # omitted = derived
  wake: 5m          # omitted = derived
```

- **Placement.** `timeouts` is a top-level deployment field beside `request_deadline`,
  in the ADR 0013 style for deployment-level operational settings. It is not part of
  `engine_config`: it bounds lifecycle operations and changes nothing the engine is
  given, so it is not in the recipe fingerprint. It is part of the deploy command's
  identity (normalized to milliseconds) only when declared.
- **Derivation (placeholder).** When a field is omitted, it is derived from the
  checkpoint's weights bytes (§7), counted in decimal GB and rounded up:
  Initialize = 120 s + 10 s per GB (plus a first-start allowance for vLLM and SGLang,
  amendment A7), capped at 1800 s; wake = 60 s + 5 s per GB, capped
  at 900 s. While the digest is pending (including the zero-weight placeholder a
  provisional revision is frozen with), Initialize is 900 s and wake 900 s. The
  formula is recomputed after the M16 measurements.
- **Bounds.** The store refuses any Initialize or Stop whose deadline lies beyond the
  revision's request deadline (SPEC §6). A declared timeout above the request deadline
  is therefore refused at resolution, and so is an Initialize below 30 s or a wake
  below 10 s. A derived value is lowered to the request deadline.
- **Provenance.** The effective configuration records `timeouts.initialize_ms`,
  `timeouts.wake_ms`, a `provenance` of `declared` or `derived` per field and, when
  anything is derived, the `basis` (`checkpoint_weights` or `checkpoint_digest_pending`)
  (T14). A revision frozen before this amendment has no `timeouts`; it still decodes,
  and its values are derived again from the same facts.
- **Use.** A start that names no deadline (CLI `start deployment`, `start instance`,
  `deploy model --activate`, and router activation) is given the resolved Initialize
  timeout; a stop is given 900 s lowered to the request deadline. Both are lowered to
  the smallest request deadline any host resolved the revision with, so every
  acceptance invariant holds. `--initialize-timeout <duration>` on those start
  commands wins over the deployment's value, up to the request deadline. The
  coordinator's own `initialize_timeout` becomes a 3600 s ceiling; the step deadline
  bounds each Initialize. Status reports the windows under each deployment's
  `timeouts`, and `validate config` checks the block (with `--host`, it shows the
  resolved values).
- **Not yet consumed.** No coordinator operation wakes a parked engine yet, so
  `timeouts.wake` is resolved, validated and shown but bounds nothing until one does.
  A non-provisional revision accepted while its digest was pending keeps the pending
  values until its next revision; the frozen revision is not rewritten under launches
  that may reference it.

## Amendment A2 — startup memory budget (owner decision 2026-09-23)

§5's derived cold phase is no longer the request. `engine_config.memory.startup` declares
the per-instance startup peak (at least `memory.request`; refused beside a declared
`resources:` block, whose cold phase states it). Undeclared, the derived cold phase is the
placeholder `max(request, weights × 1.6 + margin)` (the request while the weights are
unknown), with provenance `derived` under `memory.startup`, until a first run on a host
measures the peak; the store then reserves the measured peak for later starts of that
revision on that host and installation. Ready, parking and wake still equal the request. A
revision resolved before this amendment records no startup peak; it still decodes and its
cold phase stays the request. The launch plan carries the reserved peak
(`SingleLaunchPlan.startup_bytes`) so the host charges the same peak for a starting launch.
`validate config` checks the field and shows `startup` with its provenance; status shows
it per deployment (with every measurement) and per starting instance. See ADR 0015's
2026-09-23 amendment for the per-host activation gate. The placeholder factor is not a
measurement; nothing here is qualified live.

## Amendment A3 — vLLM `--speculative-config` approved key by key (owner decision 2026-09-25)

Found live in the 2026-09-25 single-box benchmark (`docs/benchmarks/2026-09-25-single-box.md`).
§8 listed `--speculative-config` among the path options. Its value is a JSON object, so no
value could lie inside `security.approved_paths`. Every vLLM speculative deployment was
refused at deploy time. The launch-time gate refuses any structured value named as a
path, so it would have been refused at launch too. The owner accepted the fix below.

The option keeps named approval: `security.approved_options` must list it. When it is
approved, its value must be a JSON object that meets three conditions:

- every key is on a closed list: `method`, `model`, `num_speculative_tokens`,
  `draft_tensor_parallel_size`, `prompt_lookup_max`, `prompt_lookup_min`,
  `draft_sample_method`, `moe_backend`;
- every value is a string, number or boolean (no nested object or list);
- the draft `model`, when named, is an absolute path inside
  `security.approved_paths`, checked lexically at deploy time and, at launch,
  through every existing symlink (as for path options).

Any other key is refused, for example a tokenizer, a revision, a quantization or a
nested draft configuration. This closes every path the value could carry. Both gates
apply the same rule: `engine_policy.rs` (`Sensitivity::SpeculativeConfig`) at deploy
time, and `runtime/extra_args_policy.py` on the parsed destination at launch. A new key
that vLLM adds needs this list amended; until then it is refused.

Evidence: `speculative_config_is_admitted_key_by_key` (mllm-config) and
`test_speculative_config_is_checked_key_by_key` (runtime). These are CPU tests only.
Live, MTP, DFlash, DFlash2, DSpark and the Gemma 4 assistant ran through this gate on
vLLM 0.29.0. That is not qualification of any recipe.

## Amendment A4 — the minimal deployment file (owner decision 2026-09-25)

A deployment document needs three fields:

```yaml
name: my-model
engine: vllm                 # the runtime profile; `runtime_profile` stays the long form
model: Qwen3-4B              # or an absolute path, ~/models/Qwen3-4B, or {hf: owner/repo[@commit]}
```

Every other field is optional and, when stated, means exactly what it meant before; a
full document resolves byte for byte as it did. Absent fields are defaulted in shared
code (`mllm_config::deployment_defaults`), the same for server deployments and
standalone (a server plus one host):

- **From the document alone**, inside the strict deployment parse, so the CLI, the
  management API, the store and the agent read the same completed document:
  `schema_version: 1`, `kind: deployment`, `routes: [<name>]`,
  `runtime_profile: <engine>`, `recipe: standard`, `recovery: reconcile`,
  `model.revision: "1"`, and `model.content_fingerprint: measured`. That value is a
  label, not a digest: mllm measures the checkpoint's digest on the host (§7) and
  records it. A stated `sha256:<64 hex>` stays an expectation the measurement must
  match (a different measurement is recorded `mismatch`).
- **Model shorthands.** `model: <path>` is a local path: relative to the host's models
  directory, or absolute. A leading `~/` is expanded by the CLI against the home of
  the user who runs it; a document that still carries one is refused.
  `model: {hf: owner/repo@<commit>}` is a pinned Hugging Face source (ADR 0008).
  Without a commit (or with a branch or tag after `@`), `mllm deploy model --file`
  pins it to the commit the reference names now, asking the Hugging Face API at
  `HF_ENDPOINT` (default `https://huggingface.co`), so the server only ever stores a
  pinned source. `mllm validate config` never contacts the network and refuses an
  unpinned reference with the way to pin it. Private repositories are pinned by hand.
- **From the host**, where the deployment becomes one host's document
  (`instances::assign_devices`, which acceptance and `validate config --host` run):
  an engine family name (`vllm`, `sglang`) that is not a profile name stands for the
  host's one profile of that family (standalone publishes its installation as
  `local`); `runtime_profile_revision` is the revision the host publishes; `devices`
  is the lowest-index GPU with the sharing the host states. On a host whose GPUs are
  device domains, acceptance resolves an undeclared deployment once per GPU and
  placement picks one (discrete GPU design §7); the default is the host's own row.
- **From the host and the checkpoint**, at resolution: `residency` is `restart_only`
  when the profile opted out of deep parking (ADR 0012), `deep` on a unified host,
  and on a discrete host `host_backed` when the weights plus the engine's host
  overhead fit what the system domain holds parked, otherwise `deep` (discrete GPU
  design §5). A deployment that states no memory and no `resources` gets
  `memory.kv_cache = min(4 GiB, managed_limit / 4)` of the domain it runs in, and its
  request derives from the weights (§5), sized for the card on a discrete host (the
  standalone template's rule). Both are named `mllm default` in the engine
  configuration's provenance (`residency`, `memory.kv_cache`), so a provisional
  revision re-resolved with the measured weights chooses them again (§7) and a
  snapshot of it decodes exactly.

`mllm validate config` prints the completed document (`document`); with `--host` it
prints the host's document and the resolved profile revision, devices, residency,
memory and provenance. SPEC §16 notes that its examples state every field and that
three are required.

Consequences: a minimal deployment is always provisional at acceptance, since its
request derives from weights not yet measured, and activation waits for the digest
(`checkpoint_digest_pending`). Tests are CPU and Fake-engine tests; nothing here
qualifies an engine recipe.

## Amendment A5: Hugging Face link chains (owner decision 2026-10-01)

Problem: recent `huggingface_hub` versions store a snapshot file as a link to a shared
blob, which can itself be a link, so a two-hop chain was refused as `unsafe_file` and the
model could not be measured.

Rule: a link chain of at most 8 hops is followed. Each hop is resolved lexically against
the directory holding the current link and opened from the store descriptor with
`O_NOFOLLOW`. Every hop must stay inside the store and the chain must end at a regular
file. A directory, an escape from the store, a loop or a ninth hop is `unsafe_file`.

Manifest identity: an entry records the first link's path and the final file's identity
(size and SHA-256), so digests recorded before this amendment are unchanged.

Gate wording: a checkpoint that cannot be read or resolved reports `could not be measured
(<reason>)`; `does not match its recorded digest` is kept for a measured digest that
differs from the recorded one.

## Amendment A6: draft model weights count with the checkpoint's (2026-10-02)

Problem: found live on 2026-10-02 with vLLM 0.30, Qwen3.8-27B NVFP4 and the DFlash2
draft model. §5 derives the memory request, the KV cache and the startup placeholder
from the checkpoint's weights. A speculative deployment also loads a draft model, and
its weights were counted nowhere: the engine was given a KV cache sized as if the
draft model took no memory, and its peak (53.0 GiB) went above its 49.2 GiB
reservation.

Rule: the weights a revision is sized with are the checkpoint's weight files plus the
draft model's: the directory named by vLLM's `--speculative-config` `model`, SGLang's
`--speculative-draft-model-path` or TensorFold's `--drafter`, in the profile's or the
deployment's arguments (the last one named wins). The draft model must already lie
inside `security.approved_paths` (§8); it is sized with the same confined stat walk as
the checkpoint, inside the approved directory that holds it. Both the embedded host
(standalone) and a remote host count it, whether sizing or measuring. The digest stays
the checkpoint's own; the draft model is not digested. MTP heads live in the checkpoint
and add nothing.

Everything §5 and amendment A2 derive from the weights follows: a derived request grows
by the draft model's weights, a derived KV cache (declared request) shrinks by them, so
the engine's explicit KV budget (`--kv-cache-memory-bytes`, SGLang's static fraction)
leaves room for the draft model, and the startup placeholder grows with them. A
deployment that declares both `memory.request` and `memory.kv_cache` states its own
budget and must leave room for the draft model itself. A host launching a revision
whose plan names the checkpoint's weights alone (recorded before this amendment)
accepts it, as it was sized then.

Live (2026-10-02, vLLM 0.30, Qwen3.8-27B NVFP4 with DFlash2, `kv_cache: 16GiB`): the
recorded weights were 25.77 GB (21.92 GB checkpoint plus 3.85 GB draft model), the
derived request 48.0 GiB and the derived cold phase 49.25 GiB. The first start peaked
at 50.46 GiB (status' measured peak), 1.2 GiB above the placeholder; the CUDA graphs
alone took 1.64 GiB against the 1.25 GiB overhead placeholder. As amendment A2
provides, the next start reserved the measured 50.46 GiB and peaked at 50.18 GiB;
steady use was 48.97 GiB against the 49.25 GiB Ready charge. Without the draft model
counted, every phase would have been 3.58 GiB smaller.

## Amendment A7: first-start allowance in the derived Initialize window (2026-10-02)

Problem: amendment A1 derives Initialize as 120 s plus 10 s per GB of weights. vLLM 0.30
warms up on a first start (torch.compile, FlashInfer autotuning, CUDA graph capture) and
caches the result: its first start of Qwen3.8-27B NVFP4 (22 GB) spent 236 s warming up
after loading, past the 340 s the formula gave, while recipes declared 900 s. Rerun on
2026-10-02 with DFlash2: warmup 235 s (41.6 s of it compilation) on the first start,
79 s on the next.

Rule: for vLLM and SGLang the derived Initialize window is the load term plus a
first-start allowance of 480 s (about twice that warmup), capped at 1800 s and lowered
to the request deadline as before. The pending value (900 s) and TensorFold's
first-build bound (ADR 0023 §4) are unchanged. A later start, with the compile cache
warm, is shorter; the longer window only delays noticing an engine that is alive but
stuck, never one that exited. A revision frozen before this amendment keeps the
window it was frozen with (it still decodes exactly).

## Amendment A8: the startup placeholder covers graphs and the load transient (owner decision 2026-10-02)

Problem: found live on 2026-10-02. A first start must never exceed what CapyCTL
reserved, and two placeholders did, both for Qwen3.8-27B NVFP4 on vLLM 0.30.

- **Graphs above the request.** With DFlash2 and a 16 GiB KV cache, the first start
  peaked at 50.46 GiB against a 49.25 GiB cold phase. Amendment A2's placeholder,
  `max(request, weights × 1.6 + margin)`, was the request (48.0 GiB). The CUDA graphs
  (1.64 GiB, the draft model's included) are captured after the KV cache is allocated,
  so they sit on top of the request, beyond the 1.25 GiB context and graph charge
  (ADR 0019).
- **Load transient above 1.6 × weights.** With the default 4 GiB KV cache the load term
  was the larger one, and loading dropped MemAvailable further. Without a draft model
  (20.42 GiB of weights) the peak was 47.86 GiB against 41.92 GiB, and 50.49 GiB
  (2.08 × weights plus 8 GiB) on a rerun. With DFlash2 (24.0 GiB) it was 49.12 GiB
  against 47.65 GiB.

Rule:

- For vLLM and SGLang the derived placeholder startup is
  `max(request + graphs, weights × 2.25 + margin)`.
- `graphs` is a first-start graph allowance of 1.25 GiB per model whose graphs the
  engine captures: the checkpoint, plus the draft model when the arguments name one
  (amendment A6's options).
- TensorFold declares its resources and is unchanged.
- The cold phase is that startup plus the CUDA context and graph charge, as before;
  Ready, parking and wake are unchanged.
- The allowance is recorded as `startup_graphs_bytes` beside `startup_bytes`, so a
  snapshot re-derives it. A revision frozen before this amendment records none and
  re-derives exactly as it was (no allowance, factor 1.6).
- A declared `memory.startup`, a declared `resources:` block and a device request
  (discrete GPU design §3) carry no allowance.
- As before, the first measured peak replaces the placeholder for later starts of the
  revision on that host and installation.
- Both terms are placeholders, not measurements.
- Owner decision 2026-10-02: new revisions use the 2.25 factor; revisions frozen
  before this amendment keep 1.6.

## Amendment A9: the fitted context counts the draft model's KV (2026-10-02)

Problem: found live on 2026-10-02. With no memory stated, the Qwen3.8-27B NVFP4 and
DFlash2 deployment got the default 4 GiB KV cache and a context fitted to 32752 tokens
from the checkpoint's layers alone, and vLLM 0.30 refused it ("4.2 GiB KV cache is
needed, which is larger than the available KV cache memory (3.98 GiB)"). The draft
model's KV layers share the engine's pool: vLLM groups them with the checkpoint's, and
SGLang adds the draft pool's bytes per token to the target's.

Rule: when the arguments name a draft model (amendment A6's options) on vLLM or SGLang,
the fit (§5, owner decision 2026-09-25) reads the draft model's `config.json` where the
checkpoint is read, counts its layers the same conservative way, and adds its KV per token
to the checkpoint's, with the deployment's KV dtype for both. A draft model whose
configuration cannot be read falls back to 4096 tokens with the reason. A declared
`context_length` always wins; the fit warns about a declared one only when both shapes
are exact. Status names the draft model in the fit's reason.

## Amendment A10: vLLM sequences and hybrid checkpoints (owner decision 2026-10-02)

Problem: found live on 2026-10-02 after amendment A9. On a hybrid checkpoint (attention
beside gated-delta-net layers) vLLM keeps attention KV and recurrent state in one pool of
uniform pages. It needs one state block per sequence (`max_num_seqs`, 256 by default) and,
per request, 2 + speculative state blocks per recurrent layer group. With the default
4 GiB KV cache, Qwen3.8-27B NVFP4 on vLLM 0.30 refused to start: "max_num_seqs (256)
exceeds available Mamba cache blocks", 83 blocks without DFlash2 and 254 with it. With
DFlash2 it also held at most 26368 tokens, where the per-token fit gave 32752 (30384 with
the draft KV of A9).

Rule:

- vLLM is started with `--max-num-seqs` equal to CapyCTL's per-deployment in-flight
  bound (32, `capyctl_domain::launch::MAX_REQUESTS_PER_DEPLOYMENT`, the same constant
  the router enforces), unless the deployment sets `max_concurrent_requests` or the
  installation's host-fixed arguments set `--max-num-seqs`.
- For a gated-delta-net hybrid on vLLM, the fit follows vLLM's layout (vLLM 0.29 and
  0.30, `_get_kv_cache_groups_uniform_page_size`), read from the configuration:
  - the attention block is the recurrent state's size in attention pages, in 16-token
    steps (1568 tokens for this model, 1648 with 7 speculative tokens);
  - the group size is the smallest layer kind's count, or the largest when it is under
    1.5 times the smallest;
  - a block is one page of every layer of a group.
- The grant must hold one block per sequence plus two left unused. When it does not, the
  fit falls back with a reason naming the KV cache those sequences need.
- The context is then the largest whole number of blocks that leaves each recurrent
  group 2 + 2 × (speculative tokens + 1) state blocks. A sliding-window draft layer is
  counted as holding the whole context.
- Any other shape keeps the per-token fit.
- At 4 GiB this fits 117600 tokens without DFlash2 and 23072 with it. Live: both started,
  answered, and stayed inside their reservations (amendment A8).

SGLang is unchanged. SGLang 0.5.20 sizes its recurrent-state pool from its memory budget
and then caps its running requests to what that pool holds, so a `--max-running-requests`
default would not change what it can hold. Live at the default 4 GiB KV cache:

- Without DFlash2 it started, with its running requests capped at 1.
- With DFlash2 it refused to start ("Not enough GPU memory for hybrid (mamba/linear-attention)
  state cache": 2.30 GB left, 146.81 MB of state per request, kept for every draft token).

A hybrid SGLang deployment with a draft model declares `memory.kv_cache` (16 GiB works).

## Amendment A11: a checkpoint outside the model store (2026-10-03)

Problem: found live on 2026-10-03. The guides name an absolute path as a model, and
resolution accepts one, but §7 measured a checkpoint only inside the host's model store.
An absolute path to a Hugging Face cache snapshot got the digest diagnostic `invalid_root`;
`start --wait` then waited out its whole Initialize window and the status table showed no
error. The launch check refused the path too.

Rule:

- A local model named by a path outside the model store is measured inside its own root:
  the hub directory of a Hugging Face cache snapshot (`<hub>/models--<org>--<name>/snapshots/<commit>`,
  whose files link to the repository's blobs, and the large ones on to the hub's shared
  blobs), otherwise its parent directory. Links follow the A5 chain rules inside that root.
  A root other users may write is refused `invalid_root` (open issue 3: the time-of-check
  mitigation is a directory other users cannot write). The launch accepts such a local
  path; a downloaded source stays inside the sources store, and a draft model inside its
  approved root (A6).
- `start --wait` and `deploy --activate --wait` end at once, nothing started, on a digest
  diagnostic that does not clear by itself (`invalid_root`, `unsafe_file`, `too_large`,
  `unauthorized`, `not_materializable`), saying what it means; `status deployment` shows it
  under the table.

## Note on §4: SGLang CUDA graphs while parking (2026-10-03)

The `cuda_graphs: false` default while the memory saver is on came from the first SGLang
recipe (docs/plans/2026-09-12-f2b-sglang-adapter.md §2: "disable prefill/decode CUDA graphs
for the first recipe"), not from a failure. Measured live on 2026-10-03 with SGLang 0.5.21
and FrogNano-4B-2609 on a 16 GB laptop GPU, `deep` residency, no memory stated: 34.7 to
36.1 tokens/s decoding with the default and 61.1 with `cuda_graphs: true`; with graphs on,
start, park, wake (10 s to the first answer) and decoding after the wake all worked. The
parked engine kept 1.57 GiB of the card with graphs on and 0.88 GiB without, above the
1 GiB parked device residue placeholder (ADR 0019 §3), because SGLang's park does not
release graph memory. The default is unchanged: turning it on needs a parked residue that
covers the graphs, recorded per revision so frozen revisions re-derive unchanged. Until
then a deployment that wants the speed states `cuda_graphs: true`. Amendment A13 records the
residue and turns the default on.

## Amendment A12: kernel builds are not part of the startup peak (owner decision 2026-10-02)

Problem: found live on 2026-10-02 while verifying SGLang 0.5.21 on a GB10 (unified
memory). A first start with an empty JIT cache built FlashInfer kernels for about
9 minutes (`MAX_JOBS` 14) and recorded a measured startup peak of 111 GiB, where the
same deployment normally peaks at about 45 GiB. The compilers' memory comes from the
pool the peak is measured in, so the measurement was the build's. Peaks merge with
`MAX` (amendment A2), so every later start of that deployment was refused
`capacity_blocked`. Starting the other SGLang environment rebuilt the kernels, because
the shared JIT cache's build files name the environment's path, and recorded 108 GiB.
vLLM, which builds FlashInfer kernels, can do the same. TensorFold builds its CUDA
extensions on its first start (ADR 0023 §4), but a TensorFold deployment declares its
`resources`, so no peak is measured for it.

Decision (owner, option A): the startup peak records the engine's own memory, not the
memory of a kernel build.

- **Where builds happen.** The owner's option A was phrased as "start recording when
  the engine begins loading weights". On the engines CapyCTL runs, that point does not
  separate builds from loading. SGLang and FlashInfer build each kernel the first time
  it is used, which is after weight loading has begun (SGLang's KV cache, rotary and
  speculative sampling kernels, FlashInfer's attention and GEMM modules). TensorFold
  builds at its first start or request, and vLLM builds FlashInfer kernels during
  warmup. A log line such
  as SGLang's `Load weight begin` would still count the builds, and every engine
  version words it differently.
- **Signal.** Every one of these builds runs as child processes of the engine, in the
  process group CapyCTL launched it in: `ninja` with `nvcc`, `cicc`, `ptxas`, `c++` or
  `cc1plus` under it. The signal is the same for every engine: a compiler in the
  engine's process group. While an Initialize runs, its host checks the group every
  500 ms (`capyctl-launchers` `group_building`, which reads `/proc/<pid>/stat`). It
  reports each span with a compiler as a kernel build, in the host's clock, with the
  readiness result (`EffectObservation.kernel_builds`; `MemberExecutionResult` field
  15, at most 64 spans).
  - A span starts at the last check that saw no compiler and ends at the first check
    that sees none again, so it brackets the build.
  - `ninja` runs for the whole build, so the short compiler steps between two checks
    are covered.
- **Rule.** The coordinator keeps the availability samples of an Initialize and
  measures the peak from the samples outside every reported build. Samples before
  and after a build count as before. A start whose every sample fell inside a build
  records no peak, so the next start keeps the placeholder (A8) and measures then. A
  measurement still merges with `MAX`. If the engine's own peak happened during a
  build and was left out, the next start, which builds nothing, measures it and
  raises the stored peak.
- **Fallback.** A build this signal cannot see is still counted, as before this
  amendment. That covers compilation inside the engine process (Triton, NVRTC,
  torch.compile in process), a build shorter than one check between two checks, a
  build whose compiler leaves the engine's process group, a launcher that cannot read
  `/proc`, and an older host, which reports no builds. In those cases an inflated peak
  is cleared by deleting and redeploying the deployment. A reset command (option C)
  was not chosen.
- **Stored peaks.** A peak recorded before this amendment is not changed: the store
  cannot tell which of them came from a start that built kernels. A deployment that
  is now `capacity_blocked` because of one is deleted and redeployed once (release
  notes). After that, a start that builds records no build memory, so nothing new
  needs healing.

Nothing here changes admission, the placeholder or a declared peak. Only the
measurement changes.

Live (2026-10-03, GB10, Qwen3.8-27B NVFP4 with DFlash2 on SGLang): a first start that
rebuilt the JIT kernels for about 6 minutes recorded 106.5 GiB without this amendment, and
the next start was refused `capacity_blocked`. With it, a first start that rebuilt the
same kernels (availability fell to 1.8 GiB during the build) recorded 44.8 GiB, and the
next start was ready in 177 s.

## Amendment A13: the parked charge is measured; SGLang CUDA graphs stay on (owner decision 2026-10-03)

Problem: the parked phase charged a fixed placeholder, 1 GiB of the card on a discrete GPU
(ADR 0019 §3) and 2 GiB of the pool on unified memory (§5). SGLang's park does not release
its CUDA graphs, so with graphs on a parked engine held more than the placeholder (1.57 GiB
on a 16 GB card, note on §4), and CapyCTL kept the graphs off beside the memory saver,
costing about 40 % of the decoding speed.

Rule:

- When a park completes, the coordinator samples the host. The memory the parked processes
  hold (matched by the process identities the store recorded, as for resident floors, ADR
  0007) is recorded per revision, host, engine installation and memory domain, the largest
  kept, like the startup peak (A2). Only a sample taken after the park counts. Only the
  domains that hold the engine's device memory are measured: a `device` domain (GPU bytes)
  or a `unified` pool (GPU bytes and anonymous pages). The host RAM charged on a discrete
  host's system domain keeps its placeholder.
- A park of that revision on that host and installation is charged the measured residue,
  never below the placeholder and never above the Ready charge on that domain. The host
  re-checks co-residence with the revision's own parked phase (SPEC §3.1), so the
  controller never charges less than the host does. Parked owners of the revision are moved
  to the new charge in the transaction that records it.
- A deployment that declares `resources:` keeps its declared parked phase; nothing is
  measured for a restart-only one.
- Status shows `parked`: the charge on the measured domains, `placeholder` or `measured`,
  and every residue recorded.
- SGLang's CUDA graphs are no longer turned off beside the memory saver: `cuda_graphs` is
  left to SGLang (on) unless the deployment states it. `cuda_graphs: false` still turns
  them off. A revision frozen with the old default (`cuda_graphs: false`, provenance
  `capyctl default`) re-resolves with it unchanged.
- Until the first park of a revision is measured, its first park is charged the
  placeholder. A start admitted beside it on that charge is still checked against the
  card's observed free memory at launch, so an undercharge refuses or waits rather than
  overcommitting the card; the measurement follows the park within one sample.

Found live 2026-10-03 on a 16 GB laptop GPU with SGLang 0.5.21 and FrogNano-4B-2609, no
memory stated, `deep` residency: graphs on by default (captured at start), 62 tokens/s;
the park left 1564 MiB on the card and the ledger charged 1.53 GiB (status `measured`); a
wake on request answered in 13 s and decoded at 62 tokens/s again; a vLLM deployment of
11.5 GiB started beside the parked engine (14.28 GiB charged on the card's 14.71 GiB); one
of 12.25 GiB, which the 1 GiB placeholder would have admitted beside it, reclaimed the
parked engine instead (15.03 GiB with the measured residue).

Found live 2026-10-03 on a GB10 (unified memory) with SGLang 0.5.21: Qwen3-4B, nothing
stated, graphs captured at start, 22 tokens/s at one stream; its park was measured at
6.30 GiB (3.06 GiB of GPU memory and 3.2 GiB of anonymous pages; MemAvailable dropped by the
same amount), against the 2 GiB unified placeholder, so the placeholder undercharged a
parked engine on that host too. Qwen3.8-27B (NVFP4, DFlash draft, request 48 GiB) then
started beside the parked engine on the measured charge.

Recorded with it: the 27B SGLang deployment with CUDA graphs on stops a few minutes after
Ready, with or without requests (the "exits at 2 streams" of the 2026-10-03 three-engine
benchmark, where it ran `restart_only`). Not a memory or graph failure: with graphs on, the
scheduler starts a torch inductor compile-worker pool (21 processes) before Ready; the
launch records them in its process group, the pool's workers exit when idle, and the
embedded exit watcher (`engine_exit.rs`) reads any recorded member gone as the engine
exiting and stops it. With graphs off only the pool's parent is recorded and the engine
stays up. Graphs gave that deployment almost nothing (21.3 against 20.9 tokens/s at one
stream, 39.4 against 38.1 at two). The exit watcher has since stopped reading a helper's exit
as the engine's, so graphs stay on for such a deployment too.
Checked live after that fix (GB10, request 55 GiB, KV cache 16 GiB, two concurrent requests,
graphs on by default): the compile workers exited (23 processes down to 3) and the engine
stayed ready through 10 idle minutes, then served 21.3 tokens/s at one stream and 39.4 at
two. Its park was refused `the engine is not quiescent` with graphs on and with them off
alike, so that refusal is not about graphs; Qwen3-4B on the same build parked and was
measured at 6.30 GiB again. Closed by amendment A15: the refusal came from the saver
observation, not from the engine's gauges, and a speculative SGLang deployment no longer
parks.

## Amendment A14: `memory.kv_cache` is SGLang's KV pool (owner decision 2026-10-03)

Problem: found live on 2026-10-03 with SGLang 0.5.21, Qwen3.8-27B NVFP4, DFlash2 (8 draft
tokens), fp8 KV, `memory: {request: 48GiB, kv_cache: 16GiB}` and
`max_concurrent_requests: 8`. §5 gave SGLang a static pool (`--mem-fraction-static`) of the
request less the margin, and the KV cache only bounded it from below. SGLang loaded the
weights (21.2 GB, and 3.3 GB of draft model) and split what was left between the hybrid
model's recurrent-state pool and the KV pool, about 0.9 to 1. The KV pool held 211k tokens
where vLLM, given the same 16 GiB, held 322k. The state pool held 14 slots at 5 per request,
so SGLang capped the running requests at 2 ("max_running_requests is capped to 2 by the
mamba state cache").

Rule (vLLM is unchanged; it is already given the KV cache in bytes):

- The KV pool is `memory.kv_cache` divided by SGLang's KV bytes per token, passed as
  `--max-total-tokens`. The bytes per token are the KV dtype (else the deployment's dtype,
  else the checkpoint's) times key and value heads for each layer that keeps KV. A
  gated-delta-net hybrid keeps KV for its full-attention layers only. A draft model's layers
  are added in full, in the same KV dtype or `--speculative-draft-kv-cache-dtype` (amendment
  A9; SGLang's `dflash_draft_cell_size_per_token`). The fitted context (§5) of such a hybrid
  on SGLang counts the same layers.
- On a gated-delta-net hybrid, the recurrent-state pool is passed as
  `--max-mamba-cache-size`: 5 slots per running request, SGLang 0.5.20 and 0.5.21's most
  (3, plus 2 with the radix cache's extra buffer and overlap scheduling, their defaults).
  A slot is one request's state: per linear-attention layer, a bfloat16 convolution state
  of `linear_conv_kernel_dim - 1` positions and a temporal state in `mamba_ssm_dtype`
  (float32 by default, or `--mamba-ssm-dtype`).
- The running requests are the deployment's `max_concurrent_requests`. Undeclared, they are
  the most, up to CapyCTL's in-flight bound (32, `MAX_REQUESTS_PER_DEPLOYMENT`), whose state
  fits, passed as `--max-running-requests`. (Since 2026-10-05, up to 8: see the note on
  amendment A16.)
- The static pool rendered is the weights (with the draft model's, amendment A6), the KV
  cache, the state and 2 GiB of SGLang's own allocations (CUDA context, workspaces, load
  buffers), never less than the request less the margin nor more than the request; what it
  takes beyond the request less the margin comes out of the margin. Found live on
  2026-10-03: a static pool of exactly weights, KV cache and state held 356793 of the
  399457 KV tokens passed, 1.7 GiB short. (Since 2026-10-07, 3 GiB, on every unified
  launch: see the note on amendment A14, SGLang's static pool on unified memory.) A
  discrete device keeps its static pool. The
  state must fit the request less the margin, the weights and the KV cache. The state is
  `(slots + 1) × slot`, plus `(running + 1) × draft tokens × slot` of intermediate states
  with speculative decoding (`--speculative-num-draft-tokens`), as SGLang reserves them.
  With `--enable-linear-replayssm-spec` (SGLang 0.5.20 and 0.5.21) there are none:
  `(running + 1)` ReplaySSM rings and speculative conv windows take their place
  (2026-10-14).
- The weights are the revision's recorded weights. A revision that declares both its
  request and its KV cache records none (it is not re-resolved with the measurement), so
  the launch sums the weight files it reads: the checkpoint's and the draft model's
  (found live 2026-10-03).
- With an explicit `memory.request`, sizing is strict. When a declared
  `max_concurrent_requests` does not fit, or one running request does not, the launch is
  refused before anything starts. The refusal names the state's bytes and the memory
  request that would hold it. Where the checkpoint is read locally, the status JSON
  carries the same text as the context's `warning`.
- With a derived request (owner decision 2026-10-03), CapyCTL fits what it can. A derived
  request holds the weights, the KV cache and the margin, and nothing for the state, so on
  unified memory the state may take up to half of the margin; the other half stays for
  SGLang's runtime outside its static pool. The static pool grows by what the state takes.
  The running requests are the most, up to the declared count (or 8, note on A16), that fit, and the
  launch is refused only when one request does not fit. A discrete device lends nothing
  from its margin.
- On a discrete device (found live 2026-10-04, FrogNano-4B BF16 on a 16 GB laptop GPU), a
  derived request is the weights x 1.10 plus the KV cache, its static pool exactly the
  weights and the KV cache, and its margin lends nothing, so every hybrid deployment that
  stated no memory was refused for one running request. CapyCTL chose that KV cache as
  well, so the state takes up to half of it: the running requests are the most, up to the
  declared count (or 8, note on A16), whose state fits half the KV cache, the KV pool
  (`--max-total-tokens`) is the KV cache less that state, and the fitted context is held to
  that pool. FrogNano-4B there runs 7 requests at 63920 tokens of context (it fitted 120512
  and was refused). The launch is refused only when one request's state exceeds half the KV
  cache. A declared `max_total_tokens` keeps its pool and lends nothing. Open: SGLang's own
  allocations inside a discrete static pool are not modelled (it keeps its static pool), so
  that start held 42741 of the 63935 KV tokens passed and answered a longer input with a
  400 naming the limit. Closed by the note on amendment A14 below.
- `status` sizes a deployment on a device domain as the launch does, before a card total is
  observed, so its warning and a refused start name the same memory request.
- When the state holds fewer running requests than the declared count (or the router's 32),
  `status deployment` says "Running limited to N requests by the state cache", and the
  status JSON carries `context.running_limit` (standalone; a remote host decides at launch).
- Arguments that size the state pool themselves (`--max-mamba-cache-size`,
  `--mamba-full-memory-ratio`, in the deployment's or the installation's arguments) win:
  CapyCTL then passes neither the state pool nor the running requests, and still passes
  the KV pool. A declared `max_total_tokens` is the deployment's own KV pool.
- What this does not model is left to SGLang's own sizing, as before, with the reason: a
  sliding-window or latent-attention checkpoint, another hybrid kind, an unreadable
  configuration, an unknown KV dtype, speculative decoding with no draft-token count. When
  the weights are unknown, only a declared count's state is passed.
- Dense models keep their memory request; only `--max-total-tokens` is new for them.

Consequence: an explicit memory request for a hybrid deployment has to hold its state. The
recipe above needs about 16.2 GiB more for 8 running requests with DFlash2 (113 slots of
146.81 MiB). Without a stated request, Qwen3.8-27B at the default 4 GiB KV cache runs 5
requests (it ran 1 before), and with DFlash2 at that default it runs 1 (it was
refused before). Amendment A10's note that SGLang sizes its state itself no longer applies.

Follow-up: a derived request should include the state for its running requests. That needs
the state's bytes as a checkpoint fact beside the weights (measured by the host that reads
the checkpoint, sent with the measurement, recorded with the revision), since resolution
reads no checkpoint file. Until then the margin lends it. Closed by amendment A16.

## Note on amendment A14: SGLang's fraction on a discrete GPU (2026-10-04)

Problem: the open item of amendment A14. On a 16 GB laptop GPU, FrogNano-4B BF16 with no
memory stated showed a context of 63920 tokens, but SGLang 0.5.21 held 42778 KV tokens of
the 63935 passed and refused any input over 42772 tokens. With `memory.kv_cache: 2GiB` it
held 44328 of 65536. The gap was the same, about 0.65 GiB, at both sizes.

Cause, read in SGLang 0.5.21 (`KVCacheConfigurator._profile_available_bytes`): SGLang sizes
its pools from `mem_fraction_static` times the GPU memory free when its scheduler starts
(after its own CUDA context; the driver's reserve and other processes' memory are not in
it), less what is already allocated (the weights) and a multimodal reservation
(`SGLANG_VLM_CACHE_SIZE_MB`, 100 MiB, for a multimodal checkpoint such as Qwen3.5's). CapyCTL
renders the fraction against the card's total (ADR 0019). Measured: the card totals 15.99
GiB, SGLang's baseline was 15.24 GiB, so a fraction of 0.7727 gave its pools
0.7727 × 0.75 GiB less than the static pool, plus the 100 MiB. CUDA graphs, the sampler and
the chunked-prefill activations are not part of it: they are allocated after the pools,
outside the static fraction.

Rule: on a discrete GPU, when CapyCTL fixes SGLang's pools (the KV pool in tokens, and on a
hybrid model the state pool in slots, by CapyCTL or `--max-mamba-cache-size`), the
fraction is rendered from the static pool plus 1 GiB (`DISCRETE_BASELINE_ALLOWANCE_BYTES`,
the closed memory object's `static_allowance_bytes`), never above 0.9999 of the card. SGLang
allocates only the pools it is told, so the allowance lets its profile reach them and takes
nothing more. The status context and the KV pool are unchanged. Unified memory keeps its
static pool with SGLang's own allocations (amendment A14), a pool left to SGLang's sizing
(an unmodelled shape, a state pool sized by `--mamba-full-memory-ratio`) gets no allowance,
and so does vLLM.

Live (2026-10-04, the same laptop, SGLang 0.5.21, FrogNano-4B BF16, nothing stated): the
fraction rose from 0.7727 to 0.8352, SGLang held all 63935 KV tokens passed
(`max_total_num_tokens=63935`), status showed a context of 63920 and 7 running requests, a
63820-token prompt (the context less 100) and a 63910-token one were answered, and the card
held 14478 MiB, inside the 14.5 GiB CapyCTL charged. SGLang's longest input is the context
less 6 (`max_req_input_len`).

Not covered in full: other processes' memory on the card when SGLang starts (a parked
engine's residue, for one) is outside its baseline too. The allowance covers the fraction
of about 1 GiB in all; beyond that SGLang's KV pool is short again by the fraction of the
rest, as before this note.

## Note on amendment A14: SGLang's static pool on unified memory (owner decision 2026-10-07)

Problem: found in the catalog runs on GB10 with SGLang 0.5.21 (2026-10-07). With a KV cache
of 2 GiB or less, SGLang refused to start: "Loaded weights leave no GPU memory for the KV
cache under --mem-fraction-static=…". Every failing start was one whose pools CapyCTL left
to SGLang: a sliding-window model (gpt-oss-20b, Gemma 4 26B-A4B) or a hybrid whose arguments
set `--max-mamba-cache-size` (Qwen3.6-35B-A3B with 8 slots, at 1536 MiB and at 2 GiB, cuda
graphs on and off). Those launches rendered the static pool of §5, the request less the
margin, which for a derived request is exactly the weights on disk and the KV cache; the 2
GiB above was added only when CapyCTL sized the pools. The same Qwen3.6 deployment without
the argument (CapyCTL sizing 20 slots, plus the 2 GiB) started at 1536 MiB.

Cause, read in SGLang 0.5.21 (`KVCacheConfigurator._profile_available_bytes`): the pools
get `mem_fraction_static` times SGLang's baseline (its free memory after its own start; on
an integrated GPU, `MemAvailable`) less everything allocated since that baseline, the
recurrent state the arguments fix (`_handle_max_mamba_cache`) and the multimodal cache;
when that is not positive, the start fails. What it allocates since the baseline besides
the weights on disk does not depend on who sizes the pools: the weights as loaded (padded or
repacked), the CPU-side memory its process takes while loading (on unified memory it lowers
`MemAvailable` too), and workspaces. With post-capture KV sizing off (SGLang's default),
CUDA graphs come after the pools, outside the fraction. Measured on GB10 (in SGLang's GiB):
Qwen3.8-27B NVFP4 1.7 GiB; Qwen3.6-35B-A3B NVFP4 2.2 GiB (with 2 GiB it held 141100 of
157286 KV tokens); Gemma 4 26B-A4B NVFP4 about 2.9 GiB (a 24 GiB static pool held 3.6 GiB
of KV beside 17.5 GiB of weights on disk); gpt-oss-20b MXFP4 about 5.4 GiB (SGLang loads
12.85 GiB of checkpoint as 17.08 GiB, and as 20.79 GiB with the memory saver).

Rule (unified memory; a discrete device keeps the note above):

- Every launch whose weights are known renders a static pool of the weights, the KV cache,
  the state and 3 GiB (`STATIC_OVERHEAD_BYTES`), whether CapyCTL sized the pools or left
  them to SGLang. It is never less than the request less the margin nor more than the
  request, and what it takes beyond the request less the margin comes out of the margin.
  3 GiB is the smallest whole GiB above the NVFP4 measurements.
- The state is the one CapyCTL sized, or, when the arguments fix it on a gated-delta-net
  hybrid (`--max-mamba-cache-size N`), the `N + 1` slots SGLang reserves, plus with
  speculative decoding `(running + 1) × draft tokens` intermediate states, the running
  requests being the deployment's count, at most `N` (with
  `--enable-linear-replayssm-spec`, `(running + 1)` ReplaySSM rings and conv windows
  instead, for the deployment's count). A state SGLang sizes itself
  (`--mamba-full-memory-ratio`, another hybrid kind) is not counted.
- An EAGLE draft from a gated-delta-net hybrid's own MTP head (`EAGLE`, `EAGLE3` or
  `NEXTN` without `--speculative-draft-model-path`; found live 2026-10-14 with
  Qwen3.8-27B NVFP4, SGLang 0.5.21) adds two things SGLang 0.5.20 and 0.5.21 do not count
  for it. Its worker loads its own embedding and LM head (in the model dtype) before the
  target's profile, which charges them against the static pool, and frees them only once
  the target's pool exists: the static pool holds them. Its KV pool, one full-attention
  layer for the target's token count, is allocated after the profile: like a draft
  model's KV layers (amendment A9), it shares the KV cache, so the tokens passed are the
  KV cache over the target's and that layer's bytes per token. The MTP layer itself is in
  the measured weights.
- Owner decision 2026-10-14 (uncertainty retains accounting): a stated memory request
  whose static pool (the request less the margin of its family, unified or discrete)
  cannot hold the weights (with an MTP draft's tables), the KV cache, the state the
  arguments fix with `--max-mamba-cache-size` and, on unified memory, the 3 GiB is refused
  before the launch, as an unfitting CapyCTL-sized state is: status warns and the start
  is refused, naming the components and the smallest whole-GiB request that holds them.
  The margin is no longer taken for it. A derived request still takes what it lacks from
  its margin.

Consequence: on a pool left to SGLang (a sliding-window model), SGLang's KV pool now gets
about the KV cache the deployment states, where it got that less SGLang's own allocations;
a deployment that states only its request (the Gemma 4 and gpt-oss-20b recipes) gets a
larger KV pool and a larger footprint, inside the request. Not covered: gpt-oss-20b's MXFP4
load takes about 2.4 GiB more than the 3 GiB (5.4 GiB with the memory saver), which no
checkpoint fact predicts; its deployments state a request that holds it. A pool CapyCTL
fixes in tokens and slots allocates no more than it is told, so the extra fraction costs a
model that needs less nothing but margin.

## Amendment A15: SGLang does not park a speculative deployment (owner decision 2026-10-03)

Problem: the open issue of amendment A13. Qwen3.8-27B (NVFP4, DFlash2) on SGLang 0.5.21 was
refused every park with `the engine is not quiescent` while SGLang's running and waiting
gauges read 0. The embedded check before a park needs both the gauges at zero and an
enrolled memory saver that is real and fully mapped, and reports either failing as not
quiescent. The saver half failed: the scheduler observation reads only the single-rank
topology the recipe renders, and that topology has no speculative algorithm, so the
DFlash2 scheduler failed the check when it enrolled. The enrollment then stopped without a
word, no record was written, and the host had no saver evidence. Qwen3-4B, with no draft,
enrolled and parked.

The topology check is right to refuse it. Read in SGLang 0.5.21's source: a park pauses the
draft model's weights with the target's (the same `weights` region), and a `deep` wake
sends `update_weights_from_disk` with the target's checkpoint to every weight runner, the
draft's included, so the draft would wake without its weights. The draft's host-RAM backup
(`--enable-draft-weights-cpu-backup`) is not part of the recipe either.

Rule:

- An SGLang deployment whose arguments (the installation's or the deployment's
  `extra_args`) name `--speculative-algorithm` defaults to `restart_only`, as TensorFold
  does (ADR 0023 §6). The default is named in the provenance, so an existing revision
  re-resolves to it.
- Such a deployment that states `deep` or `host_backed` is refused when it is resolved, as
  an invalid configuration (`unsupported combination at residency`) whose message gives
  the reason and `restart_only` as the way out.
- vLLM's speculative deployments are unchanged.
- An enrollment that stops part way writes one line to the engine's log,
  `capyctl_saver_enrollment_refused`, with a fixed stage word (`arguments`, `library`,
  `install`, `listen`, `record`), the exception's class name and a binding error's closed
  code (`topology` here), never its message, a path or a credential. A launch outside an
  observation scope, or without the memory saver, logs nothing.

Evidence: `crates/capyctl-config/tests/sglang_speculative_residency.rs` and
`test_a_refused_enrollment_names_its_stage` (runtime).

Live (2026-10-03, GB10, SGLang 0.5.21, Qwen3.8-27B NVFP4 with DFlash2, request 55 GiB, KV
cache 16 GiB, two running requests):

- Before: the deployment resolved `deep` and started with the memory saver on and
  `speculative_algorithm` `DFLASH`. The host's observation directory stayed empty. Both
  gauges read 0.0, and the park was refused with the host log line
  `saver_observation_unavailable` / `record_unreadable`.
- Started with this change's runtime, the engine log carried
  `capyctl_saver_enrollment_refused` with stage `install`, error `BridgeError` and code
  `topology`.
- After: the same file resolved `restart_only` (memory saver off, no refusal line), served
  requests, and stopped and started again (258 s to ready). A park request is answered
  `unsupported_capability`, as for any `restart_only` deployment. The same file with
  `residency: deep` was refused at deploy with the reason.

Follow-up: parking a speculative SGLang deployment. It needs the topology check to admit the
speculative algorithm, a wake that restores the draft's weights (its own path on a disk
reload, or the draft's host-RAM backup), and a live check that drafts are still accepted
after a wake. SGLang 0.5.20 also could not reload ModelOpt (NVFP4) weights from disk (ADR
0019 §5), so for this checkpoint the wake has to be proven on the installed build.
Amendment A17 takes this up: the park keeps the weights resident and reloads nothing, and
the default and the refusal of `deep` above no longer apply.

## Amendment A16: a derived SGLang request holds the hybrid state (2026-10-04)

Problem: the follow-up of amendment A14. A request CapyCTL derived held the weights, the KV
cache and the margin, and nothing for a hybrid model's recurrent state, so on unified memory
the state borrowed up to half of the margin and on a discrete GPU up to half of the KV
cache. Qwen3.8-27B at the default 4 GiB KV cache ran 5 requests on a host with room for
all 32.

Rule:

- The state of one request slot is a checkpoint fact, like the weights. The host that
  measures the checkpoint reads it from `config.json` with the launch's arguments
  (`--mamba-ssm-dtype`), as amendment A14 sizes a slot, and sends it with the digest
  (`CheckpointDigestEvidence.state_slot_bytes`). Only an SGLang deployment of a
  gated-delta-net hybrid has one.
- The server records it with the digest (`checkpoint_digests.state_slot_bytes`, schema
  v40) and re-resolves a provisional revision with it and the weights. The revision
  records it (`memory.state_slot_bytes`), and every launch carries it
  (`SingleLaunchPlan.checkpoint_state_slot_bytes`, capability `checkpoint_state_slot`),
  so the host resolves the same request. The host refuses a launch whose state slot is
  not the one it reads, as it refuses other weights.
- A derived request then holds the state of its running requests: the declared
  `max_concurrent_requests`, else 8 (the note below; first CapyCTL's in-flight bound, 32),
  lowered to the most whose
  request still fits the memory domain beside the engine's CUDA context (and, on unified
  memory, the first-start graph allowance). The state is amendment A14's: `(5 × running +
  1)` slots, plus `(running + 1) × draft tokens` with speculative decoding. On unified
  memory the request is weights + KV cache + margin + state; on a discrete GPU it is
  (weights + state) × 1.10 + KV cache, so the static pool holds the state. The revision
  records the state it holds (`memory.state_bytes`).
- A request that holds its state lends nothing more: no margin, no KV cache. The KV pool is
  the whole KV cache and the running requests are those the state was sized for;
  `status deployment` says "Running limited to N requests by the state cache" when they
  are fewer than the bound.
- Nothing is reserved, and amendment A14 applies unchanged, when the request is declared
  (explicit requests stay strict), when `resources:` are declared, when the arguments size
  the state pool (`--max-mamba-cache-size`, `--mamba-full-memory-ratio`), with speculative
  decoding and no draft-token count, when not even one running request fits the domain,
  and for a revision without the fact: one measured before this amendment, or by an older
  host. A host recorded with the fact that later reports none (an older host) is not a
  mismatch; one that reports another is.

Consequence: Qwen3.8-27B NVFP4 (153944064 bytes a slot) at the default 4 GiB KV cache now
asked for about 23 GiB more and ran 32 requests where the host held them; with DFlash2
(8 draft tokens) the state of 32 requests was about 61 GiB. The note below lowers the
default to 8 requests: about 6 GiB, and 16 GiB with DFlash2. On a 16 GB laptop GPU FrogNano-4B BF16 at the default
KV cache leaves no room for a slot beside it and keeps amendment A14's sizing (7 requests
out of the KV cache); with a 2 GiB KV cache its request holds 7 requests' state and the KV
pool keeps the whole 2 GiB.

Live (2026-10-04, a 16 GB laptop GPU, standalone, SGLang 0.5.21, FrogNano-4B-2609 BF16 from a
local Hugging Face snapshot): the digest recorded the state slot beside the weights
(`state_slot_bytes` 51511296 in `status deployment --json`). With `memory.kv_cache: 2GiB`
the derived request held the state of 7 requests, status showed 7 running requests and a
context of 65536 tokens (the whole 2 GiB KV cache), and the engine started and answered.
With nothing stated the card held no slot beside the default KV cache, so the deployment
kept amendment A14's sizing (7 requests, 63920 tokens). In both, SGLang held fewer KV tokens
than passed (44328 and 42778), the discrete fraction gap closed by the note on amendment A14.

Evidence: `crates/capyctl-adapters/tests/context_fit.rs`
(`a_derived_request_holds_the_state_of_its_running_requests`,
`a_derived_request_reserves_the_state_its_domain_holds`,
`an_explicit_or_legacy_request_reserves_no_state`, `the_state_slot_travels_with_the_snapshot`,
`a_derived_discrete_request_holds_the_state_the_card_fits`) and
`the_state_slot_is_recorded_and_sizes_a_derived_request` (store).

### Note on amendment A16: hybrid SGLang runs 8 requests by default (2026-10-05)

Owner decision 2026-10-05. The state a derived request reserves grows with the running
requests, and the router's bound made it large: Qwen3.8-27B NVFP4 with DFlash2 reserved
about 61 GiB of state for 32 requests on a GB10.

Rule: on a gated-delta-net hybrid SGLang deployment that does not set
`max_concurrent_requests`, the running requests are the most, up to 8
(`capyctl_domain::launch::SGLANG_HYBRID_DEFAULT_RUNNING`, TensorFold's default,
`TENSORFOLD_DEFAULT_PARALLEL`), whose state fits, instead of up to the router's bound. The
state a derived request reserves, the state pool (`--max-mamba-cache-size`) and
`--max-running-requests` all use that count, for derived and explicit requests alike. The
router still admits 32 requests per deployment; the others wait in SGLang's queue, as with
TensorFold, and `status deployment` says "Running limited to 8 requests by the state
cache". A declared `max_concurrent_requests` is honored as before, up to 32 or beyond. A
dense SGLang deployment is unchanged: its state does not scale with the running requests.

Consequence: Qwen3.8-27B NVFP4 at the default 4 GiB KV cache asks for about 6 GiB of state
(8 requests) instead of 23 GiB; with DFlash2 about 16 GiB instead of 61 GiB.

Evidence: `crates/capyctl-config/src/context_fit/sglang_pool/tests.rs`
(`a_hybrid_models_state_is_sized_beside_its_kv_cache`,
`a_derived_request_reserves_the_state_that_fits`), `crates/capyctl-adapters/tests/context_fit.rs`
(`a_derived_request_holds_the_state_of_its_running_requests`,
`sglang_sizes_a_hybrid_models_state_beside_its_kv_cache`).

## Amendment A17: SGLang parks a speculative deployment with its weights resident (owner decision 2026-10-03)

Problem: amendment A15 left a speculative SGLang deployment `restart_only` (258 s from a stop
to ready for Qwen3.8-27B NVFP4 with DFlash2). Its follow-up asked for a park that keeps the
draft model working after a wake.

Options, read in SGLang 0.5.21's source:

- **Restore target and draft separately from disk.** `/update_weights_from_disk` takes a
  model path and no runner selector. `SchedulerWeightUpdaterManager.update_weights_from_disk`
  sends it to every weight runner (`_select_runners()` with its default `all`), and the draft
  runner sets its `model_config.model_path` to that path and loads the target's checkpoint.
  Only the tensor, distributed and checksum routes take a `selector`, and they need the
  weights from the caller. Not possible over SGLang's routes.
- **Keep a host-RAM copy (`host_backed`).** The resume restores the target's weights from
  `--enable-weights-cpu-backup`, but the reload would still send the target's path to the
  draft runner if it reloaded, and the draft's own copy (`--enable-draft-weights-cpu-backup`)
  is not part of the recipe. On unified memory a host-RAM copy frees nothing (ADR 0010
  decision 5). Not taken.
- **Release only the KV cache, keep the weights mapped.** `release_memory_occupation` takes
  `tags`; with `["kv_cache"]` it pauses the KV cache region only (the KV pools, the draft's
  included, and the hybrid model's recurrent-state pool, which SGLang allocates in the same
  region) and flushes the radix cache. The weights region, the target's and the draft's, is
  never touched, so nothing has to be reloaded. Taken: it is the only one of the three that
  restores the draft correctly on 0.5.21, and the smallest change.

Rule:

- An SGLang deployment whose arguments name `--speculative-algorithm` parks `deep` again:
  that is its default when the profile parks, and it may state it. Its launch settings carry
  `weight_restore: resident` (beside `disk_reload` and `cpu_backup`) with the memory saver on
  and no weights backup.
- A `resident` launch parks with `release_memory_occupation {"tags":["kv_cache"]}` and wakes
  with `resume_memory_occupation {"tags":["kv_cache"]}`, the cache flush and the fresh probe.
  The reload step sends nothing, as under `host_backed`, and reports `WeightsUsable` only from
  the saver observations around it.
- The saver evidence follows: for a `resident` launch, released means the KV cache region
  unmapped and the weights region still fully mapped. Released weights are a partial map
  (unknown, uncertain), as a mapped weights region still is for a `disk_reload` launch.
- The scheduler observation admits a named `speculative_algorithm` only under a `resident`
  scope; under `disk_reload` or `cpu_backup` it still refuses the topology (A15).
- The rule that refuses a `deep` SGLang launch declaring a modelopt quantization (SGLang
  0.5.20 could not reload such weights from disk, ADR 0019 §5) does not apply to a
  `resident` launch, which reloads nothing.
- `host_backed` with speculative decoding is still refused when it is resolved, now naming
  `deep` as the way out. A deployment stating `restart_only` keeps it.
- The parked phase is charged as before: the placeholder until the first park is measured,
  then the measured residue (A13). The weights stay in memory, so the measured residue is
  about the weights, the CUDA graphs and SGLang's runtime; the first park after an upgrade
  is the undercharged one A13 describes, checked against observed free memory at launch.

What this frees: the KV cache and the state pool, not the weights. For the 27B deployment
below that was 31 to 32 GiB of its 65 GiB request; the weights (21.2 GB, and 3.3 GB of draft
model) stay.

Evidence: `crates/capyctl-config/tests/sglang_speculative_residency.rs`,
`resident_weights_park_the_kv_cache_alone_and_wake_without_a_reload` (adapter),
`an_embedded_launch_with_resident_weights_parks_its_kv_cache_alone`,
`weights_left_mapped_count_as_released_only_when_they_stay_resident`,
`sglang_with_resident_weights_parks_its_kv_cache_alone` and
`a_resident_weights_park_is_not_refused_for_a_disk_reload` (agent), and the runtime tests
`test_topology_admits_speculative_decoding_only_with_resident_weights`,
`test_resident_weights_take_no_backup` and
`test_a_speculative_scheduler_enrolls_only_with_resident_weights`.

Live (2026-10-05, GB10, SGLang 0.5.21, Qwen3.8-27B NVFP4 with DFlash2 and 8 draft tokens,
`quantization: modelopt`, fp8 KV, request 65 GiB, KV cache 16 GiB, 8 running requests, managed
limit 80 %, CUDA graphs on, no residency stated):

- The deployment resolved `deep`, and its launch rendered the memory saver and
  `weight_restore: resident`. It started in 242 to 293 s.
- Three park and wake cycles, each on a fresh deployment (see the parked limit below). Each
  park completed in about 1.1 s, and the host's used memory fell from 74 to 77 GiB to 43 to
  44 GiB. The parked charge measured 33.4 GiB (35.89 GB) each time, against the 2 GiB
  placeholder of the first park.
- The wake on request: the first answer after a park started 2.0, 2.0 and 2.4 s after the
  request (0.16 to 0.17 s when ready), and the rest of the answer decoded at the same speed as
  before the park.
- Draft acceptance, from SGLang's `generation_tokens_total` and `spec_verify_calls_total` over
  each 512-token greedy answer: 4.53, 4.79 and 4.88 tokens per verify step on three prompts
  before every park, and 4.51 (the wake probe's 2 tokens and one step included), 4.79 and
  4.88 after every wake.
- Greedy output (temperature 0, 512 tokens) was token for token identical on each of the three
  prompts across 12 answers: a first start and a restart, before and after each park.

Found with it, not changed here: a deployment's measured parked residue (33.4 GiB) is above a
128 GB GB10 standalone's parked limit (a quarter of the memory, about 30 GiB, which a
standalone does not let a setting raise). After the first park of a revision is measured, its
next park is refused `park_parked_capacity` and the deployment stays ready (found on the same
run: two later parks of one deployment were refused that way, leaving it serving). Such a
deployment therefore parks once per revision on that host until the parked limit is raised
or made settable on a standalone.

Follow-up (owner decision 2026-10-06): the standalone parked limit is now settable, as
`host.resource_policy.memory.system.parked_limit` in the standalone document, `--set` on
`capyctl start standalone` and `CAPYCTL_SET__HOST__RESOURCE_POLICY__MEMORY__SYSTEM__PARKED_LIMIT`
(flag over environment over YAML), as a size or a whole percentage of the observed memory, at
most the managed limit (ADR 0025, amendment of 2026-10-06). `auto` keeps the quarter. With it
raised above the measured 33.4 GiB (for example `40GiB`), a revision's later parks are admitted
instead of refused `park_parked_capacity`. CPU and Fake tests cover the setting and the admission;
no live park has run with a raised limit yet.

## Note on §3 and §4: the vLLM loader is a deployment setting (owner decision 2026-10-07)

Problem: §4 pinned `--safetensors-load-strategy eager` under sleep mode and §3 refused
the flag there. The pin came from vLLM 0.29 on Qwen3-4B BF16, where eager loading cut
the deep wake from 57 s to 7.5 s (commit 785b887, `docs/runbooks/deep-wake-optimization.md`).
On vLLM 0.30 with NVFP4 checkpoints the catalog runs measured the opposite trade: eager
kept about 15–17 GiB more memory once loaded and the wake still took about 55 s.

Decision (option B): the loader is the typed field `engine_config.vllm.safetensors_load_strategy`,
`eager` or `lazy`, as vLLM spells them (`prefetch` and `torchao` are not offered).

- Omitted, nothing changes: under sleep mode capyctl renders `eager` beside
  `--enable-sleep-mode`; outside it nothing is rendered and vLLM's own default
  (memory-mapped, with NFS prefetch) applies. The field is absent from the resolved
  configuration and from the command identity, so every existing revision keeps its
  digest and fingerprint.
- Declared, it renders `--safetensors-load-strategy <value>` with or without sleep mode.
  `lazy` is rendered explicitly rather than omitted: vLLM 0.30's default (`None`) is lazy
  plus automatic prefetch on NFS, which is not what was chosen.
- One way per setting (§2): the raw option is now a typed field's native spelling, so in
  `extra_args` it is refused with or without sleep mode (before, only under sleep mode).
  Under sleep mode it also stays reserved, and the entry still compares the parsed value
  with the rendered one.
- The field belongs to the vLLM block; another family refuses the block (§2).

CPU tests cover rendering, refusal and identity; no live park has run with `lazy` yet.

## Amendment A18: the margin on unified memory grows with the weights (owner decision 2026-10-07)

Question: since ADR 0019 amendment A1 (2026-10-03) a request declared for a discrete GPU
keeps a margin of the weights × 0.10, while unified memory kept §5's flat 8 GiB family
margin. The 2026-10-07 GB10 catalog's SGLang gpt-oss-20b recipe needed `memory.request:
32GiB` for 13.8 GB of weights, so the owner asked whether the flat margin is intended and
what it should be.

Why unified memory kept 8 GiB: the margin is everything an engine holds beside the weights
and the KV cache that the request has to account for. On a discrete host that splits in
two: the card holds the GPU-side part (CUDA graphs, activations, allocator slack: the
weights × 0.10 of ADR 0019 §3), and the engine process's own memory (interpreter, CUDA
runtime, tokenizer, staging buffers) is charged separately on the system domain
(`ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES`, 4 GiB). On unified memory both come out of the
one pool and nothing else charges the CPU-side part: the reservation is the request plus
the engine's CUDA context and graphs (`ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES`, 1.25 GiB).
A1 changed the discrete rule only, because the failure (a negative KV cache on a 16 GB card)
was a discrete one.

Measured on GB10 (capyctl-recipes, 2026-10-04 to 2026-10-07; vLLM 0.30.0, SGLang 0.5.21,
TensorFold 0.6.5). Ready footprint is machine memory in use once ready less what was in use
before the start; GPU is the engine's own GPU allocations; CPU-side is their difference.
Weights are the checkpoint's bytes on disk, as CapyCTL records them. GiB throughout.

| Engine, residency | Model, weights, KV | Ready footprint | GPU | CPU-side | Footprint − weights − KV |
|---|---|---|---|---|---|
| vLLM restart_only | gpt-oss-20b, 12.82, 4 | 23.1–23.2 | 19.5–19.6 | 3.6 | 6.4 |
| vLLM restart_only | Qwen3.6-35B-A3B, 21.89, 2 | 26.4–27.2 | 23.0–23.3 | 3.4–3.9 | 3.3 |
| vLLM restart_only | Gemma 4 26B-A4B, 17.51, 3 | 24.1–25.0 | 20.6–21.0 | 3.5–4.2 | 4.5 |
| vLLM restart_only | Gemma 4 31B, 21.70, 4 | 26.9–27.5 | 23.2–23.7 | 3.7–4.3 | 1.8 |
| vLLM restart_only | gpt-oss-120b, 60.77, 8 | 79.8–81.3 | 76.0–76.1 | 3.8–5.2 | 12.5 |
| vLLM deep (sleep mode) | Nemotron 3.5 Lightning, 20.12, 2 | 25.4–28.8 (after a wake) | 21.3–24.4 | 4.1–4.4 | 6.7 |
| vLLM deep (sleep mode) | Qwen3.8-27B, 20.40, 1.5 | 27.0–27.5 | 22.1 | 4.9–5.4 | 5.6 |
| vLLM deep (sleep mode) | Qwen3.6-35B-A3B, 21.89, 2 | 41.6–42.2 | 23.0 | 18.6–19.2 | 18.3 |
| vLLM deep (sleep mode) | Gemma 4 26B-A4B, 17.51, 3 | 39.7–40.2 | not reported | about 16 above restart_only | 19.7 |
| SGLang restart_only | gpt-oss-20b, 12.82, request 32 | 27.5 | 22.4–22.5 | 5.0–5.1 | |
| SGLang restart_only | Gemma 4 26B-A4B, 17.51, request 32 | 28.1–29.0 (30.6 under a 32k prompt) | 23.0–23.2 (25.5) | 4.9–6.0 (5.1) | |
| SGLang restart_only | Qwen3.6-35B-A3B, 21.89, 1.5 | 31.2–31.7 | 26.4–26.7 | 4.8–5.0 | |
| SGLang restart_only | Qwen3.8-27B, 20.40, 1 | 28.5–29.3 | 24.3 | 4.2–5.0 | |
| SGLang restart_only | Nemotron 3.5 Lightning, 20.12, 3 | 26.7–26.9 (29.4) | 22.1–22.2 (24.6) | 4.5–4.8 | |
| TensorFold restart_only | three models, 18.5–21.9 | 18.4–23.8 | 18.5–21.4 | 0.2–1.9 warm, up to 4.3 cold | |

Reading: what the margin and the 1.25 GiB charge must hold is the last column for vLLM, and
for SGLang the CPU-side memory plus whatever SGLang allocates above its static pool (1.5 GiB
under Gemma's 32k prompt) plus SGLang's own allocations inside the pool that amendment A14
takes out of the margin (2 GiB). vLLM up to 22 GiB of weights needs up to 6.7 GiB of the
9.25 GiB held; SGLang about 5.1 to 6.6 GiB outside its pool plus the 2 GiB inside. The flat
8 GiB is therefore justified for every checkpoint the catalog measured up to 22 GiB of
weights: there is no evidence for a smaller margin. It is not enough for large ones:
gpt-oss-120b on vLLM held 7.3 GiB of GPU memory beyond the weights and the KV cache (12 % of
the weights) and 5.2 GiB on the CPU side, 12.5 GiB in all, against the 9.25 GiB held, so its
Ready charge (78.0 GiB) was 3.3 GiB short of the 81.3 GiB in use. vLLM's sleep mode (deep
parking) loads the weights eagerly and keeps 0.5 to 19 GiB of CPU-side memory depending on
the checkpoint (most on multimodal checkpoints served as text only); no margin covers that,
and those recipes run `restart_only`. gpt-oss-20b on SGLang needed 32 GiB because SGLang
loads its MXFP4 checkpoint as 17.1 GB (20.8 GB with the memory saver) against 13.8 GB on
disk, so the static pool of a 24 GiB request did not hold the loaded weights; that gap is
SGLang's sizing, not the margin's.

Rule:

- On memory that is not a discrete GPU's (unified memory), the margin of a vLLM or SGLang
  memory request, declared or derived, is `max(family margin, weights × 0.15 + 4 GiB)`
  (`unified_margin`). The family margin, 8 GiB, is the floor; the 4 GiB is the CPU-side term
  a discrete host is charged on its system domain; 0.15 is gpt-oss-120b's measured 0.12 of
  GPU-side memory beyond the weights and the KV cache, rounded up. The term passes the floor
  above 26.7 GiB of weights (28,633,115,400 bytes), so every checkpoint up to that keeps the
  8 GiB it had. Unknown weights keep the floor; TensorFold keeps none (it declares its
  resources).
- The margin is recorded as `margin_bytes`, as before. A derived request is the weights, the
  KV cache and this margin (plus the hybrid state of A16, which the same margin sizes); a KV
  cache left out of a declared request is the request less the weights and this margin;
  SGLang's static pool is the request less it. The startup placeholder (A2, A8) keeps the
  family margin.
- A revision that records the family margin (8 GiB) re-resolves with it, exactly as it was
  frozen, on unified memory as beside a declared discrete request (ADR 0019 A1);
  `CheckpointFacts::legacy_family_margin` replaces `legacy_device_margin` for both.
- Discrete GPUs are unchanged: a declared request keeps the weights × 0.10, a derived one is
  the weights × 1.10 plus the KV cache.

Effect: no recipe in the catalog changes (all are below 26.7 GiB of weights). On a GB10
managed to 96 GiB: gpt-oss-120b on vLLM with an 8 GiB KV cache derives a 81.9 GiB request
(was 76.8; margin 13.1 GiB, was 8) and is charged 83.1 GiB once ready, above the 81.3 GiB
measured; its declared 90 GiB startup is unchanged, and it still fits. On SGLang with a
declared 90 GiB request it keeps that reservation with a 16.1 GiB KV cache instead of
21.2 GiB. Qwen3.8-Flash-Next (126 GiB of weight files, 47.7 GiB of them an N-gram table) is
refused against a 90 GiB request before and after (its weights alone exceed it); its margin
would be 22.9 GiB.

CPU tests cover the formula's boundary, the gpt-oss-20b and gpt-oss-120b cases, a frozen
revision's exact re-resolution and the #68 discrete case. Not qualification: a live run of
gpt-oss-120b on vLLM on a GB10 should confirm the new Ready charge holds the footprint.

## Amendment A19: a launch whose parked charge keeps growing restarts instead of parking (owner decision 2026-10-07)

Problem: on the 2026-10-06 catalog run (GB10, vLLM 0.30.0, Qwen3.8-27B NVFP4, request sized
for 32 GiB, `deep` residency) every wake left CPU-side memory behind. vLLM's GPU memory was
back at 22.1 GiB after each wake, but the machine's memory in use after four wakes was 38.0,
41.9, 42.1 and 44.2 GiB against 32.7 GiB after the start, and the parked charge A13 measured
grew from 4.7 to 9.6 and then 13.4 GiB over three parks of the same launch. The accounting
stayed honest, because every park is measured, but the engine held more of the machine on
every cycle, and the revision's charge (the largest residue measured, A13) rose with it until
its parks would be refused `park_parked_capacity`. A stop and a fresh start return it to its
first footprint (60.3 s to Ready warm, against about 20 s for a wake).

Rule:

- Each measured park is also recorded per launch (an instance's generation) and memory domain:
  the charge of the launch's first measured park and of its latest, the charge being the
  residue as A13 charges it (never below the placeholder, never above the Ready charge). Only
  an instance's latest measured launch is kept (store schema v44).
- The host bounds the growth with `resource_policy.parked_growth_limit`, host policy beside
  `parked_limit` and `max_parked`: the host's memory is what the growth takes, and the same
  engine grows on one platform and not on another. Forms: `auto` (the default: the first
  charge again, 100 %), a whole percentage of the first charge (`0%` to `10000%`), a size of
  growth (`8GiB`), or `off`. It is set three ways like every role setting: the YAML,
  `--set resource_policy.parked_growth_limit=…` on `capyctl start host` (standalone:
  `host.resource_policy.parked_growth_limit`) and `CAPYCTL_SET__RESOURCE_POLICY__PARKED_GROWTH_LIMIT`
  (standalone: `CAPYCTL_SET__HOST__RESOURCE_POLICY__PARKED_GROWTH_LIMIT`), flag over
  environment over YAML over the default.
- When a launch's latest charge exceeds its first by more than the bound on any domain, its
  next park is a stop: the idle policy's park (reason `ready_idle_parked_growth`), a switch
  victim's release, and `park deployment` (which answers with the stop's operation, as a
  `restart_only` group's park does, ADR 0028 §12). The stop is an ordinary one: it releases
  nothing before its own cleanup evidence, the instance stays eligible for on-demand
  activation, and its next activation is a fresh launch with no growth recorded.
- Status records it: `parked.growth` lists each instance's latest measured launch with its
  first and latest charge, the number of measured parks, the bound in bytes and its state
  (`within_limit`, `past_limit` or `stopped` with the stop's operation id), and the text
  status prints a `Parked` line for the last two. The stop's journal entry names
  `parked_growth` and the numbers.
- A host that states no `parked_growth_limit`, or `auto`, publishes, stores and resolves
  exactly what it did before: the field is encoded only when stated, so no policy digest and
  no frozen revision changes.

Why on by default, at 100 %: without a bound, growth like the catalog's raises the revision's
charge on every cycle until a park is refused and the engine stays loaded at its full footprint
(the same outcome A17 found for a residue above the parked limit). Doubling is far above the
variation of a residue that does not grow (SGLang's Qwen3-4B measured 6.30 GiB twice; the
27B with DFlash2 33.4 GiB on three parks), and a residue at or below the placeholder never
counts as growth, because charges are compared, not raw residues. With the default the catalog's
deployment parks twice and its third park is a stop (4.9 GiB of growth past a 4.7 GiB first
charge), so it holds at most 9.6 GiB parked instead of 13.4 GiB and rising.

Not changed: the revision's charge is still the largest residue measured (A13), so after the
stop the next launch is charged what the largest measured park held until a new revision is
measured. A multi-node group's parks are not measured (ADR 0028 §12) and are not bounded.
`preinitialize deployment` parks as before: it exists to leave instances parked.

Evidence: `crates/capyctl-store/src/ordinary_lifecycle/parked_charge_tests.rs`
(`a_park_after_the_parked_charge_outgrew_its_first_park_is_a_stop`,
`a_park_within_the_growth_limit_parks_as_before`,
`the_idle_policy_stops_an_outgrown_launch_instead_of_parking_it`,
`a_switch_stops_an_outgrown_victim_instead_of_parking_it`,
`the_hosts_parked_growth_limit_sets_the_bound`), `crates/capyctl-config/tests/current_resource_controls.rs`
(`an_absent_or_auto_parked_growth_limit_changes_no_digest`), the three-ways tests
`the_parked_growth_limit_is_set_three_ways` (standalone) and
`a_hosts_parked_growth_limit_is_set_three_ways` (host), and
`status_says_when_parked_growth_turns_a_park_into_a_stop` (CLI). CPU and Fake tests only; not
qualification. Live check outstanding: the catalog deployment through three park and wake
cycles on a GB10 with the default bound.

## Amendment of 2026-10-08: faster checkpoint readiness (owner decision 2026-10-08)

Problem: §7 and open issue 1 make the first placement on a host hash every file in full.
For a checkpoint CapyCTL just downloaded, every byte had already been hashed once, against
its pin, while it was written (ADR 0008); the first placement read it all a second time
before the revision could start (up to `PENDING_INITIALIZE_MS`, 900 s, while the digest was
pending). And a host whose operator already knows a local checkpoint's digest had no way to
skip the read. The owner chose option (a) now and option (b) only with host approval.

Decision:

- **(a) Fetched checkpoints.** While a Hugging Face or plain `http` source downloads, each
  file's SHA-256 is computed as it streams (beside its git blob id where that is the pin) and
  noted, with the file's stat identity right after it took its name. At commit the notes
  become an owner-only `<id>.manifest` beside the copy's marker. When a host first digests
  that copy, the verifier takes the per-file hashes from it, provided the walked files are
  exactly the downloaded ones (hidden tool files aside, as a walk skips them), every file
  still has the recorded stat identity, and every small file still hashes to its noted value.
  The manifest is built by the same canonical encoding, so the digest equals what a full read
  gives; no weight file is read again. The stat cache is seeded from it, so the usual
  re-verification applies at every launch and wake. A tar archive's extracted files, verified
  only as one archive, and a file without a note (a crash between verify and note) leave no
  manifest: the copy is measured in full as before. A file changed after the download no
  longer matches its identity and is measured.
- **(b) Trusted declarations, by host policy only.** A host setting,
  `checkpoints.trust_declared_digest` (`--trust-declared-digest`,
  `CAPYCTL_TRUST_DECLARED_DIGEST`; flag over environment over YAML; default off), lets the host
  take a local source's declared canonical `model.content_fingerprint` as the checkpoint's
  digest the first time it sees that checkpoint, reading only the small files. The stat cache
  is seeded from file stats, so any later change of a file's stat identity forces a full
  measurement, whose digest then no longer matches the recorded one and the launch is refused
  `checkpoint_mismatch`. A checkpoint the host has a record of is never trusted again, a
  remote source's declaration is never trusted (its files are verified as fetched), a label
  that is not a canonical digest expects nothing, and with the policy off every declaration is
  an expectation as before and a digest trusted earlier is measured in full again. The server
  records a trusted digest only when it is the revision's own declaration.
- **Provenance.** Every recorded digest keeps where its file hashes came from: `measured`,
  `fetched` or `declared_trusted` (`DigestCheckpoint` evidence field `provenance`, additive;
  store v46, digests stored before it are `measured`). `capyctl status deployment` shows it
  in its JSON, and in text says when a digest was fetched or trusted from a declaration.

Consequences: a trusted declaration is the operator's statement, not a measurement. A wrong
one is served until a file changes or the policy is turned off; that is the risk the host
accepts by turning it on, and why it is off by default and shown in status. Open issue 3
(the time-of-check gap) is unchanged and applies to the fetched manifest too: its mitigation
is a sources store other users cannot write, and the manifest is used only when it is a
regular file this account owns that no other account may write.

Evidence: CPU tests only (`a_fetched_checkpoint_digest_needs_no_second_read`,
`a_changed_or_unpinned_download_is_measured`,
`a_declared_digest_is_trusted_only_when_the_host_allows_it`,
`a_trusted_declaration_still_catches_a_changed_file`,
`the_embedded_host_trusts_a_declared_digest_only_by_policy`,
`a_recorded_digest_keeps_where_it_came_from`, `a_recorded_digest_keeps_its_provenance`).
No live download or launch has run with it.

## Amendment A20: tables an engine keeps on disk count against the models disk (owner decision 2026-10-09)

Qwen3.8-Flash-Next carries one n-gram (per-layer embedding) table of 47.7 GiB beside 78.3 GiB
of other weights. Every safetensors byte counted as memory weights, so the 126 GiB checkpoint
never fit a 121.7 GiB GB10. Two engines can leave the table on disk:

- SGLang 0.5.21 `--ple-offload-backend file` (with `--ple-offload-embedding`, its default for a
  BF16 model on CUDA): the table is a shared mapping of a sparse file under
  `--ple-offload-dir`, and a trimmer keeps each table's resident set under
  `SGLANG_QWEN4_PLE_FILE_RSS_BUDGET_GB` (8 GiB by default, checked every 30 s)
  (`sglang/srt/models/qwen4_exp_ple_table.py`, `arg_groups/fields/exec_.py`);
- TensorFold 0.6.5 `--ple-on-ssd`: each lookup reads its rows from the checkpoint's own files
  with `pread` and readahead off, holding no table in memory
  (`tensorfold/families/qwen4_exp/ssd_table.py`).

vLLM 0.30 has no such option. Both engines read the same tensors, the shards of each layer's
`ple_embedding.ngram_embedding` (`.shard_<n>.weight`, and `.scales` and `.biases` of a 4-bit
table); the `weight_scale` stays in memory.

Decision:

1. The host reads the tables from the safetensors headers in the same pass as the group layout
   (`checkpoint_layout::read_header_facts`): their bytes, how many there are, what of them the
   layout splits across ranks, and the largest layer without them. They travel as
   `CheckpointDigestEvidence.tables` and are re-resolved with like the layout.
2. When the deployment's engine arguments (host-fixed then accepted extras;
   `engine_policy::disk_table_cache_bytes`) turn the option on, the memory weights are
   `resident + min(tables, count x cache)`: the weights less the tables (a group member: its
   share of that, over the layout without the tables) plus the engine's cache of each table,
   8 GiB for SGLang (its default budget) and 1 GiB for TensorFold (its read buffers and the page
   cache the reads leave). Every rule sized from the weights (margin, request, startup
   placeholder, state reserve, host copy) uses them; the timeouts keep the whole checkpoint.
   The disk accounting is unchanged: the model store already holds the files.
3. The resolution records `engine_config.memory.disk_tables` (whole checkpoint, tables, cache)
   so a snapshot re-derives identically, and a launch plan names the tables
   (`SingleLaunchPlan.checkpoint_tables`, capability `checkpoint_tables`), which the host checks
   against its own headers. Without the option, or without tables, nothing is recorded and the
   sizing and fingerprint are unchanged.
4. The option is recognised in the arguments rather than given a typed field: it exists for one
   model family on two engines.
5. A SGLang deployment that sets `SGLANG_QWEN4_PLE_FILE_RSS_BUDGET_GB` beside the file backend is
   refused, since the charged cache assumes the default budget.

Open: SGLang's file backend writes its own sparse copy of the table under
`--ple-offload-dir` (default `$SGLANG_CACHE_DIR/ple/<model path>`), outside the model store and
not counted against the models disk.

## Amendment A21: the safetensors loader defaults to the host's memory shape (owner decision 2026-10-09)

The note on §3 and §4 (2026-10-07) left an omitted loader rendering `eager` under sleep mode
on every host, because that is what the Qwen3-4B qualification measured on a discrete GPU
(vLLM 0.29, `785b887`: wake 57 s to 7.5 s). The catalog's own vLLM 0.30 NVFP4 runs already
noted the opposite trade on unified memory, but left `eager` as the default pending a
controlled comparison.

Evidence (host A, Qwen3.6-35B NVFP4, vLLM 0.30, deep park, `eager` vs `lazy`): start 98 s vs
180 s, loading peak 54.2 vs 34.5 GiB, ready footprint 43.95 vs 26.63 GiB, parked charge after
three cycles 28.3 vs 8.3 GB, wake to first token about 51 s vs 81 s. `eager` also drove
amendment A19's parked-growth guard into stops.

Decision:

1. Absent a declared `vllm.safetensors_load_strategy`, a **parking** deployment's resolution
   picks `lazy` when its phases derive on unified memory (`EngineInputs::device` is `None`)
   and `eager` on a discrete GPU (`Some`, ADR 0019); a non-parking deployment resolves no
   default (see the review correction below). A default is shown in the effective
   configuration (`VllmLaunchSettings::safetensors_load_strategy: Some(..)`) with
   `provenance["vllm.safetensors_load_strategy"]` naming it `capyctl default`; a declared
   value still has no entry (SPEC §7, T14). Rendering is unchanged by this amendment: under
   sleep mode the resolved value always renders beside `--enable-sleep-mode`; outside it, only
   a declared value renders, so an undeclared, non-parking launch keeps its command identity
   (`VllmLaunchSettings::renders_eager_loader`).
2. [`STARTUP_WEIGHTS_FACTOR`](../../../crates/capyctl-config/src/effective/engine_config.rs)
   (2.25) was measured without the flag rendered at all (vLLM 0.30's own default, memory-mapped),
   which is what every non-eager launch still gets. A new constant,
   `VLLM_EAGER_STARTUP_WEIGHTS_FACTOR` (3.6), applies to the startup placeholder exactly when
   `renders_eager_loader` is true: scaled from `STARTUP_WEIGHTS_FACTOR` by the evidence's
   loading-peak ratio (54.2 / 34.5 ≈ 1.57×) and rounded up for headroom, the same way
   `STARTUP_WEIGHTS_FACTOR` itself was rounded up over its own measured ratio (amendment A8).
   A placeholder, not a measurement. Amendment A22 (2026-10-18) caps what it adds over the
   weights at 32 GiB for new revisions.
3. The command fingerprint (`deployment_command_fingerprint`, which hashes only what the
   deployment declared) is unaffected: it never saw the capyctl default before this amendment
   and does not see it now.

Review correction (2026-10-09): an earlier revision of this amendment resolved the host-shape
default for every deployment, parking or not, so an undeclared, non-parking launch on a
discrete GPU showed `eager` in its effective configuration while rendering nothing (§3: the
flag is reserved to sleep mode unless declared). vLLM 0.30's `LoadConfig.safetensors_load_strategy`
(`vllm/config/load.py`) confirms its own unrendered default is memory-mapped loading ("None
(default): Uses memory-mapped (lazy) loading[, with] prefetching... enabled automatically" on
NFS), not eager, so the shown value did not match what ran. The default now applies only while
`sleep_mode` is true (the only case it is ever rendered); a non-parking, undeclared deployment
resolves no strategy and shows none, on either memory shape, exactly as before this amendment.

Evidence: CPU tests cover the default by host shape while parking, the provenance entry, the
startup placeholder's two factors, that a declared choice still wins and keeps its command
identity, and that a non-parking, undeclared deployment resolves and renders nothing on either
memory shape (`the_default_load_strategy_follows_the_host_memory_shape`,
`an_undeclared_strategy_stays_unset_without_parking`,
`an_omitted_load_strategy_keeps_existing_identities`,
`the_startup_placeholder_follows_the_effective_loader`). No live park has run with the new
unified default yet.

Note (2026-10-15, branch `fix/vllm-deep-wake`): the unified-memory `lazy` default is reverted
before release. Live evidence on host A (GB10 unified memory, vLLM 0.30.0, Qwen3.8-27B NVFP4,
deep park; run `target/live/0.1.3-backlog/2026-10-14-2311-release-checks/`):

- B1, no declared loader (this amendment's `lazy` default): cold start 601.6 s, ready
  footprint 45.92 GiB. The first wake reloaded the weights in place in 123.16 s, beyond
  CapyCTL's 120 s `reload_weights` bound, so the wake ended uncertain
  (`activation_uncertain`, 503 after 121 s) and the instance stayed uncertain for 21 minutes
  until the deployment was deleted; wakes 2 and 3 failed at once on the retained uncertainty.
- B4, same model, declared `eager`: six parks and wakes, each wake 23-28 s end to end
  (reload 16.6-21.6 s) with a correct answer, parked charge flat at 4.8 GiB.
- Both runs logged `MRotaryEmbedding: Failed to load weights` (vLLM 0.30
  `finalize_layerwise_processing` placing a layer with no checkpoint weights back as a
  fallback); it appears on the six correct eager wakes, so it is not the cause.

Decision: absent a declared `vllm.safetensors_load_strategy`, a parking deployment resolves
`eager` on every memory shape again, as in 0.1.2, with the same `capyctl default` provenance
entry; a non-parking, undeclared deployment still resolves none. `lazy` stays available as an
explicit choice. `VLLM_EAGER_STARTUP_WEIGHTS_FACTOR` is kept and, through
`renders_eager_loader`, now applies to the defaulted `eager` on unified memory too; a declared
`lazy` keeps `STARTUP_WEIGHTS_FACTOR`. `EngineInputs::device` no longer takes part in the
loader default. Tests: `the_default_load_strategy_is_eager_on_every_memory_shape`,
`an_undeclared_strategy_stays_unset_without_parking`,
`an_omitted_load_strategy_keeps_existing_identities`,
`the_startup_placeholder_follows_the_effective_loader`.

## Amendment A22: the eager loader's startup transient is capped (owner decision 2026-10-18)

Problem: amendment A21 sized an unmeasured vLLM deployment that renders
`--safetensors-load-strategy eager` (`VllmLaunchSettings::renders_eager_loader`, every parking
deployment by default) at `max(request + graphs, weights × 3.6 + margin)`, from one
Qwen3.6-35B-A3B NVFP4 run. For large checkpoints that is far above the machine: Nemotron 3.5
Super VL 120B-A12B NVFP4 showed a 265.2 GiB startup placeholder on a GB10, more than the
machine has. The owner agreed to lower it for large checkpoints once mid-size ones were
measured (option b of the question the status runbook left open on 2026-10-16).

Evidence: CapyCTL's own measured startup peak (`startup.measured`), vLLM 0.30.0, `eager`,
GB10 host A:

| Checkpoint | Weights (bytes) | Measured peak (bytes) | Peak / weights | Peak − weights |
|---|---|---|---|---|
| Qwen3.8-27B NVFP4, KV 4 GiB, 2026-10-18 | 23749332688 | 56220348416 | 2.37 | 30.2 GiB |
| Qwen3-14B BF16, KV 4 GiB, 2026-10-18 | 29536665640 | 44531412992 | 1.51 | 13.9 GiB |
| Qwen3-30B-A3B BF16, KV 4 GiB, 2026-10-18 | 61066575648 | 76076666880 | 1.25 | 14.0 GiB |
| Qwen3.8-27B BF16, KV 4 GiB, 2026-10-18 | 55563006776 | 68840255488 | 1.24 | 12.4 GiB |
| Nemotron 3.5 Super VL 120B-A12B NVFP4, 2026-10-16 | 76328140836 | 101695578112 | 1.33 | 23.6 GiB |

What the loader adds over the weights is bounded (12 to 30 GiB, the KV cache included), not
proportional to them.

Decision:

1. The eager load term becomes `weights + min(weights × 13/5, cap)` with
   [`VLLM_EAGER_STARTUP_EXTRA_CAP_BYTES`](../../../crates/capyctl-config/src/effective/engine_config.rs)
   = 32 GiB, so the placeholder is `max(request + graphs, weights + min(weights × 13/5, 32 GiB)
   + margin)`. In integer bytes `weights × 18/5` is exactly `weights + weights × 13/5`, so the
   term is `min(weights × 3.6, weights + 32 GiB)`: a checkpoint up to 13215283988 bytes (about
   12.3 GiB) keeps amendment A21's figure to the byte, and a larger one is capped.
   `VLLM_EAGER_STARTUP_WEIGHTS_FACTOR` (3.6) stays the factor below the cap. A placeholder, not
   a measurement; a first start's measured peak still replaces it.
2. Every measured peak stays covered. The placeholder below takes the load term (each
   request plus the graph allowance is lower); the cold phase adds the 1.25 GiB CUDA context
   on top:

   | Checkpoint | A21 placeholder (bytes) | A22 placeholder (bytes) | Measured peak | Headroom |
   |---|---|---|---|---|
   | Qwen3.8-27B NVFP4 | 94087532268 (87.6 GiB) | 66699005648 (62.1 GiB) | 52.4 GiB | 9.8 GiB |
   | Qwen3-14B BF16 | 114921930896 (107.0 GiB) | 72486338600 (67.5 GiB) | 41.5 GiB | 26.0 GiB |
   | Qwen3-30B-A3B BF16 | 228429606924 (212.7 GiB) | 104016248608 (96.9 GiB) | 70.9 GiB | 26.0 GiB |
   | Qwen3.8-27B BF16 | 208616758985 (194.3 GiB) | 98512679736 (91.7 GiB) | 64.1 GiB | 27.6 GiB |
   | Super VL 120B-A12B NVFP4 | 283371241601 (263.9 GiB) | 119277813796 (111.1 GiB) | 94.7 GiB | 16.4 GiB |
   | Qwen3.6-35B-A3B NVFP4 (A21's run, 23.5 GB) | about 86.8 GiB | about 61.9 GiB | 54.2 GiB | 7.7 GiB |

   The Qwen3.6 weights are the download size the 2026-09-25 single-box benchmark recorded;
   its peak is the loading peak amendment A21 cites. Super VL's cold phase becomes 120619991076
   bytes (112.3 GiB, from 284713418881), still above a 108 GiB managed limit, so its unmeasured
   first start still runs alone and reserves the whole managed limit (owner decision
   2026-09-23, solo first start) until it is measured.
3. The cap is recorded as `startup_eager_cap_bytes` beside `startup_graphs_bytes` wherever a
   derived placeholder sizes an eager load, so a snapshot re-derives it and a claimed cap
   other than the derived one is refused. The store's solo-first-start recomputation for a
   revision frozen before its weights were known (`weighed_placeholder`) uses the recorded
   cap.
4. A revision frozen under amendment A21 records no cap and keeps `weights × 3.6`, exactly as
   it was frozen (`CheckpointFacts::legacy_eager_startup`). This follows amendment A8, whose
   owner decision kept 1.6 for revisions frozen before it (`LEGACY_STARTUP_WEIGHTS_FACTOR`),
   and the freezing rule every snapshot obeys: a frozen revision re-resolves to the exact
   bytes it was accepted with, so re-deriving it with the cap would make it fail to decode.
   The cost is bounded: the larger figure lasts only until that revision's first start is
   measured, and any new revision of the deployment takes the cap. A revision frozen before
   amendment A8 keeps 1.6 and records no cap. The non-eager factor (2.25) is unchanged.

Evidence: CPU tests cover the boundary below and above the cap
(`the_eager_placeholder_keeps_3_6_below_the_cap_and_caps_above_it`), every measured row
(`the_capped_eager_placeholder_covers_every_measured_peak`), the recorded cap and a forged one
(`the_startup_placeholder_follows_the_effective_loader`), a revision frozen under amendment
A21 (`a_revision_frozen_before_the_eager_cap_keeps_its_placeholder`) and the Super VL figure
with its whole-host first start
(`status_shows_the_whole_host_a_start_above_the_managed_limit_reserves`). Not qualification:
the measurements cover vLLM 0.30.0 on GB10 with `eager`; another engine build, a discrete GPU
or a much larger KV cache should be measured before the cap is trusted there.

## Amendment A23: a `restart_only` wake gets the Initialize window (2026-10-23)

Problem: amendment A1 derives every undeclared wake window from the deep-park formula
(60 s + 5 s per GB). A `restart_only` deployment parks only by stopping its engine beside
its LMCache server, and wakes by starting the engine again (ADR 0033 §7): its wake is a
start, not a deep-park restoration. Found live on host A (2026-10-23, CapyCTL 0.1.7,
standalone): SGLang 0.5.22 with LMCache 0.5.6 restarted Qwen3-4B (8.05 GB, a derived 105 s
wake window) in 94–99 s, and one wake in 16 ran out of its window at 103 s
(`wake_uncertain`, the readiness poll's own bound two seconds before the deadline). vLLM
0.32.0 restarted the same model in 64–68 s, inside the window only because it starts
faster.

Decision:

1. An undeclared wake window of a deployment whose residency resolves `restart_only` is its
   Initialize window, declared or derived (A1, A7), lowered to the request deadline as every
   window is. Its provenance stays `derived`. A declared `timeouts.wake` is kept. A parking
   residency (`deep`, `host_backed`) keeps the deep-park formula.
2. The store gives a wake the Initialize window whenever the revision resolved
   `restart_only`, on the deployment or on any host that resolved it (a host with deep
   parking off), and its wake is derived. This covers revisions frozen before this
   amendment, whose effective configuration still claims the deep-park formula.
3. A snapshot frozen before this amendment still decodes with the window it was frozen with
   (the formula, lowered to the request deadline), as amendment A7 does for Initialize; any
   other claimed value is refused. Status shows the window the store gives.

A longer window only delays noticing an engine that is alive but stuck, never one that
exited (its exit ends the wait at once).

Evidence: CPU tests cover the derivation (`a_restart_only_wake_gets_the_initialize_window`
in `timeouts.rs`), a frozen revision
(`a_restart_only_revision_frozen_with_the_deep_park_wake_still_decodes`) and the store's
window for frozen, host-resolved, declared and parking revisions
(`a_restart_only_wake_gets_the_initialize_window` in the store's `lifecycle_windows.rs`).
Not qualification: the live check is repeated `restart_only` wakes with LMCache on host A.

## Draft amendment A24: versioned startup-evidence identity (#272, PR A)

**Status: Draft, pending owner review.** This narrows A2's revision-scoped
reuse without changing A12's exclusion of kernel-build samples. Governing:
SPEC §§6.1, 8.1, 15.2 and 17; T14, T39 and T40; ADR 0011.

Startup evidence has a version independent of deployment revisions. Version 1
identifies the recorded canonical checkpoint content digest; registered engine,
executable and build label; host hardware and environment fingerprints; selected
device identities in rank order, products and published inventory digest where present; TP
size; the resolved engine settings (context, KV dtype/budget, recurrent state
and engine-specific launch settings included); effective environment, toolkit,
residency, API, Ready allocations and domain layout; and the frozen cache-related
settings already available to the store. It hashes canonical JSON objects and
resolved numeric values, not deployment names, revision numbers, routes,
provenance or startup estimates. Argument tails remain ordered: the store cannot
infer the semantics of arbitrary engine options.

Measurements retain their deployment, revision, step and time as provenance.
Repeated measurements retain the maximum within one identity, host, TP size and
domain. Reads take that maximum across equivalent deployment revisions, so
equivalent declarations can share evidence. Different resolved layouts, devices,
registered builds and checkpoint contents do not. Each automatic-TP candidate
uses its own stored resolved layout; an unavailable candidate identity keeps its
conservative estimate. No measured sample changes a declared memory budget.

Schema 64 copies every pre-identity measurement with version 0 and no identity.
These rows remain visible through startup status with their original values;
they are never backfilled from today's configuration and never size a new start.
Version 1 measurements without a usable identity remain visible too, but do not
match another lookup. A missing or noncanonical recorded checkpoint digest
provides no identity. A declared or approved-path drafter also provides no reusable
identity yet: ADR 0008's draft-source amendment records no separate drafter content digest.

### Collection boundary

This PR does not create collection or a new protocol. The startup store path
does not receive:

- separately measured drafter content, local or materialized;
- an observed installation-content digest or observed installation version for
  the particular launch (the installation gate's observations are elsewhere);
- a driver version;
- final engine-parser-resolved settings or launch-time-only device totals,
  recurrent-state adjustments, parser defaults and actual cache fallback plans
  not persisted into the startup plan;
- compiler-artifact, page-cache or cache-temperature observations.

Those dimensions are omitted, not invented. Registered build labels, source
pins and opaque environment fingerprints must not be described as observed
content or driver versions. In particular, a rebuild under an unchanged label
or a driver change not reflected in published inputs cannot yet be guaranteed
to miss. Adding those observations requires a new identity version; historical
version 1 rows must not acquire them retroactively. Performance/quality records
and cache-condition comparisons belong to the separate PR B, not this change.

SPEC §6.1 remains absolute: cached peaks size reservations only and never
authorize READY. Recording still requires a completed live Initialize; readiness
and allocation evidence remain mandatory. No mandatory recipe qualification is
introduced (ADR 0011). CPU tests exercise identity misses, canonical equivalence,
maxima, missing identities, legacy retention and live-completion gating. CPU and
Fake-engine tests are not qualification; rebuild, driver and cold/warm-cache live
checks remain unperformed and require the missing observations first.

## Amendment A25: a fixed engine memory share (#264)

SPEC §8.2 and T52 govern this opt-in mode. A deployment may state:

```yaml
engine_config:
  context_length: 32768
  memory:
    share: 0.80
```

The numeric share is passed unchanged to vLLM's `--gpu-memory-utilization`
or SGLang's `mem_fraction_static`. It is not a byte grant translated using
startup availability. Values are numbers from 0.01 through 0.99, with at
most ten decimal places; trailing zeroes have no semantic meaning. The raw
options remain reserved in every accepted spelling, including `extra_args`.
Other engine families refuse `memory.share` by name.

The share is mutually exclusive with `memory.request`, `memory.kv_cache`
and explicit `resources`. There is no silent precedence. Owner decision
2026-11-30: with a fixed share, a declared `memory.startup` is the owner's
measured statement of what the engine takes, not a lower bound on an estimate.
Declare a measured peak; CapyCTL holds you to it. Omitting `share` and `startup`
leaves earlier encodings and fingerprints unchanged. Changing either declared
number changes declared and resolved identity.

### Accounting and inspected source

Let `f` be the share and `T` its physical-total ceiling. On unified memory,
`T` is the domain's published `MemoryDomain.capacity_bytes`: system physical
total bounded by an effective cgroup-v2 memory limit, not host policy's
`managed_limit + free_reserve`. A deliberately smaller unified managed limit
does not shrink `T`. Discrete memory retains its existing policy ceiling
(`managed_limit + free_reserve`), validated against the observed total of
each selected card; this may conservatively reserve more than the engine's
share of a card's actual total. Without a declared peak, reserve
`ceil(f × T)`, never `f × free_at_startup`, plus the allowances below.
Managed limit, free reserve and current availability remain separate
admission constraints.
Launch refuses missing physical totals. A discrete card above its policy ceiling
refuses `fixed_share_total_exceeds_ceiling`. A changed unified physical total in
either direction refuses `fixed_share_memory_total_changed`, not the tighter-cgroup
reason. Lower startup free memory never lowers the reservation or becomes a
physical-total mismatch.

The integrated-device profilers below read host-wide memory, not the tighter
cgroup pool CapyCTL publishes. Until the engine can be bounded to that smaller
pool without changing the declared numeric share, a unified fixed-share launch
whose current physical total exceeds its current cgroup ceiling refuses
`fixed_share_total_exceeds_ceiling`. A changed frozen total alone does not prove
a tighter cgroup. Low host availability is not evidence that a later host-wide
pool fits.

### Capacity changes between boots

At each standalone role start, compare the fresh unified capacity with the
persisted fixed-share total. When it changed, materialize the same deployment
document again through ordinary stopped configuration replacement as a new
revision. This recomputes the share charge (or retains the declared peak plus
allowances) and repeats admission against the current observation. The accepted
configuration event records the previous and current totals. An unchanged total
does not create a revision or change fingerprints. Existing owned runtimes settle
through ordinary replacement and reconciliation before a replacement may launch;
uncertainty never releases a retained launch. No tolerance, in-place fingerprint
rewrite or stale charge is used. This follows ADR 0025 and #276.

For a deployment accepted by a separate server earlier, a fresh domain capacity
that differs in either direction refuses before admission with
`fixed_share_memory_total_changed`, the old and current totals, and instructions
to deploy it again. The observation establishes a changed capacity, not its cause:
it carries a cgroup-bounded domain capacity, not the physical total independently.
The launching host can distinguish a tighter cgroup using both local readings.
Missing, stale, invalid or duplicate observations remain refused.

Automatic re-resolution for server-and-host deployments would need a fresh
physical total in the launching host's observations and a new revision per host,
with charges, admission, launch fingerprints and protocol version handling bound
to that revision. This change does not migrate those immutable launch plans.
A new server refuses drift before contacting an older host. The new refusal code
is advertised as `fixed_share_memory_total_changed` in session capabilities.
A new host refuses an older server's stale denominator with the baseline
`unauthorized` wire category, preserving that server's closed decoder and session;
its local warning names the changed total and asks for redeployment and a server
upgrade. It never substitutes the tighter-cgroup reason. Older components cannot
silently opt into automatic re-resolution.

Discrete cards differ: their frozen denominator is the policy ceiling, not the
card's observed total at deployment. Every launch still observes each card and
checks it against that ceiling and any declared peak. A different reported card
total within that ceiling retains the conservative charge and uses the fresh
card total; missing totals and totals above the ceiling still refuse. Physical
card capacity normally remains constant, but a different driver-visible partition
or device configuration can change the observed total.

With **no declared peak**, behavior is unchanged:

- **Discrete card:** charge the bound plus the existing device allowance
  (1.25 GiB) and communication allowance, with the existing separate host-RAM
  reservation. The startup placeholder follows the card's existing rule.
- **Unified memory:** add the existing unified margin
  (`max(8 GiB, weights × 0.15 + 4 GiB)`); retain the existing loader and graph
  startup placeholders and device allowance.

With **both `share` and `startup` declared**, charge the declared peak plus
the fixed device allowance (and communication allowance where applicable)
in **both cold and Ready**, also parking and wake. Add no derived request,
unified margin, loader or graph placeholder. A peak below the old steady
estimate is allowed. On unified memory this is the engine's whole shared-pool
statement. On discrete memory it is the card's part only: host RAM keeps its
existing separate overhead and residency-dependent weights-copy accounting,
because those pages do not live on the card. Both vLLM and SGLang follow this
same accounting rule; their native numeric share is unchanged.

A declared peak must be positive, at least the checkpoint's measured weights
(`fixed_share_startup_below_weights` otherwise), and no greater than the memory
domain's capacity (`fixed_share_startup_exceeds_capacity` otherwise). On a
discrete card the policy ceiling is checked at resolution and the observed
card capacity at launch; a larger policy ceiling cannot make an impossible
peak true.

The frozen configuration distinguishes a declaration from a placeholder with
`memory.startup_bytes` and the absence of a derived `memory.startup` provenance
entry. The launch protocol carries the deployment configuration, so each host
resolves that same declaration; a measured startup grant is not its provenance.
SGLang's protected descriptor carries `memory.declared_peak_bytes` only for a
fixed share with that declared provenance. It must equal `request_bytes`, have
zero margin and fit the admitted total and, on a card, its observed capacity.
Without the field the request must still cover `ceil(f × T)`. Earlier
descriptors, snapshots, peer messages and digests for deployments without a
declared peak retain their encoding.

In the declared-peak case, the measured-peak guard before Ready below protects
against an overrun, not the descriptor's conservative share-ceiling invariant.
Neither the declaration nor that guard is an allocator-enforced cap.

The complete startup charge is refused above the managed limit on either
shape. Normal admission also checks current availability and the free reserve.
These are admission charges, not allocator-enforced whole-process caps.

For example, on a 121 GiB unified domain, share 0.78, weights 75,010,188,240
bytes and a declared peak of 94,572,367,872 bytes charge 95,914,545,152 bytes,
which fits a 101 GiB managed limit. Share 0.80 with weights 19,518,796,488
bytes and a declared peak of 109,369,610,240 bytes charge 110,711,787,520
bytes: above 101 GiB but below 107 GiB. These fixtures establish accounting,
not a native launch result.

Source verified for this decision:

- vLLM [v0.32.0 `request_memory`](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/v1/worker/utils.py#L710-L766)
  and [v0.33.0 `request_memory`](https://github.com/vllm-project/vllm/blob/v0.33.0/vllm/v1/worker/utils.py#L710-L766)
  compute `ceil(init_snapshot.total_memory × gpu_memory_utilization)`, then
  refuse insufficient free memory. In both versions, `MemorySnapshot.measure`
  takes total from `torch.accelerator.get_memory_info`; integrated devices
  replace only free memory with `psutil.virtual_memory().available`
  ([0.32](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/utils/mem_utils.py#L124-L144),
  [0.33](https://github.com/vllm-project/vllm/blob/v0.33.0/vllm/utils/mem_utils.py#L124-L144)).
  The worker profiles non-KV memory and gives KV the remainder of that budget.
  Explicit `kv_cache_memory_bytes` bypasses share-based sizing, so fixed-share
  mode renders no explicit KV-byte option.
- SGLang [v0.5.22 `KVCacheConfigurator._profile_available_bytes`](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/mem_cache/kv_cache_configurator.py#L2662-L2732)
  and the pinned
  [`92e894ef904bfdb5c0cf2f2a541cbd4eec023573` implementation](https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/mem_cache/kv_cache_configurator.py#L3286-L3357)
  both compute pool room as available after load minus available before load
  times `(1 − mem_fraction_static)`, minus other reservations. Hybrid
  post-capture paths can raise the slack floor; the pinned implementation
  additionally subtracts draft-ring bytes. The integrated-device helpers
  read host-wide `psutil.virtual_memory().available`; discrete devices read
  CUDA free memory
  ([release helper](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/utils/common.py#L402-L431),
  [pinned helper](https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/utils/device.py#L406-L435)).

[INFERENCE] Without competing releases, SGLang's static allocation is about
`f × available_before_load`, bounded conservatively using `f × T`.
A release during loading can let the engine take **more than the charge**.
The fixed share promises the numeric engine setting, not a constant KV pool
or a hard allocator cap. Reading these sources establishes the formula,
not native qualification of either build or a checkpoint.

[INFERENCE] On a unified device, the accelerator total is expected to describe
the shared physical pool, but these sources do not establish that it equals
Linux `MemTotal` on a particular machine. Managed qualification must record
vLLM's actual accelerator total and prove it does not exceed the admitted
unified capacity; a missing integrated-device counter is not proof of that
relationship. CPU fixtures cannot establish it.

### Overrun guard and concurrency limit

Before Ready, a measured startup peak above the charged ceiling fails
`fixed_share_peak_exceeds_charge`. Normal failed-launch settlement stops
the exact owned engine and releases only after gone evidence. It never
silently re-charges upward or saves the overrun as a larger reusable grant.
The existing adapter observation has no engine-reported static-pool byte
count: this check uses the startup sampler and a fresh final sample.
On discrete memory this is process-attributed GPU and resident host memory;
on unified memory it is the drop in available memory from the arm baseline.
Sampling can miss a short spike, and unrelated activity can mask or confound
the unified-memory drop. This is after-the-fact protection, not prevention.

After a successful uncontended start, the existing store records the measured
peak as evidence. While `startup` remains declared, every later start still
charges that declaration plus its allowances, in cold and Ready; the stored
measurement neither lowers nor raises it. A measured peak above that charge
is the failure described above, never a larger reusable grant. Without a
declaration the existing measured-peak replacement of the conservative cold
placeholder remains unchanged.

The existing `startup.rs::sglang_startup_contended` gate serializes Initialize
operations on the same machine while SGLang is involved; cold reservations
remain held until Ready. It does **not** stop another managed engine from
parking or stopping during loading: those releasing transitions have separate
scheduler slots. Unmanaged processes are outside CapyCTL's control either
way. This change does not widen the gate. Release/profiling coordination is
tracked in [#283](https://github.com/edurdias/capyctl/issues/283).

### Context and qualification

Fixed-share mode requires an explicit `context_length`. Inspection reports
that requested value with native KV/state capacity unknown until startup;
it never invents fitted capacity from an upper-bound reservation. Dense,
hybrid and ReplaySSM models retain native allocation: CapyCTL adds no derived
`max_total_tokens`, state slots or running-request reduction. Explicit typed
pool settings remain explicit limits, not inferred guarantees.

CPU tests cover exact rendering, reserved raw options, incompatible byte
grants, family/context refusals, both memory shapes' managed and available
fit refusals, snapshots and fingerprints, both published declared-peak shapes,
named peak sanity refusals, unchanged undeclared charges, declared-charge
retention on later starts, physical-total checks independent of lower
availability, tighter-cgroup refusal and owned termination of an over-ceiling
Fake start, including a declaration below the old estimate. Protected runtime
tests also refuse missing or malformed unified total memory and retain
observed card totals on discrete GPUs.
CPU and Fake-engine tests are not qualification.

Live checks must prove the exact resolved share, requested context and actual
native pool, declared startup/Ready charge and free-reserve behavior on both
memory shapes, observed-overrun failure and owned termination, and retention
of the declared charge after an in-bound peak is stored and the engine starts
again. Undeclared starts must retain conservative sizing and measured cold-peak
reuse. For vLLM on unified memory, record the accelerator total used by
`request_memory` and compare it with the admitted domain capacity.
Native recipe evidence alone does not qualify a managed launch; the source
inspection above does not replace these checks.

## Amendment A26: Inkling2 looped visit caches (#262)

### Decision and limits

Governing: SPEC §§6.1–6.2, 7.2, 7.5, 8.1–8.2 and 17; T53.
Inkling2 loop checkpoints get a separate SGLang layout. Physical layers
price weights; visits price caches. The context limit is
`max_position_embeddings`, or `text_config.model_max_length` when absent.
This alias is not a generic rename for other families.

The accounted path is one rank, BF16 model/KV/convolution storage, page size 128,
separate full/SWA pools, SWA/full token ratio 0.1, and no draft or the
checkpoint's bundled DSpark draft. Verification uses the checkpoint's
block size (eight for Mini, gamma seven). Different precision, variable
loops, shared-cache/pass overrides, unified-pool storage and unaccounted
state/layout overrides refuse. They never become a dense-layer estimate.
FP8 attention weights do not imply FP8 KV.

Byte-grant launches fit KV plus page padding and reserve convolution
slots beside weights and KV. MTP weights already belong to the checkpoint
weight total (`mtp.safetensors` included), without a second charge.
Six convolution tensors exist at every visit, including both global/local
K,V pairs. Temporal SSM state is empty.

With a fixed share (A25), SGLang profiles and sizes its own pools.
CapyCTL retains layout facts but reports actual KV token capacity,
convolution slots and allocated bytes as unknown until observed.
The required declared context remains a requirement, not proven capacity.
A physical-domain share ceiling is not a KV byte grant. The candidate's
262144 context and the native measurement without a context override
(1048576 model limit) are different configurations.

Inkling2 loop deployments use `restart_only` until lifecycle is measured.
Explicit `deep` or `host_backed` refuses, including resident-weight parking.
The launching host repeats the family gate after deferred inspection.

Use explicit reasoning parser `inkling` and tools `inkling2`. Explicit
precedence is unchanged; `auto` stays unknown rather than guessing Qwen
markup. The pinned chat template defaults effort to 0.9, ignores
`enable_thinking`, and maps `reasoning_effort: "none"` to zero.
Readiness/wake put that value in `chat_template_kwargs`, selected by
checkpoint identity, not served alias. Other families keep their probe.

### Formula evidence

Engine sources below pin `92e894ef904bfdb5c0cf2f2a541cbd4eec023573`.
The [checkpoint config][a26-config] pins
`f3a7d6f69777e2713adaffbda1460581b1dabf60`. [Generation config][a26-generation]
supplies sampling defaults only. [Quantization config][a26-quant] mixes NVFP4, MXFP8, FP8 and
unquantized weights; its MTP group is BF16. It changes no measured BF16
KV/convolution formula.

Let L be physical layers, [a,b) loop core, P passes, H KV heads, D head
width, U hidden width, K convolution kernel, F full tokens, S local tokens,
p page size, M usable state slots, R running requests and B draft tokens.
Bytes below describe tensors, not allocator/process totals.

| Component | Formula and Mini value | Evidence |
|---|---|---|
| Visits | V=L+(b−a)(P−1)=24+12×2=48 | [Loop/cache mapping][a26-loop], lines 122–134, 174–203 |
| Local/global visits | local=20+10×2=40; global=V−local=8 | Same mapping and checkpoint `local_layer_ids` |
| Context | 1048576 from `model_max_length` | [Constructor][a26-loop], lines 75–77 |
| Global target KV | (F+p)×2×8×128×2×8=(F+p)×32768 | [Pool geometry][a26-pools], lines 858–871; [padding page][a26-memory], lines 2686–2758 |
| Local target KV | (S+p)×2×8×128×2×40=(S+p)×163840 | Same geometry; S=floor(F×0.1/p)×p, solver lines 1029–1069 |
| Bundled draft | one global and two local layers: (F+p)×4096 and (S+p)×8192 | [MTP conversion][a26-loop], lines 309–355; independently confirmed by retained log |
| Conservative KV charge | 32768+0.1×163840+3×4096=61440 bytes per full token; reserve padding pages first | [Solver][a26-pools], lines 143–162, 956–973, 1078–1087 charges all draft layers at full capacity, although physical local allocation is smaller |
| Convolution slot | V×(K−1)×[2HD+2H_local D_local+2U]×2=2506752 bytes | [Six BF16 tensors][a26-conv], lines 218–255; every visit has state, loop mapping lines 191–203 |
| Main convolution | (M+1)×2506752; five usable slots per planned running request | [Slot policy][a26-state], lines 3374–3411; [physical tensors][a26-memory], lines 742–748 |
| Speculative convolution | (R+1)×B×2506752; no deduplication | [Inkling disables dedup][a26-conv], lines 408–421; [dense intermediate windows][a26-memory], lines 983–1007 |
| Local admission | S strictly greater than window+p | [SWA validation][a26-pools], lines 280–297 |

The padding reservation is a conservative CapyCTL bound on physical tensors;
the engine's token charge does not subtract it itself. Generic startup
overhead remains an estimate, not a measured Inkling peak. [INFERENCE]
It does not prove enough first-start room; conservative startup admission
and a managed live measurement still apply.

### Planned bytes and measured native pools

The fixture retains [log Git blob][a26-log]
`5a2ec477993974593a5ab500cbcd336338826fc6` values:
F=1181824, S=118144, p=128, M=1060, R=48, B=8.
This evaluates formulas at observed capacities; it does not predict
profiled free memory from a static fraction.

| Pool | Planned bytes | Planned GiB | Measured GiB |
|---|---:|---:|---:|
| Target global K / V, each | 19365101568 | 18.04 | 18.04 / 18.04 |
| Target local K / V, each | 9688842240 | 9.02 | 9.02 / 9.02 |
| Draft global K / V, each | 2420637696 | 2.25 | 2.25 / 2.25 |
| Draft local K / V, each | 484442112 | 0.45 | 0.45 / 0.45 |
| Main convolution | 2659663872 | 2.48 | 2.48 |
| Speculative convolution | 982646784 | 0.92 | 0.92 |

A separate deterministic 64 GiB KV byte grant plans 1117952 full tokens,
111744 local tokens, and caps undeclared context at 1048576. For 48
running requests it plans 240 usable convolution slots (604127232 bytes
with padding) and 982646784 scratch bytes. This is not equivalent to the
native 0.80-share measurement.

### PR installation registration

The retained installer uses `pip install --no-build-isolation --no-deps`
on its source directory, without `-e`. Both install reports record
`sglang 0.0.0.dev1+g92e894ef9` with noneditable `dir_info: {}`.
Existing metadata detection accepts it as uncertified built-in SGLang;
`engine add --custom` is not needed. Editable installs remain refused.
CPU characterization covers both cases.

The three-file loader patch must reach installed `site-packages` as well
as retained source, as the recipe directs. Patching source alone changes
neither running code nor its fingerprint. Register after patching:

```sh
capyctl --config /home/me/host.yaml engine add \
  /home/me/sglang-inkling-pr51926-venv/bin/python3 \
  --name sglang-inkling --deep-park disabled --drift refuse
```

Readable distribution metadata and installed package files, including
all three patches, are required. `direct_url.json` records provenance;
it is not a substitute fingerprint. No proven detection bug justified
weakening existing checks.

Registration itself computes core capabilities but consumes only the
parking result; `--deep-park disabled` does not enforce core compatibility.
Static inspection found a concrete protected-launch API blocker in this
pin: its `ServerArgs` no longer declares `enable_dp_attention`,
`smg_grpc_mode` or `smg_http_sidecar_port`, which CapyCTL's core check and
constructor mapping still require. The PR replaces the first with
`attn_dp_size`; its serving namespace has newer gRPC/sidecar fields.
See [removed arguments][a26-removed] and [serving fields][a26-serving].
The protected core check must stay closed. Supporting that API requires
a runtime mapping migration, not a version-detection exception. Successful
registration does not currently establish a launchable protected PR build.

### Live gate

CPU and Fake-engine tests are not qualification. A managed protected
launch on GB10 must prove wrapper/import and protected-API compatibility,
exact resolved arguments/environment, BF16 target/draft KV and convolution
allocations, requested context admission (262144 separately from the
native 1048576 limit), exact-OK readiness with effort disabled, explicit
parser behavior, and repeated stop/reinitialize/wake with correct process
cleanup and reservations. Measure startup peak and retained footprint
under the registered patched build. No whole-model parking, engine
qualification or native-command equivalence is claimed.

[a26-config]: https://huggingface.co/capyctl/Inkling-2-Mini-NVFP4-FP8/raw/f3a7d6f69777e2713adaffbda1460581b1dabf60/config.json
[a26-loop]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/configs/inkling2.py
[a26-pools]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/model_executor/pool_configurator.py
[a26-conv]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/configs/inkling.py
[a26-state]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/mem_cache/kv_cache_configurator.py
[a26-memory]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/mem_cache/memory_pool.py
[a26-removed]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/server_args.py#L218-L260
[a26-serving]: https://github.com/sgl-project/sglang/blob/92e894ef904bfdb5c0cf2f2a541cbd4eec023573/python/sglang/srt/arg_groups/fields/serving.py

[a26-generation]: https://huggingface.co/capyctl/Inkling-2-Mini-NVFP4-FP8/raw/f3a7d6f69777e2713adaffbda1460581b1dabf60/generation_config.json
[a26-quant]: https://huggingface.co/capyctl/Inkling-2-Mini-NVFP4-FP8/raw/f3a7d6f69777e2713adaffbda1460581b1dabf60/hf_quant_config.json
[a26-log]: https://api.github.com/repos/edurdias/capyctl-recipes/git/blobs/5a2ec477993974593a5ab500cbcd336338826fc6

## Amendment A27: bounded kernel-build deadlines (2026-12-02)

### Accepted fallback and evidence

I separate the accepted bounded change from the build-window proposal below.
The fallback does not add a lifecycle phase, extend a running deadline, or
claim that a compiler is making progress.

On 2026-12-02, a GB10 cold build of SGLang 0.5.21's MoE kernel set
contained 97 compile units. Two one-job attempts, each bounded at about
740 s, completed seven units (513 s summed compile time, longest 190 s),
then twelve more (575 s summed, longest 152 s). Unfinished units restarted;
completed units were reused. These attempts made progress, but neither
completed the full build. Extrapolating from those 19 of 97 units gives
roughly 5,000–7,000 job-seconds: about 100 minutes at one job, 50 at two,
20 at five, or 10 at ten, before load and warmup. This is not a measured
full-set duration or a scaling/completion guarantee. A second GB10's
two-job cold build completed five kernel command spans totalling
1956.880 s (the MoE group 1460.242 s, GEMM 439.748 s); graph compilation
was separately 44.21 s, and whole engine initialization 2072.23 s.
Those scopes overlap and are not added together. Kernel work alone
exceeded 1800 s; initialization fit an explicit 3600 s window. Compiler
resident memory peaked at 22,312,902,656 bytes; minimum available memory
was 48,822,788,096 bytes. This different kernel set does not establish
the one-job set's full duration.

The accepted default change adds a conservative 7,000 s build allowance
to the existing vLLM/SGLang derived load-and-warmup expression, **inside
the existing caps**:

`Initialize = min(120 s + 10 s × ceil(weights / decimal GB) + 480 s + 7000 s, 1800 s, request_deadline)`.
The 7000 s allowance deliberately saturates the existing cap: all newly
resolved vLLM/SGLang defaults become `min(1800 s, request_deadline)`,
including pending checkpoint facts. Resolution conservatively assumes one
job because the actual launch-time job count is not known then.

This supersedes A7's derived expression for newly resolved vLLM/SGLang
deployments. With pending checkpoint facts their derived Initialize is
also 1800 s, lowered to the request deadline: missing facts do not prove
warm kernels. Explicit timeouts, historical frozen values and other engine
families keep their existing rules. Derived `restart_only` wakes inherit
Initialize under A23. No setting named
`timeouts.kernel_build` or `timeouts.kernel_build_no_progress` is implemented.
With a request deadline of at least 1800 s, the capped default can help a
roughly five-job build. A two-job build may need an explicit Initialize and
request deadline of 3600 s, but the upper estimate alone is 3500 s: load
and warmup can still take the total beyond that ceiling. A one-job
100-minute build remains beyond the current single-operation ceiling.
Increasing only `request_deadline` does not lift the 1800 s derived cap.
The host's `resource_policy.queue.request_deadline` defaults to 1800 s
and must also be raised to 3600 s for a one-hour window; a deployment can
only shorten that host bound. Explicit `timeouts.initialize` or the CLI
override is needed too. Raising the host bound also raises inference
queue-wait time; accepted on-demand activation remains detached.
Existing deployments keep their frozen windows; use a supported CLI
override or save/redeploy a new revision to adopt the new default.
As before, a provisional revision rederives its derived windows from new
checkpoint facts when measurement completes; that finalization uses the
current formula. Exact decoding preserves historical resolved snapshots,
including each historical Initialize/derived-wake pair.

Because the capped allowance applies to every newly resolved start, not
only a proven cold cache, an alive hung load can be detected almost
20 minutes later than under the old derived formula (a 740 s window
becomes 1800 s: 17 minutes 40 seconds later). Process exit and
administrative stop still interrupt immediately; this does not increase
the existing upper bound of 1800 s for an undeclared Initialize.


At the unchanged launch deadline, **only if the existing build watcher
still observes an active build**, the embedded path carries
`kernel_build_timeout` in `RuntimeError::Uncertain` text. Fixed domain
classification supplies a status hint, which the web UI displays; no new
management/router error-envelope code is introduced. The diagnostic says
progress is unknown. CapyCTL retains
the kernel cache; whether the engine reuses completed units is
engine-dependent. No completion count, stalled-build diagnosis, successful
cleanup, or Ready state is inferred. A timeout without an active observed
build keeps its ordinary diagnostic. Reservations and ownership survive
uncertainty until normal reconciliation proves the processes gone.

The current on-demand caller can receive generic HTTP 503 `unavailable`
with `retryable: true` while its accepted start continues independently;
this is not a build-specific response or a promise of eventual readiness.
Returning structured build detail from an alive remote launch needs a
protocol change: the existing `launch_failure` field is valid only once
all processes are gone.
The owning host role log also names the build timeout; the enrolled server
retains its generic uncertainty under the existing protocol.

An observed `kernel_build_timeout` after the launch is armed does not
automatically retry: settlement terminates the owned launch, proves it
gone and closes that start (ADR 0011, decision 5). The operator must
submit a new start after cleanup. **This amends ADR 0033 §8:** an observed
compiler timeout is not an LMCache connector failure. It preserves the
cache configuration and skips the sticky connector fallback, in both
`auto` and `required` modes. Ordinary first-start LMCache readiness failure
in the default `auto` mode can still retry once without the connector,
with a fresh request deadline; `required` retains its no-fallback rule.
Separately, a pre-arm, no-effect `InitializeStatus::Planned` refusal has
the existing three-attempt budget, with 30 s and 60 s holds inside the
same original command deadline. Remote uncertainty reconciles the same
binding; it does not relaunch it.
Progress-aware retries outside that budget would require persisted
lifecycle changes and remain a proposal, not an implemented “attempt N”
phase or an automatic path to a complete build.

### Proposed separate build window — not implemented or available

The intended full behavior uses separate deployment bounds:

- `timeouts.kernel_build`: a build allowance with default maximum **2h**.
- `timeouts.kernel_build_no_progress`: **10m** of wall time without
  observed progress, independently of the total allowance.

These names are design proposals, not accepted configuration fields.
The total start bound is the original Initialize window plus at most
2h of observed build time. Only observed build intervals consume the
extra allowance; load, readiness probes and warmup outside those intervals
retain the original Initialize budget. Repeated build spans cannot reset
either total. A `restart_only` wake receives the same protection because it
launches again, not because ordinary deep-park restoration gets two hours.

The host must own observation and deadline enforcement. Compiler identity
must be tied to the owned launch (including process start identity, not
just a reusable PID). Identity alone is too weak: a sleeping compiler or
`ninja` can remain present forever. Advancing compiler CPU time counts as
progress during a long unit even when no object file is finished; bounded
observations of content changes in the launch's owned kernel cache also
count. Merely seeing the same process or touching a timestamp does not.
The no-progress interval measures elapsed wall time since the last such
advance; CPU advancement does not pause that wall clock. Unknown or
unavailable observations must not be invented as progress.

The 7,000 job-second upper estimate divided by the safe compile-job count
provides a rough allowance basis, with headroom and the 2h maximum. It
does not authorize increasing parallelism: the current memory-aware job
limit, free reserve and cold reservation still apply. Standalone can
observe launch-time availability and choose jobs then, not at deployment
resolution. An enrolled server must conservatively assume one job unless
the host negotiates the count for that launch. A measured startup peak is
memory evidence, not a cheap qualified cache identity: it cannot prove
that this installation, compiler, device and kernel set will avoid a new
build. There is no guaranteed cache qualification that safely removes
the allowance from peak evidence alone.

The host and server must agree a `kernel_build_window` capability and the
same bounded deadline contract before launch. The current `BuildWatch`
exposes an active boolean and reports spans only on completion;
`LaunchSingle` has an immutable deadline. Neither can implement a safe
pause by changing just an adapter timer. The protocol must carry
live observation, the agreed allowance/deadline and failure detail while
an owned process remains alive. Version skew must refuse the requested
feature explicitly, never silently extend a deadline or pretend the peer
understands it.

During this proposed window, inference would return HTTP 503
`model_building_kernels`, `retryable: true`, and `Retry-After`, without
holding one request for hours. `start --wait`, status and the UI would
show “building kernels” and elapsed time, never Ready. Exhausting the
build allowance would produce typed `kernel_build_timeout`; the separate
no-progress wall bound would produce typed `kernel_build_stalled`.
Both would describe retained cache and actionable checks of memory,
safe job count and engine/compiler logs, without promising reuse.
Existing generic unavailable responses do not implement this contract.

Reservations, endpoint ownership and launch identity remain held during
the build and any uncertain settlement. A deadline is not evidence of
release. Administrative stop (#300) must still stop live-verified owned
processes promptly with the normal grace, without waiting for the build
allowance, and prevent later readiness or reactivation.

### Why decoupling is deferred; acceptance boundaries

I defer the separate two-hour default until the negotiated protocol and
no-progress detection exist. Declared timeout validation, the store's
ordinary lifecycle acceptance, placement clamping and CLI windows all
tie Initialize to `request_deadline`, whose current maximum and host
ceiling are 3600 s. Raising Initialize alone to two hours is therefore
not supported. A capped default of at most one hour cannot cover the
one-job evidence. Conversely, adding a blanket two-hour wait with no
progress detector can delay detecting an alive but hung engine by up to
two hours. The accepted capped allowance helps some safe job counts;
it is not the full two-hour design.

SPEC T55 covers the capped default and observed-build diagnostic fallback.
Proposed tags BW-P1–BW-P5 cover allowance/load accounting, CPU/cache progress
and stalled wall time, host/server skew, build-specific responses/status,
and prompt administrative stop with retained accounting. They are not
normative shipped requirements. Focused fallback tests cover the capped
default, pinned snapshots and observed-build diagnostics. CPU and Fake-engine tests are not
qualification. A managed cold-cache build through readiness, cache reuse
after a bounded retry, and stop/cleanup checks remain live qualification
work; no completed full-build result is claimed here.
