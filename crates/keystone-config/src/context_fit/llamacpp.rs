//! ADR 0029 §9: a llama.cpp deployment's memory request from its GGUF header.
//!
//! llama-server allocates every slot's whole KV cache at start: Keystone
//! renders `--ctx-size <pad256(context_length) × slots> --parallel <slots>
//! --no-kv-unified` (ADR 0029 §5), so the cache holds one stream of
//! `pad256(context_length)` cells per slot in every layer that keeps one
//! (llama.cpp 0.6.0 `src/llama-context.cpp` `n_ctx_seq`,
//! `src/llama-kv-cache.cpp`). Its size is
//!
//! ```text
//! slots × pad256(context_length) × Σ_layers head_count_kv × (key_length × bytes(K) + value_length × bytes(V))
//! ```
//!
//! read from `<arch>.block_count`, `<arch>.attention.head_count_kv` (a number
//! or one per layer), `<arch>.attention.key_length` and `.value_length`
//! (else `embedding_length / head_count`), with the cache types' block sizes.
//! The request is then the launch's weights (the rendered GGUF and its
//! shards, the projector and the draft model with its shards, ADR 0014
//! amendment A6) plus that cache plus the family margin (ADR 0014 §5,
//! amendment A18, ADR 0019 §3), through the derivation every engine shares.
//!
//! Where the header or the arguments say the cache is laid out otherwise, or
//! that weights or cache leave the GPU, nothing is derived and the deployment
//! states `memory.kv_cache` or `resources`.

use std::path::{Path, PathBuf};

use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvRefusal, GgufKvShape};
use keystone_domain::launch::LlamacppGpuLayers;

use crate::engine_policy::parse_options;
use crate::gguf::GgufHeader;

/// llama.cpp 0.6.0 `llm_arch_is_recurrent` (`src/llama-arch.cpp`).
const RECURRENT_ARCHITECTURES: &[&str] =
    &["mamba", "mamba2", "rwkv6", "rwkv6qwen2", "rwkv7", "arwkv7"];

/// llama.cpp 0.6.0 `llm_arch_is_hybrid`.
const HYBRID_ARCHITECTURES: &[&str] = &[
    "jamba",
    "falcon-h1",
    "plamo2",
    "granitehybrid",
    "lfm2",
    "lfm2moe",
    "nemotron_h",
    "nemotron_h_moe",
    "qwen3next",
    "kimi-linear",
    "bailingmoe3",
    "kimi-k3",
    "glm5-next",
    "qwen35",
    "qwen35moe",
    "qwen4exp",
    "deepseek4",
    "minimax-01",
];

/// llama.cpp 0.6.0 architectures whose model code sets sliding-window (or
/// chunked) layers whatever the header says (`src/models/*.cpp`): no
/// `sliding_window` key is needed for them to have such layers.
const SLIDING_WINDOW_ARCHITECTURES: &[&str] = &[
    "gemma2",
    "gemma3",
    "gemma3n",
    "gemma4",
    "gemma4-assistant",
    "gemma-embedding",
    "cohere2",
    "cohere2moe",
    "gpt-oss",
    "granite_swa",
    "dots3note",
    "exaone-moe",
    "maple",
    "mimo2",
    "muse-glimmer",
    "spark2_5",
    "step35",
];

/// llama.cpp 0.6.0 architectures `llama_model::create_memory` gives no cache
/// or a cache of its own kind (embedding and diffusion models, an indexer
/// cache, encoder-decoder models), and the projector's.
const LAYOUT_ARCHITECTURES: &[&str] = &[
    "bert",
    "jina-bert-v2",
    "jina-bert-v3",
    "nomic-bert",
    "nomic-bert-moe",
    "neo-bert",
    "eurobert",
    "wavtokenizer-dec",
    "modern-bert",
    "dream",
    "llada",
    "llada-moe",
    "rnd1",
    "clef",
    "minimax-m3",
    "glm-dsa",
    "deepseek32",
    "hy_v4",
    "dflash",
    "eagle3",
    "t5",
    "t5encoder",
    "clip",
];

