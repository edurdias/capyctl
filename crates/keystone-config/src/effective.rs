//! Pure resolution of strict manifests into immutable, serializable launch inputs.

mod checkpoint;
mod core;
mod current_policy;
mod declared_resources;
mod engine_config;
mod legacy;
mod multi_gpu;
mod snapshot;
mod startup;
mod timeouts;
pub use current_policy::{compose_current_resource_controls, deployment_command_fingerprint};
pub use declared_resources::validate_declared_resources;
pub use engine_config::{
    default_startup_bytes, host_backed_copy_bytes, overhead_margin, resolve_memory,
    resolve_startup, startup_graph_allowance, unified_margin, CheckpointFacts, EagerStartup,
    MemoryInputs, ResolvedMemory, ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES,
    ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES, HOST_BACKED_COPY_FACTOR, LEGACY_STARTUP_WEIGHTS_FACTOR,
    PARKED_DEVICE_RESIDUE_PLACEHOLDER_BYTES, PARKED_RESIDUAL_PLACEHOLDER_BYTES,
    SGLANG_OVERHEAD_MARGIN_BYTES, STARTUP_GRAPH_ALLOWANCE_BYTES, STARTUP_WEIGHTS_FACTOR,
    UNIFIED_MARGIN_HOST_BYTES, UNIFIED_MARGIN_WEIGHTS_PERCENT, VLLM_EAGER_STARTUP_EXTRA_CAP_BYTES,
    VLLM_EAGER_STARTUP_WEIGHTS_FACTOR, VLLM_OVERHEAD_MARGIN_BYTES,
};
pub use legacy::{
    is_legacy_effective, legacy_engine_config, legacy_retained_deployment,
    migrate_legacy_effective, strip_legacy_launch_settings, LegacyEffectiveMigration,
    LegacyRefusal,
};
pub use snapshot::decode_effective_snapshot;
// ADR 0035: one model on several GPUs of one host, and `topology: auto`.
use multi_gpu::Limits;
pub use multi_gpu::{
    auto_gpus, auto_refusal, choose_tensor_parallel, communication_allowance, engine_host_overhead,
    fit_hint, topology_view, AutoCandidate, AutoChoice, AutoExcluded, AutoGpu, AutoTable,
    LocalTopologyRecord, PhaseCharges, LOCAL_TP_COMMUNICATION_PLACEHOLDER_BYTES,
    LOCAL_TP_HOST_OVERHEAD_PER_RANK_BYTES,
};
// Owner decision 2026-09-23: the startup memory budget.
pub use startup::{
    apply_planned_startup, estimated_startup_host, startup_budget, startup_device_domains,
    startup_measure, startup_over_limit, validate_declared_startup, StartupBudget, StartupMeasure,
    StartupOverLimit, StartupProvenance,
};
// Owner decision 2026-09-22 (1), ADR 0014 amendment A1: lifecycle timeouts.
pub use timeouts::{
    derived_initialize_ms, derived_wake_ms, lifecycle_windows, validate_declared_timeouts,
    DeploymentTimeouts, TimeoutBasis, TimeoutSource, INITIALIZE_BASE_MS, INITIALIZE_CAP_MS,
    INITIALIZE_PER_GB_MS, MIN_INITIALIZE_MS, MIN_WAKE_MS, PENDING_INITIALIZE_MS, PENDING_WAKE_MS,
    STARTUP_WARMUP_MS, STOP_WINDOW_MS, TENSORFOLD_FIRST_BUILD_MS, WAKE_BASE_MS, WAKE_CAP_MS,
    WAKE_PER_GB_MS,
};
// ADR 0014 §7 (WE3): checkpoint identity.
pub use checkpoint::{
    checkpoint_location, declared_checkpoint_digest, drafter_location, is_checkpoint_digest,
    resolve_snapshot_with_checkpoint, CheckpointLocation, DigestProvenance, DrafterLocation,
    CHECKPOINT_DIGEST_PREFIX,
};

use crate::engine_env::{resolve_engine_env, ApprovedEnv, ResolvedEnv};
use crate::engine_policy::{
    normalize_option_name, validate_profile_args, validate_profile_env, ExtraArgsPolicy,
};
use crate::lmcache::{HostLmcache, LmcacheMode, LmcacheRegistration, Retention};
pub use crate::parked_growth::ParkedGrowthLimit;
use crate::resource_controls::{ResourceContext, ResourceControls};
pub use crate::tensorfold_native::{NativeRegistration, TensorfoldLine};
use crate::{ConfigError, ConfigErrorCode};
use engine_config::RawEngineConfig;
use keystone_domain::launch::LaunchSettings;
use keystone_domain::resources as domain;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn invalid(path: impl Into<String>, detail: impl Into<String>) -> ConfigError {
    ConfigError::new(ConfigErrorCode::UnsupportedCombination, path, detail)
}

const DEFAULT_PENDING_PER_DEPLOYMENT: u32 = 64;
const DEFAULT_PENDING_TOTAL: u32 = 256;
const DEFAULT_QUEUED_BYTES: i64 = 64 << 20;
const DEFAULT_REQUEST_DEADLINE_MS: i64 = 600_000;
const DEFAULT_ADMISSION_WINDOW_MS: i64 = 2_000;
/// SPEC §10: how long a relayed stream may go without a backend event before
/// the router gives up on it. Not a cap on a progressing stream's length.
pub const DEFAULT_STREAM_IDLE_MS: i64 = 120_000;
const DEFAULT_OBSERVATION_TTL_MS: i64 = 2_000;
const DEFAULT_PLANNER_STATES: u32 = 4_096;
const DEFAULT_MAX_PARKED: u32 = 16;

fn parse_decimal_unit(text: &str, units: &[(&str, i128)], path: &str) -> Result<i64, ConfigError> {
    let (number, multiplier) = units
        .iter()
        .find_map(|(suffix, multiplier)| text.strip_suffix(suffix).map(|n| (n, *multiplier)))
        .ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::InvalidUnit,
                path,
                format!("invalid unit `{text}`"),
            )
        })?;
    if number.is_empty() || number.starts_with('-') || number.starts_with('+') {
        return Err(ConfigError::new(
            ConfigErrorCode::InvalidUnit,
            path,
            format!("invalid quantity `{text}`"),
        ));
    }
    let mut parts = number.split('.');
    let whole = parts.next().unwrap();
    let fraction = parts.next();
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(ConfigError::new(
            ConfigErrorCode::InvalidUnit,
            path,
            format!("invalid quantity `{text}`"),
        ));
    }
    let denominator = match fraction {
        Some(f) => 10_i128
            .checked_pow(
                f.len()
                    .try_into()
                    .map_err(|_| invalid(path, "quantity precision overflow"))?,
            )
            .ok_or_else(|| invalid(path, "quantity precision overflow"))?,
        None => 1,
    };
    let whole: i128 = whole
        .parse()
        .map_err(|_| invalid(path, "quantity overflow"))?;
    let frac: i128 = fraction.unwrap_or("").parse().unwrap_or(0);
    let numerator = whole
        .checked_mul(denominator)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| invalid(path, "quantity overflow"))?;
    let scaled = numerator
        .checked_mul(multiplier)
        .ok_or_else(|| invalid(path, "quantity overflow"))?;
    if scaled % denominator != 0 {
        let detail = if path == "bytes" {
            let bytes = scaled / denominator;
            let (value, unit) = if bytes >= 1 << 20 {
                (bytes / (1 << 20), "MiB")
            } else {
                (bytes, "B")
            };
            format!(
                "quantity `{text}` is not an integral number of bytes; choose an integral {unit} \
                 value, for example {value}{unit} (rounded down, not an exact conversion); \
                 no value was rounded or accepted"
            )
        } else {
            "quantity is not an integral base unit".to_owned()
        };
        return Err(ConfigError::new(ConfigErrorCode::InvalidUnit, path, detail));
    }
    i64::try_from(scaled / denominator).map_err(|_| invalid(path, "quantity overflow"))
}

pub fn parse_bytes(text: &str) -> Result<i64, ConfigError> {
    parse_decimal_unit(
        text,
        &[
            ("TiB", 1_i128 << 40),
            ("GiB", 1_i128 << 30),
            ("MiB", 1_i128 << 20),
            ("KiB", 1_i128 << 10),
            ("B", 1),
        ],
        "bytes",
    )
}

pub fn parse_duration_ms(text: &str) -> Result<i64, ConfigError> {
    parse_decimal_unit(
        text,
        &[("ms", 1), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)],
        "duration",
    )
}

pub use crate::engine_policy::Engine;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sharing {
    Shared,
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveDeployment {
    pub schema_version: u32,
    pub name: String,
    /// ADR 0008: explicit serial-baseline intent, absent for older revisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speculation: Option<Speculation>,
    /// ADR 0030 §1: the API the deployment serves. Part of the revision and
    /// its identity; omitted while `chat`, so every revision frozen before the
    /// field existed serializes, and fingerprints, exactly as before.
    #[serde(skip_serializing_if = "DeploymentApi::is_chat")]
    pub api: DeploymentApi,
    /// ADR 0033 §9 (contract decision 1): the declared `lmcache`, omitted
    /// while `auto` so every revision frozen before it keeps its encoding.
    #[serde(skip_serializing_if = "LmcacheMode::is_auto")]
    pub lmcache: LmcacheMode,
    /// ADR 0033 §6, ADR 0034 §4: a stated `lmcache_pool` in bytes; omitted
    /// for `auto` (the default: sized from the model and its context).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lmcache_pool_bytes: Option<u64>,
    /// ADR 0033 §10: the declared `retention`, omitted while `standard`.
    #[serde(skip_serializing_if = "Retention::is_standard")]
    pub retention: Retention,
    pub model: ModelIdentity,
    pub routes: Vec<String>,
    pub recipe: String,
    pub residency: Residency,
    pub recovery: Recovery,
    pub selected_devices: Vec<DeviceClaim>,
    /// ADR 0035 §1, §1a: the instance's tensor-parallel size on several GPUs
    /// of one host, and the candidate table of `topology: auto`. Absent on
    /// one GPU without `auto`, so every such revision encodes as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topology: Option<LocalTopologyRecord>,
    pub resources: RecipeFootprints,
    pub request_deadline_ms: i64,
    /// ADR 0014 amendment A1: the Initialize and wake timeouts, declared or
    /// derived from the checkpoint's weights, with provenance (T14). Not part
    /// of the recipe fingerprint: it bounds operations, not what is launched.
    pub timeouts: DeploymentTimeouts,
    /// ADR 0014 §1: the deployment's resolved engine configuration, with the
    /// values keystone derived or defaulted named in its provenance (T14).
    pub engine_config: LaunchSettings,
    pub profile: RuntimeProfile,
    /// ADR 0028 §2.1 rule 4: the engine environment, each variable with its
    /// source. Absent while the deployment sets none, so a configuration
    /// without one serializes exactly as before.
    #[serde(skip_serializing_if = "ResolvedEnv::has_no_deployment_entries")]
    pub engine_env: ResolvedEnv,
    pub host: HostPolicy,
    pub recipe_fingerprint: String,
}

/// Where a deployment's weights come from, per SPEC §7 and ADR 0008.
pub use crate::model_source::{Archive, ModelSource, ModelSourcePolicy, SourceSwitch};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelIdentity {
    pub source: ModelSource,
    /// The absolute local path the source resolves to, or `None` where it does not
    /// resolve to one yet. Read it through [`ModelIdentity::require_resolved_path`]
    /// rather than unwrapping, so a caller that needs a real file fails closed.
    pub resolved_path: Option<String>,
    pub content_fingerprint: String,
    pub revision: String,
    /// ADR 0008 amendment 2026-10-08: the speculative drafter's weights, a
    /// model source of their own that Keystone materializes, sizes and hands
    /// to the engine. Absent unless declared, so a deployment without one
    /// encodes and fingerprints exactly as before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftModel>,
}

/// ADR 0008 amendment 2026-10-08: a declared drafter source and the local
/// directory it resolves to, exactly as [`ModelIdentity`] resolves its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftModel {
    pub source: ModelSource,
    /// `None` where no host is in hand (a command fingerprint).
    pub resolved_path: Option<String>,
}

impl DraftModel {
    /// The directory this drafter must lie inside: the model store for a
    /// local source, the sources store for a remote one (as the weights').
    pub fn store<'a>(&self, host: &'a HostPolicy) -> &'a Path {
        match self.source {
            ModelSource::Local { .. } => &host.model_store,
            _ => host.model_sources.root(&host.model_store),
        }
    }
}

