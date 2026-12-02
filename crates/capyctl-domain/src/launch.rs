//! Normalized, immutable engine launch choices. These are requests, not grants or evidence.
//!
//! ADR 0014 §1: a deployment owns its `engine_config`; the host installation owns
//! only the executable, environment, security policy and host-fixed arguments.
//! These types are the resolved form of a deployment's `engine_config`, plus the
//! values capyctl derives from residency and host policy. Settings capyctl reserves
//! (ports, devices, ranks, memory grants, keys) never appear here: adapters
//! render them from the grant, placement and binding.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// SPEC §10 (#240), owner decision 2026-10-02: the default requests CapyCTL
/// keeps in flight per deployment when `engine_config.max_concurrent_requests`
/// is unset. A declared count overrides this bound for every inference API.
/// Also vLLM's default `--max-num-seqs` unless the deployment or host-fixed
/// arguments set it; host-fixed arguments do not change router admission.
pub const MAX_REQUESTS_PER_DEPLOYMENT: u32 = 32;

/// ADR 0023 §4 (amended 2026-10-03, owner decision): the requests TensorFold
/// decodes together (`--parallel`) unless the deployment sets
/// `max_concurrent_requests` or its arguments pass `--parallel`. Lower than
/// the router's bound: TensorFold sizes its drafter's buffers for every stream
/// at start, inside the declared memory (about 0.7 GiB a stream for
/// Qwen3.8-27B with DFlash2), and refuses a context that no longer fits. The
/// router's other requests wait in TensorFold's queue.
pub const TENSORFOLD_DEFAULT_PARALLEL: u32 = 8;

/// ADR 0014 amendment A16 (owner decision 2026-10-05): the requests SGLang
/// runs at once (`--max-running-requests`) on a hybrid model, and the
/// recurrent state CapyCTL sizes and reserves for them, unless the deployment
/// sets `max_concurrent_requests`. SGLang keeps a state slot set per running
/// request, so the reservation grows with the count: for Qwen3.8-27B with
/// DFlash2 the router's bound (32) held about 61 GiB of state. TensorFold's
/// default, for the same reason; the router's other requests wait in SGLang's
/// queue. A dense model keeps the router's bound.
pub const SGLANG_HYBRID_DEFAULT_RUNNING: u32 = TENSORFOLD_DEFAULT_PARALLEL;

/// ADR 0029 §5 (plan ruling 3): llama.cpp's slot count (`--parallel`) unless
/// the deployment sets `max_concurrent_requests`: llama-server's own
/// automatic count. Every slot's KV cache is allocated at start, so the
/// count sizes memory; the router's other requests wait in llama-server's
/// queue.
pub const LLAMACPP_DEFAULT_PARALLEL: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "engine", rename_all = "lowercase")]
pub enum LaunchSettings {
    Vllm(VllmLaunchSettings),
    Sglang(SglangLaunchSettings),
    Tensorfold(TensorfoldLaunchSettings),
    Llamacpp(LlamacppLaunchSettings),
    #[serde(rename = "tensorrt-llm")]
    TensorrtLlm(TensorrtLlmLaunchSettings),
    Custom(CustomLaunchSettings),
}

impl LaunchSettings {
    pub fn common(&self) -> &CommonEngineSettings {
        match self {
            Self::Vllm(settings) => &settings.common,
            Self::Sglang(settings) => &settings.common,
            Self::Tensorfold(settings) => &settings.common,
            Self::Llamacpp(settings) => &settings.common,
            Self::TensorrtLlm(settings) => &settings.common,
            Self::Custom(settings) => &settings.common,
        }
    }

    pub fn memory(&self) -> &MemoryRequest {
        match self {
            Self::Vllm(settings) => &settings.memory,
            Self::Sglang(settings) => &settings.memory,
            Self::Tensorfold(settings) => &settings.memory,
            Self::Llamacpp(settings) => &settings.memory,
            Self::TensorrtLlm(settings) => &settings.memory,
            Self::Custom(settings) => &settings.memory,
        }
    }

    pub fn memory_mut(&mut self) -> &mut MemoryRequest {
        match self {
            Self::Vllm(settings) => &mut settings.memory,
            Self::Sglang(settings) => &mut settings.memory,
            Self::Tensorfold(settings) => &mut settings.memory,
            Self::Llamacpp(settings) => &mut settings.memory,
            Self::TensorrtLlm(settings) => &mut settings.memory,
            Self::Custom(settings) => &mut settings.memory,
        }
    }

