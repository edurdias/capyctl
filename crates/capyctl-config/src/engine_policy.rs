//! Shared, closed launch argument and environment policy.
//!
//! ADR 0014 §3, §6, §8 (owner decisions E1, Q10): a deployment may pass ordinary
//! engine arguments behind `accept_extra_args: true`. Settings capyctl owns are
//! reserved and always refused, however they are spelled; security-sensitive
//! options (code loading, paths, listeners and egress) need named host approval.
//! Everything else is ordinary and passes through unchanged: capyctl checks shape,
//! not arity or meaning, which the engine's own parser owns.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Vllm,
    Sglang,
    /// ADR 0023: TensorFold, restart-only, registered with `engine add`.
    Tensorfold,
    /// ADR 0029: llama.cpp's `llama-server`, restart-only, one GGUF model per
    /// deployment, registered as a bare binary with `engine add`.
    Llamacpp,
    /// ADR 0038 §1: TensorRT-LLM's `trtllm-serve`, restart-only, one Hugging
    /// Face checkpoint on the PyTorch backend on one GPU, registered from its
    /// virtual environment with `engine add`. The kind is spelled after the
    /// product (owner decision 2026-10-27, question 8).
    #[serde(rename = "tensorrt-llm")]
    TensorrtLlm,
    /// ADR 0031: a custom engine, a program CapyCTL has no integration for,
    /// started from a host-approved manifest; restart-only, one process per
    /// instance, registered with `engine add --custom`.
    Custom,
}

impl Engine {
    /// Every engine kind, in the order lists show them.
    pub const ALL: [Engine; 6] = [
        Engine::Vllm,
        Engine::Sglang,
        Engine::Tensorfold,
        Engine::Llamacpp,
        Engine::TensorrtLlm,
        Engine::Custom,
    ];

    /// The serde, CLI and profile name of the kind.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Vllm => "vllm",
            Engine::Sglang => "sglang",
            Engine::Tensorfold => "tensorfold",
            Engine::Llamacpp => "llamacpp",
            Engine::TensorrtLlm => "tensorrt-llm",
            Engine::Custom => "custom",
        }
    }

    /// The kind a name stands for; exact, lowercase.
    pub fn from_name(name: &str) -> Option<Engine> {
        Self::ALL.into_iter().find(|engine| engine.name() == name)
    }
}

/// ADR 0014 §3: vLLM options capyctl renders from the grant, placement and binding.
/// `--kv-cache-dtype` and `--block-size` are typed deployment fields now, not
/// reserved.
pub const VLLM_RESERVED_FLAGS: &[&str] = &[
    "--host",
    "--port",
    "--model",
    "--served-model-name",
    "--device",
    "--tensor-parallel-size",
    "--pipeline-parallel-size",
    "--gpu-memory-utilization",
    "--cpu-offload-gb",
    "--swap-space",
    "--kv-cache-bytes",
    "--kv-cache-memory",
    "--kv-cache-memory-bytes",
    "--enable-sleep-mode",
    "--api-key",
    // Spec §3: the guard middleware is owned by capyctl, not a profile — a
    // profile cannot pass its own `--middleware` to bypass or replace it.
    "--middleware",
    // SPEC §13.3 (amended 2026-10-08; owner decision 2026-10-20): request and
    // output logging are rendered off on every launch, so no prompt or
    // completion reaches the engine log. vLLM 0.29.0, 0.30.0 and 0.31.0 define
    // `--enable-log-requests` and `--enable-log-outputs` as boolean switches
    // (each with a `--no-` negation, refused here too); `--disable-log-requests`
    // exists in none of them and stays refused at deploy time.
    "--disable-log-requests",
    "--enable-log-requests",
    "--enable-log-outputs",
    // W8 reads the engine's metrics; turning them off would blind load reports.
    "--disable-log-stats",
    // SPEC §17 (owner decision 2026-10-09): always on; the router reads the
    // per-request `metrics` object it adds to each response.
    "--enable-per-request-metrics",
    // ADR 0014 §3, ADR 0017 §2 (version skew): vLLM 0.31.0 moved logging into
    // the nested `--logging-config` dotted config (`vllm/config/logging.py`);
    // the whole surface and every `--logging-config.<field>` spelling resolve
    // to one parser destination, beside the legacy `--log-config-file` and
    // `--log-level` overrides. Reserved however the build spells them; the
    // protected entry compares the destinations the installed parser defines.
    "--log-config-file",
    "--logging-config",
    "--log-level",
    "--uvicorn-log-level",
    "--disable-uvicorn-access-log",
    "--data-parallel-size",
    "--data-parallel-address",
    "--data-parallel-rpc-port",
    "--distributed-executor-backend",
    "--headless",
    "--api-server-count",
    "--uds",
    "--root-path",
    "--ssl-keyfile",
    "--ssl-certfile",
    "--ssl-ca-certs",
    "--revision",
    "--code-revision",
    // SPEC §8.2 / T21: vLLM 0.29 serves gRPC and re-reads SSL material on
    // these switches; capyctl owns every listener and the SSL family.
    "--grpc",
    "--enable-ssl-refresh",
    // SPEC §8.2 / T21: multi-node rendezvous. A single-rank launch is capyctl's;
    // these would open or dial a TCP rendezvous off the loopback file store.
    "--nnodes",
    "--node-rank",
    "--master-addr",
    "--master-port",
    // SPEC §8.2 / T21: vLLM 0.30 scale-out registers extra serving routes
    // (`/render`, `/derender`, `/inference/v1/generate`); capyctl never enables it.
    "--enable-scale-out",
    // SPEC §8.2 / T21: vLLM 0.32.0 opens a second, gRPC listener on this port
    // beside HTTP (`FrontendArgs.grpc_port`, with its Rust frontend); capyctl
    // owns every listener.
    "--grpc-port",
    // SPEC §8.2 / T21: 0.33.0's sleep backend loads registered code, and
    // watchdog_config can write stack dumps. Dotted JSON remains owned too.
    "--sleep-mode-backend",
    "--watchdog-config",
    // ADR 0018 amendment A5 / SPEC §8.2: 0.34.0 may otherwise dial a
    // frontend, change owned KV allocation, or start parked for checkpointing.
    "--headless-client-handshake-address",
    "--enable-extensible-kv-cache",
    "--checkpoint-prepare-on-startup",
    // ADR 0018 amendment A6 / SPEC §8.2: 0.35.0 scale-out/tokens-only, S3
    // tensor fetches, and cross-process multimodal SHM buffer naming stay owned.
    "--tokens-only",
    "--mm-tensor-refs-config",
    "--mm-shm-cache-buffer-name",
    // ADR 0036 §2: CapyCTL renders `--runner pooling` on an embeddings
    // deployment and nothing on any other, so neither a chat deployment's
    // extra arguments nor an embeddings one's may choose the runner or the
    // conversion (vLLM picks `--convert auto` itself).
    "--runner",
    "--convert",
];

/// Whole option families reserved for vLLM: any option whose name starts here.
/// `--capyctl-` is the protected entry's own family (its user-arguments marker);
/// the vLLM renderer refuses it, so resolution must too, before any effect.
const VLLM_RESERVED_FAMILIES: &[&str] = &["--ssl-", "--data-parallel-", "--capyctl-"];

/// ADR 0014 §4: reserved while sleep mode is on, where capyctl always renders
/// the loader: the deployment's typed `vllm.safetensors_load_strategy`, or
/// capyctl's default `eager` on every memory shape (amendment A21, note of
/// 2026-10-15).
const VLLM_SLEEP_RESERVED: &[&str] = &["--safetensors-load-strategy"];

/// ADR 0037 §7 (owner decision 2026-10-27, question 7): vLLM's tracing
/// options are CapyCTL's in every spelling, whatever the host approves. With
/// engine tracing on the adapter renders `--otlp-traces-endpoint` in the
/// reserved block; `--collect-detailed-traces` is never rendered. An earlier
/// approval of `--otlp-traces-endpoint` no longer admits it.
pub const VLLM_TRACING_OPTIONS: &[&str] = &["--otlp-traces-endpoint", "--collect-detailed-traces"];

/// ADR 0037 §7 (owner decision 2026-10-27, question 7): SGLang's tracing
/// `ServerArgs` fields (`arg_groups/fields/observability.py`), CapyCTL's in
/// every spelling, whatever the host approves. The option is the field with
/// `_` spelled `-`.
pub const SGLANG_TRACING_FIELDS: &[&str] = &[
    "enable_trace",
    "otlp_traces_endpoint",
    "otlp_service_name",
    "trace_modules",
];

/// ADR 0037 §7: why the tracing options are owned, for the flag table.
const TRACING_OWNED: &str = "CapyCTL renders engine tracing from the host's \
     `observability.tracing.engines`, exporting only to a loopback endpoint";

fn tracing_option(engine: Engine, name: &str) -> bool {
    match engine {
        Engine::Vllm => VLLM_TRACING_OPTIONS.contains(&name),
        Engine::Sglang => SGLANG_TRACING_FIELDS
            .iter()
            .any(|field| sglang_field_option(field) == name),
        _ => false,
    }
}

/// ADR 0014 §3: SGLang `ServerArgs` fields capyctl owns. The option spelling is the
/// field with `_` replaced by `-`; [`SGLANG_RESERVED_ALIASES`] adds the other
/// spellings SGLang's parser accepts for the same fields.
pub const SGLANG_RESERVED_FIELDS: &[&str] = &[
    "host",
    "port",
    "api_key",
    "admin_api_key",
    "model_path",
    "tokenizer_path",
    "served_model_name",
    "revision",
    "device",
    "base_gpu_id",
    "gpu_id_step",
    "tp_size",
    "dp_size",
    "pp_size",
    "ep_size",
    "dcp_size",
    "attn_cp_size",
    "moe_dp_size",
    "nnodes",
    "node_rank",
    "dist_init_addr",
    // SPEC §8.2 / T21: rendezvous data is capyctl's; single-rank SGLang uses a
    // private file store (runtime/loopback_rendezvous.py), never a TCP port.
    "nccl_port",
    "use_ray",
    "enable_dp_attention",
    // SPEC §9.1 / T21, ADR 0017 §2: the replacement also stays single-rank.
    "attn_dp_size",
    "mem_fraction_static",
    "cpu_offload_gb",
    "enable_memory_saver",
    "enable_weights_cpu_backup",
    "enable_draft_weights_cpu_backup",
    "grpc_port",
    "grpc_mode",
    "smg_grpc_mode",
    "sidecar",
    "sidecar_args",
    "smg_http_sidecar_port",
    "gated_launch_port",
    "enable_http_worker_reuseport",
    // The newer weight-cache daemon has a separate rendezvous and control socket.
    "weight_cache_mode",
    "weight_cache_socket",
    "fastapi_root_path",
    "enable_http2",
    "enable_ssl_refresh",
    "log_level",
    "log_level_http",
    "log_requests",
    "log_requests_target",
    "crash_dump_folder",
    "enable_metrics",
    // SPEC §17 (owner decision 2026-10-09): always on; the router reads the
    // cached-token count it adds to each response's usage.
    "enable_cache_report",
    "skip_server_warmup",
    "disaggregation_mode",
    "enable_hierarchical_cache",
    "hicache_storage_backend",
    "hicache_storage_backend_extra_config",
    "enable_lmcache",
    "lmcache_config_file",
    "enable_flexkv",
    "flexkv_config_file",
    // ADR 0033 §11 / T21: external cache ownership is exclusive, including
    // the dynamic backend's module-loading configuration.
    "enable_unified_cache_external_linker",
    "unified_cache_external_linker_backend",
    "unified_cache_external_linker_config",
    "quantize_and_serve",
    // ADR 0036 §2: rendered `--is-embedding` on an embeddings deployment only,
    // so no deployment's extra arguments may set it.
    "is_embedding",
];

