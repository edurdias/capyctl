//! The engine toolchain environment: where the JIT compilers are found and how
//! many compile jobs they may run (owner decisions 2026-09-25, SPEC §13.3
//! amendment).
//!
//! - `cuda_home`: an optional, host-approved runtime-profile field. When set,
//!   `<cuda_home>/bin` joins the engine PATH after the engine's own bin and
//!   `CUDA_HOME` is set. vLLM treats FlashInfer as unavailable unless `nvcc` is
//!   on PATH (found live on GB10: graph capture with an FP8 KV cache then
//!   failed). Without it the PATH stays the minimal fixed one.
//! - `MAX_JOBS`: FlashInfer's ninja JIT, torch `cpp_extension` and `tvm_ffi`
//!   honour it. Each fused-MoE `nvcc`/`cicc` job held 7 to 9 GB on GB10, and
//!   one job per core ran two hosts out of memory (found live). capyctl sets
//!   `clamp(floor((host availability at launch − Ready charge − free reserve) /
//!   [`BUILD_JOB_BYTES`]), 1, CPU count)`. Availability includes cgroup-v2
//!   bounds. The Ready charge is what the deployment's Ready phase charges on
//!   the compiler memory pool ([`build_ready_bytes`]): the engines build their
//!   kernels once the model is resident (SGLang's and vLLM's FlashInfer JIT
//!   after the weights load, TensorFold's extensions on its first request).
//!   Unified allocations count on unified memory; on a discrete machine,
//!   host RAM allocations count, but the GPU's own allocations do not.
//!   The free reserve is the host policy's `free_reserve` for the pool the
//!   compilers draw from
//!   ([`build_pool_reserve_bytes`]): the unified domain's on unified memory,
//!   the system domain's (host RAM, where the compilers run) on a discrete
//!   machine. The compilers' memory is outside admission and outside the
//!   startup measurement, so nothing else holds that reserve back for them.
//!   Limits (issue #330): memory already promised to other starts on the same
//!   pool but not yet resident is not subtracted: the host's ledger is not
//!   plumbed into the launch context, which carries only this deployment; and
//!   the result is never below one job, which can itself take about 10 GiB.
//! - `FLASHINFER_NVCC_THREADS`: threads inside each FlashInfer `nvcc`; each one
//!   multiplies a job's memory, so capyctl pins FlashInfer's own default of 1.
//!
//! The resolved engine env (ADR 0028 §2.1: the runtime profile's `env` and the
//! deployment's `engine_config.env`) may set `MAX_JOBS` or
//! `FLASHINFER_NVCC_THREADS` (positive integers, checked when it is resolved);
//! its value wins over the computed one. vLLM's `NVCC_THREADS` applies only
//! when vLLM itself is built, so it is not set.

use std::collections::BTreeMap;

use capyctl_config::effective::{DomainMemory, DomainPolicy};

/// SPEC §13.3 (amended 2026-09-25): the fixed system tool directories after
/// the engine's own bin and the profile's `<cuda_home>/bin`. Defined beside
/// the toolchain check, which looks tools up on the same PATH.
pub use capyctl_config::toolchain::SYSTEM_PATH;

/// SPEC §13.3 / T67: every engine CapyCTL launches starts with the Hub offline
/// switches pinned so libraries inside the engine do not contact the model hub
/// behind CapyCTL's back.
pub(crate) fn pin_offline_switches(env: &mut BTreeMap<String, String>) {
    env.insert("HF_HUB_OFFLINE".into(), "1".into());
    env.insert("TRANSFORMERS_OFFLINE".into(), "1".into());
}

/// Config files that satisfy a local checkpoint for vLLM and SGLang loaders
/// (`config.json` for standard Hugging Face checkpoints; `params.json` for
/// Mistral-format checkpoints loaded by `mistral_common` / vLLM).
const CONFIG_FILES: &[&str] = &["config.json", "params.json"];

/// Tokenizer vocabulary/model files accepted by `transformers`, vLLM, SGLang,
/// and `mistral_common` loaders (at least one must be present alongside a
/// config file unless overridden). Metadata-only `tokenizer_config.json` is
/// deliberately excluded because it carries no vocabulary on its own.
const TOKENIZER_FILES: &[&str] = &[
    "tokenizer.json",
    "tokenizer.model",
    "tokenizer.model.v3",
    "tekken.json",
    "spiece.model",
    "sentencepiece.bpe.model",
    "vocab.json",
    "vocab.txt",
    "tiktoken.model",
    // Qwen's first-generation checkpoints (for example Qwen/Qwen-7B) ship
    // their vocabulary under this name, loaded by the repository's own
    // tokenizer class.
    "qwen.tiktoken",
];

/// Which files [`check_local_hf_source`] requires in a local checkpoint
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalHfSourceCheck {
    pub(crate) require_config: bool,
    pub(crate) require_tokenizer: bool,
}