impl ModelIdentity {
    /// The local path, or `NotMaterializable` for a source that has none.
    ///
    /// SPEC §13.3: a launch needs a directory on disk. Anything that cannot name
    /// one must refuse rather than invent a cache location.
    pub fn require_resolved_path(&self) -> Result<&str, ConfigError> {
        self.resolved_path.as_deref().ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::NotMaterializable,
                "model.source",
                "this model source names no local path here; a remote source \
                 resolves to its directory in a host's model store",
            )
        })
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): the declared digest a host may
    /// trust without a full read when its policy allows it
    /// (`checkpoints.trust_declared_digest`). Only a local source's, and only
    /// a canonical digest: a remote source is verified file by file as it is
    /// fetched, and a label expects nothing.
    pub fn trustable_declaration(&self) -> Option<&str> {
        match self.source {
            ModelSource::Local { .. } => declared_checkpoint_digest(&self.content_fingerprint),
            _ => None,
        }
    }

    /// ADR 0008: every declared source this deployment loads from, with the
    /// directory each resolves to: the weights, then (amendment 2026-10-08)
    /// the drafter.
    pub fn sources(&self) -> impl Iterator<Item = (&ModelSource, Option<&str>)> {
        std::iter::once((&self.source, self.resolved_path.as_deref())).chain(
            self.draft
                .iter()
                .map(|draft| (&draft.source, draft.resolved_path.as_deref())),
        )
    }
}

/// Which park a deployment asks for, per SPEC §6.2.
///
/// `auto` from the spec is deliberately absent: selecting a tier at runtime is a
/// fallback ladder, and SGLang cannot implement one because its memory-saver and
/// weights-CPU-backup are startup flags that a running engine cannot acquire.
/// `deep_required` is absent for the same reason it is unnecessary — a declared tier
/// the profile or host cannot deliver is already a validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Residency {
    /// Stop and initialize again. First-class behaviour, including for backends with
    /// no qualified memory-release API.
    RestartOnly,
    /// Weights retained in host RAM, KV dropped. Frees nothing where device and host
    /// memory are one pool, which the host check refuses (ADR 0010 decision 5).
    HostBacked,
    /// Weights and KV released; weights re-read from the checkpoint on wake.
    Deep,
}

impl Residency {
    /// Whether this tier parks at all, as opposed to stopping and starting again.
    pub fn parks(self) -> bool {
        matches!(self, Self::HostBacked | Self::Deep)
    }
}

/// ADR 0030 §1, ADR 0036 §1: the API a deployment serves. `chat` answers
/// `POST /v1/chat/completions`; `decisions` answers `POST /v1/systemone`
/// (decision models: typed questions answered with probabilities, no
/// generated text); `embeddings` answers `POST /v1/embeddings` (a vector per
/// input). The same checkpoint served two ways is two revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentApi {
    #[default]
    Chat,
    Decisions,
    Embeddings,
    Extractions,
    Videos,
}

impl DeploymentApi {
    /// Whether this is the default, which a document and a frozen revision
    /// may leave unstated.
    pub fn is_chat(&self) -> bool {
        *self == Self::Chat
    }