    pub fn extra_args(&self) -> &[String] {
        match self {
            Self::Vllm(settings) => &settings.extra_args,
            Self::Sglang(settings) => &settings.extra_args,
            Self::Tensorfold(settings) => &settings.extra_args,
            Self::Llamacpp(settings) => &settings.extra_args,
            Self::TensorrtLlm(settings) => &settings.extra_args,
            // ADR 0031 §4: the manifest is the whole command.
            Self::Custom(_) => &[],
        }
    }

    pub fn provenance_mut(&mut self) -> &mut BTreeMap<String, SettingSource> {
        match self {
            Self::Vllm(settings) => &mut settings.provenance,
            Self::Sglang(settings) => &mut settings.provenance,
            Self::Tensorfold(settings) => &mut settings.provenance,
            Self::Llamacpp(settings) => &mut settings.provenance,
            Self::TensorrtLlm(settings) => &mut settings.provenance,
            Self::Custom(settings) => &mut settings.provenance,
        }
    }

    pub fn provenance(&self) -> &BTreeMap<String, SettingSource> {
        match self {
            Self::Vllm(settings) => &settings.provenance,
            Self::Sglang(settings) => &settings.provenance,
            Self::Tensorfold(settings) => &settings.provenance,
            Self::Llamacpp(settings) => &settings.provenance,
            Self::TensorrtLlm(settings) => &settings.provenance,
            Self::Custom(settings) => &settings.provenance,
        }
    }
}

/// SPEC §7 / T14: where an effective value came from when the deployment did
/// not state it. A value the deployment declared has no entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SettingSource {
    /// ADR 0014 §4: a safe default capyctl applies; the deployment may override it.
    #[serde(rename = "capyctl default")]
    CapyctlDefault,
    /// Computed by capyctl from other declared values (residency, host policy,
    /// memory arithmetic, checkpoint size). Not declarable.
    #[serde(rename = "derived")]
    Derived,
}

/// ADR 0014 §2 / #236: scalar policy keeps its existing wire format.
/// SGLang alone also accepts independent prefill/decode policy; `true`
/// retains the engine's native policy rather than forcing a graph backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum CudaGraphs {
    Boolean(bool),
    Phases { prefill: bool, decode: bool },
}

impl From<bool> for CudaGraphs {
    fn from(enabled: bool) -> Self {
        Self::Boolean(enabled)
    }
}

/// ADR 0014 §2: typed parameters common to every engine family. `None` means
/// the engine's own default applies. capyctl validates type and range only; whether
/// the engine supports a value on this checkpoint is the user's responsibility
/// (ADR 0011).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommonEngineSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dtype: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kv_cache_dtype: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cuda_graphs: Option<CudaGraphs>,
    pub language_model_only: bool,
    pub trust_remote_code: bool,
}

/// SPEC §8.2 / ADR 0014 A25: a fixed engine share and the physical-total
/// ceiling used for admission. Ten decimal places match the vLLM renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MemoryShare {
    pub units: u64,
    pub total_bytes: i64,
}

impl MemoryShare {
    pub const SCALE: u64 = 10_000_000_000;

    /// Rounded upward: admission never rounds the engine's share down.
    pub fn pool_bytes(self) -> Option<i64> {
        let bytes = i128::from(self.total_bytes)
            .checked_mul(i128::from(self.units))?
            .checked_add(i128::from(Self::SCALE) - 1)?
            / i128::from(Self::SCALE);
        i64::try_from(bytes).ok()
    }
}