/// The cache shape the header describes, and its training context.
pub fn kv_of_header(header: &GgufHeader) -> (Option<u32>, GgufKv) {
    let Some(arch) = header.architecture() else {
        return (None, GgufKv::Refused(GgufKvRefusal::Unreadable));
    };
    let key = |name: &str| format!("{arch}.{name}");
    let training_context = header
        .uint(&key("context_length"))
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0);
    (training_context, kv_shape(header, arch))
}

fn kv_shape(header: &GgufHeader, arch: &str) -> GgufKv {
    use GgufKvRefusal::*;
    let key = |name: &str| format!("{arch}.{name}");
    let refused = |refusal| GgufKv::Refused(refusal);
    if HYBRID_ARCHITECTURES.contains(&arch)
        || header.keys.contains(&key("full_attention_interval"))
        || header.names_under(&key("shortconv"))
    {
        return refused(Hybrid);
    }
    if RECURRENT_ARCHITECTURES.contains(&arch)
        || header.names_under(&key("ssm"))
        || header.names_under(&key("wkv"))
    {
        return refused(Recurrent);
    }
    if header.keys.contains(&key("attention.kv_lora_rank")) {
        return refused(Mla);
    }
    // llama4 has chunked attention unless the header sets a window of 0
    // (`src/models/llama4.cpp`); elsewhere a positive window or a pattern
    // means sliding-window layers.
    let window = header.uint(&key("attention.sliding_window"));
    if SLIDING_WINDOW_ARCHITECTURES.contains(&arch)
        || (arch == "llama4" && window != Some(0))
        || window.is_some_and(|tokens| tokens > 0)
        || header
            .keys
            .contains(&key("attention.sliding_window_pattern"))
    {
        return refused(SlidingWindow);
    }
    if LAYOUT_ARCHITECTURES.contains(&arch) || header.names_under(&key("attention.indexer")) {
        return refused(Layout);
    }
    attention_shape(header, arch).map_or(refused(Unreadable), GgufKv::Attention)
}

/// `llama_model::load_hparams` for the attention shape: per-layer heads and
/// KV heads (the KV heads default to the heads), the head widths (default
/// `embedding_length / head_count` of the first layer), and the layers the
/// main context keeps a cache for (`block_count` less the MTP layers,
/// `nextn_predict_layers`, which only an MTP context caches).
fn attention_shape(header: &GgufHeader, arch: &str) -> Option<GgufKvShape> {
    let key = |name: &str| format!("{arch}.{name}");
    let blocks = usize::try_from(header.uint(&key("block_count"))?)
        .ok()
        .filter(|blocks| (1..=4096).contains(blocks))?;
    let heads = header.per_layer(&key("attention.head_count"), blocks)?;
    let kv_heads = match header.value(&key("attention.head_count_kv")) {
        Some(_) => header.per_layer(&key("attention.head_count_kv"), blocks)?,
        None => heads.clone(),
    };
    let first_heads = *heads.first().filter(|heads| **heads > 0)?;
    let width = |name: &str| match header.value(&key(name)) {
        Some(_) => header.uint(&key(name)),
        None => header
            .uint(&key("embedding_length"))
            .map(|embedding| embedding / first_heads),
    };
    let key_length = width("attention.key_length").filter(|width| *width > 0)?;
    let value_length = width("attention.value_length").filter(|width| *width > 0)?;
    let nextn = header.uint(&key("nextn_predict_layers")).unwrap_or(0);
    let nextn = usize::try_from(nextn)
        .ok()
        .filter(|nextn| *nextn <= blocks)?;
    let layers = if nextn > 0 && nextn < blocks {
        blocks - nextn
    } else {
        blocks
    };
    let mut k_values = 0u64;
    let mut v_values = 0u64;
    let mut v_widest = 0u64;
    for heads in &kv_heads[..layers] {
        let v_row = heads.checked_mul(value_length)?;
        k_values = k_values.checked_add(heads.checked_mul(key_length)?)?;
        v_values = v_values.checked_add(v_row)?;
        v_widest = v_widest.max(v_row);
    }
    let layers = u32::try_from(layers).ok()?;
    let shape = GgufKvShape {
        layers,
        k_values,
        v_values,
        v_values_padded: v_widest.checked_mul(u64::from(layers))?,
    };
    (k_values > 0 && v_values > 0).then_some(shape)
}

