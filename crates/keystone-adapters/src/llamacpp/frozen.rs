//! ADR 0029 §5, §6, §9: the one llama.cpp launch builder the host agent and
//! the embedded coordinator both use (SPEC §3: the paths cannot drift). It
//! reads the checkpoint where it is, so the GGUF and the projector are picked
//! and the path options' symlinks resolved on the machine that launches.
use std::path::{Path, PathBuf};

use keystone_config::checkpoint_layout::{
    pick_draft_gguf_confined, pick_gguf_with_ple, ple_file as resolve_ple_file, projector_file,
};
use keystone_config::effective::EffectiveDeployment;
use keystone_config::engine_policy::{parse_options, sensitivity, Engine, Sensitivity};
use keystone_config::llamacpp::{path_values, DEFAULT_CACHE_TYPE};
use keystone_domain::launch::LaunchSettings;

use super::args::PlanInputLlamacpp;

/// ADR 0029 §6: the private directories `XDG_CONFIG_HOME` and `LLAMA_CACHE`
/// point at (`<state>/engines/llamacpp/{config,cache}`, created by the host's
/// engine cache).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamacppDirs {
    pub config: PathBuf,
    pub cache: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum LlamacppPlanError {
    #[error("the frozen profile declares llama.cpp but carries another family's launch settings")]
    OtherFamily,
    #[error("the deployment serves no route")]
    NoRoute,
    #[error("{0}")]
    Unresolved(String),
    #[error("a llama.cpp deployment states context_length")]
    NoContext,
    /// ADR 0029 §9: the checkpoint holds no GGUF to render, several without
    /// `gguf_file`, or not the file the deployment names.
    #[error("{0}")]
    Checkpoint(String),
    #[error("the selected GPU cannot be pinned")]
    UnpinnableDevice,
    /// ADR 0014 §8, ADR 0029 §8: a path option's value resolves outside the
    /// approved paths through a symlink (the launch-time half of the check).
    #[error("{0} names a path outside the approved paths")]
    PathNotApproved(String),
    /// ADR 0035 §4: a launch on several GPUs whose per-GPU grants do not
    /// give one positive share per GPU.
    #[error(
        "the launch on several GPUs has no device grant on each of them to split the layers by"
    )]
    NoSplit,
}