/// ADR 0014 §5 (owner decision P2): the per-instance memory request.
/// Reservations always use `request_bytes`, never a sampled value (SPEC §7.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryRequest {
    /// SPEC §8.2 / T52: absent preserves every earlier snapshot and fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<MemoryShare>,
    /// The per-instance reservation, declared or derived.
    pub request_bytes: i64,
    /// The KV cache the engine is asked to size, declared or derived.
    pub kv_cache_bytes: i64,
    /// The overhead margin beside the weights and the KV cache: on unified
    /// memory `max(family margin, weights x 0.15 + 4 GiB)` (ADR 0014
    /// amendment A18), on a discrete GPU the weights x 0.10 of a declared
    /// request (ADR 0019 §3), else the family margin.
    pub margin_bytes: i64,
    /// Sum of weight-file sizes from the checkpoint manifest (ADR 0014 §7),
    /// when known at resolution. Recorded so a snapshot re-derives identically.
    /// For a group member with derived phases (`member`), the share of them it
    /// holds (ADR 0028 §5), which everything sized from the weights uses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights_bytes: Option<i64>,
    /// Owner decision 2026-09-23 (startup memory budget): the per-instance
    /// peak admission reserves from arm until Ready (the cold phase, ADR 0007),
    /// declared as `memory.startup` or the conservative placeholder default.
    /// A launch reached Ready drops to `request_bytes`. Absent when the
    /// deployment declares its `resources:` phases, and in a revision resolved
    /// before the budget existed (its cold phase is the request).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_bytes: Option<i64>,
    /// Discrete GPU design §6 (ADR 0019): the total memory of the GPU a launch
    /// on a device domain runs on, as the host observed it for that launch.
    /// Never part of a resolved configuration: resolution leaves it `None`, and
    /// only the host that launches fills it in its own copy, so SGLang's static
    /// fraction and vLLM's `--gpu-memory-utilization` are fractions of the card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_total_bytes: Option<i64>,
    /// ADR 0019 (parity rule): the engine's CUDA context and graphs, charged
    /// beside the request in every active derived phase on every host shape.
    /// Absent in a revision frozen before the charge existed (or one whose
    /// `resources:` are declared), which re-derives without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_bytes: Option<i64>,
    /// ADR 0014 amendment A8: the first-start graph allowance a derived
    /// startup placeholder carries (the CUDA graphs of the checkpoint and of a
    /// draft model). Absent when the startup is declared or follows a device
    /// request, when `resources:` are declared, and in a revision frozen
    /// before the allowance existed, which re-derives without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_graphs_bytes: Option<i64>,
    /// ADR 0014 amendment A22 (owner decision 2026-10-18): the most vLLM's
    /// eager safetensors loader adds over the weights in a derived startup
    /// placeholder. Recorded beside `startup_graphs_bytes` exactly where the
    /// placeholder sizes an eager load (`renders_eager_loader`), so a snapshot
    /// re-derives it. Absent wherever no eager placeholder is derived, and in
    /// a revision frozen before the cap existed, which re-derives uncapped
    /// (amendment A21, weights × 3.6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_eager_cap_bytes: Option<i64>,
    /// ADR 0014 amendment A16: one request slot of a hybrid model's recurrent
    /// state on SGLang, a checkpoint fact the host measured from
    /// `config.json` beside the weights. Recorded so a snapshot re-derives
    /// identically; absent for any other model or engine, and in a revision
    /// measured before the fact existed, which keeps its sizing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_slot_bytes: Option<i64>,
    /// ADR 0014 amendment A16: the recurrent state a derived request holds
    /// for its running requests (their slots, the padding slot and any
    /// draft-token states). Absent when the request holds none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_bytes: Option<i64>,
    /// ADR 0028 §5 (amendment of 2026-10-07): the topology, whole checkpoint
    /// and layout a group member's `weights_bytes` share was taken of.
    /// Absent for a single-host deployment and a member whose `resources`
    /// are declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<crate::member_weights::MemberWeights>,
    /// ADR 0014 amendment A20 (owner decision 2026-10-09): the whole
    /// checkpoint, its tables and the cache charged back when the engine
    /// keeps the tables on disk; `weights_bytes` is then what stays in
    /// memory. Absent whenever the engine option is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_tables: Option<crate::disk_tables::DiskTables>,
    /// ADR 0029 §9: a llama.cpp revision's GGUF facts and the whole
    /// checkpoint they were measured beside; `weights_bytes` is then what the
    /// launch loads (the rendered GGUF, its projector and draft model).
    /// Absent for any other engine and before a host read the header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gguf: Option<crate::gguf::GgufSizing>,
}