/// ADR 0029 §9: what a llama.cpp launch loads beside its checkpoint, as the
/// deployment names it, for [`measure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamacppFiles {
    /// `engine_config.llamacpp.gguf_file`.
    pub gguf_file: Option<String>,
    /// `engine_config.llamacpp.mmproj_file`.
    pub mmproj_file: Option<String>,
    /// `engine_config.llamacpp.ple_file`.
    pub ple_file: Option<String>,
    /// Bounded GPU MoE LRU cache size when `--cpu-moe` + `--moe-cache-mib` +
    /// `--no-host` (without `--load-mode dio`) streams routed MoE experts from
    /// disk rather than holding them in RAM.
    pub moe_cache_bytes: Option<i64>,
    /// `engine_config.llamacpp.draft_gguf_file`.
    pub draft_gguf_file: Option<String>,
    /// Resolved directory of a declared `model.draft`.
    pub draft_dir: Option<PathBuf>,
    /// Confinement root for symlinks inside `draft_dir` (model store or
    /// sources store).
    pub draft_confinement_root: Option<PathBuf>,
    /// Whether `draft_dir` may lie outside `draft_confinement_root` under its
    /// own root (local `model.draft`, matching `CheckpointVerifier`).
    pub draft_outside_root_allowed: bool,
    /// ADR 0029 §8: the draft model the arguments name (`--model-draft`).
    pub draft: Option<String>,
    /// `security.approved_paths`, which an argument-named draft model must lie in.
    pub approved_paths: Vec<String>,
}

impl LlamacppFiles {
    /// The files of a llama.cpp launch whose installation and deployment
    /// arguments are `args`.
    pub fn new(
        gguf_file: Option<String>,
        mmproj_file: Option<String>,
        args: &[String],
        approved_paths: &[String],
    ) -> Self {
        Self {
            gguf_file,
            mmproj_file,
            ple_file: None,
            moe_cache_bytes: crate::llamacpp::moe_cache_budget_bytes(args),
            draft_gguf_file: None,
            draft_dir: None,
            draft_confinement_root: None,
            draft_outside_root_allowed: false,
            draft: draft_model(args),
            approved_paths: approved_paths.to_vec(),
        }
    }

    /// Attach an external PLE / Engram table shard (`engine_config.llamacpp.ple_file`).
    pub fn with_ple_file(mut self, ple_file: Option<String>) -> Self {
        self.ple_file = ple_file;
        self
    }

    /// Attach a declared `model.draft` directory, confinement root,
    /// outside-root policy, and optional `draft_gguf_file`.
    pub fn with_declared_draft(
        mut self,
        draft_dir: Option<PathBuf>,
        draft_confinement_root: Option<PathBuf>,
        draft_outside_root_allowed: bool,
        draft_gguf_file: Option<String>,
    ) -> Self {
        self.draft_dir = draft_dir;
        self.draft_confinement_root = draft_confinement_root;
        self.draft_outside_root_allowed = draft_outside_root_allowed;
        self.draft_gguf_file = draft_gguf_file;
        self
    }
}

/// Every spelling of llama-server's draft model option.
const DRAFT_MODEL: &[&str] = &["--model-draft", "--spec-draft-model"];