impl LocalHfSourceCheck {
    /// Standard target model: requires both a config file and a tokenizer file.
    pub(crate) const TARGET: Self = Self {
        require_config: true,
        require_tokenizer: true,
    };

    /// Speculative draft model (e.g. EAGLE/MTP heads): consumes target token
    /// IDs rather than raw text, so a config file is required but a separate
    /// tokenizer is not.
    pub(crate) const DRAFT: Self = Self {
        require_config: true,
        require_tokenizer: false,
    };

    /// Derive the check for a vLLM launch, honouring admitted pass-through
    /// overrides (`--tokenizer` skips the tokenizer check; `--hf-config-path`
    /// skips the config check).
    pub(crate) fn from_vllm_args<'a>(args: impl IntoIterator<Item = &'a str>) -> Self {
        let mut check = Self::TARGET;
        for arg in args {
            if arg == "--tokenizer" || arg.starts_with("--tokenizer=") {
                check.require_tokenizer = false;
            } else if arg == "--hf-config-path" || arg.starts_with("--hf-config-path=") {
                check.require_config = false;
            }
        }
        check
    }
}

/// Pre-launch check for local Hugging Face checkpoints used by vLLM and SGLang
/// (issue #371). Because both engines launch with `HF_HUB_OFFLINE=1` and
/// `TRANSFORMERS_OFFLINE=1`, a local directory or partial
/// `model.source.huggingface.files` snapshot that lacks a required config or
/// tokenizer file is refused by name before the engine starts instead of
/// failing late or attempting a hub fetch.
///
/// Only runs when `model_path` is an existing directory on disk so unit tests
/// that pass synthetic paths to a fake launcher are unaffected.
pub(crate) fn check_local_hf_source(
    model_path: &str,
    check: LocalHfSourceCheck,
) -> Result<(), crate::traits::RuntimeError> {
    let root = std::path::Path::new(model_path);
    if !root.is_dir() {
        return Ok(());
    }
    if check.require_config && !CONFIG_FILES.iter().any(|name| root.join(name).is_file()) {
        return Err(crate::traits::RuntimeError::LaunchFailed(format!(
            "the source lacks a config file (expected one of {}): {model_path} (vLLM and SGLang launch offline; include config.json or params.json in the local source or model.source.huggingface.files)",
            CONFIG_FILES.join(", ")
        )));
    }
    if check.require_tokenizer && !TOKENIZER_FILES.iter().any(|name| root.join(name).is_file()) {
        return Err(crate::traits::RuntimeError::LaunchFailed(format!(
            "the source lacks a tokenizer file (expected one of {}): {model_path} (vLLM and SGLang launch offline; include the tokenizer files in the local source or model.source.huggingface.files)",
            TOKENIZER_FILES.join(", ")
        )));
    }
    Ok(())
}

/// Memory one JIT compile job is budgeted. Each fused-MoE `nvcc`/`cicc` job
/// held 7 to 9 GB on GB10 (found live 2026-09-25), and the budget was 8 GiB.
/// Found live 2026-10-09 (SGLang 0.5.21, a model whose Ready charge is about
/// 95 GiB on a GB10): sized from `MemAvailable` before the model loaded, 14
/// jobs ran in the roughly 20 GiB the loaded model left, the host reached
/// 116.4 GiB and the first start was killed for memory twice; 2 jobs, which is
/// 20 GiB / 8 GiB, built in a first start of 1745 s. Found live in the 0.2.0
/// certification campaign (2026-12-02, SGLang 0.5.23, a 32 GiB deployment on a
/// 121 GiB GB10, issue #330): nine `cicc` jobs held 7.12 to 10.61 GB each (up
/// to 9.9 GiB), the compilers 80.7 GB together, and the host fell to 12.8 GiB
/// available. 11 GiB covers the largest measured job with a margin.
pub const BUILD_JOB_BYTES: u64 = 11 << 30;

/// `clamp(floor((available − committed − reserve) / BUILD_JOB_BYTES), 1,
/// cpus)`, where `committed` is the memory the engine itself takes from the
/// same pool before its builds run ([`build_ready_bytes`]) and `reserve` is
/// the pool's free reserve ([`build_pool_reserve_bytes`]). An unknown
/// `available` or `reserve` gives 1.
pub fn build_job_cap(
    available_bytes: Option<u64>,
    committed_bytes: u64,
    reserve_bytes: Option<u64>,
    cpus: usize,
) -> usize {
    let by_memory = build_budget_bytes(available_bytes, committed_bytes, reserve_bytes)
        .map_or(1, |bytes| bytes / BUILD_JOB_BYTES);
    usize::try_from(by_memory)
        .unwrap_or(usize::MAX)
        .clamp(1, cpus.max(1))
}