/// Other spellings SGLang's parser accepts for reserved fields.
const SGLANG_RESERVED_ALIASES: &[&str] = &[
    "--model",
    "--tensor-parallel-size",
    "--tp",
    "--data-parallel-size",
    "--dp",
    "--pipeline-parallel-size",
    "--expert-parallel-size",
    "--ep",
    // Further aliases the installed 0.5.20 parser declares (fields/parallel.py,
    // fields/observability.py) for reserved fields.
    "--nccl-init-addr",
    "--decode-context-parallel-size",
    "--attention-context-parallel-size",
    "--attention-data-parallel-size",
    "--moe-data-parallel-size",
    "--grpc-http-sidecar-port",
];

/// ADR 0023 §3: TensorFold 0.6.0 to 0.6.5 `serve` options capyctl renders or forbids
/// (`tensorfold/cli_args.py`). `--drafter` is not here: like other engines'
/// draft model options it is an approved path option. `--tp`, `--rank`,
/// `--master` and `--master-port` are rendered by capyctl for a two-rank group
/// member (ADR 0028 §10) and never stated by the user.
/// `--api-key`, `--api-key-file` and `--metrics-open` (0.6.5) are reserved as
/// vLLM's `--api-key` is: capyctl owns authentication, and an engine key would
/// lock capyctl out of the engine's routes and `/metrics`.
pub const TENSORFOLD_RESERVED_FLAGS: &[&str] = &[
    "--host",
    "--port",
    "--name",
    "--alias",
    "--backend",
    "--context",
    "--tp",
    "--rank",
    "--master",
    "--master-port",
    "--snapshot-dir",
    "--no-update-check",
    "--api-key",
    "--api-key-file",
    "--metrics-open",
];
const TENSORFOLD_RESERVED_FAMILIES: &[&str] = &["--capyctl-"];
/// ADR 0023 §4: the native spelling of each typed TensorFold field.
const TENSORFOLD_TYPED_OPTIONS: &[(&str, &str)] = &[
    ("--kv-dtype", "kv_cache_dtype"),
    ("--max-tokens", "tensorfold.max_tokens"),
    ("--thinking", "tensorfold.thinking"),
];
/// ADR 0023 §3: sensitive TensorFold 0.6.0 to 0.6.5 options. `--snapshot-dir` is
/// also reserved. `--drafter` is a path option exactly as SGLang's
/// `--speculative-draft-model-path` (ADR 0014 §8, ADR 0023 §5): named approval,
/// and a value inside `security.approved_paths`.
const TENSORFOLD_SENSITIVE: &[(&str, Sensitivity)] = &[
    ("--vision-urls", Sensitivity::ListenerOrEgress),
    ("--lane-kernels", Sensitivity::Code),
    (
        "--snapshot-dir",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--drafter",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
];
const TENSORFOLD_SHAPED: &[&str] = &[];

/// ADR 0023 §3, §5: what a TensorFold pass-through vector says about drafts:
/// whether it names a `--drafter`, and whether it turns drafts off with
/// `--no-drafts` (both in any spelling TensorFold's parser expands). capyctl
/// renders `--drafter none` only when it says neither, so TensorFold never
/// picks a drafter itself; saying both is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TensorfoldDrafts {
    pub names_drafter: bool,
    pub drafts_off: bool,
}

/// Why a TensorFold argument vector's drafter choice is refused.
pub const TENSORFOLD_DRAFTS_CONFLICT: &str =
    "`--no-drafts` turns drafts off and `--drafter` names a drafter; keep one of them";

pub fn tensorfold_drafts(args: &[String]) -> Result<TensorfoldDrafts, ProfileArgError> {
    let mut drafts = TensorfoldDrafts::default();
    for option in parse_options(args)? {
        let name = option.name.as_str();
        drafts.names_drafter |= matches_name(name, "--drafter");
        drafts.drafts_off |= name.len() > "--no-".len() && "--no-drafts".starts_with(name);
    }
    Ok(drafts)
}

/// ADR 0023 §4 (amended 2026-10-03): TensorFold's `--parallel` among `args`,
/// in any spelling its parser expands (exact, `=value`, underscores, an
/// abbreviation): `Some` with the last occurrence's value, `None` when absent.
pub fn tensorfold_parallel(args: &[String]) -> Result<Option<Option<String>>, ProfileArgError> {
    Ok(parse_options(args)?
        .into_iter()
        .rev()
        .find(|option| matches_name(&option.name, TENSORFOLD_PARALLEL))
        .map(|option| option.value))
}

/// TensorFold's option for the requests it decodes together.
pub const TENSORFOLD_PARALLEL: &str = "--parallel";

/// Whole option families reserved for SGLang: every `ssl_*` field, the
/// `modelopt_*_path` fields (quantization is out of scope, SPEC §1.2), the
/// disaggregation, hierarchical-cache and external-cache integrations (SPEC §12),
/// and the tensor dump family ([`SGLANG_DUMP_FAMILY`]).
const SGLANG_RESERVED_FAMILIES: &[&str] = &[
    "--ssl-",
    "--modelopt-",
    "--disaggregation-",
    "--hicache-storage-",
    "--lmcache-",
    "--flexkv-",
    SGLANG_DUMP_FAMILY,
];

/// SPEC §8.2, T21 (owner decision 2026-10-20): SGLang's tensor dump options.
/// They write activations, which carry request content, to disk.
const SGLANG_DUMP_FAMILY: &str = "--debug-tensor-dump-";

/// SPEC §8.2, T21 (owner decision 2026-10-20): SGLang 0.5.21 and 0.5.22
/// options that write requests, tensors or debug data to a destination of the
/// operator's choosing, or read the key that marks every answer. They are
/// refused in every spelling, not approval-gated: no host approval makes a
/// dump of request content safe. Enumerated from both installed parsers
/// (`ServerArgs.add_cli_args`) and the code that reads each field. Names
/// are `ServerArgs` fields; the option is the field with `_` spelled `-`.
pub const SGLANG_DUMP_RESERVED: &[(&str, &str)] = &[
    (
        "watermark_config",
        "0.5.22: names the file or JSON holding the watermark key that marks \
         every answer (sampling/watermarking/config.py)",
    ),
    (
        "debug_tensor_dump_output_folder",
        "writes every layer's activations, which carry request content, to the \
         folder (load_model_utils.py)",
    ),
    (
        "debug_tensor_dump_layers",
        "selects the layers the tensor dump writes",
    ),
    (
        "debug_tensor_dump_input_file",
        "replays tensors from a file in place of the request's input \
         (entrypoints/http_server.py)",
    ),
    (
        "msprobe_dump_config",
        "a precision-debugger configuration that dumps tensors to disk \
         (misc_utils.py)",
    ),
    (
        "export_metrics_to_file",
        "appends a record of every request to an hourly file \
         (observability/request_metrics_exporter.py)",
    ),
    (
        "export_metrics_to_file_dir",
        "the directory the per-request records are written to",
    ),
    (
        "spec_trace_dir",
        "a directory for speculative-decoding traces",
    ),
];

/// ADR 0014 §6: a configuration file would hide values from every check here
/// (SPEC §8.2), so it is refused for both engines.
const CONFIG_FILE_OPTIONS: &[&str] = &["--config"];

/// ADR 0014 §2: the native spelling of each typed field. A typed field's native
/// spelling in `extra_args` is refused; the typed field is the one way to say it.
const VLLM_TYPED_OPTIONS: &[(&str, &str)] = &[
    ("--dtype", "dtype"),
    ("--quantization", "quantization"),
    ("--kv-cache-dtype", "kv_cache_dtype"),
    ("--max-model-len", "context_length"),
    ("--max-num-seqs", "max_concurrent_requests"),
    ("--enforce-eager", "cuda_graphs"),
    ("--language-model-only", "language_model_only"),
    ("--trust-remote-code", "trust_remote_code"),
    ("--block-size", "vllm.block_size_tokens"),
    ("--max-num-batched-tokens", "vllm.max_num_batched_tokens"),
    // ADR 0014 §4 (amended 2026-10-07): typed, so the raw spelling is refused
    // with or without sleep mode; one way per setting.
    (
        "--safetensors-load-strategy",
        "vllm.safetensors_load_strategy",
    ),
];
const SGLANG_TYPED_OPTIONS: &[(&str, &str)] = &[
    ("--dtype", "dtype"),
    ("--quantization", "quantization"),
    ("--kv-cache-dtype", "kv_cache_dtype"),
    ("--context-length", "context_length"),
    ("--max-running-requests", "max_concurrent_requests"),
    ("--disable-cuda-graph", "cuda_graphs"),
    // SGLang 0.5.20 (arg_groups/fields/exec_.py): the per-phase switches and
    // backends the typed field renders are the same setting.
    ("--disable-prefill-cuda-graph", "cuda_graphs"),
    ("--disable-decode-cuda-graph", "cuda_graphs"),
    ("--cuda-graph-backend-prefill", "cuda_graphs"),
    ("--cuda-graph-backend-decode", "cuda_graphs"),
    // SGLang 0.5.20 `language_model_only` (fields/disagg.py). `--language-only`
    // is a different switch (encoder/language disaggregation), not text-only.
    ("--language-model-only", "language_model_only"),
    ("--trust-remote-code", "trust_remote_code"),
    ("--max-total-tokens", "sglang.max_total_tokens"),
    ("--chunked-prefill-size", "sglang.chunked_prefill_size"),
    ("--tokenizer-worker-num", "sglang.tokenizer_workers"),
];

/// ADR 0014 §8 (owner decision Q10): why an option needs named host approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    /// Loads remote or custom code.
    Code,
    /// Takes a filesystem path; the value must lie inside `approved_paths`.
    /// `checkpoint_exempt` paths may instead lie inside the checkpoint.
    Path { checkpoint_exempt: bool },
    /// Opens a listener or reaches off the host.
    ListenerOrEgress,
    /// A JSON configuration value, which can carry paths or endpoints no
    /// check here reads (SPEC §8.2).
    Config,
    /// vLLM `--speculative-config`: a JSON object whose keys are all in
    /// [`SPECULATIVE_CONFIG_KEYS`] and whose draft `model`, when named, lies
    /// inside `approved_paths`. Anything else is refused, so every path it
    /// can carry is checked (found live 2026-09-25: as a plain path option a
    /// JSON value could never be approved, so vLLM speculation never deployed).
    SpeculativeConfig,
}

/// The `--speculative-config` keys a deployment may set. Only `model` names a
/// path; every other key is a number or a closed word (`moe_backend` picks the
/// draft's MoE kernels, e.g. `triton` where FlashInfer would JIT-compile). A key outside this list
/// (a tokenizer, a revision, a quantization config) is refused.
pub const SPECULATIVE_CONFIG_KEYS: &[&str] = &[
    "method",
    "model",
    "num_speculative_tokens",
    "draft_tensor_parallel_size",
    "prompt_lookup_max",
    "prompt_lookup_min",
    "draft_sample_method",
    "moe_backend",
    // ADR 0018 amendment A5 / #239: only the drafter head's fp8/nvfp4 kernels.
    "draft_lm_head_quantization",
];