impl MemoryRequest {
    /// The whole checkpoint's measured weights: what a launch plan names and
    /// the host verifies, whatever share of them this member holds, whatever
    /// tables stay on disk and whichever GGUF files a llama.cpp launch loads.
    pub fn checkpoint_weights_bytes(&self) -> Option<i64> {
        match (&self.member, &self.disk_tables, &self.gguf) {
            (Some(member), _, _) => member.checkpoint_weights_bytes,
            (None, Some(tables), _) => Some(tables.checkpoint_weights_bytes),
            (None, None, Some(gguf)) => Some(gguf.checkpoint_weights_bytes),
            (None, None, None) => self.weights_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VllmLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    /// ADR 0019 §§3–4 / #225: derivation marker, not an operator setting.
    /// New derived device requests record zero; older snapshots omit it and
    /// retain their accepted 75% floor. Declared and unified requests omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_request_floor_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_size_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_num_batched_tokens: Option<u32>,
    /// ADR 0014 §4 (amended 2026-10-07; amendment A21, note of 2026-10-15):
    /// vLLM's safetensors loader. `None` means CapyCTL applies no choice:
    /// the deployment did not declare one and does not park (vLLM's own
    /// default then governs, already memory-mapped/lazy loading). A parking
    /// deployment that does not declare one always resolves `Some`:
    /// capyctl's default `eager`, on every memory shape.
    /// `provenance["vllm.safetensors_load_strategy"]` names a defaulted
    /// value; a declared one has no entry. Only
    /// `VllmLaunchSettings::renders_eager_loader` says whether CapyCTL
    /// actually passes it to vLLM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safetensors_load_strategy: Option<SafetensorsLoadStrategy>,
    /// ADR 0024: the deployment's tool-call and reasoning parser choice:
    /// a parser name, or `none` to turn it off. `None` is `auto`: capyctl
    /// chooses by model family where the checkpoint is read, at launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_parser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_parser: Option<String>,
    /// Derived, reserved: sleep (development) mode is on only where the host
    /// leaves deep parking enabled and the deployment parks (SPEC §6.2, §9.1).
    pub enable_sleep_mode: bool,
    /// ADR 0014 §6: ordinary engine arguments the deployment accepted, already
    /// checked against the reserved and sensitive lists.
    pub extra_args: Vec<String>,
    pub provenance: BTreeMap<String, SettingSource>,
}

impl VllmLaunchSettings {
    /// ADR 0014 amendment A21 (owner decision 2026-10-09): true exactly when
    /// `--safetensors-load-strategy eager` is the flag CapyCTL will render to
    /// vLLM: under sleep mode, where the resolved value (declared or
    /// defaulted) always renders beside `--enable-sleep-mode`; outside it,
    /// only when the deployment declared it (note on §3 and §4, 2026-10-07: a
    /// declared loader renders with or without sleep mode, a defaulted one
    /// stays silent so an undeclared, non-parking launch keeps vLLM's own
    /// default and its command identity).
    pub fn renders_eager_loader(&self) -> bool {
        let declared = !self
            .provenance
            .contains_key("vllm.safetensors_load_strategy");
        matches!(
            self.safetensors_load_strategy,
            Some(SafetensorsLoadStrategy::Eager)
        ) && (self.enable_sleep_mode || declared)
    }
}

/// ADR 0014 §4 (amended 2026-10-07): the vLLM safetensors loaders a deployment
/// may choose, spelled as vLLM 0.29 and 0.30 spell them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SafetensorsLoadStrategy {
    /// Read each file into CPU memory before loading (capyctl's default for a
    /// parking deployment on every memory shape, ADR 0014 amendment A21 note
    /// of 2026-10-15: the fast deep wake measured on vLLM 0.29 and 0.30).
    Eager,
    /// Memory-map each file and load on demand (an explicit choice only,
    /// amendment A21: on vLLM 0.30 NVFP4 on unified memory it held far less
    /// memory loading and parked, at a slower start and deep wake; its
    /// in-place wake failed live on Qwen3.8-27B NVFP4, note of 2026-10-15).
    Lazy,
}

impl SafetensorsLoadStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eager => "eager",
            Self::Lazy => "lazy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SglangLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u32>,
    /// ADR 0014 amendment A14: the recurrent-state slots of a hybrid model,
    /// derived where the checkpoint is read at launch; never declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_mamba_cache_size: Option<u32>,
    /// ADR 0014, note on amendment A14: what the fraction rendered for a
    /// discrete GPU carries beyond the static pool when CapyCTL fixed the
    /// pools, so SGLang's own profile reaches them; derived at launch, never
    /// declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_allowance_bytes: Option<i64>,
    /// SGLang accepts `-1` to disable chunked prefill.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunked_prefill_size: Option<i32>,
    /// ADR 0014 §4: capyctl default 1 (live finding), overridable.
    pub tokenizer_workers: u32,
    /// ADR 0024: the deployment's tool-call and reasoning parser choice:
    /// a parser name, or `none` to turn it off. `None` is `auto`: capyctl
    /// chooses by model family where the checkpoint is read, at launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_parser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_parser: Option<String>,
    /// Derived from residency (ADR 0010): SGLang takes its park strategy at
    /// launch, so these are startup settings, not park parameters.
    pub memory_saver: bool,
    pub cpu_weight_backup: bool,
    pub weight_restore: String,
    pub extra_args: Vec<String>,
    pub provenance: BTreeMap<String, SettingSource>,
}