/// What the compilers may use: `available − committed − reserve`, saturating
/// at zero; `None` when the availability or the reserve is unknown.
fn build_budget_bytes(
    available_bytes: Option<u64>,
    committed_bytes: u64,
    reserve_bytes: Option<u64>,
) -> Option<u64> {
    Some(
        available_bytes?
            .saturating_sub(committed_bytes)
            .saturating_sub(reserve_bytes?),
    )
}

/// The free reserve of the memory pool the JIT compilers draw from, in bytes
/// (ADR 0025: a domain's `free_reserve` is what its policy keeps free). On a
/// unified-memory host that is the `unified` domain's (the largest, were
/// there several, since they share one pool); on a discrete host the
/// compilers run in host RAM, so it is the one `distinct` system domain's.
/// `None` when the host policy names no such domain or several system
/// domains: the reserve is then unknown and the limit is one job. Callers
/// supply the applicable host policy's domains; there is no capacity-share
/// fallback.
pub fn build_pool_reserve_bytes(domains: &BTreeMap<String, DomainPolicy>) -> Option<u64> {
    let reserve = |domain: &DomainPolicy| u64::try_from(domain.free_reserve).unwrap_or(0);
    let in_pool = |memory| {
        domains
            .values()
            .filter(move |domain| domain.memory == memory)
    };
    if let Some(unified) = in_pool(DomainMemory::Unified).map(reserve).max() {
        return Some(unified);
    }
    let mut systems = in_pool(DomainMemory::Distinct);
    match (systems.next(), systems.next()) {
        (Some(system), None) => Some(reserve(system)),
        _ => None,
    }
}

/// What the deployment's Ready phase charges on the compiler memory pool, in
/// bytes (ADR 0007 footprints; SPEC §7.2): all unified allocations when there
/// is unified memory, otherwise allocations on the single distinct system
/// domain. Device allocations never count. With no unambiguous pool this is
/// zero; the unknown reserve independently limits compilation to one job.
pub fn build_ready_bytes(effective: &capyctl_config::effective::EffectiveDeployment) -> u64 {
    let domains = &effective.host.domains;
    let memory = if domains
        .values()
        .any(|domain| domain.memory == DomainMemory::Unified)
    {
        DomainMemory::Unified
    } else {
        let mut systems = domains
            .values()
            .filter(|domain| domain.memory == DomainMemory::Distinct);
        if systems.next().is_none() || systems.next().is_some() {
            return 0;
        }
        DomainMemory::Distinct
    };
    effective
        .resources
        .ready
        .allocations
        .iter()
        .filter(|allocation| {
            domains
                .get(&allocation.domain)
                .is_some_and(|domain| domain.memory == memory)
        })
        .fold(0_u64, |total, allocation| {
            total.saturating_add(u64::try_from(allocation.bytes).unwrap_or(0))
        })
}

/// SPEC §7.2: host availability bounded by cgroup-v2 limits and ancestors,
/// using the same observation as ordinary host admission.
pub fn mem_available_bytes() -> Option<u64> {
    crate::host_memory::read_host_memory()
        .ok()
        .and_then(|sample| u64::try_from(sample.memory.available_bytes).ok())
}

/// The CPUs this process may use.
pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// The engine PATH: the engine's own bin, then `<cuda_home>/bin` when the
/// profile names one, then the fixed system directories.
pub fn tool_path(engine_bin: Option<&str>, cuda_home: Option<&str>, system: &str) -> String {
    let cuda_bin = cuda_home.map(|home| format!("{}/bin", home.trim_end_matches('/')));
    engine_bin
        .into_iter()
        .map(str::to_owned)
        .chain(cuda_bin)
        .chain(std::iter::once(system.to_owned()))
        .collect::<Vec<_>>()
        .join(":")
}

/// Exact bytes plus approximate GiB, so rounding cannot imply another job fits.
fn gib(bytes: u64) -> String {
    format!(
        "{bytes} bytes (~{:.1} GiB)",
        bytes as f64 / (1_u64 << 30) as f64
    )
}

/// The log line's account of the computed job count, so an operator can check
/// the arithmetic.
fn build_limit_source(
    available_bytes: Option<u64>,
    committed_bytes: u64,
    reserve_bytes: Option<u64>,
    cpus: usize,
) -> String {
    let Some(available) = available_bytes else {
        return "host memory unreadable".to_owned();
    };
    let Some(reserve) = reserve_bytes else {
        return format!(
            "host available memory {}, the host policy's free reserve is unknown",
            gib(available)
        );
    };
    let budget = build_budget_bytes(available_bytes, committed_bytes, reserve_bytes).unwrap_or(0);
    format!(
        "host available memory {} less Ready charge {} less free reserve {} leaves {}, \
         / {} per job, between 1 and {cpus} CPUs",
        gib(available),
        gib(committed_bytes),
        gib(reserve),
        gib(budget),
        gib(BUILD_JOB_BYTES),
    )
}