/// ADR 0014 §5 amendment A6: the draft model directory a launch's arguments
/// (host-fixed then the deployment's) name for `engine`: vLLM's
/// `--speculative-config` `model`, SGLang's `--speculative-draft-model-path`,
/// TensorFold's `--drafter`. The last one named wins, as in the engines'
/// parsers; only an absolute path is a directory. `None` when the arguments
/// name none (MTP heads live in the checkpoint) or do not parse.
pub fn draft_model_path(engine: Engine, args: &[String]) -> Option<String> {
    let option = match engine {
        Engine::Vllm => "--speculative-config",
        Engine::Sglang => "--speculative-draft-model-path",
        Engine::Tensorfold => "--drafter",
        // ADR 0029 §8: llama.cpp's draft model is a GGUF file
        // (`--model-draft`), never a draft directory.
        Engine::Llamacpp => return None,
        // ADR 0038 §1: speculative decoding is out of scope; its options and
        // `speculative_config` are reserved.
        Engine::TensorrtLlm => return None,
        // ADR 0031 §4: CapyCTL reads nothing from a custom engine's options.
        Engine::Custom => return None,
    };
    let mut named = None;
    for parsed in parse_options(args).ok()? {
        if !matches_name(&parsed.name, option) {
            continue;
        }
        let Some(value) = parsed.value else {
            continue;
        };
        named = match engine {
            Engine::Vllm => serde_json::from_str::<serde_json::Value>(&value)
                .ok()
                .and_then(|config| config["model"].as_str().map(str::to_owned)),
            Engine::Sglang
            | Engine::Tensorfold
            | Engine::Llamacpp
            | Engine::TensorrtLlm
            | Engine::Custom => Some(value),
        };
    }
    named.filter(|path| Path::new(path).is_absolute())
}

/// ADR 0014 amendment A15: whether SGLang arguments (host-fixed then the
/// deployment's) turn on speculative decoding, which SGLang does with
/// `--speculative-algorithm` (abbreviations and the `=` spelling included).
/// Arguments that do not parse are refused by their own validation.
pub fn sglang_speculative(args: &[String]) -> bool {
    parse_options(args).is_ok_and(|options| {
        options
            .iter()
            .any(|parsed| matches_name(&parsed.name, "--speculative-algorithm"))
    })
}

/// SPEC §8.1 / ADR 0008: reject enabling settings before rendering a serial
/// baseline. Use the same parser and abbreviation rules as ordinary validation.
pub fn no_speculation_admitted(engine: Engine, args: &[String]) -> Result<(), String> {
    if matches!(engine, Engine::Custom | Engine::TensorrtLlm) {
        return Err(
            "capability_missing: explicit no-speculation is unsupported for this engine".into(),
        );
    }
    for option in parse_options(args).map_err(|error| error.to_string())? {
        let name = option.name.as_str();
        let value = option.value.as_deref();
        let enables = match engine {
            Engine::Vllm => matches_name(name, "--speculative-config"),
            Engine::Sglang => {
                matches_name(name, "--speculative-algorithm")
                    || matches_name(name, "--speculative-draft-model-path")
                    || matches_name(name, "--enable-mtp")
            }
            Engine::Tensorfold => {
                matches_name(name, "--drafter")
                    || matches_name(name, "--mtp")
                    || matches_name(name, "--enable-drafts")
            }
            Engine::Llamacpp => {
                matches!(
                    name,
                    "--model-draft"
                        | "--spec-draft-model"
                        | "-md"
                        | "--spec-default"
                        | "--spec-draft-hf"
                        | "--hf-repo-draft"
                ) || (name == "--spec-type" && value != Some("none"))
            }
            Engine::Custom | Engine::TensorrtLlm => unreachable!(),
        };
        if enables {
            return Err(format!("`speculation: off` conflicts with `{name}`"));
        }
    }
    Ok(())
}

/// ADR 0008 amendment 2026-10-08: SGLang loads a declared drafter only with
/// speculation on, which is the operator's `--speculative-algorithm`.
pub const DRAFT_NEEDS_SGLANG_ALGORITHM: &str = "`model.draft` is loaded only with speculative \
     decoding on: add `--speculative-algorithm` to the engine arguments; capyctl passes the \
     drafter's directory";
/// ADR 0008 amendment 2026-10-08: vLLM takes its drafter in
/// `--speculative-config`, whose method and token count are the operator's.
pub const DRAFT_NEEDS_VLLM_CONFIG: &str = "`model.draft` needs a `--speculative-config` object \
     in the engine arguments stating `num_speculative_tokens` (and the method); capyctl adds \
     its draft `model`";
/// Why arguments that name their own draft model contradict `model.draft`.
pub const DRAFT_PATH_CONFLICT: &str = "the engine arguments already name a draft model \
     (`--speculative-draft-model-path`, or a `--speculative-config` `model`) and `model.draft` \
     names the drafter; keep one of them";
/// ADR 0023 §5: TensorFold's `--drafter <dir>` is capyctl's for a declared
/// drafter, so the arguments may neither name one nor turn drafts off.
pub const TENSORFOLD_DECLARED_DRAFTER_CONFLICT: &str = "`model.draft` names TensorFold's \
     drafter, so the engine arguments may state neither `--drafter` nor `--no-drafts`";
/// ADR 0029 §8: a llama.cpp draft model is an engine argument, not `model.draft`.
pub const LLAMACPP_DECLARED_DRAFTER: &str = "llama.cpp takes its draft model as \
     `--model-draft <file>` in the engine arguments, inside security.approved_paths; \
     `model.draft` is not supported for llama.cpp";
/// ADR 0038 §1: TensorRT-LLM's speculative decoding is out of scope.
pub const TENSORRT_LLM_DECLARED_DRAFTER: &str = "TensorRT-LLM's speculative decoding is not \
     supported in this version, so `model.draft` is refused";

/// Whether `args` set `option` (abbreviations and the `=` spelling included).
fn names_option(args: &[String], option: &str) -> Result<bool, ProfileArgError> {
    Ok(parse_options(args)?
        .iter()
        .any(|parsed| matches_name(&parsed.name, option)))
}

/// ADR 0008 amendment 2026-10-08: whether a launch's arguments (host-fixed
/// then the deployment's) admit a declared drafter on `engine`, else why
/// not. CapyCTL renders the drafter's directory itself, so arguments that
/// name another draft model contradict the declaration (ADR 0014 §8: the
/// declared path needs no approval because no argument names it); turning
/// speculation on stays the operator's where the engine needs it.
pub fn declared_draft_admitted(engine: Engine, args: &[String]) -> Result<(), String> {
    let malformed = |error: ProfileArgError| error.to_string();
    match engine {
        Engine::Sglang => {
            if names_option(args, "--speculative-draft-model-path").map_err(malformed)? {
                return Err(DRAFT_PATH_CONFLICT.into());
            }
            if !sglang_speculative(args) {
                return Err(DRAFT_NEEDS_SGLANG_ALGORITHM.into());
            }
        }
        Engine::Vllm => {
            let (_, config) = take_speculative_config(args)?;
            let config = config.ok_or(DRAFT_NEEDS_VLLM_CONFIG)?;
            if config.contains_key("model") {
                return Err(DRAFT_PATH_CONFLICT.into());
            }
            if !config.contains_key("num_speculative_tokens") {
                return Err(DRAFT_NEEDS_VLLM_CONFIG.into());
            }
        }
        // ADR 0023 §5: `--drafter <dir>` alone turns TensorFold's drafts on.
        Engine::Tensorfold => {
            let drafts = tensorfold_drafts(args).map_err(malformed)?;
            if drafts.names_drafter || drafts.drafts_off {
                return Err(TENSORFOLD_DECLARED_DRAFTER_CONFLICT.into());
            }
        }
        // ADR 0029 §8: llama.cpp names its draft model with `--model-draft
        // <file>`, an approved path option; there is no declared drafter.
        Engine::Llamacpp => return Err(LLAMACPP_DECLARED_DRAFTER.into()),
        // ADR 0038 §1: speculative decoding is out of scope in 0.2.0.
        Engine::TensorrtLlm => return Err(TENSORRT_LLM_DECLARED_DRAFTER.into()),
        // ADR 0031 §4: a custom engine takes no typed engine field.
        Engine::Custom => return Err(
            "custom_field_unsupported:draft_model: a custom engine's manifest is its whole command"
                .into(),
        ),
    }
    Ok(())
}

/// A `--speculative-config` value: a JSON object.
type SpeculativeConfig = serde_json::Map<String, serde_json::Value>;

/// `args` without their `--speculative-config` (any spelling), and its value
/// as a JSON object. Validation admits at most one across a launch's
/// arguments; a value that is not an object is [`DRAFT_NEEDS_VLLM_CONFIG`].
fn take_speculative_config(
    args: &[String],
) -> Result<(Vec<String>, Option<SpeculativeConfig>), String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut value = None;
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let name = normalize_option_name(token);
        if !token.starts_with("--") || !matches_name(&name, "--speculative-config") {
            kept.push(token.clone());
            continue;
        }
        let text = match token.split_once('=') {
            Some((_, text)) => text,
            None => tokens.next().ok_or(DRAFT_NEEDS_VLLM_CONFIG)?,
        };
        match serde_json::from_str(text) {
            Ok(serde_json::Value::Object(map)) => value = Some(map),
            _ => return Err(DRAFT_NEEDS_VLLM_CONFIG.into()),
        }
    }
    Ok((kept, value))
}

/// ADR 0008 amendment 2026-10-08: vLLM's host-fixed and extra arguments for
/// a launch whose declared drafter CapyCTL materialized at `dir`. The
/// operator's `--speculative-config` leaves the vector it was written in
/// and is rendered with the host-fixed arguments, its `model` set to `dir`:
/// the merged value is CapyCTL's rendering, outside the extras the
/// protected entry gates against `approved_paths` (ADR 0014 §8), because
/// its path is the one CapyCTL chose. Refused as resolution refuses it.
pub fn vllm_args_with_draft(
    fixed: &[String],
    extra: &[String],
    dir: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let all: Vec<String> = fixed.iter().chain(extra).cloned().collect();
    declared_draft_admitted(Engine::Vllm, &all)?;
    let (mut fixed, from_fixed) = take_speculative_config(fixed)?;
    let (extra, from_extra) = take_speculative_config(extra)?;
    let mut config = from_extra.or(from_fixed).ok_or(DRAFT_NEEDS_VLLM_CONFIG)?;
    config.insert("model".into(), serde_json::Value::String(dir.into()));
    fixed.extend([
        "--speculative-config".to_owned(),
        serde_json::Value::Object(config).to_string(),
    ]);
    Ok((fixed, extra))
}
/// ADR 0014 amendment A20 (owner decision 2026-10-09): the in-memory cache of
/// one table an engine keeps when its arguments (host-fixed then the
/// deployment's) leave the checkpoint's tables on disk; `None` when they do
/// not. The last spelling of an option wins, as in the engines' parsers.
///
/// - SGLang 0.5.21: `--ple-offload-backend file`, unless
///   `--no-ple-offload-embedding` turns the offload off (SGLang then refuses
///   to start: the file backend is the offloaded table);
/// - TensorFold 0.6.5: `--ple-on-ssd`;
/// - vLLM 0.30 has no such option.
pub fn disk_table_cache_bytes(engine: Engine, args: &[String]) -> Option<i64> {
    use capyctl_domain::disk_tables::{SGLANG_TABLE_CACHE_BYTES, TENSORFOLD_TABLE_CACHE_BYTES};
    let options = parse_options(args).ok()?;
    match engine {
        Engine::Sglang => {
            let (mut file, mut offload) = (false, true);
            for parsed in &options {
                if matches_name(&parsed.name, "--ple-offload-backend") {
                    file = parsed.value.as_deref() == Some("file");
                } else if matches_name(&parsed.name, "--ple-offload-embedding") {
                    offload = true;
                } else if matches_name(&parsed.name, "--no-ple-offload-embedding") {
                    offload = false;
                }
            }
            (file && offload).then_some(SGLANG_TABLE_CACHE_BYTES)
        }
        Engine::Tensorfold => options
            .iter()
            .any(|parsed| matches_name(&parsed.name, "--ple-on-ssd"))
            .then_some(TENSORFOLD_TABLE_CACHE_BYTES),
        Engine::Vllm | Engine::Llamacpp | Engine::TensorrtLlm | Engine::Custom => None,
    }
}