/// ADR 0023 §4: a TensorFold deployment's resolved settings. TensorFold has
/// no park strategy, so nothing here is derived from residency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TensorfoldLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    pub extra_args: Vec<String>,
    pub provenance: BTreeMap<String, SettingSource>,
}

/// ADR 0029 §5: a llama.cpp deployment's resolved settings. llama.cpp has no
/// park strategy, so nothing here is derived from residency. The slot count
/// is `common.max_concurrent_requests`, else [`LLAMACPP_DEFAULT_PARALLEL`]
/// ([`Self::slots`]); `common.kv_cache_dtype` is one of llama.cpp's cache
/// types (`f16` by default) and renders both `--cache-type-k` and
/// `--cache-type-v`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlamacppLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    /// `--gpu-layers`: a layer count or every layer (the default).
    pub n_gpu_layers: LlamacppGpuLayers,
    /// ADR 0029 §9: the GGUF to serve, relative to the checkpoint; `None`
    /// when the checkpoint holds exactly one candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gguf_file: Option<String>,
    /// ADR 0029 §9: a multimodal projector, relative to the checkpoint
    /// (`--mmproj`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmproj_file: Option<String>,
    pub extra_args: Vec<String>,
    pub provenance: BTreeMap<String, SettingSource>,
}

impl LlamacppLaunchSettings {
    /// ADR 0029 §5: the slots (`--parallel`) a launch runs.
    pub fn slots(&self) -> u32 {
        self.common
            .max_concurrent_requests
            .unwrap_or(LLAMACPP_DEFAULT_PARALLEL)
    }
}

/// ADR 0038 §3: a TensorRT-LLM deployment's resolved settings. TensorRT-LLM
/// has no park strategy (restart-only), so nothing here is derived from
/// residency. `max_batch_size` is `common.max_concurrent_requests`, else
/// [`MAX_REQUESTS_PER_DEPLOYMENT`] (owner decision 2026-10-27, question 5);
/// `common.kv_cache_dtype` is `auto` or `fp8`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TensorrtLlmLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    /// ADR 0024, ADR 0038 §14: the deployment's tool-call and reasoning
    /// parser choice, in TensorRT-LLM's names, or `none`. `None` is `auto`:
    /// chosen by model family where the checkpoint is read, at launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_parser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_parser: Option<String>,
    /// ADR 0038 §3 (owner decision 2026-10-27, question 6):
    /// `engine_config.tensorrt-llm.llm_api_options`, merged under CapyCTL's
    /// keys into the file it writes; no reserved key.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub llm_api_options: serde_json::Map<String, serde_json::Value>,
    pub extra_args: Vec<String>,
    pub provenance: BTreeMap<String, SettingSource>,
}

impl TensorrtLlmLaunchSettings {
    /// ADR 0038 §3: the `--max_batch_size` a launch runs.
    pub fn max_batch_size(&self) -> u32 {
        self.common
            .max_concurrent_requests
            .unwrap_or(MAX_REQUESTS_PER_DEPLOYMENT)
    }
}

/// ADR 0031 §4: a custom engine's resolved settings. CapyCTL renders none of
/// the program's options: `common` holds at most `context_length`, used only
/// through its placeholder, and `memory` is the deployment's declared
/// `resources` (there is no derivation and no KV cache CapyCTL sizes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomLaunchSettings {
    pub common: CommonEngineSettings,
    pub memory: MemoryRequest,
    pub provenance: BTreeMap<String, SettingSource>,
}

/// ADR 0029 §5: llama.cpp's `--gpu-layers`, written `all` or as a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LlamacppGpuLayers {
    #[default]
    All,
    Count(u32),
}