/// The toolchain variables one launch sets, and a log line naming the chosen
/// build limit and where it came from. `committed_bytes` is the deployment's
/// [`build_ready_bytes`]; `reserve_bytes` is [`build_pool_reserve_bytes`].
pub fn toolchain_environment(
    cuda_home: Option<&str>,
    overrides: &BTreeMap<String, String>,
    available_bytes: Option<u64>,
    committed_bytes: u64,
    reserve_bytes: Option<u64>,
    cpus: usize,
) -> (BTreeMap<String, String>, String) {
    let mut env = BTreeMap::new();
    if let Some(home) = cuda_home {
        env.insert("CUDA_HOME".to_owned(), home.to_owned());
    }
    // ADR 0028 §2.1: the resolved engine env (the runtime profile's `env`
    // and the deployment's `engine_config.env`) wins over the computed cap.
    let (jobs, source) = match overrides.get("MAX_JOBS") {
        Some(value) => (value.clone(), "engine env".to_owned()),
        None => (
            build_job_cap(available_bytes, committed_bytes, reserve_bytes, cpus).to_string(),
            build_limit_source(available_bytes, committed_bytes, reserve_bytes, cpus),
        ),
    };
    env.insert("MAX_JOBS".to_owned(), jobs.clone());
    let threads = overrides
        .get("FLASHINFER_NVCC_THREADS")
        .cloned()
        .unwrap_or_else(|| "1".to_owned());
    env.insert("FLASHINFER_NVCC_THREADS".to_owned(), threads.clone());
    let line = format!(
        "engine build limits: MAX_JOBS={jobs} ({source}), FLASHINFER_NVCC_THREADS={threads}{}",
        cuda_home.map_or(String::new(), |home| format!(", CUDA_HOME={home}"))
    );
    (env, line)
}