/// ADR 0014 amendment A20: SGLang's budget for the resident part of a
/// file-backed table, which the allowance charged for it assumes at its
/// default.
pub const SGLANG_TABLE_BUDGET_ENV: &str = "SGLANG_QWEN4_PLE_FILE_RSS_BUDGET_GB";

/// Whether a `--speculative-config` value is admissible under the host's
/// approved directories (ADR 0014 §8).
fn speculative_config_admitted(value: &str, approved_paths: &[PathBuf]) -> bool {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(value)
    else {
        return false;
    };
    map.iter().all(|(key, field)| {
        if !SPECULATIVE_CONFIG_KEYS.contains(&key.as_str()) {
            return false;
        }
        match (key.as_str(), field) {
            ("model", serde_json::Value::String(path)) => {
                approved_paths.iter().any(|root| path_within(path, root))
            }
            ("model", _) => false,
            (_, serde_json::Value::String(_) | serde_json::Value::Number(_)) => true,
            (_, serde_json::Value::Bool(_)) => true,
            _ => false,
        }
    })
}

const VLLM_SENSITIVE: &[(&str, Sensitivity)] = &[
    ("--worker-cls", Sensitivity::Code),
    ("--worker-extension-cls", Sensitivity::Code),
    ("--logits-processors", Sensitivity::Code),
    ("--logits-processor-pattern", Sensitivity::Code),
    ("--tool-parser-plugin", Sensitivity::Code),
    ("--reasoning-parser-plugin", Sensitivity::Code),
    (
        "--download-dir",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--tokenizer",
        Sensitivity::Path {
            checkpoint_exempt: true,
        },
    ),
    (
        "--chat-template",
        Sensitivity::Path {
            checkpoint_exempt: true,
        },
    ),
    (
        "--lora-modules",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    ("--speculative-config", Sensitivity::SpeculativeConfig),
    (
        "--generation-config",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--allowed-local-media-path",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--hf-config-path",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    // ADR 0037 §7: `--otlp-traces-endpoint` is owned now
    // ([`VLLM_TRACING_OPTIONS`]), not approval-gated.
    ("--kv-transfer-config", Sensitivity::ListenerOrEgress),
    ("--kv-events-config", Sensitivity::ListenerOrEgress),
    ("--ec-events-config", Sensitivity::ListenerOrEgress),
    ("--load-format", Sensitivity::ListenerOrEgress),
    ("--allowed-media-domains", Sensitivity::ListenerOrEgress),
    ("--hf-token", Sensitivity::ListenerOrEgress),
];
const SGLANG_SENSITIVE: &[(&str, Sensitivity)] = &[
    ("--enable-custom-logit-processor", Sensitivity::Code),
    (
        "--download-dir",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--chat-template",
        Sensitivity::Path {
            checkpoint_exempt: true,
        },
    ),
    (
        "--completion-template",
        Sensitivity::Path {
            checkpoint_exempt: true,
        },
    ),
    (
        "--lora-paths",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--speculative-draft-model-path",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    (
        "--file-storage-path",
        Sensitivity::Path {
            checkpoint_exempt: false,
        },
    ),
    // ADR 0037 §7: `--otlp-traces-endpoint` is owned now
    // ([`SGLANG_TRACING_FIELDS`]), not approval-gated.
    ("--tool-server", Sensitivity::ListenerOrEgress),
    ("--kv-events-config", Sensitivity::ListenerOrEgress),
    ("--load-format", Sensitivity::ListenerOrEgress),
    (
        "--remote-instance-weight-loader-seed-instance-ip",
        Sensitivity::ListenerOrEgress,
    ),
];

/// ADR 0014 open issue 5: the explicit lists above are initial. These name
/// shapes catch the obvious remainder (an extra port, a socket, an endpoint, a
/// bind address, a path or a hub token) so a new engine option of that kind
/// needs approval rather than passing as ordinary. `runtime/extra_args_policy.py`
/// applies the same shapes to the destination the engine's own parser resolves,
/// at launch, which is where an abbreviation is finally known.
const LISTENER_SUFFIXES: &[&str] = &[
    "-port",
    "-ports",
    "-host",
    "-address",
    "-addr",
    "-ip",
    "-socket",
    "-endpoint",
    "-endpoints",
    "-url",
    "-urls",
    "-token",
    "-bind",
];
const PATH_SUFFIXES: &[&str] = &["-path", "-paths", "-dir", "-directory", "-folder", "-file"];
/// SPEC §8.2: a JSON configuration value can name paths and endpoints that no
/// check here reads, so a `*-config` option needs named approval.
const CONFIG_SUFFIXES: &[&str] = &["-config"];
/// ADR 0014 §8: an option naming a class, a loader or a plugin loads code
/// (vLLM `--scheduler-cls`, `--io-processor-plugin`; SGLang
/// `--custom-weight-loader`).
const CODE_SUFFIXES: &[&str] = &["-cls", "-class", "-loader"];

/// Sensitive-shaped option names the installed parsers declare (SGLang 0.5.20
/// `arg_groups/field_order.py`, no new ones in 0.5.21; vLLM `serve`), listed so an abbreviation of
/// one is refused at deploy time. The launch-time check on the parsed
/// destination remains the authority for names not listed here.
const SGLANG_SHAPED: &[&str] = &[
    "--quantization-param-path",
    "--radix-eviction-policy-config",
    "--gated-launch-port",
    "--file-storage-path",
    "--load-publish-endpoint",
    "--cuda-graph-config",
    "--uno-lora-path",
    "--speculative-draft-model-path",
    "--speculative-dspark-sps-table-path",
    "--speculative-dspark-confidence-sts-path",
    "--speculative-adaptive-config",
    "--decoupled-spec-bind-endpoint",
    "--decoupled-spec-connect-endpoints",
    "--speculative-ngram-external-corpus-path",
    "--deepep-config",
    "--hisparse-config",
    "--mm-process-config",
    "--lora-paths",
    "--kt-weight-path",
    "--dllm-algorithm-config",
    "--encoder-urls",
    "--encoder-bootstrap-port",
    "--encoder-register-urls",
    "--pdmux-config-path",
    "--remote-instance-weight-loader-seed-instance-ip",
    "--remote-instance-weight-loader-seed-instance-service-port",
    "--remote-instance-weight-loader-send-weights-group-ports",
    "--engine-info-bootstrap-port",
    "--modelexpress-config",
    "--download-dir",
    "--decrypted-config-file",
    "--decrypted-draft-config-file",
    "--weight-cache-socket",
    "--model-loader-extra-config",
    "--kv-events-config",
    "--custom-weight-loader",
];
const VLLM_SHAPED: &[&str] = &[
    "--scheduler-cls",
    "--io-processor-plugin",
    "--additional-config",
    "--allowed-local-media-path",
    "--attention-config",
    "--compilation-config",
    "--diffusion-config",
    "--download-dir",
    "--ec-events-config",
    "--ec-transfer-config",
    "--engram-config",
    "--eplb-config",
    "--generation-config",
    "--hf-config-path",
    "--kernel-config",
    "--kv-events-config",
    "--kv-transfer-config",
    "--mm-encoder-fp8-scale-path",
    "--mm-encoder-fp8-scale-save-path",
    "--model-loader-extra-config",
    "--numa-bind",
    "--numa-bind-cpus",
    "--numa-bind-nodes",
    "--override-generation-config",
    "--pooler-config",
    "--profiler-config",
    "--quantization-config",
    "--reasoning-config",
    "--speculative-config",
    "--structured-outputs-config",
    "--watermark-config",
    "--weight-transfer-config",
];

/// Ordinary options whose full name happens to be a prefix of a sensitive one
/// (`--reasoning-parser` of `--reasoning-parser-plugin`). The parser resolves an
/// exact name before any abbreviation, so these are what they say they are.
// ADR 0023 §3: TensorFold's --vision is a prefix of --vision-urls.
const ORDINARY_EXACT: &[&str] = &["--reasoning-parser", "--vision"];

/// ADR 0014 §8, SPEC §8.2: the environment variable carrying the host's
/// approvals for sensitive extra arguments to the protected entries, which
/// gate the destinations the engine's own parser resolved
/// (`runtime/extra_args_policy.py`).
pub const EXTRA_APPROVALS_ENV: &str = "CAPYCTL_EXTRA_APPROVALS";

/// The approvals document the entries read: the approved option names, the
/// approved directories, and whether the host allows `trust_remote_code`.
pub fn extra_approvals_document(
    approved_options: &[String],
    approved_paths: &[String],
    trust_remote_code: bool,
) -> String {
    serde_json::json!({
        "options": approved_options,
        "paths": approved_paths,
        "trust_remote_code": trust_remote_code,
    })
    .to_string()
}

/// Host policy over deployment extra arguments (`security.extra_args`).
/// Owner decision Q10: allowed unless the host denies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtraArgsPolicy {
    #[default]
    Allowed,
    Denied,
}

impl ExtraArgsPolicy {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Why an argument list was refused. Messages name options, never values:
/// a value may be a token or a path an operator did not mean to publish.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProfileArgError {
    #[error("reserved option `{0}` is rendered by capyctl and cannot be passed")]
    Reserved(String),
    #[error("duplicate option `{0}`")]
    Duplicate(String),
    #[error("option `{0}` is not accepted here")]
    Unsupported(String),
    #[error("option `{0}` requires a value")]
    MissingValue(String),
    #[error("unexpected positional argument at position {0}")]
    UnexpectedArgument(usize),
    #[error("short option `{0}` is refused; spell it as a long option")]
    ShortOption(String),
    #[error("configuration-file option `{0}` would hide values from validation")]
    ConfigFile(String),
    #[error(
        "option `{option}` duplicates typed field `engine_config.{field}`; set the typed field"
    )]
    TypedField { option: String, field: String },
    #[error(
        "option `{0}` is security-sensitive; it needs the host installation to list it \
         in security.approved_options"
    )]
    Sensitive(String),
    #[error("option `{0}` names a path outside the host's security.approved_paths")]
    PathNotApproved(String),
    /// ADR 0029 §5, §6: a reserved llama.cpp option a typed field renders.
    #[error(
        "reserved option `{option}` is rendered by capyctl from `engine_config.{field}`; \
         set that field instead"
    )]
    ReservedField { option: String, field: String },
    /// ADR 0029 §6: llama-server refuses `--name=value`.
    #[error(
        "option `{0}` is written `--name=value`, which llama.cpp refuses; pass the value \
         as the next argument"
    )]
    EqualsSpelling(String),
    /// ADR 0033 §11: a `--kv-transfer-config` naming an LMCache connector.
    #[error(
        "option `{0}` names an LMCache connector; CapyCTL renders LMCache itself from the \
         deployment's `lmcache` setting, so it cannot be passed (set `lmcache: off` to run \
         without it)"
    )]
    Lmcache(String),
    /// ADR 0033 §11: a `--kv-transfer-config` value that is not a JSON
    /// object, so it cannot be shown not to name an LMCache connector.
    #[error(
        "option `{0}` is not a JSON object CapyCTL can read, so it cannot be shown not to \
         name an LMCache connector (`lmcache`); pass a JSON object"
    )]
    LmcacheUnreadable(String),
    /// ADR 0036 §2: llama.cpp's embeddings route refuses pooling `none`.
    #[error(
        "option `{0}` is `none`, and llama.cpp serves no embeddings without pooling; pick \
         another pooling or leave it out (the model's own is used)"
    )]
    PoolingNone(String),
    /// ADR 0039 §6: CapyCTL renders no drafter on TensorFold's native line.
    #[error("{refusal} (option `{0}`)", refusal = crate::tensorfold_native::DRAFTER_REFUSAL)]
    NativeDrafter(String),
}