impl LlamacppGpuLayers {
    /// The value llama-server takes.
    pub fn argument(self) -> String {
        match self {
            Self::All => "all".into(),
            Self::Count(count) => count.to_string(),
        }
    }
}

impl Serialize for LlamacppGpuLayers {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Count(count) => serializer.serialize_u32(*count),
        }
    }
}

impl<'de> serde::Deserialize<'de> for LlamacppGpuLayers {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Written {
            Count(u32),
            Word(String),
        }
        match Written::deserialize(deserializer)? {
            Written::Count(count) => Ok(Self::Count(count)),
            Written::Word(word) if word == "all" => Ok(Self::All),
            Written::Word(_) => Err(serde::de::Error::custom(
                "n_gpu_layers is a layer count or `all`",
            )),
        }
    }
}

/// Reviewed logical placement, not an observed CUDA index or physical UUID.
/// Native startup must independently resolve and corroborate this selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeDeviceSelection {
    pub host_id: String,
    pub hardware_fingerprint: String,
    pub device_id: String,
    pub memory_domain: String,
    /// The host policy's service-authorized physical UUID for this device.
    /// It is a guarded launch parameter, not descriptor content: the launcher
    /// sets the engine child's `CUDA_VISIBLE_DEVICES` from it (profile env
    /// rejects that name, `engine_policy.rs::SAFE_ENV`), and the native entry
    /// corroborates the inherited namespace against it and the placement
    /// digest. Deliberately never serialized: the descriptor's device object
    /// is closed at exactly the four reviewed selectors above.
    #[serde(skip_serializing)]
    pub physical_gpu_uuid: Option<String>,
    /// Discrete GPU design §7 (review decision): on a host with a choice of
    /// GPU that published no UUID for this one, its driver index; the guarded
    /// launcher then pins the child with `CUDA_DEVICE_ORDER=PCI_BUS_ID` and
    /// `CUDA_VISIBLE_DEVICES=<index>` rather than handing it every GPU. A
    /// launch parameter like the UUID, never descriptor content.
    #[serde(skip_serializing)]
    pub cuda_pci_index: Option<u32>,
}

/// Redacted native launch description. Neither metadata nor its digest is send authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLaunchMetadata {
    pub engine: String,
    pub recipe: String,
    pub checkpoint_revision: String,
    pub binding_id: String,
    pub incarnation: String,
    pub endpoint: String,
    pub served_name: String,
    pub rendered_settings_digest: String,
    /// The host's service-authorized device inventory digest, or `None` when
    /// the host published none. Carried in the private descriptor only, so the
    /// native entry can assert placement against it; never a public field.
    pub placement_digest: Option<String>,
    pub device: NativeDeviceSelection,
    /// ADR 0035 §4: on several GPUs of the host, every chosen one in rank
    /// order (the first is `device`); empty on one GPU, whose descriptor is
    /// unchanged. The engine runs one rank per entry (`tp_size`).
    pub devices: Vec<NativeDeviceSelection>,
}

impl NativeLaunchMetadata {
    /// ADR 0035 §4: the launch's tensor-parallel size, one rank per GPU of
    /// its device list; 1 on one GPU.
    pub fn tensor_parallel(&self) -> u32 {
        u32::try_from(self.devices.len()).unwrap_or(u32::MAX).max(1)
    }
}