/// ADR 0029 §8: the draft model the arguments name, the last one llama.cpp
/// would take.
pub fn draft_model(args: &[String]) -> Option<String> {
    parse_options(args)
        .ok()?
        .into_iter()
        .filter(|option| DRAFT_MODEL.contains(&option.name.as_str()))
        .filter_map(|option| option.value)
        .next_back()
}

/// ADR 0029 §9: measure a llama.cpp launch's GGUF facts on the machine that
/// holds `checkpoint`: the bytes it loads and its header's cache shape. Reads
/// file sizes and the one header, never tensor data. A checkpoint with no
/// model to pick, or a projector that is not there, is
/// [`GgufKvRefusal::NoModel`]; the launch refuses it too. A draft model the
/// arguments name that cannot be counted is [`GgufKvRefusal::Draft`], and
/// resolution refuses it whatever the deployment declares.
pub fn measure(checkpoint: &Path, files: &LlamacppFiles) -> GgufFacts {
    let no_model = GgufFacts {
        weights_bytes: 0,
        training_context: None,
        kv: GgufKv::Refused(GgufKvRefusal::NoModel),
    };
    let Ok(pick) = crate::checkpoint_layout::pick_gguf_with_ple(
        checkpoint,
        files.gguf_file.as_deref(),
        files.ple_file.as_deref(),
    ) else {
        return no_model;
    };
    let mut loaded: Vec<PathBuf> = pick
        .files
        .iter()
        .map(|file| checkpoint.join(file))
        .collect();
    if let Some(mmproj) = &files.mmproj_file {
        match crate::checkpoint_layout::projector_file(checkpoint, mmproj) {
            Ok(relative) => loaded.push(checkpoint.join(relative)),
            Err(_) => return no_model,
        }
    }
    if let Some(ple) = &files.ple_file {
        match crate::checkpoint_layout::ple_file(checkpoint, ple) {
            Ok(relative) => loaded.push(checkpoint.join(relative)),
            Err(_) => return no_model,
        }
    }
    // ADR 0014 amendment A6, ADR 0029 §8: a draft model (declared via
    // `model.draft`, or named via `--model-draft`) counts with every shard
    // llama.cpp loads. One that cannot be counted is refused, never dropped, so
    // the draft a launch loads is always the draft its request holds.
    let mut draft_weights_bytes = 0i64;
    if let Some(draft_dir) = files.draft_dir.as_deref() {
        let confinement_root = files.draft_confinement_root.as_deref().unwrap_or(draft_dir);
        match crate::checkpoint_layout::pick_draft_gguf_confined_measured(
            confinement_root,
            draft_dir,
            files.draft_outside_root_allowed,
            files.draft_gguf_file.as_deref(),
        ) {
            Ok((_draft_pick, bytes)) => {
                draft_weights_bytes = bytes;
            }
            Err(_) => {
                return GgufFacts {
                    kv: GgufKv::Refused(GgufKvRefusal::Draft),
                    ..no_model
                };
            }
        }
    } else if let Some(draft) = files.draft.as_deref() {
        match draft_files(draft, &files.approved_paths) {
            Some(shards) => loaded.extend(shards),
            None => {
                return GgufFacts {
                    kv: GgufKv::Refused(GgufKvRefusal::Draft),
                    ..no_model
                }
            }
        }
    }
    let mut weights_bytes = draft_weights_bytes;
    for path in &loaded {
        let Some(sum) = std::fs::metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|metadata| i64::try_from(metadata.len()).ok())
            .and_then(|bytes| weights_bytes.checked_add(bytes))
        else {
            return no_model;
        };
        weights_bytes = sum;
    }
    if let Some(cache_bytes) = files.moe_cache_bytes {
        let mut moe_expert_bytes = 0i64;
        let mut readable = true;
        for file in &pick.files {
            match crate::gguf::read_tensor_summary_file(&checkpoint.join(file)) {
                Ok(summary) => {
                    if let Some(next) = moe_expert_bytes.checked_add(summary.moe_expert_bytes) {
                        moe_expert_bytes = next;
                    } else {
                        readable = false;
                        break;
                    }
                }
                Err(_) => {
                    readable = false;
                    break;
                }
            }
        }
        if readable && moe_expert_bytes > cache_bytes {
            let saved = moe_expert_bytes - cache_bytes;
            weights_bytes = weights_bytes.saturating_sub(saved);
        }
    }
    let (training_context, kv) = match crate::gguf::read_header_file(&checkpoint.join(&pick.file)) {
        Ok(header) => kv_of_header(&header),
        Err(_) => (None, GgufKv::Refused(GgufKvRefusal::Unreadable)),
    };
    GgufFacts {
        weights_bytes,
        training_context,
        kv,
    }
}