/// Lowercase long-option name with `_` spelled `-`, without any `=value`.
pub fn normalize_option_name(argument: &str) -> String {
    argument
        .split_once('=')
        .map_or(argument, |(name, _)| name)
        .to_ascii_lowercase()
        .replace('_', "-")
}

fn sglang_field_option(field: &str) -> String {
    format!("--{}", field.replace('_', "-"))
}

/// Every option name capyctl reserves for `engine`, as exact names. Families are
/// matched separately by [`reserved_option`].
pub fn reserved_options(engine: Engine, sleep_mode: bool) -> Vec<String> {
    match engine {
        Engine::Vllm => VLLM_RESERVED_FLAGS
            .iter()
            .chain(VLLM_TRACING_OPTIONS)
            .chain(if sleep_mode { VLLM_SLEEP_RESERVED } else { &[] })
            .map(|name| (*name).to_owned())
            .collect(),
        Engine::Sglang => SGLANG_RESERVED_FIELDS
            .iter()
            .chain(SGLANG_DUMP_RESERVED.iter().map(|(field, _)| field))
            .chain(SGLANG_TRACING_FIELDS)
            .map(|field| sglang_field_option(field))
            .chain(
                SGLANG_RESERVED_ALIASES
                    .iter()
                    .map(|name| (*name).to_owned()),
            )
            .collect(),
        Engine::Tensorfold => TENSORFOLD_RESERVED_FLAGS
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        // ADR 0029 §6: every spelling of every reserved option, matched
        // exactly ([`validate_llamacpp_args`]).
        Engine::Llamacpp => crate::llamacpp::RESERVED_RENDERED
            .iter()
            .chain(crate::llamacpp::RESERVED_NEVER_RENDERED)
            .flat_map(|row| row.iter().map(|name| (*name).to_owned()))
            .collect(),
        // ADR 0038 §3: every spelling of every reserved option, matched
        // exactly ([`validate_tensorrt_llm_args`]).
        Engine::TensorrtLlm => crate::tensorrt_llm::RESERVED_RENDERED
            .iter()
            .chain(crate::tensorrt_llm::RESERVED_NEVER_RENDERED)
            .flat_map(|row| row.iter().map(|name| (*name).to_owned()))
            .collect(),
        // ADR 0031 §4: CapyCTL renders none of a custom engine's options.
        Engine::Custom => Vec::new(),
    }
}

/// Whole reserved option families (prefixes) for `engine`.
pub fn reserved_families(engine: Engine) -> &'static [&'static str] {
    match engine {
        Engine::Vllm => VLLM_RESERVED_FAMILIES,
        Engine::Sglang => SGLANG_RESERVED_FAMILIES,
        Engine::Tensorfold => TENSORFOLD_RESERVED_FAMILIES,
        Engine::Llamacpp | Engine::TensorrtLlm | Engine::Custom => &[],
    }
}

/// ADR 0014 §2, ADR 0023 §4: each typed field's native spelling for `engine`,
/// as `(option, field)`.
pub fn typed_options(engine: Engine) -> &'static [(&'static str, &'static str)] {
    match engine {
        Engine::Vllm => VLLM_TYPED_OPTIONS,
        Engine::Sglang => SGLANG_TYPED_OPTIONS,
        Engine::Tensorfold => TENSORFOLD_TYPED_OPTIONS,
        Engine::Llamacpp => crate::llamacpp::TYPED_OPTIONS,
        Engine::TensorrtLlm => crate::tensorrt_llm::TYPED_OPTIONS,
        Engine::Custom => &[],
    }
}

/// The native option a typed field renders to, for duplicate detection against
/// host-fixed profile arguments.
pub fn typed_field_option(engine: Engine, field: &str) -> Option<&'static str> {
    typed_options(engine)
        .iter()
        .find(|(_, typed)| *typed == field)
        .map(|(option, _)| *option)
}

/// Both engines' parsers accept any unambiguous prefix of a long option, so a
/// name that is a prefix of a protected name could reach it (ADR 0014 §3). An
/// abbreviation is refused whether or not it is ambiguous in the full parser.
pub(crate) fn matches_name(given: &str, protected: &str) -> bool {
    given.len() > 2 && protected.starts_with(given)
}

/// The names this option could stand for: itself, its `--no-` negation's base
/// (vLLM's boolean options accept `--no-<name>`), and a dotted JSON sub-key's
/// base (`--compilation-config.level`).
fn candidate_names(name: &str) -> Vec<String> {
    let base = name
        .split_once('.')
        .map_or(name, |(base, _)| base)
        .to_owned();
    let mut names = vec![base.clone()];
    if let Some(stripped) = base.strip_prefix("--no-") {
        names.push(format!("--{stripped}"));
    }
    names
}

fn reserved_option(engine: Engine, name: &str, sleep_mode: bool) -> bool {
    let reserved = reserved_options(engine, sleep_mode);
    candidate_names(name).iter().any(|candidate| {
        reserved.iter().any(|protected| {
            matches_name(candidate, protected)
                // ADR 0017 §2 / T21: 0.33.0's EnableDisableAction aliases
                // retain the same parser destination as the owned boolean.
                || (engine == Engine::Vllm
                    && [("--enable-", "--disable-"), ("--disable-", "--enable-")]
                        .iter()
                        .any(|(prefix, inverse)| {
                            protected
                                .strip_prefix(*prefix)
                                .zip(candidate.strip_prefix(*inverse))
                                .is_some_and(|(tail, given)| {
                                    !given.is_empty() && tail.starts_with(given)
                                })
                        }))
        }) || reserved_families(engine)
            .iter()
            .any(|family| candidate.starts_with(family))
    })
}

fn config_file_option(name: &str) -> bool {
    candidate_names(name).iter().any(|candidate| {
        CONFIG_FILE_OPTIONS
            .iter()
            .any(|protected| matches_name(candidate, protected))
    })
}

fn typed_option(engine: Engine, name: &str) -> Option<(&'static str, &'static str)> {
    candidate_names(name).iter().find_map(|candidate| {
        typed_options(engine)
            .iter()
            .find(|(option, _)| matches_name(candidate, option))
            .copied()
    })
}

/// The typed option (native spelling, field) a pass-through name stands for, in
/// any spelling: abbreviated, `_` for `-`, `=value`, or `--no-` negated.
pub fn typed_option_of(engine: Engine, name: &str) -> Option<(&'static str, &'static str)> {
    typed_option(engine, &normalize_option_name(name))
}

/// The sensitivity a full option name's shape implies (ADR 0014 open issue 5).
fn shape(name: &str) -> Option<Sensitivity> {
    let parts: Vec<&str> = name.trim_start_matches('-').split('-').collect();
    if CODE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || parts
            .iter()
            .any(|part| matches!(*part, "plugin" | "plugins"))
    {
        return Some(Sensitivity::Code);
    }
    let bind_like = parts.contains(&"bind");
    if LISTENER_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix))
        || bind_like
        || name.contains("remote-instance")
    {
        return Some(Sensitivity::ListenerOrEgress);
    }
    if PATH_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) {
        return Some(Sensitivity::Path {
            checkpoint_exempt: false,
        });
    }
    if CONFIG_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) {
        return Some(Sensitivity::Config);
    }
    None
}

/// ADR 0014 §8: whether an option needs named host approval, and why.
pub fn sensitivity(engine: Engine, name: &str) -> Option<Sensitivity> {
    let (explicit, shaped) = match engine {
        Engine::Vllm => (VLLM_SENSITIVE, VLLM_SHAPED),
        Engine::Sglang => (SGLANG_SENSITIVE, SGLANG_SHAPED),
        Engine::Tensorfold => (TENSORFOLD_SENSITIVE, TENSORFOLD_SHAPED),
        // ADR 0031 §4: a custom engine's options are its manifest's, which
        // CapyCTL never classifies.
        Engine::Custom => return None,
        // ADR 0029 §6: llama-server takes exact names only, so its own table
        // and the name shapes apply to the name as written, never to a
        // prefix or a folded negation.
        Engine::Llamacpp => {
            return crate::llamacpp::sensitive(name)
                .map(|(_, kind)| kind)
                .or_else(|| {
                    if crate::llamacpp::ORDINARY_SHAPED.contains(&name) {
                        None
                    } else {
                        shape(name)
                    }
                });
        }
        // ADR 0038 §3: Click takes exact names only, as llama-server does.
        Engine::TensorrtLlm => {
            return crate::tensorrt_llm::sensitive(name)
                .map(|(_, kind)| kind)
                .or_else(|| {
                    if crate::tensorrt_llm::ORDINARY_SHAPED.contains(&name) {
                        None
                    } else {
                        shape(name)
                    }
                });
        }
    };
    for candidate in candidate_names(name) {
        let abbreviation_ok = ORDINARY_EXACT.contains(&candidate.as_str());
        if let Some((_, kind)) = explicit.iter().find(|(option, _)| {
            candidate == *option || (!abbreviation_ok && matches_name(&candidate, option))
        }) {
            return Some(*kind);
        }
        if let Some(kind) = shape(&candidate) {
            return Some(kind);
        }
        // SPEC §8.2: the parsers expand any unambiguous prefix, so an
        // abbreviation of a known sensitive name is that name.
        if let Some(kind) = shaped
            .iter()
            .find(|option| !abbreviation_ok && matches_name(&candidate, option))
            .and_then(|option| shape(option))
        {
            return Some(kind);
        }
    }
    None
}

/// One long option in an argument list, with its value when one follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOption {
    pub name: String,
    pub value: Option<String>,
}