/// Trusted, process-local projection of a persisted launch descriptor.
///
/// Deliberately has no Debug, Display, or serialization implementation. Reading,
/// constructing, or retaining this value does not authorize a send. The controller
/// must separately own the current persisted arm's `New` outcome.
///
/// `Clone` exists so an application-supplied source can hand out the same frozen
/// value on every call. Copying it still authorizes nothing.
#[derive(Clone)]
pub struct NativeLaunch {
    metadata: NativeLaunchMetadata,
    checkpoint_root: String,
    executable: String,
    inference_credential_ref: String,
    admin_credential_ref: String,
    settings: SglangLaunchSettings,
    cuda_home: Option<String>,
    build_env: std::collections::BTreeMap<String, String>,
    build_ready_bytes: u64,
    build_reserve_bytes: Option<u64>,
    group: Option<crate::group::GroupMemberArgs>,
    draft_model_path: Option<String>,
}
impl NativeLaunch {
    /// Internal cross-crate bridge. Call only with a validated persisted store read;
    /// this constructor does not supply proof of persistence or launch authority.
    #[doc(hidden)]
    pub fn from_frozen_store(
        metadata: NativeLaunchMetadata,
        checkpoint_root: String,
        executable: String,
        inference_credential_ref: String,
        admin_credential_ref: String,
        settings: SglangLaunchSettings,
    ) -> Self {
        Self {
            metadata,
            checkpoint_root,
            executable,
            inference_credential_ref,
            admin_credential_ref,
            settings,
            cuda_home: None,
            build_env: std::collections::BTreeMap::new(),
            build_ready_bytes: 0,
            build_reserve_bytes: None,
            group: None,
            draft_model_path: None,
        }
    }
    /// SPEC §13.3 amendment (owner decision 2026-09-25): the profile's
    /// host-approved CUDA toolkit root, for the engine's PATH and `CUDA_HOME`;
    /// `build_env` holds the profile `env` build-limit overrides
    /// (`MAX_JOBS`, `FLASHINFER_NVCC_THREADS`).
    #[doc(hidden)]
    pub fn with_toolchain(
        mut self,
        cuda_home: Option<String>,
        build_env: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.cuda_home = cuda_home;
        self.build_env = build_env;
        self
    }
    /// SPEC §7.2: the deployment's Ready charge on the compiler memory pool:
    /// unified allocations, or the single system domain's allocations on a
    /// discrete host, never device allocations. The engine holds this memory
    /// by the time builds run, so compile jobs use what remains
    /// (`capyctl_adapters::engine_env::build_job_cap`).
    #[doc(hidden)]
    pub fn with_build_ready_bytes(mut self, bytes: u64) -> Self {
        self.build_ready_bytes = bytes;
        self
    }
    #[doc(hidden)]
    pub fn build_ready_bytes(&self) -> u64 {
        self.build_ready_bytes
    }
    /// Issue #330: the host policy's free reserve for the memory pool the JIT
    /// compilers draw from, which the compile-job count holds back
    /// (`capyctl_adapters::engine_env::build_pool_reserve_bytes`). `None`
    /// when unknown, which gives one job.
    #[doc(hidden)]
    pub fn with_build_reserve_bytes(mut self, bytes: Option<u64>) -> Self {
        self.build_reserve_bytes = bytes;
        self
    }
    #[doc(hidden)]
    pub fn build_reserve_bytes(&self) -> Option<u64> {
        self.build_reserve_bytes
    }
    /// ADR 0028 §10: this member's multi-node arguments. A launch without one
    /// is a single-rank launch and renders exactly as before (T39). HOLD #10:
    /// `checkpoint_root` stays this member's own model path.
    #[doc(hidden)]
    pub fn with_group(mut self, group: crate::group::GroupMemberArgs) -> Self {
        self.group = Some(group);
        self
    }
    #[doc(hidden)]
    pub fn group(&self) -> Option<&crate::group::GroupMemberArgs> {
        self.group.as_ref()
    }
    /// ADR 0008 amendment 2026-10-08: the declared drafter's directory,
    /// which CapyCTL materialized and the entry renders as SGLang's
    /// `speculative_draft_model_path`. A launch without one renders exactly
    /// as before.
    #[doc(hidden)]
    pub fn with_draft_model(mut self, path: Option<String>) -> Self {
        self.draft_model_path = path;
        self
    }
    #[doc(hidden)]
    pub fn draft_model_path(&self) -> Option<&str> {
        self.draft_model_path.as_deref()
    }
    #[doc(hidden)]
    pub fn cuda_home(&self) -> Option<&str> {
        self.cuda_home.as_deref()
    }
    #[doc(hidden)]
    pub fn build_env(&self) -> &std::collections::BTreeMap<String, String> {
        &self.build_env
    }
    pub fn metadata(&self) -> &NativeLaunchMetadata {
        &self.metadata
    }
    /// Trusted launcher/adapter use only; never expose through a management DTO.
    #[doc(hidden)]
    pub fn checkpoint_root(&self) -> &str {
        &self.checkpoint_root
    }
    #[doc(hidden)]
    pub fn executable(&self) -> &str {
        &self.executable
    }
    #[doc(hidden)]
    pub fn inference_credential_ref(&self) -> &str {
        &self.inference_credential_ref
    }
    #[doc(hidden)]
    pub fn admin_credential_ref(&self) -> &str {
        &self.admin_credential_ref
    }
    pub fn settings(&self) -> &SglangLaunchSettings {
        &self.settings
    }
}