/// ADR 0029 §8: the files a draft model loads, as llama.cpp's loader opens
/// them (0.6.0 `llama_get_list_splits`, `src/llama-model-loader.cpp`): the
/// named file, or every shard of the split set its first shard
/// `<prefix>-00001-of-0000N.gguf` names, beside it. `None` when a shard is
/// missing or not a file, when a later shard names the set (llama.cpp
/// refuses to load from one), or when a file lies outside the approved paths
/// once symlinks resolve.
fn draft_files(draft: &str, approved_paths: &[String]) -> Option<Vec<PathBuf>> {
    let named = Path::new(draft);
    let shards: Vec<PathBuf> =
        match crate::checkpoint_layout::shard_of(named.file_name()?.to_str()?) {
            Some((_, index, _)) if index != 1 => return None,
            Some((prefix, _, total)) => (1..=total)
                .map(|index| {
                    named.with_file_name(format!("{prefix}-{index:05}-of-{total:05}.gguf"))
                })
                .collect(),
            None => vec![named.to_path_buf()],
        };
    let roots: Vec<PathBuf> = approved_paths
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    shards
        .into_iter()
        .map(|shard| {
            let real = std::fs::canonicalize(shard).ok()?;
            (std::fs::metadata(&real).ok()?.is_file()
                && roots.iter().any(|root| real.starts_with(root)))
            .then_some(real)
        })
        .collect()
}

/// ADR 0029 §5: the bytes one block of `values` cache values takes in a
/// llama.cpp cache type (`ggml-common.h`: `q8_0` is 34 bytes per 32).
pub fn cache_type_block(cache_type: &str) -> Option<(u64, u64)> {
    Some(match cache_type {
        "f32" => (1, 4),
        "f16" | "bf16" => (1, 2),
        // ADR 0029 v1.0.0 audit: GGML_TYPE_F8_E4M3 has block size 1, size 1.
        "f8_e4m3" => (1, 1),
        "q8_0" => (32, 34),
        "q4_0" | "iq4_nl" => (32, 18),
        "q4_1" => (32, 20),
        "q5_0" => (32, 22),
        "q5_1" => (32, 24),
        _ => return None,
    })
}

/// ADR 0029 §9: the KV cache llama-server allocates for `shape` with
/// `slots` slots of `context_length` tokens in `cache_type` (keys and
/// values both). Without flash attention known to be on, the V cache is
/// counted padded to its widest layer, as llama.cpp lays it out then.
pub fn kv_cache_bytes(
    shape: &GgufKvShape,
    context_length: u32,
    slots: u32,
    cache_type: &str,
    flash_attention: bool,
) -> Option<i64> {
    let (block, bytes) = cache_type_block(cache_type)?;
    let row = |values: u64| values.div_ceil(block).checked_mul(bytes);
    let v_values = if flash_attention {
        shape.v_values
    } else {
        shape.v_values_padded
    };
    let per_token = row(shape.k_values)?.checked_add(row(v_values)?)?;
    let cells = u64::from(crate::llamacpp::slot_pool_tokens(context_length, slots)?);
    i64::try_from(per_token.checked_mul(cells)?).ok()
}