/// Split an ordered token list into long options and their values.
///
/// ADR 0014 §6: only long options; a value is either `--name=value` or the one
/// token that follows an option. Short options and positional tokens that do
/// not follow an option are refused. A single-dash token that parses as a
/// number is a (negative) value, e.g. SGLang's `--chunked-prefill-size -1`.
pub fn parse_options(args: &[String]) -> Result<Vec<ParsedOption>, ProfileArgError> {
    let mut options: Vec<ParsedOption> = Vec::new();
    let mut awaiting_value = false;
    for (index, token) in args.iter().enumerate() {
        if let Some(rest) = token.strip_prefix("--") {
            if rest.is_empty() || rest.starts_with('=') {
                return Err(ProfileArgError::UnexpectedArgument(index));
            }
            let name = normalize_option_name(token);
            let value = match token.split_once('=') {
                Some((_, "")) => return Err(ProfileArgError::MissingValue(name)),
                Some((_, value)) => Some(value.to_owned()),
                None => None,
            };
            awaiting_value = value.is_none();
            options.push(ParsedOption { name, value });
        } else if token.starts_with('-') && token.len() > 1 && token.parse::<f64>().is_err() {
            return Err(ProfileArgError::ShortOption(
                token.chars().take(2).collect(),
            ));
        } else if awaiting_value {
            awaiting_value = false;
            if let Some(last) = options.last_mut() {
                last.value = Some(token.clone());
            }
        } else {
            return Err(ProfileArgError::UnexpectedArgument(index));
        }
    }
    Ok(options)
}

/// A path value inside `root`, compared lexically. Relative paths and any `.`
/// or `..` component are refused so a value cannot climb out of an approval.
pub(crate) fn path_within(value: &str, root: &Path) -> bool {
    let path = Path::new(value);
    path.is_absolute()
        && root.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
        && path.starts_with(root)
}

/// What a deployment's extra arguments are checked against.
#[derive(Debug, Clone)]
pub struct ExtraArgsContext<'a> {
    pub engine: Engine,
    /// ADR 0036 §2: the deployment's API; llama.cpp's `--pooling` is
    /// ordinary on an embeddings deployment only.
    pub api: crate::effective::DeploymentApi,
    /// ADR 0039 §4: the TensorFold line, whose native parser matches names
    /// exactly (always `Python` for the other engines).
    pub line: crate::tensorfold_native::TensorfoldLine,
    /// Whether capyctl renders sleep mode for this launch (ADR 0014 §4).
    pub sleep_mode: bool,
    /// The installation's `security.approved_options`, normalized.
    pub approved_options: &'a BTreeSet<String>,
    /// The installation's `security.approved_paths`.
    pub approved_paths: &'a [PathBuf],
    /// The resolved checkpoint directory, where known.
    pub checkpoint_root: Option<&'a Path>,
    /// Option names the host-fixed profile arguments already set.
    pub host_fixed: &'a BTreeSet<String>,
}

/// ADR 0014 §6: deploy-time checks over a deployment's `extra_args`: short
/// options, positional tokens, reserved names and their prefixes, duplicates,
/// typed-field spellings, configuration files, and sensitive options the host
/// has not approved. Arity and meaning are left to the engine's parser.
pub fn validate_extra_args(
    args: &[String],
    context: &ExtraArgsContext<'_>,
) -> Result<(), ProfileArgError> {
    if context.engine == Engine::Llamacpp {
        return validate_llamacpp_args(args, Some(context));
    }
    // ADR 0039 §4: exact names, the native tables, no prefix rule.
    if context.engine == Engine::Tensorfold && context.line.is_native() {
        return crate::tensorfold_native::validate_args(args, Some(context));
    }
    if context.engine == Engine::TensorrtLlm {
        return validate_tensorrt_llm_args(args, Some(context));
    }
    let mut seen = BTreeSet::new();
    for option in parse_options(args)? {
        let name = option.name.clone();
        if config_file_option(&name) {
            return Err(ProfileArgError::ConfigFile(name));
        }
        if reserved_option(context.engine, &name, context.sleep_mode) {
            // SPEC §8.2 / T52: the flag remains owned; name its typed setting.
            if matches_name(&name, "--gpu-memory-utilization")
                || matches_name(&name, "--mem-fraction-static")
            {
                return Err(ProfileArgError::ReservedField {
                    option: name,
                    field: "memory.share".into(),
                });
            }
            return Err(ProfileArgError::Reserved(name));
        }
        if let Some((native, field)) = typed_option(context.engine, &name) {
            return Err(ProfileArgError::TypedField {
                option: native.to_owned(),
                field: field.to_owned(),
            });
        }
        // ADR 0033 §11: an LMCache connector is CapyCTL's, refused in every
        // spelling whatever the host approves.
        let kv_transfer = kv_transfer(context.engine, &option);
        if kv_transfer == Some(KvTransfer::Lmcache) {
            return Err(ProfileArgError::Lmcache(name));
        }
        let base = candidate_names(&name).pop().unwrap_or_else(|| name.clone());
        if !seen.insert(base.clone()) || context.host_fixed.contains(&base) {
            return Err(ProfileArgError::Duplicate(name));
        }
        match sensitivity(context.engine, &name) {
            None => {}
            Some(Sensitivity::Path { checkpoint_exempt }) => {
                let value = option.value.as_deref().unwrap_or_default();
                let in_checkpoint = checkpoint_exempt
                    && context
                        .checkpoint_root
                        .is_some_and(|root| path_within(value, root));
                if in_checkpoint {
                    continue;
                }
                if !approved(context.approved_options, &name) {
                    return Err(ProfileArgError::Sensitive(name));
                }
                if !context
                    .approved_paths
                    .iter()
                    .any(|root| path_within(value, root))
                {
                    return Err(ProfileArgError::PathNotApproved(name));
                }
            }
            Some(Sensitivity::SpeculativeConfig) => {
                if !approved(context.approved_options, &name) {
                    return Err(ProfileArgError::Sensitive(name));
                }
                let value = option.value.as_deref().unwrap_or_default();
                if !speculative_config_admitted(value, context.approved_paths) {
                    return Err(ProfileArgError::PathNotApproved(name));
                }
            }
            Some(Sensitivity::Code | Sensitivity::ListenerOrEgress | Sensitivity::Config)
                if !approved(context.approved_options, &name) =>
            {
                return Err(ProfileArgError::Sensitive(name));
            }
            Some(Sensitivity::Code | Sensitivity::ListenerOrEgress | Sensitivity::Config) => {}
        }
        // ADR 0033 §11: an approved value that cannot be read cannot be
        // shown not to name LMCache.
        if kv_transfer == Some(KvTransfer::Unreadable) {
            return Err(ProfileArgError::LmcacheUnreadable(name));
        }
    }
    Ok(())
}

fn approved(approved_options: &BTreeSet<String>, name: &str) -> bool {
    candidate_names(name)
        .iter()
        .any(|candidate| approved_options.contains(candidate))
}

/// The option names an argument list sets (base names, `--no-` folded).
pub fn option_names(args: &[String]) -> Result<BTreeSet<String>, ProfileArgError> {
    Ok(parse_options(args)?
        .into_iter()
        .filter_map(|option| candidate_names(&option.name).pop())
        .collect())
}

/// ADR 0029 §6: llama-server's parser takes exact names only (no
/// abbreviation), spells `_` as `-` in `--` options, refuses `--name=value`
/// and accepts every long alias and negative form of an option, so the
/// prefix rules above would misjudge it (they would flag `--cache-reuse`
/// beside the reserved `--cache-ram`). The names here are compared exactly,
/// after the same `_` to `-` folding, against every spelling in
/// `llamacpp.rs`'s tables. With `context`, the deploy-time checks of a
/// deployment's extra arguments apply too (duplicates of host-fixed
/// options, host approval of sensitive options and their paths); without it,
/// this is the check of host-fixed and rendered pass-through arguments.
fn validate_llamacpp_args(
    args: &[String],
    context: Option<&ExtraArgsContext<'_>>,
) -> Result<(), ProfileArgError> {
    use crate::llamacpp;
    if let Some(token) = args
        .iter()
        .find(|token| token.starts_with("--") && token.contains('='))
    {
        return Err(ProfileArgError::EqualsSpelling(normalize_option_name(
            token,
        )));
    }
    let mut seen = BTreeSet::new();
    for option in parse_options(args)? {
        let name = option.name;
        if let Some(field) = llamacpp::typed_field(&name) {
            return Err(ProfileArgError::ReservedField {
                option: name,
                field: field.to_owned(),
            });
        }
        // ADR 0036 §2: `--pooling` is the deployment's on an embeddings
        // deployment, except `none`, which the OpenAI route refuses; it stays
        // reserved on chat and decisions deployments and in host-fixed args.
        let pooling = llamacpp::is_pooling(&name)
            && context.is_some_and(|c| c.api == crate::effective::DeploymentApi::Embeddings);
        if pooling && option.value.as_deref() == Some("none") {
            return Err(ProfileArgError::PoolingNone(name));
        }
        if llamacpp::is_reserved(&name) && !pooling {
            return Err(ProfileArgError::Reserved(name));
        }
        let key = llamacpp::option_key(&name);
        let Some(context) = context else {
            if !seen.insert(key) {
                return Err(ProfileArgError::Duplicate(name));
            }
            continue;
        };
        // ADR 0014 §2: host-fixed names are folded by `option_names`.
        let folded = candidate_names(&name).pop().unwrap_or_else(|| name.clone());
        if !seen.insert(key.clone())
            || context.host_fixed.contains(&key)
            || context.host_fixed.contains(&folded)
        {
            return Err(ProfileArgError::Duplicate(name));
        }
        let Some(kind) = sensitivity(Engine::Llamacpp, &name) else {
            continue;
        };
        // ADR 0014 §8: an approval of any spelling approves the option.
        let spellings = llamacpp::sensitive(&name).map_or(&[][..], |(row, _)| row);
        let approved = context.approved_options.contains(&name)
            || spellings
                .iter()
                .any(|spelling| context.approved_options.contains(*spelling));
        if !approved {
            return Err(ProfileArgError::Sensitive(name));
        }
        if let Sensitivity::Path { .. } = kind {
            // ADR 0029 §8: every path the value names, as llama-server
            // splits it, lies inside an approved directory (lexically here,
            // through symlinks before launch).
            let value = option.value.as_deref().unwrap_or_default();
            let inside = llamacpp::path_values(&name, value).is_some_and(|paths| {
                paths.iter().all(|path| {
                    context
                        .approved_paths
                        .iter()
                        .any(|root| path_within(path, root))
                })
            });
            if !inside {
                return Err(ProfileArgError::PathNotApproved(name));
            }
        }
    }
    Ok(())
}