pub fn plan_from_effective(
    effective: &EffectiveDeployment,
    port: u16,
    engine_log: String,
    dirs: &LlamacppDirs,
) -> Result<PlanInputLlamacpp, LlamacppPlanError> {
    let profile = &effective.profile;
    let LaunchSettings::Llamacpp(settings) = &effective.engine_config else {
        return Err(LlamacppPlanError::OtherFamily);
    };
    let served_model_name = effective
        .routes
        .first()
        .cloned()
        .ok_or(LlamacppPlanError::NoRoute)?;
    let checkpoint = PathBuf::from(
        effective
            .model
            .require_resolved_path()
            .map_err(|error| LlamacppPlanError::Unresolved(error.to_string()))?,
    );
    // ADR 0029 §9: one GGUF model, or the one `gguf_file` names, inside the
    // checkpoint; the projector and external PLE shard likewise.
    let gguf = pick_gguf_with_ple(
        &checkpoint,
        settings.gguf_file.as_deref(),
        settings.ple_file.as_deref(),
    )
    .map_err(LlamacppPlanError::Checkpoint)?;
    let mmproj_file = settings
        .mmproj_file
        .as_deref()
        .map(|file| projector_file(&checkpoint, file))
        .transpose()
        .map_err(LlamacppPlanError::Checkpoint)?
        .map(|relative| display(&checkpoint.join(relative)));
    let ple_file = settings
        .ple_file
        .as_deref()
        .map(|file| resolve_ple_file(&checkpoint, file))
        .transpose()
        .map_err(LlamacppPlanError::Checkpoint)?
        .map(|relative| display(&checkpoint.join(relative)));
    let draft_model_file = effective
        .model
        .draft
        .as_ref()
        .map(|draft| {
            let draft_dir = PathBuf::from(draft.resolved_path.as_deref().ok_or_else(|| {
                LlamacppPlanError::Unresolved("the drafter resolves to no directory".into())
            })?);
            let draft_gguf = pick_draft_gguf_confined(
                draft.store(&effective.host),
                &draft_dir,
                matches!(
                    draft.source,
                    keystone_config::model_source::ModelSource::Local { .. }
                ),
                settings.draft_gguf_file.as_deref(),
            )
            .map_err(LlamacppPlanError::Checkpoint)?;
            Ok::<_, LlamacppPlanError>(display(&draft_dir.join(draft_gguf.file)))
        })
        .transpose()?;
    // ADR 0014 §8, ADR 0029 §8: every path a path option among the extras
    // names (the draft model included) must still lie inside an approved
    // path once symlinks resolve.
    let approved: Vec<PathBuf> = profile
        .security
        .approved_paths
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    let options = parse_options(&settings.extra_args)
        .map_err(|error| LlamacppPlanError::Unresolved(error.to_string()))?;
    for option in options {
        if let Some(Sensitivity::Path { .. }) = sensitivity(Engine::Llamacpp, &option.name) {
            let value = option.value.unwrap_or_default();
            let inside = path_values(&option.name, &value).is_some_and(|paths| {
                paths.iter().all(|path| {
                    std::fs::canonicalize(path)
                        .is_ok_and(|real| approved.iter().any(|root| real.starts_with(root)))
                })
            });
            if !inside {
                return Err(LlamacppPlanError::PathNotApproved(option.name));
            }
        }
    }
    Ok(PlanInputLlamacpp {
        engine_bin: profile.executable.clone(),
        engine_path_extra: Path::new(&profile.executable)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(display),
        cuda_home: profile.cuda_home.clone(),
        build_env: effective.engine_env.values(),
        model_file: display(&checkpoint.join(gguf.file)),
        mmproj_file,
        ple_file,
        draft_model_file,
        served_model_name,
        port,
        context_length: settings
            .common
            .context_length
            .ok_or(LlamacppPlanError::NoContext)?,
        slots: settings.slots(),
        n_gpu_layers: settings.n_gpu_layers,
        cache_type: settings
            .common
            .kv_cache_dtype
            .clone()
            .unwrap_or_else(|| DEFAULT_CACHE_TYPE.to_owned()),
        engine_args: profile.args.clone(),
        extra_args: settings.extra_args.clone(),
        config_dir: display(&dirs.config),
        cache_dir: display(&dirs.cache),
        engine_log: Some(engine_log),
        cuda_namespaces: effective
            .cuda_namespaces()
            .map_err(|_| LlamacppPlanError::UnpinnableDevice)?
            .unwrap_or_default(),
        tensor_split: tensor_split(effective)?,
        // ADR 0036 §2: an embeddings deployment renders `--embeddings` and
        // its batch sizes.
        api: effective.api,
    })
}

/// ADR 0035 §4: on several GPUs each one's share of the layers is its Ready
/// grant in rank order, reduced by their common divisor (equal grants on
/// identical GPUs split `1,1`). One GPU splits nothing.
fn tensor_split(effective: &EffectiveDeployment) -> Result<Vec<u64>, LlamacppPlanError> {
    if effective.local_tensor_parallel() < 2 {
        return Ok(Vec::new());
    }
    let grants = effective
        .ready_device_allocations()
        .into_iter()
        .map(|(_, bytes)| u64::try_from(bytes).ok().filter(|bytes| *bytes > 0))
        .collect::<Option<Vec<u64>>>()
        .filter(|grants| grants.len() == effective.selected_devices.len())
        .ok_or(LlamacppPlanError::NoSplit)?;
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 {
            a
        } else {
            gcd(b, a % b)
        }
    }
    let common = grants.iter().copied().fold(0, gcd).max(1);
    Ok(grants.into_iter().map(|grant| grant / common).collect())
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