/// Whether the arguments turn flash attention on (`--flash-attn on`; its
/// default `auto` may leave it off).
pub fn flash_attention_on(args: &[String]) -> bool {
    parse_options(args).is_ok_and(|options| {
        options
            .into_iter()
            .filter(|option| option.name == "--flash-attn")
            .filter_map(|option| option.value)
            .next_back()
            .is_some_and(|value| matches!(value.as_str(), "on" | "enabled" | "true" | "1"))
    })
}

/// Options that keep weights or the KV cache off the GPU, every long
/// spelling (llama-server 0.6.0 `common/arg.cpp`).
const OFFLOADING: &[&str] = &[
    "--override-tensor",
    "--cpu-moe",
    "--n-cpu-moe",
    "--n-cpu-ffn",
    "--no-kv-offload",
];

/// Why automatic sizing is unavailable; placement failures also explain the
/// built-in engine's whole-model reservation on a discrete GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DerivationRefusal {
    Placement(String),
    Other(String),
}

impl DerivationRefusal {
    pub fn reason(&self) -> &str {
        match self {
            Self::Placement(reason) | Self::Other(reason) => reason,
        }
    }
}

/// ADR 0029 §9: why the arguments (installation's, then deployment's) or the
/// layer count keep the KV cache from being derived, if they do: weights or
/// cache off the GPU, an `mlock` load mode, or a draft context (a draft
/// model or a `draft-*` speculative type) whose own cache is not derived.
pub fn derivation_refusal(
    n_gpu_layers: LlamacppGpuLayers,
    args: &[String],
) -> Option<DerivationRefusal> {
    derivation_refusal_with_cpu_placement(n_gpu_layers, args, false)
}