/// ADR 0038 §3: `trtllm-serve` (Click) takes exact names only and accepts
/// `--name=value`, so extra and host-fixed arguments are compared by exact
/// name, after the `=value` is split off and `_` folded onto `-`, against
/// every spelling in `tensorrt_llm.rs`'s tables. A positional token (the
/// model, or a subcommand other than `serve`) is refused by
/// [`parse_options`]. With `context`, the deploy-time checks of a
/// deployment's extra arguments apply too (duplicates of host-fixed options,
/// host approval of `--chat_template` and its path); without it, this is the
/// check of host-fixed and rendered pass-through arguments.
fn validate_tensorrt_llm_args(
    args: &[String],
    context: Option<&ExtraArgsContext<'_>>,
) -> Result<(), ProfileArgError> {
    use crate::tensorrt_llm;
    let mut seen = BTreeSet::new();
    for option in parse_options(args)? {
        let name = option.name;
        if let Some(field) = tensorrt_llm::typed_field(&name) {
            return Err(ProfileArgError::ReservedField {
                option: name,
                field: field.to_owned(),
            });
        }
        if tensorrt_llm::is_reserved(&name) {
            return Err(ProfileArgError::Reserved(name));
        }
        let key = tensorrt_llm::option_key(&name);
        let Some(context) = context else {
            if !seen.insert(key) {
                return Err(ProfileArgError::Duplicate(name));
            }
            continue;
        };
        if !seen.insert(key.clone()) || context.host_fixed.contains(&key) {
            return Err(ProfileArgError::Duplicate(name));
        }
        let Some(kind) = sensitivity(Engine::TensorrtLlm, &name) else {
            continue;
        };
        // ADR 0014 §8: an approval of any spelling approves the option.
        let spellings = tensorrt_llm::sensitive(&name).map_or(&[][..], |(row, _)| row);
        let approved = context.approved_options.contains(&name)
            || spellings.iter().any(|spelling| {
                context
                    .approved_options
                    .contains(&normalize_option_name(spelling))
            });
        if !approved {
            return Err(ProfileArgError::Sensitive(name));
        }
        if let Sensitivity::Path { .. } = kind {
            let value = option.value.as_deref().unwrap_or_default();
            if !context
                .approved_paths
                .iter()
                .any(|root| path_within(value, root))
            {
                return Err(ProfileArgError::PathNotApproved(name));
            }
        }
    }
    Ok(())
}

/// Host-fixed profile arguments (ADR 0014 §1). The host operator writes these,
/// so sensitive options are theirs to pass; reserved names, configuration files
/// and malformed lists are still refused. SGLang's protected entry takes no
/// argument vector, so an SGLang profile carries none. ADR 0039 §4: a
/// TensorFold profile of the native line is checked by exact name against the
/// native tables.
pub fn validate_profile_args(
    engine: Engine,
    line: crate::tensorfold_native::TensorfoldLine,
    args: &[String],
    sleep_mode: bool,
) -> Result<(), ProfileArgError> {
    if engine == Engine::Sglang {
        return args.first().map_or(Ok(()), |arg| {
            Err(ProfileArgError::Unsupported(normalize_option_name(arg)))
        });
    }
    if engine == Engine::Tensorfold && line.is_native() {
        return crate::tensorfold_native::validate_args(args, None);
    }
    validate_rendered_args(engine, args, sleep_mode)
}

/// The launch-time subset: shape, reserved names, configuration files and
/// duplicates over the complete pass-through vector (host-fixed plus extra
/// arguments). Used again by the adapter right before rendering.
pub fn validate_rendered_args(
    engine: Engine,
    args: &[String],
    sleep_mode: bool,
) -> Result<(), ProfileArgError> {
    if engine == Engine::Llamacpp {
        return validate_llamacpp_args(args, None);
    }
    if engine == Engine::TensorrtLlm {
        return validate_tensorrt_llm_args(args, None);
    }
    let mut seen = BTreeSet::new();
    for option in parse_options(args)? {
        let name = option.name.clone();
        if config_file_option(&name) {
            return Err(ProfileArgError::ConfigFile(name));
        }
        if reserved_option(engine, &name, sleep_mode) {
            return Err(ProfileArgError::Reserved(name));
        }
        // ADR 0033 §11: host-fixed arguments may not name LMCache either.
        match kv_transfer(engine, &option) {
            Some(KvTransfer::Lmcache) => return Err(ProfileArgError::Lmcache(name)),
            Some(KvTransfer::Unreadable) => return Err(ProfileArgError::LmcacheUnreadable(name)),
            _ => {}
        }
        let base = candidate_names(&name).pop().unwrap_or_else(|| name.clone());
        if !seen.insert(base) {
            return Err(ProfileArgError::Duplicate(name));
        }
    }
    Ok(())
}

/// ADR 0033 §11: vLLM's KV connector configuration, a JSON object. CapyCTL
/// renders LMCache's here; another connector needs named approval.
pub const KV_TRANSFER_CONFIG: &str = "--kv-transfer-config";

/// What a `--kv-transfer-config` option says about LMCache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KvTransfer {
    /// It names an LMCache connector.
    Lmcache,
    /// It names another connector (or none).
    Other,
    /// Its value is not a JSON object, so it cannot be shown not to.
    Unreadable,
}

/// The dotted sub-key path of a `--kv-transfer-config` spelling (`None` for
/// the whole object), in any spelling the policy normalizes: exact, an
/// abbreviation, `_` for `-`, `=value` or a separate value. `None` for any
/// other option.
fn kv_transfer_spelling(name: &str) -> Option<Option<&str>> {
    let (base, subkey) = match name.split_once('.') {
        Some((base, subkey)) => (base, Some(subkey)),
        None => (name, None),
    };
    matches_name(base, KV_TRANSFER_CONFIG).then_some(subkey)
}

/// ADR 0033 §11: what a vLLM `--kv-transfer-config` option names; `None` for
/// any other option or engine.
fn kv_transfer(engine: Engine, option: &ParsedOption) -> Option<KvTransfer> {
    if engine != Engine::Vllm {
        return None;
    }
    let subkey = kv_transfer_spelling(&option.name)?;
    let Some(value) = option.value.as_deref() else {
        return Some(KvTransfer::Unreadable);
    };
    let parsed = serde_json::from_str::<serde_json::Value>(value).ok();
    let config = match subkey {
        // vLLM's dotted form sets one key of the object; its value is JSON
        // when it parses as JSON, else the string.
        Some(path) => path.rsplit('.').fold(
            parsed.unwrap_or_else(|| serde_json::Value::String(value.to_owned())),
            |inner, key| serde_json::json!({ key.replace('-', "_"): inner }),
        ),
        None => match parsed {
            Some(object @ serde_json::Value::Object(_)) => object,
            // Unreadable, and plainly naming LMCache: refused as LMCache.
            _ if value.to_ascii_lowercase().contains("lmcache") => {
                return Some(KvTransfer::Lmcache)
            }
            _ => return Some(KvTransfer::Unreadable),
        },
    };
    Some(if names_lmcache(&config) {
        KvTransfer::Lmcache
    } else {
        KvTransfer::Other
    })
}

/// Whether a KV transfer configuration names an LMCache connector anywhere
/// in it: a `kv_connector` naming LMCache (`LMCacheConnectorV1`,
/// `LMCacheMPConnector`), a `kv_connector_module_path` with a module under
/// `lmcache`, or either nested inside another object or list (a
/// `MultiConnector`'s `kv_connector_extra_config.connectors`).
fn names_lmcache(config: &serde_json::Value) -> bool {
    use serde_json::Value;
    match config {
        Value::Object(fields) => fields.iter().any(|(key, field)| {
            let key = key.replace('-', "_").to_ascii_lowercase();
            let text = field.as_str().map(str::to_ascii_lowercase);
            let named = match (key.as_str(), text.as_deref()) {
                ("kv_connector", Some(connector)) => connector.contains("lmcache"),
                ("kv_connector_module_path", Some(module)) => module
                    .split('.')
                    .any(|segment| segment.starts_with("lmcache")),
                _ => false,
            };
            named || names_lmcache(field)
        }),
        Value::Array(items) => items.iter().any(names_lmcache),
        _ => false,
    }
}

/// ADR 0033 §11: whether `args` (a profile's host-fixed arguments and a
/// deployment's `extra_args`, already validated) set vLLM's
/// `--kv-transfer-config` in any spelling. Validation refuses an LMCache
/// connector there, so a set one is another connector, and the deployment
/// runs without LMCache (`kv_transfer_config_set`).
pub fn kv_transfer_config_set(engine: Engine, args: &[String]) -> bool {
    engine == Engine::Vllm
        && parse_options(args).is_ok_and(|options| {
            options
                .iter()
                .any(|option| kv_transfer_spelling(&option.name).is_some())
        })
}

/// SGLang's `--disable-radix-cache`.
pub const DISABLE_RADIX_CACHE: &str = "--disable-radix-cache";

/// ADR 0033 amendment of 2026-10-22 (LC7): whether `args` (a profile's
/// host-fixed arguments and a deployment's `extra_args`) set SGLang's
/// `--disable-radix-cache` in any spelling. SGLang 0.5.22 builds the plain
/// radix cache when it is set, before its LMCache branch
/// (`mem_cache/registry.py`, `default_radix_cache_factory`), and the
/// scheduler's idle check then fails on it with LMCache on
/// (`managers/scheduler.py`, `is_fully_idle`), so such a launch runs without
/// LMCache (`engine_unsupported`).
pub fn radix_cache_disabled(engine: Engine, args: &[String]) -> bool {
    engine == Engine::Sglang
        && parse_options(args).is_ok_and(|options| {
            options
                .iter()
                .any(|option| matches_name(&option.name, DISABLE_RADIX_CACHE))
        })
}

/// ADR 0028 §2.1: the profile half of engine environment resolution. The
/// error is the closed reason code or the detail naming the entry.
pub fn validate_profile_env(env: &BTreeMap<String, String>) -> Result<(), String> {
    crate::engine_env::resolve_engine_env(
        env,
        &crate::engine_env::ApprovedEnv::default(),
        &BTreeMap::new(),
    )
    .map(|_| ())
    .map_err(|refusal| refusal.code())
}

impl Sensitivity {
    /// The approval kind the ownership table prints.
    pub fn kind(self) -> &'static str {
        match self {
            Sensitivity::Code => "code",
            Sensitivity::Path {
                checkpoint_exempt: false,
            } => "path",
            Sensitivity::Path {
                checkpoint_exempt: true,
            } => "path_or_checkpoint",
            Sensitivity::ListenerOrEgress => "listener_or_egress",
            Sensitivity::Config => "config",
            Sensitivity::SpeculativeConfig => "speculative_config",
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Sensitivity::Code => "loads code",
            Sensitivity::Path {
                checkpoint_exempt: false,
            } => "takes a path, which must lie inside security.approved_paths",
            Sensitivity::Path {
                checkpoint_exempt: true,
            } => {
                "takes a path, which must lie inside the checkpoint or \
                 security.approved_paths"
            }
            Sensitivity::ListenerOrEgress => "opens a listener or reaches off the host",
            Sensitivity::Config => "a JSON value that can name paths or endpoints no check reads",
            Sensitivity::SpeculativeConfig => {
                "a JSON object of known keys whose draft `model` must lie inside \
                 security.approved_paths"
            }
        }
    }
}

/// How a table row's name is matched against an option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NameMatch {
    /// The name, and for every engine but llama.cpp any abbreviation of it,
    /// `_` for `-`, `--no-` negated and `=value` (ADR 0014 §3).
    Name,
    /// Every option starting with the name.
    Prefix,
}

/// What CapyCTL does with an option or an environment name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlagClass {
    /// CapyCTL renders or closes it, or a typed field says it; refused.
    Owned,
    /// Nobody may set it; refused whatever an approval says.
    Reserved,
    /// Needs the host's named approval (`approval` names the kind).
    Sensitive,
    /// Passes unchanged.
    Ordinary,
}