    /// The value as a document writes it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Decisions => "decisions",
            Self::Embeddings => "embeddings",
            Self::Extractions => "extractions",
            Self::Videos => "videos",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    Reconcile,
    ColdRestart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceClaim {
    pub id: String,
    pub sharing: Sharing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Allocation {
    pub domain: String,
    pub bytes: i64,
    pub host_kv_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PhaseFootprint {
    pub allocations: Vec<Allocation>,
    pub devices: Vec<DeviceClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecipeFootprints {
    pub cold: PhaseFootprint,
    pub ready: PhaseFootprint,
    pub parking: PhaseFootprint,
    pub parked: PhaseFootprint,
    pub wake: PhaseFootprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeProfile {
    pub engine: Engine,
    pub revision: u64,
    pub executable: String,
    pub build_fingerprint: String,
    /// ADR 0044 §4: optional installer provenance, not a launch identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_receipt: Option<crate::registration::InstallReceipt>,
    /// ADR 0014 §1: host-fixed arguments of the installation.
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// SPEC §13.3 amendment (owner decision 2026-09-25): the host-approved CUDA
    /// toolkit root. The engine gets `<cuda_home>/bin` on PATH and `CUDA_HOME`;
    /// without it the engine PATH stays minimal. Omitted from serialization
    /// when absent, so existing snapshots and fingerprints do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_home: Option<String>,
    pub security: Security,
    pub log_policy: LogPolicy,
    /// ADR 0031 §1, §2: a custom engine's manifest, as `engine add --custom`
    /// copied it, with its digest. Absent for every other engine, so their
    /// profiles serialize exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<crate::custom::CustomProfile>,
    /// ADR 0033 §1: the LMCache package registered with the installation.
    /// Absent when none is, so such a profile serializes exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lmcache: Option<LmcacheRegistration>,
    /// ADR 0039 §1: the TensorFold line of the installation, fixed at
    /// registration from its form. Absent means `python`, so every existing
    /// profile serializes and fingerprints exactly as before; a profile that
    /// changes line changes its build fingerprint (drift, ADR 0008).
    #[serde(default, skip_serializing_if = "TensorfoldLine::is_python")]
    pub line: TensorfoldLine,
    /// ADR 0039 §2, §7: what `engine add` recorded from a native release
    /// (the capabilities document's families, the publisher's checksums).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeRegistration>,
}

/// Whether this profile may park at all.
/// SPEC §9.1 / T21 / ADR 0012: deep parking is enabled unless host policy
/// forbids it; `deep_park: disabled` is the host opt-out. Enablement never
/// relaxes the mandatory controls (loopback engine listener, per-launch key,
/// guard middleware, no control path through ingress or the router).
/// Legacy `experimental_controls` remains rejected by `Security`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepPark {
    #[default]
    Enabled,
    Disabled,
}

impl DeepPark {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// SPEC §7 / T14: where a profile's `deep_park` value came from. Derived at
/// resolution, never declared: a host document naming it is refused as an
/// unknown field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepParkSource {
    /// The host policy declared `deep_park`.
    #[default]
    HostPolicy,
    /// The host policy omitted it and the ADR 0012 default applied.
    Default,
}

impl DeepParkSource {
    pub fn is_host_policy(&self) -> bool {
        matches!(self, Self::HostPolicy)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawSecurity")]
pub struct Security {
    pub deep_park: DeepPark,
    /// SPEC §7 / T14: shown only when the value was defaulted, so a profile that
    /// declares the switch serializes exactly as it did before provenance existed.
    #[serde(skip_serializing_if = "DeepParkSource::is_host_policy")]
    pub deep_park_source: DeepParkSource,
    /// Whether this profile may run an engine flag that executes Python shipped
    /// inside a checkpoint. SPEC §3: off unless the host says otherwise.
    pub trust_remote_code: bool,
    pub credential_ref: Option<String>,
    pub admin_credential_ref: Option<String>,
    /// ADR 0014 §6 (owner decision Q10): deployment extra arguments are allowed
    /// unless the host denies them.
    pub extra_args: ExtraArgsPolicy,
    /// ADR 0014 §8: security-sensitive options approved by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approved_options: Vec<String>,
    /// ADR 0014 §8: directories an approved path option may name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approved_paths: Vec<String>,
    /// ADR 0028 §2.1: environment names and globs a deployment may set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approved_env: Vec<String>,
    /// ADR 0008 (owner decision 2026-09-23): what a launch does when the
    /// installation no longer measures to the fingerprint recorded at
    /// registration. Shown only when the host declared `refuse`, so a profile
    /// without it serializes exactly as before.
    #[serde(skip_serializing_if = "InstallationDrift::is_warn")]
    pub installation_drift: InstallationDrift,
}

/// ADR 0008 (owner decision 2026-09-23): host policy for installation drift.
/// `warn` (the default) flags drift in the host's status and the event journal
/// and launches; `refuse` refuses the launch with the closed reason
/// `installation_drift` before any effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallationDrift {
    #[default]
    Warn,
    Refuse,
}

impl InstallationDrift {
    pub fn is_warn(&self) -> bool {
        matches!(self, Self::Warn)
    }
}

/// The declared shape of a profile's `security` block. `deep_park` is optional
/// here so resolution can tell a declared value from the ADR 0012 default.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSecurity {
    // An explicit `null` is not an omission: it is refused like any other
    // value that is neither `enabled` nor `disabled`.
    #[serde(default, deserialize_with = "declared_deep_park")]
    deep_park: Option<DeepPark>,
    #[serde(default)]
    trust_remote_code: bool,
    credential_ref: Option<String>,
    admin_credential_ref: Option<String>,
    #[serde(default)]
    extra_args: ExtraArgsPolicy,
    #[serde(default)]
    approved_options: Vec<String>,
    #[serde(default)]
    approved_paths: Vec<String>,
    #[serde(default)]
    approved_env: Vec<String>,
    #[serde(default)]
    installation_drift: InstallationDrift,
}

fn declared_deep_park<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DeepPark>, D::Error> {
    DeepPark::deserialize(deserializer).map(Some)
}

impl From<RawSecurity> for Security {
    fn from(raw: RawSecurity) -> Self {
        let (deep_park, deep_park_source) = match raw.deep_park {
            Some(declared) => (declared, DeepParkSource::HostPolicy),
            None => (DeepPark::default(), DeepParkSource::Default),
        };
        Self {
            deep_park,
            deep_park_source,
            trust_remote_code: raw.trust_remote_code,
            credential_ref: raw.credential_ref,
            admin_credential_ref: raw.admin_credential_ref,
            extra_args: raw.extra_args,
            approved_options: raw.approved_options,
            approved_paths: raw.approved_paths,
            approved_env: raw.approved_env,
            installation_drift: raw.installation_drift,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogPolicy {
    pub max_file_bytes: i64,
    pub retained_files: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostPolicy {
    pub name: String,
    pub hardware_fingerprint: String,
    pub environment_fingerprint: String,
    /// The host's published NVIDIA device inventory digest
    /// (`runtime/sglang_device.collect_inventory()` schema
    /// `keystone-nvidia-inventory-v1`), stated at boot like the fingerprints.
    /// Optional: a host that has not published one launches with placement
    /// unasserted and fails closed at the native placement gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_inventory_digest: Option<String>,
    /// Absolute directory this host keeps model weights under. SPEC §7: a relative
    /// local model path is resolved against it. A published host document
    /// always states it: the roles fill `~/models` (or `KEYSTONE_MODELS_ROOT`,
    /// `--models-root`) before publishing (owner decision 2026-09-25).
    pub model_store: PathBuf,
    pub domains: BTreeMap<String, DomainPolicy>,
    pub devices: BTreeMap<String, DevicePolicy>,
    pub max_parked: u32,
    pub observation_ttl_ms: i64,
    pub device_sharing: Sharing,
    pub endpoint_port_range: PortRange,
    pub planner_max_states: u32,
    pub queue: QueuePolicy,
    /// ADR 0008: which remote model sources this host materializes, and the
    /// model store's ceiling for them. Encoded only when stated.
    #[serde(skip_serializing_if = "ModelSourcePolicy::is_default")]
    pub model_sources: ModelSourcePolicy,
    /// ADR 0014 amendment A19: how far one launch's measured parked charge
    /// may grow past its first measured park before its next park is a stop
    /// (`crate::parked_growth`). Encoded only when stated, so a host without
    /// it keeps every digest.
    #[serde(skip_serializing_if = "ParkedGrowthLimit::is_auto")]
    pub parked_growth_limit: ParkedGrowthLimit,
    /// ADR 0033 §9, §13: the host's `lmcache`, published so placement can
    /// refuse `lmcache: required` on a host that turned it off. Encoded only
    /// when `off`.
    #[serde(skip_serializing_if = "HostLmcache::is_auto")]
    pub lmcache: HostLmcache,
    /// ADR 0033 §10: the host's `retention`. Encoded only when `zero`.
    #[serde(skip_serializing_if = "Retention::is_standard")]
    pub retention: Retention,
}

/// Whether a domain's device memory and host memory are one physical pool.
///
/// On a unified-memory host such as a GB10, retaining a weight backup "in host RAM"
/// allocates from the same pool the device allocates from, so it frees nothing. Only
/// the operator registering the host knows this; it must not be inferred from a
/// domain's name or from which limits are set. SPEC §6.2's host-backed park is
/// meaningful only where this is `Distinct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainMemory {
    Unified,
    Distinct,
    /// ADR 0019: a discrete GPU's own memory. The domain names its device, and
    /// host RAM is a separate `distinct` system domain beside it.
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainPolicy {
    pub managed_limit: i64,
    pub free_reserve: i64,
    pub host_kv_limit: Option<i64>,
    pub parked_limit: Option<i64>,
    pub memory: DomainMemory,
    /// ADR 0019: the device whose memory this is. `Some` exactly when `memory` is
    /// `Device`; omitted from the encoding otherwise, so a unified or distinct
    /// domain encodes exactly as it did before device domains existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePolicy {
    pub domain: String,
    pub sharing: Sharing,
    /// The device's physical GPU UUID as the `keystone-nvidia-inventory-v1`
    /// collector observed it. Service-authorized placement evidence: the
    /// guarded launcher sets the engine child's `CUDA_VISIBLE_DEVICES` from
    /// it, and the native placement gate corroborates it against a freshly
    /// collected inventory. Optional: a host that publishes no inventory
    /// publishes no UUID, and placement then fails closed at the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_gpu_uuid: Option<String>,
    /// ADR 0033 §7 (amendment A12): the device's product name as the host's
    /// GPU inventory (its boot `nvidia-smi` sample) reports it, published
    /// by the host beside the UUID; the qualified LMCache parking table is
    /// keyed on it. Optional: a host that publishes none leaves the GPU
    /// unknown, which no row of the table matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
}
/// Discrete GPU design §7 (review decision): how an engine child's CUDA
/// namespace is narrowed to the one GPU its launch selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CudaNamespace {
    /// `CUDA_VISIBLE_DEVICES` set to the physical UUID the host published.
    Uuid(String),
    /// `CUDA_DEVICE_ORDER=PCI_BUS_ID` and `CUDA_VISIBLE_DEVICES` set to the
    /// driver index the host published the GPU under (`gpuN`). `nvidia-smi`
    /// numbers GPUs in PCI bus order; CUDA's default order is fastest first,
    /// so without the order variable the index could name another GPU.
    PciIndex(u32),
}

impl CudaNamespace {
    /// The variables that narrow the engine child to this GPU.
    pub fn environment(&self) -> Vec<(&'static str, String)> {
        match self {
            CudaNamespace::Uuid(uuid) => vec![("CUDA_VISIBLE_DEVICES", uuid.clone())],
            CudaNamespace::PciIndex(index) => vec![
                ("CUDA_DEVICE_ORDER", "PCI_BUS_ID".into()),
                ("CUDA_VISIBLE_DEVICES", index.to_string()),
            ],
        }
    }
}

/// A launch that must be pinned to one GPU names no GPU it can pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the selected GPU has neither a published UUID nor a gpuN index to pin the engine to")]
pub struct UnpinnableDevice;

/// SPEC §§6.2, 9.1 / ADR 0010: model families whose parked wake the engine
/// cannot complete, matched on the checkpoint's `config.json` `model_type`,
/// else its `architectures` (as parser defaults match a family). Each entry
/// names the engine versions it was observed on; delete the entry to lift it
/// once a live park-and-wake on a fixed engine answers correctly.
pub struct DeepWakeBrokenFamily {
    pub engine: Engine,
    pub model_types: &'static [&'static str],
    pub architectures: &'static [&'static str],
    /// The engine versions the broken wake was observed on (documentation).
    pub observed_on: &'static str,
}

/// The families [`EffectiveDeployment::deep_wake_refusal`] refuses to park.
///
/// gpt-oss (recipe catalog, host B, 2026-10-07): on vLLM 0.30.0 the wake's
/// weight reload logs `OAIAttention: Failed to load weights` for each of the
/// 24 attention layers, the woken engine still answers Keystone's readiness
/// probe, and a request then decodes garbage to the context limit (answered
/// `engine_error` after 778 s; `Harmony parser ended in a non-terminal
/// state`). On SGLang 0.5.21 `update_weights_from_disk` raises `TypeError:
/// default_weight_loader() got an unexpected keyword argument 'weight_name'`.
/// Rechecked on vLLM 0.31.0 (host A, 2026-10-16, vLLM alone): the same 24
/// warnings after `/sleep?level=2`, `/wake_up` and `reload_weights`, then the
/// engine failed on its first request.
///
/// Nemotron 3.5 Super VL (`nemotron_h_omni`; recipe catalog, host A,
/// 2026-10-16): on vLLM 0.31.0 every deep park's wake failed Keystone's wake
/// canary (`wake_mismatch`), with and without a drafter. vLLM alone, with no
/// Keystone, reproduces it: after `/sleep?level=2`, `/wake_up` and
/// `reload_weights` the same greedy prompt that answered in prose before the
/// sleep repeats `</think>` to the token limit.
pub const DEEP_WAKE_BROKEN_FAMILIES: &[DeepWakeBrokenFamily] = &[
    DeepWakeBrokenFamily {
        engine: Engine::Vllm,
        model_types: &["gpt_oss"],
        architectures: &["GptOssForCausalLM"],
        observed_on: "vLLM 0.30.0 and 0.31.0",
    },
    DeepWakeBrokenFamily {
        engine: Engine::Sglang,
        model_types: &["gpt_oss"],
        architectures: &["GptOssForCausalLM"],
        observed_on: "SGLang 0.5.21",
    },
    DeepWakeBrokenFamily {
        engine: Engine::Vllm,
        model_types: &["nemotron_h_omni"],
        architectures: &["NemotronH_Omni_Reasoning_V3"],
        observed_on: "vLLM 0.31.0",
    },
];

/// Whether a parked wake of the checkpoint `config` describes is known broken
/// on `engine` ([`DEEP_WAKE_BROKEN_FAMILIES`]).
pub fn deep_wake_broken(engine: Engine, config: &serde_json::Value) -> bool {
    let model_type = config.get("model_type").and_then(serde_json::Value::as_str);
    let architectures: Vec<&str> = config
        .get("architectures")
        .and_then(serde_json::Value::as_array)
        .map(|names| names.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    DEEP_WAKE_BROKEN_FAMILIES
        .iter()
        .filter(|family| family.engine == engine)
        .any(|family| match model_type {
            Some(model_type) => family.model_types.contains(&model_type),
            None => architectures
                .iter()
                .any(|name| family.architectures.contains(name)),
        })
}

// SPEC §§6.2, 9.1 / ADR 0014 A26: looped-model parking is unmeasured.
// Match checkpoint identity, never a filename or a served alias.
fn inkling_loop_config(config: &serde_json::Value) -> bool {
    match config.get("model_type").and_then(serde_json::Value::as_str) {
        Some(kind) => matches!(kind, "inkling2_loop" | "inkling2_loop_text"),
        None => config
            .get("architectures")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|names| {
                names.iter().any(|name| {
                    matches!(
                        name.as_str(),
                        Some("Inkling2LoopForConditionalGeneration" | "Inkling2LoopForCausalLM")
                    )
                })
            }),
    }
}

const INKLING_LOOP_RESIDENCY: &str = "capability_missing:deep_park: Inkling2 loop checkpoints \
    require residency: restart_only until park and wake have been measured";

impl EffectiveDeployment {
    /// The directory this deployment's checkpoint must be inside: the host's
    /// model store for a local source, its sources store for a remote one
    /// (ADR 0008; owner decision 2026-09-25 gives downloads a store of their
    /// own). Whoever opens the checkpoint checks containment against it.
    pub fn checkpoint_store(&self) -> &Path {
        match self.model.source {
            ModelSource::Local { .. } => &self.host.model_store,
            _ => self.host.model_sources.root(&self.host.model_store),
        }
    }

    /// SPEC §§6.2, 9.1 / ADR 0010: a residency tier the engine cannot honor
    /// fails closed. The launch-time probe inspects installation shapes only
    /// and cannot see a wake that breaks on one kind of checkpoint, so these
    /// are rules on the deployment and its checkpoint, not probe results:
    ///
    /// - Every SGLang deep wake reloads weights from disk, and SGLang 0.5.20
    ///   and 0.5.21 cannot reload modelopt-quantized (NVFP4) weights: the
    ///   reload raises `AttributeError: 'Parameter' object has no attribute
    ///   'weight_loader'` (live, host A, 2026-09-24 and 2026-10-06). Keyed on
    ///   the declared quantization method. vLLM is not affected.
    /// - A checkpoint of a model family in [`DEEP_WAKE_BROKEN_FAMILIES`] for
    ///   the launch's engine (gpt-oss on vLLM 0.30.0 and SGLang 0.5.21,
    ///   recipe catalog, host B, 2026-10-07; Nemotron 3.5 Super VL on vLLM
    ///   0.31.0, host A, 2026-10-16). Keyed on the checkpoint's
    ///   `config.json`, read where this machine sees the checkpoint.
    ///
    /// Lift a rule once a probe or a live run proves the wake works on the
    /// installed engine. The engine version is not part of the effective
    /// deployment, so the rules hold for every version of the engine.
    ///
    /// Both parking tiers are refused: a `host_backed` wake of these
    /// checkpoints is unproven, so it fails closed too. ADR 0014 amendment
    /// A17: an SGLang launch whose park keeps the weights resident reloads
    /// nothing from disk, so neither rule applies to it.
    ///
    /// One decision for every host that runs the launch: a host agent and
    /// standalone's embedded host both refuse its launch, Park and Restore
    /// with this closed reason (ADR 0008), before any effect. A machine that
    /// does not see the checkpoint (a server whose host holds it) cannot read
    /// its family; the host that launches it refuses it.
    pub fn deep_wake_refusal(&self) -> Option<&'static str> {
        Self::deep_wake_refusal_for(
            self.residency,
            self.profile.engine,
            self.model.resolved_path.as_deref(),
            self.engine_config.common().quantization.as_deref(),
            matches!(&self.engine_config, keystone_domain::launch::LaunchSettings::Sglang(settings)
                if settings.weight_restore == "resident"),
        )
    }

    fn deep_wake_refusal_for(
        residency: Residency,
        engine: Engine,
        model_path: Option<&str>,
        quantization: Option<&str>,
        resident: bool,
    ) -> Option<&'static str> {
        if !residency.parks() {
            return None;
        }
        let config =
            model_path.and_then(|root| crate::context_fit::read_model_config(Path::new(root)).ok());
        // A26: resident weights do not qualify the looped state for parking.
        if config.as_ref().is_some_and(inkling_loop_config) {
            return Some(INKLING_LOOP_RESIDENCY);
        }
        if resident {
            return None;
        }
        let modelopt = engine == Engine::Sglang
            && quantization
                .map(str::to_ascii_lowercase)
                .is_some_and(|method| method.starts_with("modelopt") || method == "nvfp4");
        let broken_family = config
            .as_ref()
            .is_some_and(|config| deep_wake_broken(engine, config));
        (modelopt || broken_family).then_some("capability_missing:deep_park")
    }

    /// Discrete GPU design §7 (review decision): the namespace a launch's
    /// engine child is narrowed to. Where there is a choice of GPU (several
    /// devices) or the GPU is a discrete device domain, the selected GPU is
    /// always pinned: by the physical UUID the host published, else by its
    /// `gpuN` index in PCI bus order. A launch is never handed every GPU, so
    /// with several devices one it cannot name is [`UnpinnableDevice`].
    /// `Ok(None)` keeps the agent's own namespace: a one-device unified host
    /// (a GB10), or a lone discrete GPU with no name to pin.
    pub fn cuda_namespace(&self) -> Result<Option<CudaNamespace>, UnpinnableDevice> {
        let several = self.host.devices.len() > 1;
        let unpinned = || {
            if several {
                Err(UnpinnableDevice)
            } else {
                Ok(None)
            }
        };
        let [claim] = self.selected_devices.as_slice() else {
            return unpinned();
        };
        let Some(device) = self.host.devices.get(&claim.id) else {
            return unpinned();
        };
        let discrete = self
            .host
            .domains
            .get(&device.domain)
            .is_some_and(|domain| domain.memory == DomainMemory::Device);
        if !several && !discrete {
            return Ok(None);
        }
        if let Some(uuid) = &device.physical_gpu_uuid {
            return Ok(Some(CudaNamespace::Uuid(uuid.clone())));
        }
        match gpu_index(&claim.id) {
            Some(index) => Ok(Some(CudaNamespace::PciIndex(index))),
            None => unpinned(),
        }
    }

    /// Discrete GPU design §6 (ADR 0019): the device domain this deployment's
    /// Ready footprint charges, as the driver index of the GPU the domain names
    /// (`gpuN`) and the bytes the Ready phase holds there. `None` on a unified
    /// or host-only footprint. A device domain whose device is not a `gpuN` id
    /// has no index (`Some((None, bytes))`): no sample can name it.
    pub fn ready_device_allocation(&self) -> Option<(Option<u32>, i64)> {
        self.resources
            .ready
            .allocations
            .iter()
            .find_map(|allocation| {
                let domain = self.host.domains.get(&allocation.domain)?;
                (domain.memory == DomainMemory::Device).then(|| {
                    (
                        domain.device.as_deref().and_then(gpu_index),
                        allocation.bytes,
                    )
                })
            })
    }

    /// Discrete GPU design §6: state the observed total of the card a launch on
    /// a device domain runs on, in this launch's own copy of the settings.
    /// `totals` maps a driver index to the card's total bytes (a GPU sample).
    /// A deployment that charges no device domain is left unchanged; one whose
    /// card the sample does not report is [`DeviceTotalUnknown`]: sizing it
    /// against anything else would size the engine against the wrong memory.
    /// ADR 0035 §3: on several GPUs each rank sizes from one GPU; every card
    /// must be reported, and the smallest total is stated.
    pub fn with_device_total(
        mut self,
        totals: impl Fn(u32) -> Option<i64>,
    ) -> Result<Self, DeviceTotalUnknown> {
        // SPEC §8.2 / T52, ADR 0014 A25: unified shares carry the observed
        // domain total in the frozen share. Only discrete cards require an
        // independent per-card memory counter.
        if let Some(share) = self.engine_config.memory().share {
            for claim in self.selected_devices.iter().filter(|claim| {
                self.host
                    .devices
                    .get(&claim.id)
                    .and_then(|device| self.host.domains.get(&device.domain))
                    .is_none_or(|domain| domain.memory != DomainMemory::Unified)
            }) {
                let total = gpu_index(&claim.id)
                    .and_then(&totals)
                    .filter(|total| *total > 0 && *total <= share.total_bytes)
                    .ok_or(DeviceTotalUnknown::Unknown)?;
                // ADR 0014 A25 / T52: a card's actual capacity can be below
                // its policy ceiling. Check the declared peak against both.
                let memory = self.engine_config.memory();
                if let Some(peak) = memory.startup_bytes.filter(|peak| {
                    !self
                        .engine_config
                        .provenance()
                        .contains_key("memory.startup")
                        && *peak > total
                }) {
                    return Err(DeviceTotalUnknown::FixedShareStartupExceedsCapacity {
                        peak,
                        capacity: total,
                    });
                }
            }
        }
        let ranks = self.ready_device_allocations();
        let indices: Vec<Option<u32>> = if ranks.len() > 1 {
            ranks.into_iter().map(|(index, _)| index).collect()
        } else {
            match self.ready_device_allocation() {
                Some((index, _)) => vec![index],
                None => return Ok(self),
            }
        };
        let total = indices
            .into_iter()
            .map(|index| {
                index
                    .and_then(&totals)
                    .filter(|total| *total > 0)
                    .ok_or(DeviceTotalUnknown::Unknown)
            })
            .collect::<Result<Vec<i64>, _>>()?
            .into_iter()
            .min()
            .ok_or(DeviceTotalUnknown::Unknown)?;
        self.engine_config.memory_mut().device_total_bytes = Some(total);
        Ok(self)
    }
}

/// Discrete GPU design §6: a launch on a device domain whose card total was not
/// observed. The launch is refused rather than sized against host memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceTotalUnknown {
    #[error("the GPU memory total was not observed or exceeds the fixed-share admission ceiling")]
    Unknown,
    #[error("fixed_share_startup_exceeds_capacity: the declared {peak}-byte peak exceeds the card's {capacity}-byte capacity")]
    FixedShareStartupExceedsCapacity { peak: i64, capacity: i64 },
}

/// The driver index a `gpuN` device id names; `None` for any other id.
fn gpu_index(device_id: &str) -> Option<u32> {
    device_id
        .strip_prefix("gpu")
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuePolicy {
    pub max_pending_per_deployment: u32,
    pub max_pending_total: u32,
    pub max_buffered_bytes_total: i64,
    pub request_deadline_ms: i64,
    pub admission_window_ms: i64,
    /// SPEC §10: the idle bound between a relayed stream's backend events
    /// (`queue.stream_idle_timeout`). Omitted from the encoding at its default,
    /// so policies published before it existed keep their identity.
    #[serde(skip_serializing_if = "is_default_stream_idle")]
    pub stream_idle_ms: i64,
}

fn is_default_stream_idle(value: &i64) -> bool {
    *value == DEFAULT_STREAM_IDLE_MS
}

/// Explicit no-speculation intent; absence retains the engine's ordinary policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speculation {
    Off,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentInput {
    schema_version: u32,
    kind: String,
    name: String,
    #[serde(default)]
    speculation: Option<Speculation>,
    /// ADR 0030 §1: optional; `chat` when omitted.
    #[serde(default)]
    api: DeploymentApi,
    /// ADR 0033 §9: optional; `auto` when omitted.
    #[serde(default)]
    lmcache: LmcacheMode,
    /// ADR 0033 §6: optional; a whole number of GiB, at least 1 GiB.
    #[serde(default)]
    lmcache_pool: Option<String>,
    /// ADR 0033 §10: optional; `standard` when omitted.
    #[serde(default)]
    retention: Retention,
    model: RawModel,
    routes: Vec<String>,
    runtime_profile: String,
    /// Owner decision 2026-09-25: optional; the revision the host publishes
    /// (`deployment_defaults::for_host`).
    #[serde(default)]
    runtime_profile_revision: Option<u64>,
    recipe: String,
    /// Owner decision 2026-09-25: optional; chosen by host type and checkpoint
    /// (`deployment_defaults::default_residency`).
    #[serde(default)]
    residency: Option<Residency>,
    recovery: Recovery,
    /// Owner decision 2026-09-25: optional; the host's first GPU, or one per
    /// GPU on a discrete host (`deployment_defaults::for_host`).
    #[serde(default)]
    devices: Option<Vec<DeviceClaim>>,
    /// ADR 0014 §5: optional; derived from `engine_config.memory` when omitted.
    #[serde(default)]
    resources: Option<RawRecipe>,
    request_deadline: Option<String>,
    /// ADR 0014 amendment A1: optional; derived when omitted.
    #[serde(default)]
    timeouts: Option<timeouts::RawTimeouts>,
    #[serde(default)]
    engine_config: RawEngineConfig,
    /// ADR 0013 §2: instance count, placement constraints and the `host`
    /// shorthand are deployment-level and shared by every instance; they are
    /// validated by `instances::parse_instance_spec` and never enter the
    /// per-host recipe or its fingerprint.
    #[serde(default, rename = "instances")]
    _instances: Option<serde_json::Value>,
    #[serde(default, rename = "placement")]
    _placement: Option<serde_json::Value>,
    #[serde(default, rename = "host")]
    _host: Option<serde_json::Value>,
    /// ADR 0028 §2: parsed with the instance spec like `placement`.
    #[serde(default, rename = "topology")]
    _topology: Option<serde_json::Value>,
    /// SPEC §6.5 (ADR 0013 amendment 2026-09-23): `lifecycle.warm` is a
    /// deployment-level policy parsed with the instance spec; it never enters
    /// the per-host recipe or its fingerprint.
    #[serde(default, rename = "lifecycle")]
    _lifecycle: Option<serde_json::Value>,
}
/// A deployment's `model` block as written. SPEC §7 accepts two spellings: the
/// original `path`, and `source`, which can also name a remote origin. Exactly one
/// of them must be present, so a file cannot state a path and a source that differ.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    source: Option<ModelSource>,
    content_fingerprint: String,
    revision: String,
    /// ADR 0008 amendment 2026-10-08: the drafter's own source, in any
    /// spelling `source` accepts.
    #[serde(default)]
    draft: Option<ModelSource>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelStore {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecipe {
    cold: RawPhase,
    ready: RawPhase,
    parking: RawPhase,
    parked: RawPhase,
    wake: RawPhase,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhase {
    allocations: Vec<RawAllocation>,
    devices: Vec<DeviceClaim>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllocation {
    domain: String,
    bytes: String,
    host_kv_bytes: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostInput {
    schema_version: u32,
    kind: String,
    name: String,
    hardware_fingerprint: String,
    environment_fingerprint: String,
    #[serde(default)]
    device_inventory_digest: Option<String>,
    model_store: RawModelStore,
    /// ADR 0008: remote model sources are denied unless stated here.
    #[serde(default)]
    model_sources: Option<crate::model_source::RawModelSources>,
    /// ADR 0014 §7 (amendment of 2026-10-08): the host's checkpoint trust
    /// policy. Validated here; the host applies it to its own verifier at
    /// start (`model_settings::trusts_declared_digest`), so it never enters
    /// a resolved revision.
    #[serde(default)]
    #[allow(dead_code)]
    checkpoints: Option<crate::model_settings::RawCheckpoints>,
    /// ADR 0044: the host's installation job settings. Validated here; only
    /// the host's own job requests read them, never a resolved revision.
    #[serde(default)]
    #[allow(dead_code)]
    engine_install: Option<crate::install_settings::RawEngineInstall>,
    resource_policy: RawHostPolicy,
    runtime_profiles: BTreeMap<String, RawProfile>,
    /// ADR 0033 §9, §10: the host's `lmcache` and `retention`, published
    /// with the document (`remote_resources::local_host_document` keeps
    /// them); absent is `auto` and `standard`.
    #[serde(default)]
    lmcache: HostLmcache,
    #[serde(default)]
    retention: Retention,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHostPolicy {
    domains: BTreeMap<String, RawDomain>,
    devices: BTreeMap<String, DevicePolicy>,
    max_parked: Option<u32>,
    observation_ttl: Option<String>,
    device_sharing: Sharing,
    endpoint_port_range: PortRange,
    planner_max_states: Option<u32>,
    queue: Option<RawQueue>,
    /// ADR 0013 §2: placement labels, validated by
    /// `instances::host_labels`; they select hosts and change no resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    labels: Option<BTreeMap<String, String>>,
    /// ADR 0028 §3: the host's group policy, parsed by `groups_policy`. It is
    /// not part of the normalized policy, so a host without it keeps its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    groups: Option<serde_json::Value>,
    /// ADR 0014 amendment A19: `auto` (the default), `off`, a percentage of
    /// the first measured parked charge, or a size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked_growth_limit: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDomain {
    managed_limit: String,
    free_reserve: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_kv_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parked_limit: Option<String>,
    memory: DomainMemory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQueue {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_pending_per_deployment: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_pending_total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_buffered_bytes_total: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_deadline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission_window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream_idle_timeout: Option<String>,
}

/// Composes the `resource_policy` object of a host document's raw JSON shape from
/// normalized resource controls, by constructing the same `Raw*` structs that
/// `resolve_effective` parses rather than writing keys by hand. This is the one
/// writer of that shape: a required field added to `RawDomain`, `RawHostPolicy`, or
/// `RawQueue` breaks this struct literal at compile time instead of silently being
/// omitted at runtime by an independent hand-built JSON writer.
///
/// SPEC §6.2: a domain's memory topology is a declared hardware fact, required on
/// every domain, so it must round-trip through composition like the other required
/// fields.
pub fn compose_resource_policy(
    controls: &crate::resource_controls::ResourceControls,
    context: &crate::resource_controls::ResourceContext,
) -> serde_json::Value {
    let domains: BTreeMap<String, RawDomain> = controls
        .domains
        .iter()
        .map(|(id, d)| {
            (
                id.clone(),
                RawDomain {
                    managed_limit: format!("{}B", d.managed_limit),
                    free_reserve: format!("{}B", d.free_reserve),
                    host_kv_limit: d.host_kv_limit.map(|n| format!("{n}B")),
                    parked_limit: d.parked_limit.map(|n| format!("{n}B")),
                    memory: d.memory,
                    device: d.device.clone(),
                },
            )
        })
        .collect();
    let devices: BTreeMap<String, DevicePolicy> = context
        .device_domains
        .iter()
        .map(|(id, domain)| {
            let sharing = controls
                .device_sharing_overrides
                .get(id)
                .copied()
                .unwrap_or(controls.device_sharing);
            (
                id.clone(),
                DevicePolicy {
                    domain: domain.clone(),
                    sharing,
                    physical_gpu_uuid: None,
                    product_name: None,
                },
            )
        })
        .collect();
    let raw = RawHostPolicy {
        domains,
        devices,
        max_parked: Some(controls.max_parked),
        observation_ttl: Some(format!("{}ms", controls.observation_ttl_ms)),
        device_sharing: controls.device_sharing,
        endpoint_port_range: context.endpoint_port_range.clone(),
        planner_max_states: Some(controls.planner_max_states),
        queue: Some(RawQueue {
            max_pending_per_deployment: Some(controls.queue.max_pending_per_deployment),
            max_pending_total: Some(controls.queue.max_pending_total),
            max_buffered_bytes_total: Some(format!("{}B", controls.queue.max_buffered_bytes_total)),
            request_deadline: Some(format!("{}ms", controls.queue.request_deadline_ms)),
            admission_window: Some(format!("{}ms", controls.queue.admission_window_ms)),
            stream_idle_timeout: (controls.queue.stream_idle_ms != DEFAULT_STREAM_IDLE_MS)
                .then(|| format!("{}ms", controls.queue.stream_idle_ms)),
        }),
        labels: None,
        groups: None,
        parked_growth_limit: controls.parked_growth_limit.stated(),
    };
    serde_json::to_value(&raw).expect("Raw* composition types always encode to JSON")
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    engine: Engine,
    revision: u64,
    executable: String,
    build_fingerprint: String,
    #[serde(default)]
    install_receipt: Option<crate::registration::InstallReceipt>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    #[serde(default)]
    cuda_home: Option<String>,
    security: Security,
    log_policy: RawLogPolicy,
    /// ADR 0031 §1: the copied manifest and its digest, a custom engine's only.
    #[serde(default)]
    custom: Option<serde_json::Value>,
    /// ADR 0033 §1: the LMCache package `engine add` registered.
    #[serde(default)]
    lmcache: Option<LmcacheRegistration>,
    /// ADR 0039 §1: `native` for a TensorFold native release.
    #[serde(default)]
    line: TensorfoldLine,
    /// ADR 0039 §2, §7: the native registration's record.
    #[serde(default)]
    native: Option<NativeRegistration>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogPolicy {
    max_file_bytes: String,
    retained_files: u32,
}

const TENSORFOLD_NEEDS_RESOURCES: &str =
    "a TensorFold deployment states resources: TensorFold sizes \
    itself from free memory, and its Ready allocation is the cap it is launched with";

const SGLANG_SPECULATIVE_HOST_BACKED: &str =
    "capability_missing: SGLang cannot park a deployment with speculative decoding \
    (`--speculative-algorithm`) as host_backed: its wake restores the target's weights from \
    host RAM and the draft model has no copy there; use deep (the weights stay resident) or \
    restart_only";

/// ADR 0014 amendment A20: the memory charged for SGLang's file-backed table
/// assumes SGLang's default budget for the part of it held in memory.
const SGLANG_TABLE_BUDGET_SET: &str =
    "SGLANG_QWEN4_PLE_FILE_RSS_BUDGET_GB changes how much of the on-disk table SGLang keeps in \
    memory, and keystone charges memory for its default of 8 GiB; remove the variable, or drop \
    `--ple-offload-backend file` to keep the table in memory";

fn decode<T: for<'de> Deserialize<'de>>(
    value: &serde_json::Value,
    path: &str,
) -> Result<T, ConfigError> {
    let encoded =
        serde_json::to_vec(value).map_err(|_| invalid(path, "typed input could not be encoded"))?;
    let mut deserializer = serde_json::Deserializer::from_slice(&encoded);
    serde_path_to_error::deserialize(&mut deserializer).map_err(|e| {
        let detail = e.inner().to_string();
        let code = if detail.starts_with("missing field") {
            ConfigErrorCode::MissingRequired
        } else if detail.starts_with("unknown field") {
            ConfigErrorCode::UnknownField
        } else {
            ConfigErrorCode::UnsupportedCombination
        };
        let safe_detail = match code {
            ConfigErrorCode::MissingRequired => "required typed field is missing",
            ConfigErrorCode::UnknownField => "unknown typed field",
            _ => "wrong type or invalid typed value",
        };
        let mut nested = e.path().to_string();
        if matches!(
            code,
            ConfigErrorCode::MissingRequired | ConfigErrorCode::UnknownField
        ) {
            if let Some(field) = detail.split('`').nth(1).filter(|field| {
                !field.is_empty()
                    && field
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            }) {
                if !nested.ends_with(field) {
                    if !nested.is_empty() {
                        nested.push('.');
                    }
                    nested.push_str(field);
                }
            }
        }
        let error_path = if nested.is_empty() {
            path.to_owned()
        } else {
            format!("{path}.{nested}")
        };
        ConfigError::new(code, error_path, safe_detail)
    })
}

fn phase(raw: RawPhase) -> Result<PhaseFootprint, ConfigError> {
    Ok(PhaseFootprint {
        allocations: raw
            .allocations
            .into_iter()
            .map(|a| {
                Ok(Allocation {
                    domain: a.domain,
                    bytes: parse_bytes(&a.bytes)?,
                    host_kv_bytes: parse_bytes(&a.host_kv_bytes)?,
                })
            })
            .collect::<Result<_, ConfigError>>()?,
        devices: raw.devices,
    })
}

fn raw_recipe(raw: RawRecipe) -> Result<RecipeFootprints, ConfigError> {
    Ok(RecipeFootprints {
        cold: phase(raw.cold)?,
        ready: phase(raw.ready)?,
        parking: phase(raw.parking)?,
        parked: phase(raw.parked)?,
        wake: phase(raw.wake)?,
    })
}

/// Decode a host document, refusing moved fields with a pointer first.
fn decode_host(host: &serde_json::Value) -> Result<HostInput, ConfigError> {
    engine_config::refuse_moved_profile_fields(host)?;
    // ADR 0028 §3: a malformed groups block is refused with the host.
    crate::groups_policy::stated_groups(host)?;
    decode(host, "host")
}

/// ADR 0031 §2, §4, §10: a custom engine's deployment states its
/// `resources`, serves the API the manifest names, runs on one host without a
/// parking residency, and states the context its manifest renders.
fn check_custom_deployment(
    raw_profile: &RawProfile,
    d: &DeploymentInput,
    grouped: bool,
) -> Result<(), ConfigError> {
    let Some(block) = &raw_profile.custom else {
        // `normalize_profile` names the missing manifest.
        return Ok(());
    };
    let manifest = crate::custom::CustomProfile::from_value(block)
        .map_err(|e| e.at("runtime_profiles.custom"))?
        .manifest;
    if grouped {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "topology",
            "group_shape_unsupported:custom: a custom engine runs one process per instance \
             on one host; remove `topology` (several `instances` are allowed)",
        ));
    }
    if let Some(tier @ (Residency::Deep | Residency::HostBacked)) = d.residency {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            format!(
                "capability_missing:deep_park: a custom engine cannot park, so residency `{}` \
                 is refused; declare `restart_only` or leave it out",
                match tier {
                    Residency::Deep => "deep",
                    _ => "host_backed",
                }
            ),
        ));
    }
    if d.api != manifest.api {
        // ADR 0031 §2, ADR 0036 §1: the deployment's API is the one missing.
        return Err(invalid(
            "api",
            format!(
                "capability_missing:{}: this custom engine's manifest serves `api: {}`, and \
                 every deployment on it serves the same API",
                d.api.name(),
                manifest.api.name()
            ),
        ));
    }
    if d.resources.is_none() {
        return Err(ConfigError::new(
            ConfigErrorCode::MissingRequired,
            "resources",
            "a custom engine's deployment states resources: Keystone derives nothing for a \
             program it does not know, and the first start's measured peak shows what it used",
        ));
    }
    if manifest
        .placeholders()
        .contains(&crate::custom::Placeholder::ContextLength)
        && d.engine_config.context_length().is_none()
    {
        return Err(ConfigError::new(
            ConfigErrorCode::MissingRequired,
            "engine_config.context_length",
            "custom_placeholder_unset:context_length: the engine's manifest renders \
             `{context_length}`, so the deployment states engine_config.context_length",
        ));
    }
    // ADR 0031 §8: deployment operators cannot add arguments, so the served
    // name `{served_name}` renders may not read as an option.
    if crate::custom::is_invalid_value(&d.routes[0]) {
        return Err(invalid(
            "routes",
            "custom_value_invalid:served_name: a custom engine's served name (the first \
             route) may not start with `-` or hold a control character, so the engine can \
             never read it as an option",
        ));
    }
    Ok(())
}

/// ADR 0033 §6, §9, §10, §14, ADR 0034 §4: what a deployment's `lmcache`,
/// `lmcache_pool` and `retention` say by themselves. The pool, in bytes,
/// when stated: a whole number of GiB, at least 1 GiB, and never beside
/// `lmcache: off`; `auto` (the default) is `None`. `lmcache: required` beside
/// `retention: zero` is `retention_zero:lmcache`.
fn lmcache_declaration(
    lmcache: LmcacheMode,
    lmcache_pool: Option<&str>,
    retention: Retention,
) -> Result<Option<u64>, ConfigError> {
    let pool = lmcache_pool
        .map(crate::lmcache::parse_pool)
        .transpose()
        .map_err(|detail| invalid("lmcache_pool", detail))?
        .flatten();
    if pool.is_some() && lmcache == LmcacheMode::Off {
        return Err(invalid(
            "lmcache_pool",
            "lmcache_pool sizes the LMCache pool, and `lmcache: off` runs no LMCache; \
             remove one of them",
        ));
    }
    if lmcache == LmcacheMode::Required && retention == Retention::Zero {
        return Err(invalid(
            "lmcache",
            format!(
                "{}: `retention: zero` never starts LMCache, so `lmcache: required` cannot \
                 be met; remove one of them",
                crate::lmcache::LmcacheOffReason::RetentionZero.required_refusal()
            ),
        ));
    }
    Ok(pool)
}

/// ADR 0039 §4 (owner decision 2026-10-27, question 4), beside ADR 0033
/// §10's [`lmcache_declaration`]: under the deployment's `retention: zero` a
/// native TensorFold profile's host-fixed or extra arguments may name
/// neither a compaction option (`retention_zero:compaction`) nor one that
/// writes request state to disk (`retention_zero:engine_disk`): the option
/// the operator asked for is refused, never silently dropped. The Python
/// line has neither, and is unchanged.
fn native_retention_refusal(
    profile: &RawProfile,
    extra_args: &[String],
    retention: Retention,
) -> Result<(), ConfigError> {
    if profile.engine != Engine::Tensorfold
        || !profile.line.is_native()
        || retention != Retention::Zero
    {
        return Ok(());
    }
    for (args, path) in [
        (profile.args.as_slice(), "runtime_profiles.args"),
        (extra_args, "engine_config.extra_args"),
    ] {
        if let Some((code, option)) = crate::tensorfold_native::retention_zero_refusal(args) {
            return Err(invalid(
                path,
                crate::tensorfold_native::retention_zero_message(code, &option),
            ));
        }
    }
    Ok(())
}

/// ADR 0039 §6, §13: the native TensorFold line serves one GPU and no group,
/// so a `topology` is refused, naming the line and the fix, with the codes
/// groups (ADR 0028 §16) and several GPUs (ADR 0035 §13) already use.
fn native_topology_refusal(group: bool) -> ConfigError {
    invalid(
        "topology",
        if group {
            "group_shape_unsupported:tensorfold: the TensorFold native line has no multi-node \
             mode; remove `topology`, or run the group on a TensorFold 0.6 profile"
                .to_owned()
        } else {
            format!(
                "{}: the TensorFold native line runs one model on one GPU; remove `topology`",
                crate::topology::MULTI_GPU_UNSUPPORTED
            )
        },
    )
}

/// Whether `document`'s runtime profile on `host` is a native TensorFold one.
fn names_native_profile(document: &serde_json::Value, host: &serde_json::Value) -> bool {
    let Some(name) = document
        .get("runtime_profile")
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    decode_host(host).is_ok_and(|host| {
        host.runtime_profiles
            .get(name)
            .is_some_and(|profile| profile.engine == Engine::Tensorfold && profile.line.is_native())
    })
}

pub fn resolve_effective(
    deployment: &serde_json::Value,
    host: &serde_json::Value,
) -> Result<EffectiveDeployment, ConfigError> {
    resolve_effective_with_checkpoint(deployment, host, CheckpointFacts::default())
}

/// ADR 0014 §5, §7: resolve with what the checkpoint manifest says, so a memory
/// request the deployment omitted can be derived from the weights' size. Both
/// sides of a launch must resolve with the same facts to agree on the result.
///
/// ADR 0035 §1a: `topology: auto` resolves to the N this host's cards hold,
/// with the candidate table recorded; ADR 0035 §1: a refusal for device
/// memory or GPU count names what would fit this host.
pub fn resolve_effective_with_checkpoint(
    deployment: &serde_json::Value,
    host: &serde_json::Value,
    facts: CheckpointFacts,
) -> Result<EffectiveDeployment, ConfigError> {
    let mut document = deployment.clone();
    crate::deployment_defaults::expand(&mut document)?;
    let spec = crate::instances::parse_instance_spec(&document)?;
    if spec.local == Some(crate::topology::LocalTopology::Auto) {
        // ADR 0039 §13: `auto` would resolve the native line to one GPU
        // silently; a topology is refused there instead.
        if names_native_profile(&document, host) {
            return Err(native_topology_refusal(false));
        }
        return multi_gpu::resolve_auto(&document, host, facts);
    }
    resolve_with(deployment, host, facts, Limits::Enforce)
        .map_err(|error| multi_gpu::with_fit_hint(error, &document, host, facts))
}

/// One resolution of an explicit deployment (no `auto`); with
/// [`Limits::Ignore`] a charge above a device domain's managed limit is
/// derived rather than refused (the candidate table, ADR 0035 §1a).
fn resolve_with(
    deployment: &serde_json::Value,
    host: &serde_json::Value,
    facts: CheckpointFacts,
    limits: Limits,
) -> Result<EffectiveDeployment, ConfigError> {
    // Owner decision 2026-09-25 (ADR 0014 amendment): complete a minimal
    // document, first from itself, then from this host. A full document is
    // unchanged by both.
    let (completed, instance_spec) = {
        let mut document = deployment.clone();
        crate::deployment_defaults::expand(&mut document)?;
        // ADR 0013 §2–3: the declaration is validated as written; the host's
        // defaults fill a device only afterwards, and a group names none.
        let spec = crate::instances::parse_instance_spec(&document)?;
        (crate::deployment_defaults::for_host(&document, host)?, spec)
    };
    let deployment = &completed;
    // ADR 0035 §1: a world size above one without two or more named hosts
    // is one instance on N GPUs of this host.
    let local = match instance_spec.local {
        Some(crate::topology::LocalTopology::Fixed(topology)) => Some(topology),
        Some(crate::topology::LocalTopology::Auto) => {
            return Err(invalid(
                "topology",
                "`topology: auto` resolves through its candidate table",
            ))
        }
        None => None,
    };
    let ranks = local.map_or(1, |topology| topology.tensor_parallel);
    let mut d: DeploymentInput = decode(deployment, "deployment")?;
    let h: HostInput = decode_host(host)?;
    if d.schema_version != 1 || d.kind != "deployment" {
        return Err(invalid(
            "schema_version",
            "schema version 1 and deployment kind required",
        ));
    }
    if d.name.is_empty() {
        return Err(invalid("deployment.name", "must not be empty"));
    }
    let lmcache_pool_bytes =
        lmcache_declaration(d.lmcache, d.lmcache_pool.as_deref(), d.retention)?;
    if d.routes.is_empty()
        || d.routes.iter().any(String::is_empty)
        || d.routes.iter().collect::<BTreeSet<_>>().len() != d.routes.len()
    {
        return Err(invalid("routes", "must be nonempty and unique"));
    }
    let mut raw_profile = h
        .runtime_profiles
        .get(&d.runtime_profile)
        .ok_or_else(|| invalid("runtime_profile", "unknown runtime profile"))?
        .clone();
    d.engine_config
        .check_memory_share_engine(raw_profile.engine)?;
    // ADR 0039 §4, beside `lmcache_declaration` above: the deployment's
    // `retention: zero` refuses the native line's compaction and disk options.
    native_retention_refusal(&raw_profile, d.engine_config.extra_args(), d.retention)?;
    // ADR 0039 §6, §13: the native line runs no group and one GPU.
    let native = raw_profile.engine == Engine::Tensorfold && raw_profile.line.is_native();
    if native && (instance_spec.group.is_some() || local.is_some()) {
        return Err(native_topology_refusal(instance_spec.group.is_some()));
    }
    // ADR 0030 §1: only an installation that serves `/v1/systemone` takes a
    // decisions deployment; ADR 0036 §1: only one with an embeddings route
    // takes an embeddings deployment. Refused before anything else resolves.
    match d.api {
        DeploymentApi::Decisions => {
            crate::decisions::check_engine(raw_profile.engine, &raw_profile.build_fingerprint)?
        }
        DeploymentApi::Embeddings => crate::embeddings::check_engine(raw_profile.engine)?,
        DeploymentApi::Extractions => crate::extractions::check_engine(raw_profile.engine)?,
        DeploymentApi::Videos => crate::videos::check_engine(raw_profile.engine)?,
        DeploymentApi::Chat => {}
    }
    // ADR 0035 §1, §10: the engine's local multi-GPU mode, from its support
    // data, before anything else is resolved.
    let local_support = crate::group_support::local_support(raw_profile.engine.name());
    if let Some(topology) = local {
        let unsupported = |detail: String| invalid("topology", detail);
        // ADR 0035 owner decision 9: no pipeline parallel on one host.
        if topology.pipeline_parallel > 1 {
            return Err(unsupported(format!(
                "group_shape_unsupported:{}: pipeline_parallel above 1 on one host is not \
                 supported in this version; use tensor_parallel alone",
                raw_profile.engine.name()
            )));
        }
        let Some(support) = local_support else {
            let reason = format!(
                "the {} engine has no mode that runs one model on several GPUs of one host",
                raw_profile.engine.name()
            );
            return Err(unsupported(format!(
                "{}: {reason}; remove `topology`",
                crate::topology::MULTI_GPU_UNSUPPORTED,
            )));
        };
        if support
            .max_tensor_parallel
            .is_some_and(|max| topology.tensor_parallel > max)
        {
            return Err(unsupported(format!(
                "{}: the {} engine runs at most tensor_parallel: {} on one host",
                crate::topology::MULTI_GPU_UNSUPPORTED,
                raw_profile.engine.name(),
                support.max_tensor_parallel.unwrap_or_default()
            )));
        }
        // ADR 0035 §9: deep parking at N > 1 waits for the engine's live
        // row; a stated parking tier is refused until then.
        if let Some(tier @ (Residency::Deep | Residency::HostBacked)) = d.residency {
            if !support.deep_park {
                return Err(ConfigError::new(
                    ConfigErrorCode::UnsupportedCombination,
                    "residency",
                    format!(
                        "capability_missing:deep_park: the {} engine does not park on several \
                         GPUs of one host yet (residency `{}`); declare `residency: \
                         restart_only`",
                        raw_profile.engine.name(),
                        if tier == Residency::Deep {
                            "deep"
                        } else {
                            "host_backed"
                        }
                    ),
                ));
            }
        }
    }
    // ADR 0023 §4: TensorFold has no memory cap, so its reservation is the
    // operator's explicit statement.
    if raw_profile.engine == Engine::Tensorfold && d.resources.is_none() {
        return Err(ConfigError::new(
            ConfigErrorCode::MissingRequired,
            "resources",
            TENSORFOLD_NEEDS_RESOURCES,
        ));
    }
    // ADR 0031 §2, §4: what a custom engine's deployment may state, checked
    // against the manifest its profile carries before anything is resolved.
    if raw_profile.engine == Engine::Custom {
        check_custom_deployment(&raw_profile, &d, instance_spec.group.is_some())?;
    }
    // ADR 0029 §6: llama-server reads options and its configuration and
    // cache directories from these names; a deployment may not set them,
    // whatever the profile approves.
    if raw_profile.engine == Engine::Llamacpp {
        if let Some(reason) = crate::llamacpp::refused_env(d.engine_config.env().keys()) {
            return Err(invalid("engine_config.env", reason));
        }
    }
    // ADR 0039 §5: a native TensorFold deployment's env names neither what
    // the native line renders nor what it never carries.
    if native {
        if let Some(reason) =
            crate::engine_env::tensorfold_native_refused(d.engine_config.env().keys())
        {
            return Err(invalid("engine_config.env", reason));
        }
    }
    let host = core::normalize_host(h)?;
    let devices = d.devices.take().unwrap_or_default();
    // ADR 0035 §1: a unified host has one GPU domain; the N GPUs are N
    // identical discrete GPUs of this host, pinned or chosen.
    if let Some(topology) = local {
        multi_gpu::check_local_devices(topology.tensor_parallel, &devices, &host)?;
    }
    // Owner decision 2026-09-25: an undeclared residency follows the host
    // type and the checkpoint (`deployment_defaults::default_residency`); it
    // is named in the provenance so a re-resolution with the measured weights
    // chooses again (ADR 0014 §7).
    let residency_defaulted = d.residency.is_none();
    let engine_args: Vec<String> = raw_profile
        .args
        .iter()
        .chain(d.engine_config.extra_args())
        .cloned()
        .collect();
    // ADR 0008 drafter amendment / SPEC §8.1: a baseline is a guarantee,
    // never a last-option-wins override of an enabling argument.
    if d.speculation.is_some() {
        if d.model.draft.is_some() {
            return Err(invalid(
                "speculation",
                "`speculation: off` conflicts with `model.draft`",
            ));
        }
        crate::engine_policy::no_speculation_admitted(raw_profile.engine, &engine_args)
            .map_err(|detail| invalid("speculation", detail))?;
        // Both TensorFold lines can otherwise use checkpoint MTP automatically.
        if raw_profile.engine == Engine::Tensorfold
            && !crate::engine_policy::tensorfold_drafts(&engine_args)
                .map_err(|error| invalid("speculation", error.to_string()))?
                .drafts_off
        {
            raw_profile.args.push("--no-drafts".into());
        }
        if raw_profile.engine == Engine::Llamacpp
            && !engine_args.iter().any(|arg| {
                matches!(arg.as_str(), "--spec-type" | "--spec_type")
                    || arg.starts_with("--spec-type=")
                    || arg.starts_with("--spec_type=")
            })
        {
            raw_profile
                .args
                .extend(["--spec-type".into(), "none".into()]);
        }
    }
    // ADR 0014 amendments A15 and A17: SGLang parks a speculative deployment
    // with its weights resident, never through the host-RAM tier.
    let sglang_speculative = raw_profile.engine == Engine::Sglang
        && crate::engine_policy::sglang_speculative(&engine_args);
    if sglang_speculative && d.residency == Some(Residency::HostBacked) {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            SGLANG_SPECULATIVE_HOST_BACKED,
        ));
    }
    // ADR 0028 §5 (amendment of 2026-10-07): a group member whose phases
    // derive from `engine_config.memory` holds its share of the weights, not
    // the whole checkpoint, and every rule sized from the weights (margin,
    // request, startup peak, recurrent state, host copy, residency) applies
    // to that share as on a single host. Declared `resources` are the
    // member's as written, and the timeouts keep the whole checkpoint.
    // ADR 0035 §3: each GPU of an instance on N GPUs of one host is charged
    // one rank, its share by the same formula with `T = N`, `P = 1`.
    let member_of = instance_spec
        .group
        .as_ref()
        .map(|group| group.topology)
        .or(local.map(|topology| crate::topology::Topology {
            tensor_parallel: topology.tensor_parallel,
            pipeline_parallel: 1,
        }))
        .or(facts.member_of)
        .filter(|topology| topology.world_size() > 1 && d.resources.is_none());
    let overflow = || invalid("engine_config.memory", "memory arithmetic overflows");
    // ADR 0014 amendment A20 (owner decision 2026-10-09): an engine whose
    // arguments keep the checkpoint's tables on disk holds the rest of the
    // weights (a member: its share of them) and its cache of the tables. The
    // tables count against the models disk, which already holds the files.
    // Without the option, or without tables, nothing here changes.
    let table_cache =
        crate::engine_policy::disk_table_cache_bytes(raw_profile.engine, &engine_args);
    if table_cache.is_some()
        && raw_profile.engine == Engine::Sglang
        && [&raw_profile.env, d.engine_config.env()]
            .iter()
            .any(|env| env.contains_key(crate::engine_policy::SGLANG_TABLE_BUDGET_ENV))
    {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "engine_config.env",
            SGLANG_TABLE_BUDGET_SET,
        ));
    }
    let (tensor_parallel, pipeline_parallel) = member_of.map_or((1, 1), |topology| {
        (topology.tensor_parallel, topology.pipeline_parallel)
    });
    let mut disk_tables = None;
    // ADR 0029 §9: a llama.cpp launch loads the GGUF it renders (all its
    // shards), its projector and its draft model, not every weight file of
    // a checkpoint that may hold several quantizations: those bytes are its
    // weights, and the whole checkpoint stays what a plan names and a host
    // verifies.
    let gguf_sizing = match (raw_profile.engine, facts.weights_bytes, facts.gguf) {
        (Engine::Llamacpp, Some(whole), Some(gguf)) => Some(keystone_domain::gguf::GgufSizing {
            checkpoint_weights_bytes: whole,
            facts: gguf,
        }),
        _ => None,
    };
    let weights_bytes = match (facts.weights_bytes, table_cache, facts.disk_tables) {
        // ADR 0035 §3 + ADR 0014 amendment A20: llama.cpp's layer split puts a
        // share of the GGUF on each GPU; when `--lazy-mode on` keeps GGUF
        // PLE/Engram tables on disk, subtract those tables and charge back the
        // engine's per-table cache allowance while preserving the whole
        // checkpoint bytes in `disk_tables.checkpoint_weights_bytes`.
        (_, Some(cache), Some(tables)) if gguf_sizing.is_some() => {
            let sizing = gguf_sizing.expect("checked above");
            let (memory, cache_bytes) = keystone_domain::disk_tables::disk_table_weights_bytes(
                sizing.facts.weights_bytes,
                None,
                &tables,
                tensor_parallel,
                pipeline_parallel,
                cache,
            )
            .ok_or_else(overflow)?;
            disk_tables = Some(keystone_domain::disk_tables::DiskTables {
                checkpoint_weights_bytes: sizing.checkpoint_weights_bytes,
                tables,
                cache_bytes,
            });
            Some(memory)
        }
        // ADR 0035 §3: llama.cpp's layer split puts a share of the GGUF on
        // each GPU; its layout is not read, so the fallback allowance holds.
        _ if gguf_sizing.is_some() => gguf_sizing
            .map(|sizing| {
                keystone_domain::member_weights::member_weights_bytes(
                    sizing.facts.weights_bytes,
                    None,
                    tensor_parallel,
                    pipeline_parallel,
                )
                .ok_or_else(overflow)
            })
            .transpose()?,
        (Some(weights), Some(cache), Some(tables)) => {
            let (memory, cache_bytes) = keystone_domain::disk_tables::disk_table_weights_bytes(
                weights,
                facts.layout.as_ref(),
                &tables,
                tensor_parallel,
                pipeline_parallel,
                cache,
            )
            .ok_or_else(overflow)?;
            disk_tables = Some(keystone_domain::disk_tables::DiskTables {
                checkpoint_weights_bytes: weights,
                tables,
                cache_bytes,
            });
            Some(memory)
        }
        (weights, ..) => weights
            .map(|weights| {
                keystone_domain::member_weights::member_weights_bytes(
                    weights,
                    facts.layout.as_ref(),
                    tensor_parallel,
                    pipeline_parallel,
                )
                .ok_or_else(overflow)
            })
            .transpose()?,
    };
    let sizing = CheckpointFacts {
        weights_bytes,
        gguf: facts
            .gguf
            .filter(|_| raw_profile.engine == Engine::Llamacpp),
        ..facts
    };
    let device_sizing = core::derived_device_sizing(
        &devices,
        &host,
        multi_gpu::communication_allowance(ranks),
        limits,
    );
    let model = core::normalize_model(
        d.model,
        Some(&host.model_store),
        Some(host.model_sources.root(&host.model_store)),
    )?;
    let inkling_loop = model
        .resolved_path
        .as_deref()
        .and_then(|root| crate::context_fit::read_model_config(Path::new(root)).ok())
        .as_ref()
        .is_some_and(inkling_loop_config);
    // SPEC §§6.2, 9.1 / ADR 0014 A26: no parking tier is qualified yet.
    if inkling_loop
        && d.residency
            .is_some_and(|tier| tier != Residency::RestartOnly)
    {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            INKLING_LOOP_RESIDENCY,
        ));
    }
    // ADR 0036 §7.2: an embeddings deployment parks only where its engine's
    // support data says embeddings parking passed; a stated `deep` elsewhere
    // is refused.
    if d.api == DeploymentApi::Embeddings {
        crate::embeddings::check_residency(
            raw_profile.engine,
            d.residency,
            crate::embeddings::support(raw_profile.engine),
        )?;
    }
    let residency = d.residency.unwrap_or_else(|| {
        if inkling_loop {
            return Residency::RestartOnly;
        }
        // ADR 0030 §7: a decisions deployment restarts instead of parking.
        if d.api == DeploymentApi::Decisions {
            return Residency::RestartOnly;
        }
        // ADR 0041 §1: extraction deployments never park.
        if d.api == DeploymentApi::Extractions {
            return crate::extractions::default_residency();
        }
        // ADR 0053 §1: video deployments restart instead of parking.
        if d.api == DeploymentApi::Videos {
            return crate::videos::default_residency();
        }
        // ADR 0036 §7.2: an embeddings deployment that states no residency
        // parks `deep` on vLLM and SGLang (discrete hosts too) while its
        // engine's support data allows it, and restarts everywhere else.
        if d.api == DeploymentApi::Embeddings {
            return crate::embeddings::default_residency(
                crate::embeddings::support(raw_profile.engine),
                raw_profile.security.deep_park.is_enabled(),
            );
        }
        // ADR 0035 §9: on several GPUs an engine parks only once its live
        // row passes; until then a deployment stating no residency restarts.
        if ranks > 1 && !local_support.is_some_and(|support| support.deep_park) {
            return Residency::RestartOnly;
        }
        // A17: a speculative SGLang deployment never defaults to the host-RAM
        // tier, so it is sized as on a unified host (`deep`).
        let discrete = device_sizing
            .filter(|_| !sglang_speculative)
            .map(|_| (sizing.weights_bytes, core::system_parked_limit(&host)));
        // TensorFold, llama.cpp and custom engines default to restart_only.
        crate::deployment_defaults::default_residency(
            raw_profile.security.deep_park.is_enabled()
                && !matches!(
                    raw_profile.engine,
                    Engine::Tensorfold | Engine::Llamacpp | Engine::Custom
                ),
            discrete,
        )
    });
    // ADR 0028 §2: a group's shape and residency must fit the profile's engine.
    if let Some(group) = &instance_spec.group {
        let tier = match residency {
            Residency::RestartOnly => "restart_only",
            Residency::HostBacked => "host_backed",
            Residency::Deep => "deep",
        };
        crate::group_support::check_engine_shape(raw_profile.engine.name(), group, tier)?;
    }
    // Owner decision 2026-09-25: a deployment that states no memory (and no
    // resources) gets the default KV cache of the domain it runs in; its
    // request derives from the checkpoint's weights (ADR 0014 §5). ADR 0029
    // §9: llama.cpp's is derived from its GGUF header instead, since the
    // rendered context and slots fix the cache it allocates.
    let mut kv_defaulted = false;
    if d.resources.is_none()
        && !d.engine_config.states_memory()
        && raw_profile.engine != Engine::Llamacpp
    {
        let managed = match device_sizing {
            Some(sizing) => Some(sizing.managed_limit),
            None => core::single_domain(&devices, &host).map(|domain| domain.managed_limit),
        };
        if let Some(managed) = managed {
            d.engine_config
                .default_kv_cache(crate::deployment_defaults::default_kv_cache(managed));
            kv_defaulted = true;
        }
    }
    let profile = core::normalize_profile(
        &raw_profile,
        d.runtime_profile_revision.unwrap_or(raw_profile.revision),
        residency,
    )?;
    // ADR 0028 §2.1: the deployment's env resolves against its own profile.
    let approved_env = ApprovedEnv::parse(&profile.security.approved_env)
        .map_err(|e| invalid("runtime_profiles.security.approved_env", e.code()))?;
    // ADR 0031 §2: a custom engine's manifest env is the lowest layer.
    let engine_env = match &profile.custom {
        Some(custom) => crate::engine_env::resolve_engine_env_with_manifest(
            &custom.manifest.env,
            &profile.env,
            &approved_env,
            d.engine_config.env(),
        ),
        None => resolve_engine_env(&profile.env, &approved_env, d.engine_config.env()),
    }
    .map_err(|e| invalid("engine_config.env", e.code()))?;
    // ADR 0031 §8: the checkpoint directory `{model_dir}` renders comes from
    // the deployment's model, so it may not read as an option either.
    if profile.custom.is_some()
        && model
            .resolved_path
            .as_deref()
            .is_some_and(crate::custom::is_invalid_value)
    {
        return Err(invalid(
            "model",
            "custom_value_invalid:model_dir: a custom engine's checkpoint directory may not \
             start with `-` or hold a control character, so the engine can never read it as \
             an option",
        ));
    }
    // ADR 0008: a remote source resolves only on a host that opted in to it.
    host.model_sources.permits(&model.source)?;
    // ADR 0008 amendment 2026-10-08: and so does a remote drafter source.
    if let Some(draft) = &model.draft {
        host.model_sources
            .permits(&draft.source)
            .map_err(core::as_draft)?;
    }
    // ADR 0035 §1: N divides the attention heads (vLLM, SGLang), read from
    // the checkpoint where this machine sees it.
    multi_gpu::check_heads(
        profile.engine,
        ranks,
        model.resolved_path.as_deref().map(Path::new),
    )?;
    core::check_single_device(&devices, &host, ranks)?;
    let declared_resources = d.resources.map(raw_recipe).transpose()?;
    if let Some(resources) = &declared_resources {
        core::check_system_allocation(resources, &host)?;
    }
    // ADR 0014 §5: an explicit Ready phase states the memory request. On a
    // discrete host (review decision, discrete GPU design §6) that is the
    // device allocation alone: the request sizes the engine on the card (vLLM's
    // utilization, SGLang's static fraction), and the system allocation beside
    // it is the engine process's host RAM, which the card does not hold.
    let (declared_ready_total, declared_ready_combined, on_device) = match &declared_resources {
        Some(resources) => {
            let on_device = |domain: &str| {
                host.domains
                    .get(domain)
                    .is_some_and(|policy| policy.memory == DomainMemory::Device)
            };
            let on_host = |domain: &str| {
                host.domains
                    .get(domain)
                    .is_some_and(|policy| policy.memory == DomainMemory::Distinct)
            };
            let ready = &resources.ready.allocations;
            let discrete = ready.iter().any(|a| on_device(&a.domain));
            let total = ready
                .iter()
                .filter(|a| !discrete || on_device(&a.domain))
                .fold(0_i64, |total, a| total.saturating_add(a.bytes));
            let host_total = ready
                .iter()
                .filter(|a| on_host(&a.domain))
                .fold(0_i64, |sum, a| sum.saturating_add(a.bytes));
            let combined = (discrete && host_total > 0).then(|| total.saturating_add(host_total));
            (Some(total), combined, discrete)
        }
        None => (None, None, device_sizing.is_some()),
    };
    // ADR 0033 §9, §14: `lmcache: required` is refused here when the
    // deployment and its profile alone keep LMCache off; what the host
    // decides (its settings, its capabilities, the GPU) is placement's.
    let lmcache_inputs = crate::lmcache::PlanInputs {
        mode: d.lmcache,
        pool_bytes: lmcache_pool_bytes,
        retention: d.retention,
        api: d.api,
        topology: instance_spec.group.is_some(),
        // ADR 0035 §9, ADR 0034 §6: several GPUs keep LMCache off under
        // `auto` (`multi_gpu_unqualified`) and run it uncertified under
        // `required`, which is not refused for it.
        multi_gpu: ranks > 1,
        registration: profile.lmcache.as_ref(),
        kv_transfer_config_set: crate::engine_policy::kv_transfer_config_set(
            profile.engine,
            &engine_args,
        ),
        radix_cache_disabled: crate::engine_policy::radix_cache_disabled(
            profile.engine,
            &engine_args,
        ),
        ..crate::lmcache::PlanInputs::for_profile(
            profile.engine,
            &profile.build_fingerprint,
            residency,
        )
    };
    if let Some(code) =
        crate::lmcache::deployment_refusal(&lmcache_inputs, crate::lmcache::QUALIFIED_PARKING)
    {
        return Err(invalid("lmcache", code));
    }
    // SPEC §15.3: finish checks independent of sizing before reporting that
    // an offline fixed share needs a physical memory observation.
    let deadline_ceiling_ms = if raw_profile.engine == Engine::Tensorfold && !native {
        host.queue
            .request_deadline_ms
            .max(timeouts::TENSORFOLD_FIRST_BUILD_MS)
    } else {
        host.queue.request_deadline_ms
    };
    let request_deadline_ms = d
        .request_deadline
        .as_deref()
        .map(parse_duration_ms)
        .transpose()?
        .unwrap_or(deadline_ceiling_ms);
    core::validate_identity_intrinsic(&model, &d.recipe, &devices, request_deadline_ms)?;
    core::validate_device_policy(&devices, residency, &host)?;
    if request_deadline_ms > deadline_ceiling_ms {
        return Err(invalid(
            "request_deadline",
            "deployment deadline may only shorten host limit",
        ));
    }
    let timeouts = timeouts::resolve_timeouts(
        d.timeouts.as_ref(),
        request_deadline_ms,
        facts,
        raw_profile.engine,
        raw_profile.line,
        residency,
    )?;
    if instance_spec.group.is_some() {
        if let Some(reason) = EffectiveDeployment::deep_wake_refusal_for(
            residency,
            profile.engine,
            model.resolved_path.as_deref(),
            d.engine_config.quantization(),
            sglang_speculative && residency == Residency::Deep,
        ) {
            return Err(invalid("residency", reason));
        }
    }
    // New revisions and their first provisional measurement use the current
    // whole-model failure remedy. Measured revisions keep their accepted rules.
    let placement = if (!facts.accepted_revision || facts.provisional_measurement)
        && on_device
        && (declared_ready_total.is_some() || d.engine_config.states_memory())
    {
        crate::llamacpp::placement_reason(deployment, profile.engine, &profile.args, true)
            .map(|(reason, _)| reason)
    } else {
        None
    };
    let declared_ready_weight_budget = declared_ready_combined
        .filter(|_| crate::llamacpp::offloads_weights(deployment, profile.engine, &profile.args));
    let mut engine_config = engine_config::normalize_engine_config(
        d.engine_config,
        engine_config::EngineInputs {
            engine: profile.engine,
            api: d.api,
            line: profile.line,
            residency,
            security: &profile.security,
            profile_args: &profile.args,
            checkpoint_root: model.resolved_path.as_deref().map(Path::new),
            declared_ready_total,
            declared_ready_weight_budget,
            facts: sizing,
            device: match &declared_resources {
                Some(_) => None,
                None => device_sizing,
            },
            domain_limit: core::single_domain(&devices, &host).map(|domain| domain.managed_limit),
            domain_total: core::single_domain(&devices, &host).and_then(|domain| {
                // ADR 0014 A25 / T52: a policy budget is not physical capacity.
                // Unified shares use the fresh observation admission uses.
                if domain.memory == DomainMemory::Unified {
                    facts.unified_total_bytes
                } else {
                    domain.managed_limit.checked_add(domain.free_reserve)
                }
            }),
            observed_total_required: core::single_domain(&devices, &host)
                .is_some_and(|domain| domain.memory == DomainMemory::Unified),
            draft_declared: model.draft.is_some(),
            llamacpp_placement: placement.as_deref(),
        },
    )?;
    if let Some(topology) = member_of {
        let known = facts.weights_bytes.is_some();
        engine_config.memory_mut().member = Some(keystone_domain::member_weights::MemberWeights {
            tensor_parallel: topology.tensor_parallel,
            pipeline_parallel: topology.pipeline_parallel,
            checkpoint_weights_bytes: facts.weights_bytes,
            layout: facts.layout.filter(|_| known),
        });
    }
    engine_config.memory_mut().disk_tables = disk_tables;
    engine_config.memory_mut().gguf = gguf_sizing;
    {
        // T14: what keystone chose is named as its default, so a snapshot
        // re-resolution chooses it again rather than restating it.
        let provenance = engine_config.provenance_mut();
        if residency_defaulted {
            provenance.insert(
                "residency".into(),
                keystone_domain::launch::SettingSource::KeystoneDefault,
            );
        }
        if kv_defaulted {
            provenance.insert(
                "memory.kv_cache".into(),
                keystone_domain::launch::SettingSource::KeystoneDefault,
            );
        }
    }
    // ADR 0035 §1, §3: the tensor-parallel size of an instance on several
    // GPUs of one host, with the communication allowance when derived.
    let topology = (ranks > 1).then(|| LocalTopologyRecord {
        tensor_parallel: ranks,
        communication_bytes: declared_resources
            .is_none()
            .then(|| multi_gpu::communication_allowance(ranks)),
        auto: None,
    });
    let resources = match declared_resources {
        Some(resources) => resources,
        None => {
            // Re-review parity rule: the engine's CUDA context and graphs are
            // charged on every host shape; a revision frozen before the charge
            // re-derives without it.
            let overhead = if facts.legacy_overhead {
                0
            } else {
                ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES
            };
            let mut derived = engine_config::derive_resources(
                engine_config.memory().request_bytes,
                engine_config.memory().startup_bytes,
                residency,
                &devices,
                &host,
                sizing.weights_bytes,
                engine_config::Overheads {
                    device: overhead,
                    communication: multi_gpu::communication_allowance(ranks),
                },
                limits,
                placement.as_deref(),
            )?;
            // ADR 0019 amendment 2026-11-30 / T54: only a changed cold
            // host charge records the new derivation. mmap GGUF and ordinary
            // declared peaks keep their fingerprints; snapshots remain exact.
            if !facts.legacy_discrete_host_startup
                && (engine_config.provenance().contains_key("memory.startup")
                    || engine_config.memory().share.is_some())
            {
                if let Some(system) = derived.cold.allocations.iter_mut().find(|a| {
                    host.domains
                        .get(&a.domain)
                        .is_some_and(|d| d.memory == DomainMemory::Distinct)
                }) {
                    if let Some(estimate) = startup::host_estimate(
                        &engine_config,
                        &profile.args,
                        ranks,
                        system.bytes,
                        engine_config.memory().checkpoint_weights_bytes(),
                    )? {
                        if estimate > system.bytes {
                            system.bytes = estimate;
                            engine_config.provenance_mut().insert(
                                "memory.startup_host".into(),
                                keystone_domain::launch::SettingSource::Derived,
                            );
                        }
                    }
                }
            }
            if !facts.legacy_overhead {
                engine_config.memory_mut().overhead_bytes = Some(overhead);
            }
            engine_config.provenance_mut().insert(
                "resources".into(),
                keystone_domain::launch::SettingSource::Derived,
            );
            derived
        }
    };
    let recipe = core::NormalizedRecipe {
        api: d.api,
        speculation: d.speculation,
        lmcache: d.lmcache,
        lmcache_pool_bytes,
        retention: d.retention,
        model,
        recipe: d.recipe,
        residency,
        recovery: d.recovery,
        devices,
        resources,
        request_deadline_ms,
    };
    core::validate_recipe_resources(&recipe, &host)?;
    if !facts.accepted_revision {
        core::validate_device_coverage(&recipe.resources)?;
    }
    let recipe_fingerprint =
        core::recipe_fingerprint(&recipe, &profile, &engine_config, &engine_env, &host)?;
    Ok(EffectiveDeployment {
        schema_version: 1,
        name: d.name,
        speculation: d.speculation,
        api: recipe.api,
        lmcache: recipe.lmcache,
        lmcache_pool_bytes: recipe.lmcache_pool_bytes,
        retention: recipe.retention,
        model: recipe.model,
        routes: d.routes,
        recipe: recipe.recipe,
        residency: recipe.residency,
        recovery: recipe.recovery,
        selected_devices: recipe.devices,
        topology,
        resources: recipe.resources,
        request_deadline_ms: recipe.request_deadline_ms,
        timeouts,
        engine_config,
        profile: RuntimeProfile {
            engine: profile.engine,
            revision: profile.revision,
            executable: profile.executable,
            build_fingerprint: profile.build_fingerprint,
            install_receipt: profile.install_receipt,
            args: profile.args,
            env: profile.env,
            cuda_home: profile.cuda_home,
            security: profile.security,
            log_policy: profile.log_policy,
            custom: profile.custom,
            lmcache: profile.lmcache,
            line: profile.line,
            native: profile.native,
        },
        engine_env,
        host,
        recipe_fingerprint,
    })
}