fn derivation_refusal_with_cpu_placement(
    n_gpu_layers: LlamacppGpuLayers,
    args: &[String],
    cpu_only: bool,
) -> Option<DerivationRefusal> {
    if let LlamacppGpuLayers::Count(layers) = n_gpu_layers {
        return Some(DerivationRefusal::Placement(if layers == 0 {
            "engine_config.llamacpp.n_gpu_layers 0 requests CPU-only execution".to_owned()
        } else {
            format!("engine_config.llamacpp.n_gpu_layers {layers} sets GPU layer placement")
        }));
    }
    let options = parse_options(args).ok()?;
    let moe_cache_bounded = crate::llamacpp::moe_cache_budget_bytes(args).is_some();
    if let Some(option) = options.iter().find(|option| {
        if !OFFLOADING.contains(&option.name.as_str()) {
            return false;
        }
        if moe_cache_bounded && matches!(option.name.as_str(), "--cpu-moe" | "-cmoe") {
            return false;
        }
        if !cpu_only {
            return true;
        }
        match (option.name.as_str(), option.value.as_deref()) {
            ("--n-cpu-moe" | "--n-cpu-ffn", Some(value)) => value.parse::<u32>() != Ok(0),
            ("--override-tensor", Some(value)) => value.split(',').any(|assignment| {
                // CUDA device buffers are known GPU targets. Other backend
                // buffer names stay conservative without loading model facts.
                assignment.rsplit_once('=').is_none_or(|(_, target)| {
                    !target.strip_prefix("CUDA").is_some_and(|device| {
                        !device.is_empty() && device.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
            }),
            _ => true,
        }
    }) {
        return Some(DerivationRefusal::Placement(format!(
            "`{}` sets weight or KV-cache placement",
            option.name
        )));
    }
    for option in &options {
        let name = option.name.as_str();
        let value = option.value.as_deref().unwrap_or_default();
        if name == "--load-mode" && value.split('+').any(|mode| mode == "mlock") {
            return Some(DerivationRefusal::Other(format!(
                "`--load-mode {value}` locks a host copy of the weights"
            )));
        }
        if DRAFT_MODEL.contains(&name) {
            return Some(DerivationRefusal::Other(format!(
                "`{name}` loads a draft model whose own context keeps a KV cache"
            )));
        }
        if name == "--spec-type" {
            if let Some(kind) = value.split(',').find(|kind| kind.starts_with("draft-")) {
                return Some(DerivationRefusal::Other(format!(
                    "`--spec-type {kind}` keeps a draft context whose KV cache is not measured"
                )));
            }
        }
    }
    None
}

/// Classify installation and deployment arguments without copying them,
/// retaining the source of placement and preferring it over cache-layout reasons.
pub(crate) fn launch_derivation_refusal(
    layers: LlamacppGpuLayers,
    profile_args: &[String],
    extra_args: &[String],
    cpu_only: bool,
) -> Option<(DerivationRefusal, &'static str)> {
    let profile = derivation_refusal_with_cpu_placement(layers, profile_args, cpu_only);
    if matches!(profile, Some(DerivationRefusal::Placement(_))) {
        let path = if matches!(layers, LlamacppGpuLayers::Count(_)) {
            "engine_config.llamacpp.n_gpu_layers"
        } else {
            "runtime_profile.args"
        };
        return profile.map(|reason| (reason, path));
    }
    let extra = derivation_refusal_with_cpu_placement(LlamacppGpuLayers::All, extra_args, cpu_only);
    if matches!(extra, Some(DerivationRefusal::Placement(_))) {
        return extra.map(|reason| (reason, "engine_config.extra_args"));
    }
    profile
        .map(|reason| (reason, "runtime_profile.args"))
        .or_else(|| extra.map(|reason| (reason, "engine_config.extra_args")))
}

/// ADR 0029 §9: whether the layer count or the arguments keep KV cache layers
/// off the GPU (`n_gpu_layers` other than `all`, `--no-kv-offload`). Every
/// other reason [`derivation_refusal`] gives (weights off the GPU, an `mlock`
/// load mode, a draft context) leaves the target model's cache where the
/// formula puts it, so that cache is a lower bound a declared budget must
/// hold.
pub fn kv_leaves_gpu(n_gpu_layers: LlamacppGpuLayers, args: &[String]) -> bool {
    matches!(n_gpu_layers, LlamacppGpuLayers::Count(_))
        || parse_options(args).map_or(true, |options| {
            options
                .iter()
                .any(|option| option.name == "--no-kv-offload")
        })
}

/// Issue #337: whether the layer count or the arguments offload model weights
/// off the GPU (`n_gpu_layers` other than `all`, `--cpu-moe`, non-zero
/// `--n-cpu-moe` / `--n-cpu-ffn`, or `--override-tensor` with a non-CUDA
/// target). `--no-kv-offload` alone moves only the KV cache, not weights.
pub fn weights_leave_gpu(n_gpu_layers: LlamacppGpuLayers, args: &[String]) -> bool {
    if matches!(n_gpu_layers, LlamacppGpuLayers::Count(_)) {
        return true;
    }
    let Ok(options) = parse_options(args) else {
        return false;
    };
    let moe_cache_bounded = crate::llamacpp::moe_cache_budget_bytes(args).is_some();
    options.iter().any(
        |option| match (option.name.as_str(), option.value.as_deref()) {
            ("--cpu-moe" | "-cmoe", _) => !moe_cache_bounded,
            ("--n-cpu-moe" | "--n-cpu-ffn", Some(value)) => value.parse::<u32>() != Ok(0),
            ("--override-tensor", Some(value)) => value.split(',').any(|assignment| {
                assignment.rsplit_once('=').is_none_or(|(_, target)| {
                    !target.strip_prefix("CUDA").is_some_and(|device| {
                        !device.is_empty() && device.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
            }),
            _ => false,
        },
    )
}