/// One row of the published ownership table (`capyctl engine flags`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlagRow {
    pub name: String,
    #[serde(rename = "match")]
    pub name_match: NameMatch,
    pub class: FlagClass,
    /// The approval kind of a sensitive row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<&'static str>,
    /// A value this row is about (ADR 0033 §11: `--kv-transfer-config`
    /// naming an LMCache connector reads owned, another value reads as the
    /// option's next row). Absent: the row holds for every value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<&'static str>,
    pub reason: String,
}

/// Adds `row` unless an earlier row names the same option (and value): rows
/// are added in the order the checks apply, so the first class is the one a
/// check gives.
fn add_row(rows: &mut Vec<FlagRow>, row: FlagRow) {
    if !rows
        .iter()
        .any(|existing| existing.name == row.name && existing.value == row.value)
    {
        rows.push(row);
    }
}

fn row(name: &str, name_match: NameMatch, class: FlagClass, reason: String) -> FlagRow {
    FlagRow {
        name: name.to_owned(),
        name_match,
        class,
        approval: None,
        value: None,
        reason,
    }
}

/// ADR 0033 §11: why an owned option is CapyCTL's when LMCache renders it
/// (SGLang's `--enable-lmcache` and every `--lmcache-*` option).
const LMCACHE_OWNED: &str = "CapyCTL renders LMCache from the deployment's `lmcache` setting";

/// ADR 0033 §4: the connector configuration CapyCTL renders for vLLM, the
/// value the table's owned `--kv-transfer-config` row is about.
const LMCACHE_CONNECTOR_EXAMPLE: &str = "{\"kv_connector\":\"LMCacheMPConnector\",\
    \"kv_connector_module_path\":\"lmcache.integration.vllm.lmcache_mp_connector\",\
    \"kv_role\":\"kv_both\"}";

fn lmcache_option(name: &str) -> bool {
    name == "--enable-lmcache" || name.starts_with("--lmcache-")
}

/// ADR 0014 §3, §6, §8, ADR 0021: every option the policy names for
/// `engine`, with its class and why, built from the same tables the checks
/// read (no copy), in the order [`validate_extra_args`] applies them. An
/// option not listed is classed by its name's shape, and otherwise ordinary.
pub fn flag_table(engine: Engine) -> Vec<FlagRow> {
    let mut rows = Vec::new();
    // ADR 0029 §6, ADR 0038 §3: their configuration file options are rows of
    // their own tables.
    if !matches!(engine, Engine::Llamacpp | Engine::TensorrtLlm) {
        for name in CONFIG_FILE_OPTIONS {
            add_row(
                &mut rows,
                row(
                    name,
                    NameMatch::Name,
                    FlagClass::Reserved,
                    "a configuration file would hide values from every check".to_owned(),
                ),
            );
        }
    }
    if engine == Engine::Sglang {
        for (field, reason) in SGLANG_DUMP_RESERVED {
            add_row(
                &mut rows,
                row(
                    &sglang_field_option(field),
                    NameMatch::Name,
                    FlagClass::Reserved,
                    (*reason).to_owned(),
                ),
            );
        }
        add_row(
            &mut rows,
            row(
                SGLANG_DUMP_FAMILY,
                NameMatch::Prefix,
                FlagClass::Reserved,
                "tensor dumps write activations, which carry request content, to disk".to_owned(),
            ),
        );
    }
    for family in reserved_families(engine) {
        let reason = if lmcache_option(family) {
            LMCACHE_OWNED
        } else {
            "CapyCTL owns every option in this family"
        };
        add_row(
            &mut rows,
            row(
                family,
                NameMatch::Prefix,
                FlagClass::Owned,
                reason.to_owned(),
            ),
        );
    }
    for name in reserved_options(engine, false) {
        let typed = match engine {
            Engine::Llamacpp => crate::llamacpp::typed_field(&name),
            Engine::TensorrtLlm => crate::tensorrt_llm::typed_field(&name),
            _ => None,
        };
        let reason = match typed {
            Some(field) => format!("CapyCTL renders it from the typed field `{field}`"),
            _ if lmcache_option(&name) => LMCACHE_OWNED.to_owned(),
            _ if tracing_option(engine, &name) => TRACING_OWNED.to_owned(),
            _ => "CapyCTL renders or closes it".to_owned(),
        };
        add_row(
            &mut rows,
            row(&name, NameMatch::Name, FlagClass::Owned, reason),
        );
    }
    // ADR 0033 §11: vLLM's connector option reads owned with an LMCache
    // connector; with another one it is the sensitive row below.
    if engine == Engine::Vllm {
        add_row(
            &mut rows,
            FlagRow {
                value: Some(LMCACHE_CONNECTOR_EXAMPLE),
                ..row(
                    KV_TRANSFER_CONFIG,
                    NameMatch::Name,
                    FlagClass::Owned,
                    "with a value naming an LMCache connector (LMCacheConnectorV1, \
                     LMCacheMPConnector, a kv_connector_module_path under `lmcache.`, or \
                     either inside a MultiConnector), in any spelling: CapyCTL renders \
                     LMCache from the deployment's `lmcache` setting"
                        .to_owned(),
                )
            },
        );
    }
    for (name, field) in typed_options(engine) {
        add_row(
            &mut rows,
            row(
                name,
                NameMatch::Name,
                FlagClass::Owned,
                format!("the typed field `{field}` is the one way to set it"),
            ),
        );
    }
    let explicit: Vec<&str> = match engine {
        Engine::Vllm => VLLM_SENSITIVE.iter().map(|(name, _)| *name).collect(),
        Engine::Sglang => SGLANG_SENSITIVE.iter().map(|(name, _)| *name).collect(),
        Engine::Tensorfold => TENSORFOLD_SENSITIVE.iter().map(|(name, _)| *name).collect(),
        Engine::Llamacpp => crate::llamacpp::SENSITIVE
            .iter()
            .flat_map(|(names, _)| names.iter().copied())
            .collect(),
        Engine::TensorrtLlm => crate::tensorrt_llm::SENSITIVE
            .iter()
            .flat_map(|(names, _)| names.iter().copied())
            .collect(),
        // ADR 0031 §4: CapyCTL knows none of a custom engine's options.
        Engine::Custom => Vec::new(),
    };
    let shaped: &[&str] = match engine {
        Engine::Vllm => VLLM_SHAPED,
        Engine::Sglang => SGLANG_SHAPED,
        Engine::Tensorfold => TENSORFOLD_SHAPED,
        Engine::Llamacpp | Engine::TensorrtLlm => &[],
        Engine::Custom => &[],
    };
    for name in explicit.into_iter().chain(shaped.iter().copied()) {
        if let Some(kind) = sensitivity(engine, name) {
            add_row(
                &mut rows,
                FlagRow {
                    approval: Some(kind.kind()),
                    ..row(
                        name,
                        NameMatch::Name,
                        FlagClass::Sensitive,
                        kind.reason().to_owned(),
                    )
                },
            );
        }
    }
    let ordinary: &[&str] = match engine {
        Engine::Llamacpp => crate::llamacpp::ORDINARY_SHAPED,
        Engine::TensorrtLlm => crate::tensorrt_llm::ORDINARY_SHAPED,
        _ => ORDINARY_EXACT,
    };
    for name in ordinary {
        if *name == "--vision" && engine != Engine::Tensorfold {
            continue;
        }
        let reason = match engine {
            Engine::TensorrtLlm => {
                "its name has a sensitive shape, but its value names no path, code or listener"
            }
            _ => "its exact name is ordinary although a longer option it prefixes is sensitive",
        };
        add_row(
            &mut rows,
            row(
                name,
                NameMatch::Name,
                FlagClass::Ordinary,
                reason.to_owned(),
            ),
        );
    }
    rows
}

#[cfg(test)]
mod tracing_tests {
    use super::*;

    fn extras(engine: Engine, args: &[&str], approved: &[&str]) -> Result<(), ProfileArgError> {
        let approved_options: BTreeSet<String> =
            approved.iter().map(|name| (*name).to_owned()).collect();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        validate_extra_args(
            &args,
            &ExtraArgsContext {
                engine,
                api: crate::effective::DeploymentApi::Chat,
                line: crate::tensorfold_native::TensorfoldLine::Python,
                sleep_mode: false,
                approved_options: &approved_options,
                approved_paths: &[],
                checkpoint_root: None,
                host_fixed: &BTreeSet::new(),
            },
        )
    }

    // T48 T03 T21 (ADR 0037 §7, owner decision 2026-10-27 q7): the engines'
    // tracing options are owned in every spelling, whatever the host
    // approves; an earlier approval of `--otlp-traces-endpoint` no longer
    // admits it. The refusal names the option, never the value.
    #[test]
    fn tracing_options_are_owned_in_every_spelling_even_when_approved() {
        let endpoint = "http://collector.example:4317";
        let vllm: &[&[&str]] = &[
            &["--otlp-traces-endpoint", endpoint],
            &["--otlp_traces_endpoint", endpoint],
            &["--otlp-traces-endpoint=http://collector.example:4317"],
            &["--OTLP-Traces-Endpoint", endpoint],
            &["--otlp-traces", endpoint],
            &["--collect-detailed-traces", "all"],
            &["--collect_detailed_traces=all"],
        ];
        let sglang: &[&[&str]] = &[
            &["--enable-trace"],
            &["--enable_trace"],
            &["--otlp-traces-endpoint", endpoint],
            &["--otlp_traces_endpoint=http://collector.example:4317"],
            &["--otlp-service-name", "mine"],
            &["--otlp_service_name=mine"],
            &["--trace-modules", "request"],
            &["--trace_modules=all"],
        ];
        let approvals = [
            "--otlp-traces-endpoint",
            "--collect-detailed-traces",
            "--enable-trace",
            "--otlp-service-name",
            "--trace-modules",
        ];
        for (engine, cases) in [(Engine::Vllm, vllm), (Engine::Sglang, sglang)] {
            for args in cases {
                for approved in [&[][..], &approvals[..]] {
                    let error = extras(engine, args, approved).unwrap_err();
                    assert!(
                        matches!(error, ProfileArgError::Reserved(_)),
                        "{engine:?} {args:?}: {error}"
                    );
                    assert!(!error.to_string().contains("collector"), "{error}");
                }
            }
        }
        // Host-fixed vLLM arguments cannot state them either.
        let fixed = vec!["--otlp-traces-endpoint".to_owned(), endpoint.to_owned()];
        assert!(matches!(
            validate_profile_args(
                Engine::Vllm,
                crate::tensorfold_native::TensorfoldLine::Python,
                &fixed,
                false
            ),
            Err(ProfileArgError::Reserved(_))
        ));
        // Neither is a sensitive (approvable) option any more.
        for (engine, option) in [
            (Engine::Vllm, "--otlp-traces-endpoint"),
            (Engine::Sglang, "--otlp-traces-endpoint"),
        ] {
            let table = flag_table(engine);
            let rows: Vec<_> = table.iter().filter(|row| row.name == option).collect();
            assert_eq!(rows.len(), 1, "{engine:?} {option}");
            assert_eq!(rows[0].class, FlagClass::Owned, "{engine:?} {option}");
            assert_eq!(rows[0].reason, TRACING_OWNED);
        }
        // Unrelated options beside them stay as they were.
        extras(Engine::Sglang, &["--enable-torch-compile"], &[]).unwrap();
        extras(Engine::Vllm, &["--seed", "1"], &[]).unwrap();
    }
}