/// ADR 0018: one runtime profile checked with the rules deployment resolution
/// applies (`core::normalize_profile`), before `keystone engine add` writes it. A
/// parking residency is checked too when the profile allows deep parking, so a
/// sleep-mode-reserved argument is refused now rather than at the first
/// deployment (T14, T21).
pub fn check_runtime_profile(profile: &serde_json::Value) -> Result<(), ConfigError> {
    let raw: RawProfile = decode(profile, "runtime_profiles")?;
    core::normalize_profile(&raw, raw.revision, Residency::RestartOnly)?;
    if raw.security.deep_park.is_enabled() {
        core::normalize_profile(&raw, raw.revision, Residency::Deep)?;
    }
    Ok(())
}

/// SPEC §§4.2, 8.1, 12: validate a host document's runtime profiles with the
/// same typed decoding that `normalize_host_policy` applies, whether or not a
/// `resource_policy` is present.
pub fn validate_host_runtime_profiles(host: &serde_json::Value) -> Result<(), ConfigError> {
    engine_config::refuse_moved_profile_fields(host)?;
    let Some(profiles) = host.get("runtime_profiles") else {
        return Ok(());
    };
    let _: BTreeMap<String, RawProfile> = decode(profiles, "host.runtime_profiles")?;
    Ok(())
}