/// ADR 0028 §2.1: the whole launch environment of an engine, in one place: the
/// resolved engine env first, then CapyCTL's own values, which win. `engine_exe`
/// is the engine executable; its directory leads the PATH. The second value is
/// the log line naming the chosen build limit.
pub fn launch_environment_noted(
    resolved: &BTreeMap<String, String>,
    engine_exe: Option<&str>,
    cuda_home: Option<&str>,
    available_bytes: Option<u64>,
    committed_bytes: u64,
    reserve_bytes: Option<u64>,
    cpus: usize,
) -> (BTreeMap<String, String>, String) {
    let mut env = resolved.clone();
    let engine_bin = engine_exe
        .and_then(|exe| std::path::Path::new(exe).parent())
        .and_then(|dir| dir.to_str())
        .filter(|dir| !dir.is_empty());
    env.insert(
        "PATH".to_owned(),
        tool_path(engine_bin, cuda_home, SYSTEM_PATH),
    );
    let (toolchain, line) = toolchain_environment(
        cuda_home,
        resolved,
        available_bytes,
        committed_bytes,
        reserve_bytes,
        cpus,
    );
    env.extend(toolchain);
    (env, line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use capyctl_config::effective::DomainPolicy;

    const GIB: u64 = 1 << 30;

    /// [`launch_environment_noted`]'s environment, with the Ready charge and
    /// the free reserve left out.
    fn launch_environment(
        resolved: &BTreeMap<String, String>,
        engine_exe: Option<&str>,
        cuda_home: Option<&str>,
        available_bytes: u64,
        cpus: usize,
    ) -> BTreeMap<String, String> {
        launch_environment_noted(
            resolved,
            engine_exe,
            cuda_home,
            Some(available_bytes),
            0,
            Some(0),
            cpus,
        )
        .0
    }

    // T37: the launch environment carries the resolved engine env; CapyCTL's own values win.
    #[test]
    fn launch_environment_includes_resolved_engine_env() {
        let resolved = BTreeMap::from([("MBX_FUSED_DRAFT".to_owned(), "1".to_owned())]);
        let env = launch_environment(&resolved, Some("/opt/venv/bin/vllm"), None, 8 << 30, 4);
        assert_eq!(env["MBX_FUSED_DRAFT"], "1");
        assert!(env["PATH"].starts_with("/opt/venv/bin"));
        // CapyCTL's computed limits and PATH are not replaced by a resolved name
        // of the same spelling beyond the documented MAX_JOBS override.
        let overridden = BTreeMap::from([("MAX_JOBS".to_owned(), "2".to_owned())]);
        let env = launch_environment(&overridden, None, None, 64 << 30, 8);
        assert_eq!(env["MAX_JOBS"], "2");
        assert_eq!(env["FLASHINFER_NVCC_THREADS"], "1");
        // ADR 0028 §2.1: CapyCTL's values are applied last. Owned names cannot
        // reach here through resolution, but the function holds regardless.
        let colliding = BTreeMap::from([
            ("PATH".to_owned(), "/evil".to_owned()),
            ("CUDA_HOME".to_owned(), "/evil".to_owned()),
        ]);
        let env = launch_environment(
            &colliding,
            Some("/opt/venv/bin/vllm"),
            Some("/cuda"),
            8 << 30,
            4,
        );
        assert!(env["PATH"].starts_with("/opt/venv/bin"));
        assert_eq!(env["CUDA_HOME"], "/cuda");
    }

    // T21 (SPEC §13.3 amendment): the job cap follows free memory over
    // 11 GiB per job, bounded by 1 and the CPU count. Changed from 8 GiB per
    // job (#330: jobs were measured at up to 9.9 GiB).
    #[test]
    fn the_job_cap_is_free_memory_over_eleven_gib_clamped() {
        assert_eq!(BUILD_JOB_BYTES, 11 * GIB);
        assert_eq!(build_job_cap(Some(118 * GIB), 0, Some(0), 20), 10);
        assert_eq!(build_job_cap(Some(118 * GIB), 0, Some(0), 8), 8);
        assert_eq!(build_job_cap(Some(22 * GIB), 0, Some(0), 20), 2);
        assert_eq!(build_job_cap(Some(22 * GIB - 1), 0, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(21 * GIB), 0, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(7 * GIB), 0, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(0), 0, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(64 * GIB), 0, Some(0), 0), 1);
    }

    // T21, SPEC §7.2 (found live 2026-10-09 on a GB10): 117 GiB available
    // less 95 GiB Ready and the real 8 GiB reserve leaves 14 GiB: one job
    // under today's 11 GiB budget. The historical two-job count used 8 GiB
    // per job without holding back the reserve. Zero reserve below is an
    // explicitly artificial arithmetic case, not the live host policy.
    #[test]
    fn the_job_cap_leaves_out_the_build_ready_charge() {
        assert_eq!(build_job_cap(Some(117 * GIB), 0, Some(0), 20), 10);
        assert_eq!(build_job_cap(Some(117 * GIB), 95 * GIB, Some(0), 20), 2);
        assert_eq!(
            build_job_cap(Some(117 * GIB), 95 * GIB, Some(8 * GIB), 20),
            1
        );
        assert_eq!(build_job_cap(Some(117 * GIB), 110 * GIB, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(60 * GIB), 95 * GIB, Some(0), 20), 1);
        assert_eq!(build_job_cap(Some(117 * GIB), u64::MAX, Some(0), 20), 1);
        assert_eq!(build_job_cap(None, 95 * GIB, Some(0), 20), 1);
    }

    // T21, T26 (issue #330): the free reserve of the pool is held back, and a
    // reserve that is unknown, or larger than what is left, gives the floor
    // of 1 rather than 0.
    #[test]
    fn the_job_cap_holds_back_the_free_reserve() {
        assert_eq!(build_job_cap(Some(100 * GIB), 0, Some(0), 20), 9);
        assert_eq!(build_job_cap(Some(100 * GIB), 0, Some(20 * GIB), 20), 7);
        assert_eq!(
            build_job_cap(Some(100 * GIB), 30 * GIB, Some(20 * GIB), 20),
            4
        );
        // The reserve exceeds the remainder: one job, never none.
        assert_eq!(
            build_job_cap(Some(100 * GIB), 30 * GIB, Some(80 * GIB), 20),
            1
        );
        assert_eq!(build_job_cap(Some(10 * GIB), 0, Some(u64::MAX), 20), 1);
        // An unknown reserve or availability keeps the conservative result.
        assert_eq!(build_job_cap(Some(100 * GIB), 0, None, 20), 1);
        assert_eq!(build_job_cap(None, 0, Some(0), 20), 1);
    }

    fn golden_sglang() -> capyctl_config::effective::EffectiveDeployment {
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
        ))
        .unwrap();
        capyctl_config::effective::resolve_effective(
            &source["input"]["deployment"],
            &source["input"]["host"],
        )
        .unwrap()
    }

    /// The golden deployment on a unified-memory machine of `capacity` bytes
    /// with the 20 % default free reserve (ADR 0025) and `ready` bytes
    /// charged in the Ready phase.
    fn unified_machine(
        capacity: u64,
        ready: u64,
    ) -> capyctl_config::effective::EffectiveDeployment {
        let mut effective = golden_sglang();
        effective
            .host
            .domains
            .get_mut("unified")
            .unwrap()
            .free_reserve = i64::try_from(capacity / 5).unwrap();
        for allocation in &mut effective.resources.ready.allocations {
            if allocation.domain == "unified" {
                allocation.bytes = i64::try_from(ready).unwrap();
            }
        }
        effective
    }

    /// The golden deployment moved onto a discrete machine: the GPU's own
    /// memory is a `device` domain, and `system_capacity` bytes of host RAM
    /// are a `distinct` system domain with the 20 % default free reserve.
    fn discrete_machine(system_capacity: u64) -> capyctl_config::effective::EffectiveDeployment {
        let mut effective = golden_sglang();
        let device = effective.host.domains.get_mut("unified").unwrap();
        device.memory = DomainMemory::Device;
        device.device = Some("gpu0".into());
        device.free_reserve = 1;
        effective.host.domains.insert(
            "system".into(),
            DomainPolicy {
                managed_limit: i64::try_from(system_capacity / 2).unwrap(),
                free_reserve: i64::try_from(system_capacity / 5).unwrap(),
                host_kv_limit: None,
                parked_limit: None,
                memory: DomainMemory::Distinct,
                device: None,
            },
        );
        let mut system_allocation = effective.resources.ready.allocations[0].clone();
        system_allocation.domain = "system".into();
        system_allocation.bytes = 4 * GIB as i64;
        effective
            .resources
            .ready
            .allocations
            .push(system_allocation);
        effective
    }

    // T21, T26 (SPEC §13.3 amendment, #330, measured 0.2.0 certification
    // campaign): a 32 GiB deployment on a 121 GiB unified-memory machine with
    // 117.9 GiB available. The old rule gave 10 jobs and left 12.8 GiB; the
    // new one holds the 20 % reserve of the pool back and gives 5.
    #[test]
    fn the_measured_unified_machine_gets_five_jobs() {
        const AVAILABLE: u64 = 126_594_654_208;
        let effective = unified_machine(121 * GIB, 32 * GIB);
        assert_eq!(build_ready_bytes(&effective), 32 * GIB);
        let reserve = build_pool_reserve_bytes(&effective.host.domains);
        assert_eq!(reserve, Some(121 * GIB / 5));
        let (env, line) = toolchain_environment(
            None,
            &BTreeMap::new(),
            Some(AVAILABLE),
            build_ready_bytes(&effective),
            reserve,
            20,
        );
        // (126_594_654_208 − 32 GiB − 24.2 GiB) / 11 GiB = 61.7 / 11 → 5.
        assert_eq!(env["MAX_JOBS"], "5");
        assert_eq!(env["FLASHINFER_NVCC_THREADS"], "1");
        assert!(line.contains("MAX_JOBS=5"), "{line}");
        assert!(line.contains("126594654208 bytes (~117.9 GiB)"), "{line}");
        assert!(
            line.contains(&format!("Ready charge {} bytes", 32 * GIB)),
            "{line}"
        );
        let budget = AVAILABLE - 32 * GIB - 121 * GIB / 5;
        assert!(line.contains(&format!("leaves {budget} bytes")), "{line}");
    }

    // T26 (ADR 0019): compilers share host RAM with the engine's system
    // allocations, not its device allocations; the system reserve also counts.
    #[test]
    fn a_discrete_machine_holds_back_the_system_reserve() {
        let effective = discrete_machine(64 * GIB);
        assert!(effective.resources.ready.allocations[0].bytes > 0);
        assert_eq!(build_ready_bytes(&effective), 4 * GIB);
        let reserve = build_pool_reserve_bytes(&effective.host.domains);
        assert_eq!(reserve, Some(64 * GIB / 5));
        let (env, line) = toolchain_environment(
            None,
            &BTreeMap::new(),
            Some(60 * GIB),
            build_ready_bytes(&effective),
            reserve,
            16,
        );
        // (60 − 4 − 12.8) / 11 = 3.92 → 3.
        assert_eq!(env["MAX_JOBS"], "3");
        assert!(
            line.contains(&format!("Ready charge {} bytes", 4 * GIB)),
            "{line}"
        );
        let budget = 60 * GIB - 4 * GIB - 64 * GIB / 5;
        assert!(line.contains(&format!("leaves {budget} bytes")), "{line}");
        // A discrete host with no single system domain has no known reserve.
        let mut no_system = effective.clone();
        no_system.host.domains.remove("system");
        assert_eq!(build_pool_reserve_bytes(&no_system.host.domains), None);
        assert_eq!(build_ready_bytes(&no_system), 0);
        let mut two_systems = effective;
        let system = two_systems.host.domains["system"].clone();
        two_systems.host.domains.insert("system2".into(), system);
        assert_eq!(build_pool_reserve_bytes(&two_systems.host.domains), None);
        assert_eq!(build_ready_bytes(&two_systems), 0);
    }

    // T21: unknown availability or an unknown reserve gives one job, and the
    // log line says which was unknown.
    #[test]
    fn unknown_availability_or_reserve_gives_one_job() {
        let (env, line) = toolchain_environment(None, &BTreeMap::new(), None, 0, Some(0), 20);
        assert_eq!(env["MAX_JOBS"], "1");
        assert!(line.contains("host memory unreadable"), "{line}");
        let (env, line) =
            toolchain_environment(None, &BTreeMap::new(), Some(100 * GIB), 0, None, 20);
        assert_eq!(env["MAX_JOBS"], "1");
        assert!(line.contains("free reserve is unknown"), "{line}");
    }

    // T21: a reserve larger than the remainder leaves one job, never none.
    #[test]
    fn a_reserve_larger_than_the_remainder_gives_one_job() {
        let effective = unified_machine(121 * GIB, 32 * GIB);
        let (env, line) = toolchain_environment(
            None,
            &BTreeMap::new(),
            Some(50 * GIB),
            build_ready_bytes(&effective),
            build_pool_reserve_bytes(&effective.host.domains),
            20,
        );
        assert_eq!(env["MAX_JOBS"], "1");
        assert!(line.contains("leaves 0 bytes (~0.0 GiB)"), "{line}");
    }

    // T26 (ADR 0019): unified memory takes precedence over distinct domains;
    // without unified memory the single system domain counts, never devices.
    #[test]
    fn only_the_ready_charge_on_the_compiler_pool_counts() {
        let unified = golden_sglang();
        // The golden deployment's Ready phase charges 8 GiB on `unified`.
        assert_eq!(build_ready_bytes(&unified), 8 * GIB);
        let mut system = unified.clone();
        system.host.domains.get_mut("unified").unwrap().memory = DomainMemory::Distinct;
        assert_eq!(build_ready_bytes(&system), 8 * GIB);
        let mut device = unified.clone();
        device.host.domains.get_mut("unified").unwrap().memory = DomainMemory::Device;
        assert_eq!(build_ready_bytes(&device), 0);
        let mut mixed = discrete_machine(64 * GIB);
        mixed.host.domains.get_mut("unified").unwrap().memory = DomainMemory::Unified;
        assert_eq!(build_ready_bytes(&mixed), 8 * GIB);
    }

    #[test]
    fn launch_environment_noted_carries_the_reserve_and_ready_charge() {
        let (env, line) = launch_environment_noted(
            &BTreeMap::new(),
            None,
            None,
            Some(64 * GIB),
            8 * GIB,
            Some(12 * GIB),
            20,
        );
        assert_eq!(env["MAX_JOBS"], "4");
        assert!(
            line.contains(&format!("free reserve {} bytes", 12 * GIB)),
            "{line}"
        );
    }

    #[test]
    fn the_log_preserves_the_one_byte_job_boundary() {
        let (env, line) =
            toolchain_environment(None, &BTreeMap::new(), Some(22 * GIB - 1), 0, Some(0), 20);
        assert_eq!(env["MAX_JOBS"], "1");
        assert!(
            line.contains("leaves 23622320127 bytes (~22.0 GiB)"),
            "{line}"
        );
        assert!(
            line.contains("/ 11811160064 bytes (~11.0 GiB) per job"),
            "{line}"
        );
    }

    // T21: CUDA's bin joins PATH only when the profile names a CUDA home.
    #[test]
    fn the_cuda_bin_joins_path_only_when_named() {
        let system = "/usr/local/bin:/usr/bin:/bin";
        assert_eq!(
            tool_path(Some("/opt/venv/bin"), None, system),
            "/opt/venv/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(
            tool_path(Some("/opt/venv/bin"), Some("/usr/local/cuda-13.0/"), system),
            "/opt/venv/bin:/usr/local/cuda-13.0/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(tool_path(None, None, "/usr/bin:/bin"), "/usr/bin:/bin");
    }

    // T21: the computed limits are set and logged; the engine env's value wins.
    #[test]
    fn toolchain_variables_are_computed_and_overridable() {
        let (env, line) = toolchain_environment(
            Some("/usr/local/cuda"),
            &BTreeMap::new(),
            Some(60 * GIB),
            0,
            Some(5 * GIB),
            20,
        );
        // (60 − 5) / 11 = 5.
        assert_eq!(env["MAX_JOBS"], "5");
        assert_eq!(env["FLASHINFER_NVCC_THREADS"], "1");
        assert_eq!(env["CUDA_HOME"], "/usr/local/cuda");
        assert!(line.contains("MAX_JOBS=5"), "{line}");
        assert!(line.contains("Ready charge 0 bytes (~0.0 GiB)"), "{line}");
        // SPEC §7.2: the Ready charge and the real 8 GiB reserve are named.
        let (env, line) = toolchain_environment(
            None,
            &BTreeMap::new(),
            Some(117 * GIB),
            95 * GIB,
            Some(8 * GIB),
            20,
        );
        assert_eq!(env["MAX_JOBS"], "1");
        assert!(
            line.contains(&format!("Ready charge {} bytes", 95 * GIB)),
            "{line}"
        );
        assert!(
            line.contains(&format!("free reserve {} bytes", 8 * GIB)),
            "{line}"
        );
        // ADR 0028 §2.1: a set MAX_JOBS wins, whatever the charge, the reserve
        // and the availability, and FLASHINFER_NVCC_THREADS is unchanged.
        let overrides: BTreeMap<String, String> = [("MAX_JOBS".into(), "6".into())].into();
        for (available, reserve) in [(Some(117 * GIB), Some(24 * GIB)), (None, None)] {
            let (env, line) =
                toolchain_environment(None, &overrides, available, 95 * GIB, reserve, 20);
            assert_eq!(env["MAX_JOBS"], "6");
            assert_eq!(env["FLASHINFER_NVCC_THREADS"], "1");
            assert!(!env.contains_key("CUDA_HOME"));
            assert!(line.contains("MAX_JOBS=6 (engine env)"), "{line}");
        }
    }

    #[test]
    fn pin_offline_switches_sets_both_to_one() {
        let mut env = BTreeMap::from([
            ("HF_HUB_OFFLINE".into(), "0".into()),
            ("TRANSFORMERS_OFFLINE".into(), "0".into()),
        ]);
        pin_offline_switches(&mut env);
        assert_eq!(env["HF_HUB_OFFLINE"], "1");
        assert_eq!(env["TRANSFORMERS_OFFLINE"], "1");
    }

    #[test]
    fn check_local_hf_source_refuses_missing_config_or_tokenizer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_str().unwrap();

        // Empty directory: missing config file.
        let err = check_local_hf_source(path, LocalHfSourceCheck::TARGET).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("the source lacks a config file"), "{msg}");

        // Has config.json but no tokenizer file (e.g. partial files recipe).
        std::fs::write(root.path().join("config.json"), "{}").unwrap();
        let err = check_local_hf_source(path, LocalHfSourceCheck::TARGET).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("the source lacks a tokenizer file"), "{msg}");

        // Metadata-only tokenizer_config.json without a vocabulary file (e.g. a
        // partial WordPiece/BERT snapshot missing vocab.txt) must still be refused.
        let tok_cfg = root.path().join("tokenizer_config.json");
        std::fs::write(&tok_cfg, "{}").unwrap();
        let err = check_local_hf_source(path, LocalHfSourceCheck::TARGET).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("the source lacks a tokenizer file"), "{msg}");
        std::fs::remove_file(&tok_cfg).unwrap();

        // Adding any recognized tokenizer file (including WordPiece vocab.txt
        // and Qwen's `qwen.tiktoken`) satisfies the check.
        for name in [
            "tokenizer.json",
            "tokenizer.model",
            "vocab.txt",
            "qwen.tiktoken",
        ] {
            let file = root.path().join(name);
            std::fs::write(&file, "{}").unwrap();
            check_local_hf_source(path, LocalHfSourceCheck::TARGET).unwrap();
            std::fs::remove_file(&file).unwrap();
        }

        // Draft model: config.json without a tokenizer is valid (EAGLE/MTP heads).
        check_local_hf_source(path, LocalHfSourceCheck::DRAFT).unwrap();

        // Mistral-format directory: params.json + tokenizer.model.v3 or tekken.json.
        std::fs::remove_file(root.path().join("config.json")).unwrap();
        std::fs::write(root.path().join("params.json"), "{}").unwrap();
        for name in ["tokenizer.model.v3", "tekken.json"] {
            let file = root.path().join(name);
            std::fs::write(&file, "").unwrap();
            check_local_hf_source(path, LocalHfSourceCheck::TARGET).unwrap();
            std::fs::remove_file(&file).unwrap();
        }

        // vLLM pass-through overrides skip the corresponding local check.
        let tok_override = LocalHfSourceCheck::from_vllm_args(["--tokenizer", "/other/tok"]);
        assert_eq!(
            tok_override,
            LocalHfSourceCheck {
                require_config: true,
                require_tokenizer: false,
            }
        );
        check_local_hf_source(path, tok_override).unwrap();

        std::fs::remove_file(root.path().join("params.json")).unwrap();
        let cfg_and_tok_override = LocalHfSourceCheck::from_vllm_args([
            "--hf-config-path=/other/cfg",
            "--tokenizer=/other/tok",
        ]);
        assert_eq!(
            cfg_and_tok_override,
            LocalHfSourceCheck {
                require_config: false,
                require_tokenizer: false,
            }
        );
        check_local_hf_source(path, cfg_and_tok_override).unwrap();

        // Non-existent synthetic paths (used by fake-launcher unit tests) are skipped.
        check_local_hf_source(
            "/nonexistent/synthetic/model/path",
            LocalHfSourceCheck::TARGET,
        )
        .unwrap();
    }
}