/// SPEC §7: normalize a declared host policy without selecting or launching a model.
pub fn normalize_host_policy(host: &serde_json::Value) -> Result<HostPolicy, ConfigError> {
    core::normalize_host(decode_host(host)?)
}

/// Check a standalone host's stated queue before initializing role state.
pub(crate) fn normalize_queue(value: &serde_json::Value) -> Result<QueuePolicy, ConfigError> {
    let queue = core::normalize_queue(Some(decode(value, "resource_policy.queue")?))?;
    crate::resource_controls::validate_queue(&queue)?;
    Ok(queue)
}

/// Validate a host document's stated queue before role state is initialized.
/// Unrelated host fields and machine-derived defaults are not needed.
pub fn validate_host_queue(document: &serde_json::Value) -> Result<(), ConfigError> {
    if let Some(queue) = document
        .get("resource_policy")
        .and_then(|policy| policy.get("queue"))
    {
        normalize_queue(queue)?;
    }
    Ok(())
}

pub fn binding_fingerprint(
    endpoint: &str,
    served_name: &str,
    credential_ref: &str,
    incarnation: &str,
) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&(endpoint, served_name, credential_ref, incarnation))
            .expect("tuple serialization cannot fail"),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagedCeiling {
    pub observed_capacity_bytes: i64,
    pub protected_headroom_bytes: i64,
    pub managed_limit_bytes: i64,
    pub provenance: String,
}

pub fn derive_default_managed_ceiling(
    observed_capacity_bytes: Option<i64>,
) -> Result<Option<ManagedCeiling>, ConfigError> {
    let Some(capacity) = observed_capacity_bytes else {
        return Ok(None);
    };
    if capacity <= 0 {
        return Err(invalid("observed_capacity_bytes", "must be positive"));
    }
    let fifth = capacity
        .checked_add(4)
        .ok_or_else(|| invalid("observed_capacity_bytes", "overflow"))?
        / 5;
    let headroom = fifth.max(16_i64 << 30);
    let managed = capacity.checked_sub(headroom).ok_or_else(|| {
        invalid(
            "observed_capacity_bytes",
            "capacity below protected headroom",
        )
    })?;
    if managed <= 0 {
        return Err(invalid(
            "observed_capacity_bytes",
            "capacity below protected headroom",
        ));
    }
    Ok(Some(ManagedCeiling {
        observed_capacity_bytes: capacity,
        protected_headroom_bytes: headroom,
        managed_limit_bytes: managed,
        provenance: "observed capacity minus max(16GiB, ceil(capacity/5))".into(),
    }))
}
