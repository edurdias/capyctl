//! Turning a frozen binding into the adapter spec its engine family needs.
//!
//! The coordinator deliberately knows nothing about credentials or launch plans, so
//! this supplies them. It reads the binding's own frozen profile rather than any
//! ambient configuration: the profile is what the deployment was admitted against,
//! and reading anything else would let a runtime drift from what was qualified.
//!
//! Only families that can be built honestly are built. A family whose production
//! prerequisites are missing is refused by name, because constructing it with
//! plausible placeholders would produce a runtime that looks configured and is not.

use std::path::PathBuf;

use capyctl_adapters::lmcache::{LmcacheLaunch, LmcacheState, ServerPlan};
use capyctl_adapters::resolve::AdapterSpec;
use capyctl_adapters::vllm::args::PlanInputVllm;
use capyctl_config::engine_policy::Engine;
use capyctl_store::ordinary_lifecycle::worker::InitializeWork;

use crate::coordinator::{CoordinatorError, EngineBindings};

/// Builds adapter specs from frozen bindings.
pub struct ProfileBindings {
    log_dir: PathBuf,
    runtime_dir: PathBuf,
    /// ADR 0014 §7 (WE3): this host's checkpoint digests and stat cache.
    checkpoints: std::sync::Arc<capyctl_agent::checkpoint::CheckpointVerifier>,
    /// SPEC §9.2 (W5): the saver observation source a memory-saver SGLang
    /// launch is parked and restored on. Without one its Park is refused.
    saver: Option<std::sync::Arc<dyn capyctl_agent::native_execution::SaverResidency>>,
    /// SPEC §8.2 / T21 (owner decision 2026-09-25): the private root SGLang
    /// launches keep their file rendezvous in, as on a host. Without one the
    /// entry falls back to its own temporary directory.
    rendezvous: Option<capyctl_agent::rendezvous::RendezvousRoot>,
    /// ADR 0023 §3, ADR 0029 §6: the private root TensorFold launches build
    /// extensions in and llama.cpp launches keep their configuration and
    /// cache directories in.
    engine_cache: Option<capyctl_agent::engine_cache::EngineCacheRoot>,
    /// Discrete GPU design §6 (ADR 0019): the total memory of each discrete
    /// GPU on this host, by driver index, as sampled at boot. An engine on a
    /// device domain is sized against its card's total; a card's total does not
    /// change while the host runs.
    device_totals: std::collections::BTreeMap<u32, i64>,
    memory: capyctl_adapters::host_memory::MemoryReader,
    /// ADR 0033 §4 (lifecycle design §1.8): the private root (0700) each
    /// launch with an LMCache server keeps its own directory in
    /// (`<state>/lmcache/<incarnation>`, SGLang's connector configuration).
    /// Without one a launch the store planned with a server is refused.
    lmcache: Option<capyctl_agent::rendezvous::RendezvousRoot>,
    /// SPEC §3.2 / T22: this role boot's published placement constraint.
    /// A kept revision's inventory digest is historical, not launch authority.
    placement_inventory: Option<capyctl_config::effective::HostPolicy>,
}

impl ProfileBindings {
    /// `log_dir` is where the launcher writes each engine's own output, and
    /// `runtime_dir` holds capyctl's guard middleware. Neither is part of the frozen
    /// effective configuration, because both are properties of this installation
    /// rather than of the deployment that was admitted.
    ///
    /// Deployment settings come from the frozen profile. Boot-scoped placement
    /// evidence must additionally be supplied with `with_placement_inventory`.
    pub fn new(log_dir: PathBuf, runtime_dir: PathBuf) -> Self {
        Self {
            log_dir,
            runtime_dir,
            checkpoints: std::sync::Arc::new(
                capyctl_agent::checkpoint::CheckpointVerifier::in_memory(),
            ),
            saver: None,
            rendezvous: None,
            engine_cache: None,
            device_totals: std::collections::BTreeMap::new(),
            memory: std::sync::Arc::new(|| {
                capyctl_adapters::host_memory::read_host_memory().map_err(|error| error.to_string())
            }),
            lmcache: None,
            placement_inventory: None,
        }
    }

    /// Discrete GPU design §6: the total memory of each discrete GPU by driver
    /// index. Without it a launch on a device domain is refused rather than
    /// sized against the wrong memory.
    pub fn with_device_totals(mut self, totals: std::collections::BTreeMap<u32, i64>) -> Self {
        self.device_totals = totals;
        self
    }

    /// SPEC §3.2: supplied only after this boot's inventory publication. An
    /// absent publication never falls back to a kept revision's digest.
    pub fn with_placement_inventory(
        mut self,
        host: Option<capyctl_config::effective::HostPolicy>,
    ) -> Self {
        self.placement_inventory = host;
        self
    }

    /// Observe physical RAM and its cgroup ceiling through the admission source.
    pub fn with_memory_reader(
        mut self,
        memory: capyctl_adapters::host_memory::MemoryReader,
    ) -> Self {
        self.memory = memory;
        self
    }

    /// This launch's own copy of the frozen effective configuration, stating the
    /// total of the card it runs on when it runs on a device domain.
    fn sized(
        &self,
        work: &InitializeWork,
    ) -> Result<capyctl_config::effective::EffectiveDeployment, CoordinatorError> {
        let effective = work.effective();
        if let Some(share) = effective
            .engine_config
            .memory()
            .share
            .filter(|_| effective.ready_device_allocation().is_none())
        {
            let sample = (self.memory)().map_err(|error| {
                CoordinatorError::Service(format!("fixed_share_capacity_unobserved: {error}"))
            })?;
            check_engine_share_total(
                share.total_bytes,
                sample.physical_capacity_bytes,
                sample.memory.capacity_bytes,
            )?;
        }
        work.effective()
            .clone()
            .with_device_total(|index| self.device_totals.get(&index).copied())
            .map_err(|error| CoordinatorError::Service(error.to_string()))
    }

    /// ADR 0023 §3: TensorFold launches build their extensions under this
    /// private root (`<dir>/tensorfold/<version>/torch_extensions`); ADR 0029
    /// §6: llama.cpp launches point `XDG_CONFIG_HOME` and `LLAMA_CACHE` at
    /// `<dir>/llamacpp/{config,cache}`. Without one either launch is refused.
    pub fn with_engine_cache_root(mut self, dir: PathBuf) -> Self {
        self.engine_cache = Some(capyctl_agent::engine_cache::EngineCacheRoot::new(dir));
        self
    }

    /// SPEC §8.2 / T21 (owner decision 2026-09-25): SGLang launches keep their
    /// rendezvous in `<dir>/<incarnation>` (the role creates `dir` 0700), and
    /// each launch's directory is removed once its group is proved gone.
    pub fn with_rendezvous_root(mut self, dir: PathBuf) -> Self {
        self.rendezvous = Some(capyctl_agent::rendezvous::RendezvousRoot::new(dir));
        self
    }

    /// ADR 0033 §4 (lifecycle design §1.8): launches with an LMCache server
    /// keep their private directory in `<dir>/<incarnation>` (the role
    /// creates `dir` 0700), removed once the launch is proved gone.
    pub fn with_lmcache_root(mut self, dir: PathBuf) -> Self {
        self.lmcache = Some(capyctl_agent::rendezvous::RendezvousRoot::new(dir));
        self
    }

    /// ADR 0033 §§3, 6 (lifecycle design §2.3): the launch's LMCache as the
    /// store planned it. Planned on: a server started before the engine on
    /// the grant's ports and pool, from the registered environment, its log
    /// beside the engine's and its private directory under the role's state.
    /// Planned off: off with the store's reason, nothing started. `None` for
    /// a binding planned before ADR 0033.
    fn lmcache(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<Option<std::sync::Arc<LmcacheState>>, CoordinatorError> {
        use capyctl_store::ordinary_lifecycle::lmcache::PlannedLmcache;
        const GIB: i64 = 1 << 30;
        let refuse = |what: &str| {
            CoordinatorError::Service(format!("cannot build an LMCache launch plan: {what}"))
        };
        let Some(plan) = work.lmcache() else {
            return Ok(None);
        };
        let grant = match &plan.planned {
            PlannedLmcache::Off(off) => {
                return Ok(Some(LmcacheState::off(off.reason, off.detail.clone())))
            }
            PlannedLmcache::On(grant) => grant,
        };
        // ADR 0033 §6: the pool is a whole number of GiB, at least one.
        let pool_gib = u64::try_from(grant.pool_bytes / GIB)
            .ok()
            .filter(|gib| *gib > 0 && grant.pool_bytes % GIB == 0)
            .ok_or_else(|| refuse("the granted pool is not a whole number of GiB"))?;
        // ADR 0033 §3: `lmcache` of the registered environment, beside the
        // engine's own executable.
        let bin = std::path::Path::new(&effective.profile.executable)
            .parent()
            .filter(|dir| dir.is_absolute())
            .ok_or_else(|| refuse("the engine executable names no environment"))?;
        let config_dir = self
            .lmcache
            .as_ref()
            .ok_or_else(|| refuse("no private LMCache directory"))?
            .launch_dir(work.incarnation())
            .ok_or_else(|| {
                refuse("the private LMCache directory is not this user's with mode 0700")
            })?;
        // ADR 0033 §3: the instance's GPU namespace, else the role's own; a
        // GPU pinned by its driver index also needs the engine's device order.
        let (cuda_visible_devices, cuda_device_order) = match effective.cuda_namespace() {
            Ok(Some(namespace)) => {
                let env = namespace.environment();
                let find = |wanted: &str| {
                    env.iter()
                        .find_map(|(name, value)| (*name == wanted).then(|| value.clone()))
                };
                (find("CUDA_VISIBLE_DEVICES"), find("CUDA_DEVICE_ORDER"))
            }
            Ok(None) => (std::env::var("CUDA_VISIBLE_DEVICES").ok(), None),
            Err(error) => return Err(refuse(&error.to_string())),
        };
        let engine_log = crate::engine_logs::standalone_log_path(
            &self.log_dir,
            &work.fence().deployment_id,
            work.incarnation(),
        );
        Ok(Some(LmcacheState::new(LmcacheLaunch::Start(ServerPlan {
            lmcache_bin: bin.join("lmcache"),
            rpc_port: grant.rpc_port,
            http_port: grant.http_port,
            pool_gib,
            path: capyctl_adapters::engine_env::tool_path(
                bin.to_str(),
                None,
                capyctl_config::toolchain::SYSTEM_PATH,
            ),
            home: std::env::var("HOME").ok(),
            cuda_visible_devices,
            cuda_device_order,
            log: Some(capyctl_adapters::lmcache::server_log_path(&engine_log)),
            config_dir,
            start_bound: std::time::Duration::from_millis(
                capyctl_config::lmcache::SERVER_START_BOUND_MS,
            ),
            proc_root: PathBuf::from("/proc"),
            required: plan.required(),
            // ADR 0034 §1: a parking residency's server serves engine-driven
            // transfer (one GPU or several).
            transfer: capyctl_config::lmcache::transfer_mode(effective.residency),
        }))))
    }

    /// SPEC §9.2 (W5): memory-saver SGLang launches enroll their saver
    /// observation in this private directory (0700, this service user), and
    /// their park and restore are observed through it, as on a remote host.
    pub fn with_saver_observation(self, dir: PathBuf) -> Self {
        self.with_saver_residency(std::sync::Arc::new(
            capyctl_agent::native_execution::EnrolledSaver::new(dir),
        ))
    }

    /// The saver source itself (tests supply a fake one).
    pub fn with_saver_residency(
        mut self,
        saver: std::sync::Arc<dyn capyctl_agent::native_execution::SaverResidency>,
    ) -> Self {
        self.saver = Some(saver);
        self
    }

    /// ADR 0014 §7, owner decision Q9: keep the checkpoint stat cache in this
    /// private directory so a restart does not hash unchanged checkpoints again.
    pub fn with_checkpoint_cache(mut self, dir: PathBuf) -> Self {
        self.checkpoints =
            std::sync::Arc::new(capyctl_agent::checkpoint::CheckpointVerifier::with_cache_dir(dir));
        self
    }

    /// The verifier this host measures checkpoints with, shared with the
    /// digest supervisor so both use one cache.
    pub fn checkpoints(&self) -> std::sync::Arc<capyctl_agent::checkpoint::CheckpointVerifier> {
        self.checkpoints.clone()
    }

    fn refuse(what: impl std::fmt::Display) -> CoordinatorError {
        CoordinatorError::Service(format!("cannot build a vLLM launch plan: {what}"))
    }

    /// The launch plan for one vLLM start, built from the frozen effective
    /// configuration and the binding's own leased endpoint (Spec §3). Nothing here
    /// is read from the environment: a plan that differed from what the deployment
    /// was admitted against would be a runtime nobody reviewed.
    fn vllm_plan(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<PlanInputVllm, CoordinatorError> {
        let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
            Self::refuse(format!("endpoint names no address: {}", work.endpoint()))
        })?;
        let port = endpoint
            .port()
            .ok_or_else(|| Self::refuse("the leased endpoint names no port"))?;
        // Spec §3: the one shared builder the remote host agent also renders
        // through, so the embedded and remote recipes cannot drift apart.
        capyctl_adapters::vllm::plan_from_effective(
            effective,
            port,
            crate::engine_logs::standalone_log_path(
                &self.log_dir,
                &work.fence().deployment_id,
                work.incarnation(),
            )
            .to_string_lossy()
            .into_owned(),
            self.runtime_dir.to_string_lossy().into_owned(),
        )
        .map_err(Self::refuse)
    }

    /// ADR 0023 §3: the embedded TensorFold plan through the shared builder,
    /// with the version's private extensions directory, and whether an
    /// earlier start left a build there.
    fn tensorfold_plan(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<(capyctl_adapters::tensorfold::PlanInputTensorfold, bool), CoordinatorError> {
        let refuse = |what: String| {
            CoordinatorError::Service(format!("cannot build a TensorFold launch plan: {what}"))
        };
        let endpoint = crate::port::engine_url(work.endpoint())
            .ok_or_else(|| refuse(format!("endpoint names no address: {}", work.endpoint())))?;
        let port = endpoint
            .port()
            .ok_or_else(|| refuse("the leased endpoint names no port".into()))?;
        // ADR 0039 §2: the native line compiles nothing, so it gets no
        // extensions directory and needs no private root for one.
        let dir = if effective.profile.line.is_native() {
            None
        } else {
            // ADR 0023 §3, SPEC §13.3: without a private root nothing is
            // launched.
            let cache = self
                .engine_cache
                .as_ref()
                .ok_or_else(|| refuse("no private engine cache".into()))?;
            Some(
                cache
                    .torch_extensions(&effective.profile.build_fingerprint)
                    .map_err(|error| refuse(error.to_string()))?,
            )
        };
        let built = dir
            .as_deref()
            .is_some_and(capyctl_agent::engine_cache::has_build);
        let plan = capyctl_adapters::tensorfold::plan_from_effective(
            effective,
            port,
            crate::engine_logs::standalone_log_path(
                &self.log_dir,
                &work.fence().deployment_id,
                work.incarnation(),
            )
            .to_string_lossy()
            .into_owned(),
            dir.map(|dir| dir.to_string_lossy().into_owned()),
        )
        .map_err(|error| refuse(error.to_string()))?;
        Ok((plan, built))
    }

    /// ADR 0029 §6: the embedded llama.cpp plan through the shared builder,
    /// with the private `XDG_CONFIG_HOME` and `LLAMA_CACHE` directories.
    fn llamacpp_plan(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<capyctl_adapters::llamacpp::PlanInputLlamacpp, CoordinatorError> {
        let refuse = |what: String| {
            CoordinatorError::Service(format!("cannot build a llama.cpp launch plan: {what}"))
        };
        let endpoint = crate::port::engine_url(work.endpoint())
            .ok_or_else(|| refuse(format!("endpoint names no address: {}", work.endpoint())))?;
        let port = endpoint
            .port()
            .ok_or_else(|| refuse("the leased endpoint names no port".into()))?;
        // ADR 0029 §6, SPEC §13.3: without a private root no user-level
        // configuration could be shut out, so nothing is launched.
        let dirs = self
            .engine_cache
            .as_ref()
            .ok_or_else(|| refuse("no private engine cache".into()))?
            .llamacpp_dirs()
            .map_err(|error| refuse(error.to_string()))?;
        capyctl_adapters::llamacpp::plan_from_effective(
            effective,
            port,
            crate::engine_logs::standalone_log_path(
                &self.log_dir,
                &work.fence().deployment_id,
                work.incarnation(),
            )
            .to_string_lossy()
            .into_owned(),
            &dirs,
        )
        .map_err(|error| refuse(error.to_string()))
    }

    /// ADR 0031 §2: the embedded custom plan through the shared builder. The
    /// key is left for the resolver, which takes it from the spec.
    fn custom_plan(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
        endpoint: &reqwest::Url,
    ) -> Result<capyctl_adapters::custom::PlanInputCustom, CoordinatorError> {
        let refuse = |what: String| {
            CoordinatorError::Service(format!("cannot build a custom engine launch plan: {what}"))
        };
        let port = endpoint
            .port()
            .ok_or_else(|| refuse("the leased endpoint names no port".into()))?;
        capyctl_adapters::custom::plan_from_effective(
            effective,
            port,
            crate::engine_logs::standalone_log_path(
                &self.log_dir,
                &work.fence().deployment_id,
                work.incarnation(),
            )
            .to_string_lossy()
            .into_owned(),
            None,
        )
        .map_err(|error| refuse(error.to_string()))
    }

    /// ADR 0038 §3: the embedded TensorRT-LLM plan through the shared
    /// builder. The launch directory is the launch's own in the role's
    /// private per-launch root (`<state>/rendezvous/<incarnation>`, 0700),
    /// which Initialize creates and the verified stop removes
    /// ([`EngineBindings::launch_gone`]); without a private root nothing is
    /// launched.
    fn tensorrt_llm_plan(
        &self,
        work: &InitializeWork,
        effective: &capyctl_config::effective::EffectiveDeployment,
        endpoint: &reqwest::Url,
    ) -> Result<capyctl_adapters::tensorrt_llm::PlanInputTensorrtLlm, CoordinatorError> {
        let refuse = |what: String| {
            CoordinatorError::Service(format!("cannot build a TensorRT-LLM launch plan: {what}"))
        };
        let port = endpoint
            .port()
            .ok_or_else(|| refuse("the leased endpoint names no port".into()))?;
        let launch_dir = self
            .rendezvous
            .as_ref()
            .and_then(|root| root.launch_dir(work.incarnation()))
            .ok_or_else(|| {
                refuse("the private per-launch directory is not this user's with mode 0700".into())
            })?;
        capyctl_adapters::tensorrt_llm::plan_from_effective(
            effective,
            port,
            crate::engine_logs::standalone_log_path(
                &self.log_dir,
                &work.fence().deployment_id,
                work.incarnation(),
            )
            .to_string_lossy()
            .into_owned(),
            &launch_dir,
        )
        .map_err(|error| refuse(error.to_string()))
    }
}

/// ADR 0023 §3: before a TensorFold launch, clear the build locks a killed
/// build left in its version's private directory, then read the build state
/// again. `recorded` is every process recorded for a launch this role still
/// retains; while any of them may run, it may be building there and nothing
/// is removed. Called under the owner, so no launch records a process (and
/// so starts) meanwhile. Any other spec is left alone.
pub(crate) fn clear_stale_build_locks(
    spec: &mut AdapterSpec,
    recorded: &[capyctl_domain::completion::ProcessIdentity],
) {
    let AdapterSpec::Tensorfold {
        launch: Some(launch),
        extensions_built,
        ..
    } = spec
    else {
        return;
    };
    let Some(dir) = launch.extensions_dir.as_deref().map(std::path::Path::new) else {
        return;
    };
    if capyctl_agent::engine_cache::clear_stale_locks(dir, recorded) > 0 {
        *extensions_built = capyctl_agent::engine_cache::has_build(dir);
    }
}

/// SPEC §8.2 / ADR 0014 A25 / T52: only the current physical/ceiling pair
/// proves a tighter cgroup. A frozen denominator is not the current ceiling.
fn check_engine_share_total(
    frozen: i64,
    physical: i64,
    ceiling: i64,
) -> Result<(), CoordinatorError> {
    if physical > ceiling {
        return Err(CoordinatorError::Service(format!(
            "fixed_share_total_exceeds_ceiling: engine memory total {physical} bytes exceeds the current {ceiling}-byte memory ceiling; run the role outside the tighter memory limit, or remove engine_config.memory.share and let the engine size itself"
        )));
    }
    if physical != frozen {
        return Err(CoordinatorError::Service(format!(
            "fixed_share_memory_total_changed: physical memory total changed from {frozen} to {physical} bytes since the deployment was made; deploy it again"
        )));
    }
    Ok(())
}

/// ADR 0037 §§7, 11: an embedded launch's engine tracing, from this role's
/// host setting, its engine and registered build, the deployment's or the
/// embedded host's zero retention, and (only when everything else would
/// trace) the shape of its environment. An embedded launch is never a
/// multi-node group member.
fn embedded_engine_tracing(
    effective: &capyctl_config::effective::EffectiveDeployment,
) -> capyctl_adapters::engine_tracing::EngineTracing {
    use capyctl_config::lmcache::Retention;
    capyctl_agent::tracing_install::decide_launch(
        effective.profile.engine,
        &effective.profile.build_fingerprint,
        std::path::Path::new(&effective.profile.executable),
        effective.retention == Retention::Zero || effective.host.retention == Retention::Zero,
        false,
    )
}

impl EngineBindings for ProfileBindings {
    /// SPEC §8.2 / T21: a signalled stop never runs the entry's exit handler,
    /// so the gone launch's rendezvous directory is removed here, on the same
    /// verified cleanup evidence a host removes it on.
    fn launch_gone(&self, incarnation: &str) {
        if let Some(root) = &self.rendezvous {
            root.retire(incarnation);
        }
        // ADR 0033 §4 (lifecycle design §1.8): the launch's private LMCache
        // directory goes with it, on the same verified evidence.
        if let Some(root) = &self.lmcache {
            root.retire(incarnation);
        }
    }

    fn checkpoint_verifier(
        &self,
    ) -> Option<std::sync::Arc<capyctl_agent::checkpoint::CheckpointVerifier>> {
        Some(self.checkpoints.clone())
    }
    fn validate_launch_prerequisites(
        &self,
        effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<(), CoordinatorError> {
        if effective.profile.engine != Engine::Sglang {
            return Ok(());
        }
        let host = self
            .placement_inventory
            .as_ref()
            .filter(|host| host.device_inventory_digest.is_some())
            .ok_or(CoordinatorError::PlacementInventoryUnavailable)?;
        for selected in &effective.selected_devices {
            let accepted = effective.host.devices.get(&selected.id);
            let published = host.devices.get(&selected.id);
            if accepted.and_then(|device| device.physical_gpu_uuid.as_ref())
                != published.and_then(|device| device.physical_gpu_uuid.as_ref())
                || published.is_none()
            {
                return Err(CoordinatorError::PlacementInventoryChanged);
            }
        }
        Ok(())
    }

    fn spec(&self, work: &InitializeWork) -> Result<AdapterSpec, CoordinatorError> {
        self.validate_launch_prerequisites(work.effective())?;
        self.build_spec(work, self.placement_inventory.as_ref(), false, None)
    }

    fn spec_retained(&self, work: &InitializeWork) -> Result<AdapterSpec, CoordinatorError> {
        // Adoption, observation and Stop must remain possible without publication.
        // A restart-parked wake can relaunch: only a validated current publication
        // may authorize that descriptor, never the accepted snapshot.
        let (publication, refusal) = match self.validate_launch_prerequisites(work.effective()) {
            Ok(()) => (self.placement_inventory.as_ref(), None),
            Err(CoordinatorError::PlacementInventoryChanged) => {
                (None, Some("placement_inventory_changed"))
            }
            Err(_) => (None, Some("placement_inventory_unpublished")),
        };
        self.build_spec(work, publication, true, refusal)
    }
}

impl ProfileBindings {
    fn build_spec(
        &self,
        work: &InitializeWork,
        placement_inventory: Option<&capyctl_config::effective::HostPolicy>,
        retained: bool,
        placement_refusal: Option<&'static str>,
    ) -> Result<AdapterSpec, CoordinatorError> {
        let effective = work.effective();
        let profile = &effective.profile;
        match profile.engine {
            Engine::Vllm => {
                // The frozen binding records the authority the lease reserved, not a
                // URL; the adapter talks HTTP to it over loopback (Spec §3).
                let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "frozen binding endpoint names no address: {}",
                        work.endpoint()
                    ))
                })?;
                // ADR 0037 §§7, 11: the embedded launch's engine tracing, decided
                // here as a host agent decides its own, and rendered by its plan.
                let engine_tracing = embedded_engine_tracing(effective);
                // Discrete GPU design §6: sized against the card's total.
                let mut launch = self.vllm_plan(work, &self.sized(work)?)?;
                launch.engine_tracing = capyctl_adapters::engine_tracing::VllmTrace::for_launch(
                    &engine_tracing,
                    &effective.name,
                    work.instance_index(),
                );
                Ok(AdapterSpec::Vllm {
                    endpoint,
                    // The adapter talks to the engine with the same per-launch key
                    // the child is given, and the driver factory stores it before
                    // the builder is constructed.
                    api_key: None,
                    fingerprint: profile.build_fingerprint.clone(),
                    // SPEC §9.1 / T21 / ADR 0012: deep parking is on unless the
                    // host opts out, and SPEC §6.2 keeps sleep calls away from a
                    // restart-only deployment. The same rule the host agent uses,
                    // so the embedded and remote paths cannot disagree.
                    policy: capyctl_adapters::vllm::park_policy(effective),
                    // Readiness is the served id appearing in the engine's model
                    // list, so the adapter must use the route the deployment serves
                    // rather than the checkpoint path.
                    model_id: effective
                        .routes
                        .first()
                        .cloned()
                        .unwrap_or_else(|| effective.name.clone()),
                    launch: Some(launch),
                    // SPEC §13.3: local-only is not unauthenticated. One fresh key
                    // per launch, hex so it survives an environment variable; the
                    // driver factory seals it under the binding before the builder
                    // is handed it.
                    engine_key: Some(hex::encode(capyctl_store::secrets::new_engine_key())),
                    // SPEC §9.1 / T21, ADR 0012: a second fresh key for the
                    // admin role, sealed beside the inference key like SGLang's
                    // two roles. The guard keys the development and control
                    // routes with it alone, so the inference key ingress holds
                    // cannot sleep, wake or reload the engine. The remote host
                    // agent keys its vLLM launches the same way.
                    admin_key: Some(hex::encode(capyctl_store::secrets::new_engine_key())),
                    // ADR 0010, discrete GPU design §5: `host_backed` parks at
                    // sleep level 1, fixed by the frozen residency.
                    residency: effective.residency,
                    // ADR 0030 §1, §6: readiness and the wake canary follow
                    // the deployment's API.
                    api: effective.api,
                    // ADR 0033 §§3, 6: the store's grant (or its reason off).
                    lmcache: self.lmcache(work, effective)?,
                    engine_tracing,
                })
            }
            Engine::Sglang => {
                // The pinned native builder refuses anything the frozen profile
                // does not name, and maps its refusals onto this error type.
                // The credential references name the two fresh keys this spec
                // carries, so the store rows the factory seals can be traced
                // back to the launch that used them.
                let binding = work.binding_id();
                let inference_ref = format!("sglang-inference-{binding}");
                let admin_ref = format!("sglang-admin-{binding}");
                // The served name is the deployment's route, the same rule the
                // vLLM branch follows (Spec §3): clients request the route the
                // deployment serves, never a derived binding artifact.
                let served_name = effective.routes.first().cloned().ok_or_else(|| {
                    CoordinatorError::Service("the deployment serves no route".into())
                })?;
                let mut launch_effective = if retained {
                    effective.clone()
                } else {
                    self.sized(work)?
                };
                launch_effective.host.device_inventory_digest =
                    placement_inventory.and_then(|host| host.device_inventory_digest.clone());
                if let Some(host) = placement_inventory {
                    for selected in &effective.selected_devices {
                        if let Some(device) = host.devices.get(&selected.id) {
                            if let Some(accepted) =
                                launch_effective.host.devices.get_mut(&selected.id)
                            {
                                accepted.physical_gpu_uuid = device.physical_gpu_uuid.clone();
                            }
                        }
                    }
                }
                let frozen = Box::new(
                    crate::native_launch::frozen_for_launch(
                        work,
                        &launch_effective,
                        served_name,
                        inference_ref.clone(),
                        admin_ref.clone(),
                    )?
                    .with_placement_refusal(placement_refusal),
                );
                // SPEC §9.2 (W5): a memory-saver launch is parked and restored
                // through the saver observation it enrolls; a restart-only one
                // has nothing to observe and never parks.
                let observer = match (&self.saver, frozen.settings().memory_saver) {
                    (Some(saver), true) => Some(std::sync::Arc::new(
                        capyctl_agent::native_execution::LaunchSglangObserver::new(saver.clone()),
                    )
                        as std::sync::Arc<dyn capyctl_adapters::sglang::SglangRuntimeObserver>),
                    _ => None,
                };
                Ok(AdapterSpec::Sglang {
                    // ADR 0037 §§7, 11: on, Initialize names the collector in
                    // the descriptor.
                    engine_tracing: embedded_engine_tracing(effective),
                    frozen,
                    // SPEC §13.3: one fresh key per role, hex so it survives the
                    // factory's decode-and-seal; the resolved-spawn factory
                    // stores both under the binding before the builder runs.
                    inference: hex::encode(capyctl_store::secrets::new_engine_key()),
                    admin: hex::encode(capyctl_store::secrets::new_engine_key()),
                    observer,
                    // The wrapper is capyctl's own protected entrypoint in this
                    // installation's runtime directory, the same directory that
                    // holds the vLLM guard middleware. Rendering revalidates the
                    // path immediately before use, so a directory that does not
                    // carry it refuses the launch rather than half-running.
                    wrapper: Some(self.runtime_dir.join("sglang_entry.py")),
                    // The engine's own output, one file per incarnation, next
                    // to every other engine's log.
                    log: Some(
                        crate::engine_logs::standalone_log_path(
                            &self.log_dir,
                            &work.fence().deployment_id,
                            work.incarnation(),
                        )
                        .to_string_lossy()
                        .into_owned(),
                    ),
                    // The coordinator session is not the bindings' to know; the
                    // resolved-spawn factory threads it under the owner lock.
                    session: None,
                    // ADR 0014 §8, SPEC §8.2: the host's approvals, which the
                    // entry applies to what the extras resolve to.
                    extra_approvals: Some(capyctl_config::engine_policy::extra_approvals_document(
                        &effective.profile.security.approved_options,
                        &effective.profile.security.approved_paths,
                        effective.profile.security.trust_remote_code,
                    )),
                    // SPEC §8.2 / T21: the launch's rendezvous directory in
                    // the private root, never the entry's `/tmp` fallback
                    // while the root is private.
                    rendezvous: self
                        .rendezvous
                        .as_ref()
                        .and_then(|root| root.launch_dir(work.incarnation())),
                    // ADR 0030 §3: readiness and the canary follow the
                    // deployment's API.
                    api: effective.api,
                    // ADR 0033 §§3, 6: the store's grant (or its reason off).
                    lmcache: self.lmcache(work, effective)?,
                })
            }
            Engine::Tensorfold => {
                let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "frozen binding endpoint names no address: {}",
                        work.endpoint()
                    ))
                })?;
                let (launch, extensions_built) = self.tensorfold_plan(work, &self.sized(work)?)?;
                Ok(AdapterSpec::Tensorfold {
                    endpoint,
                    fingerprint: profile.build_fingerprint.clone(),
                    model_id: effective
                        .routes
                        .first()
                        .cloned()
                        .unwrap_or_else(|| effective.name.clone()),
                    line: profile.line,
                    launch: Some(launch),
                    extensions_built,
                })
            }
            Engine::Llamacpp => {
                let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "frozen binding endpoint names no address: {}",
                        work.endpoint()
                    ))
                })?;
                let launch = self.llamacpp_plan(work, &self.sized(work)?)?;
                Ok(AdapterSpec::Llamacpp {
                    endpoint,
                    fingerprint: profile.build_fingerprint.clone(),
                    // Readiness waits for the route the deployment serves.
                    model_id: launch.served_model_name.clone(),
                    launch: Some(launch),
                    // ADR 0030 §3: readiness and the canary follow the
                    // deployment's API.
                    api: effective.api,
                })
            }
            Engine::Custom => {
                let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "frozen binding endpoint names no address: {}",
                        work.endpoint()
                    ))
                })?;
                let manifest = &profile
                    .custom
                    .as_ref()
                    .ok_or_else(|| {
                        CoordinatorError::Service(
                            "the frozen custom profile carries no manifest".into(),
                        )
                    })?
                    .manifest;
                // ADR 0031 §7: a fresh key per launch, only when the
                // manifest places `{api_key}`; the resolved-spawn factory
                // seals it under the binding before the builder runs, and
                // the resolver hands it to the plan.
                let api_key = manifest
                    .uses_api_key()
                    .then(|| hex::encode(capyctl_store::secrets::new_engine_key()));
                let launch = self.custom_plan(work, &self.sized(work)?, &endpoint)?;
                Ok(AdapterSpec::Custom {
                    fingerprint: profile.build_fingerprint.clone(),
                    // ADR 0031 §5: the probe asks for the route served.
                    model_id: launch.values.served_name.clone(),
                    api: manifest.api,
                    // ADR 0041 §4: readiness follows the frozen manifest.
                    field_types: manifest.field_types.clone().unwrap_or_default(),
                    inputs: manifest.extraction_inputs().to_vec(),
                    idle: manifest.idle.clone(),
                    health: manifest.health.clone(),
                    endpoint,
                    launch: Some(launch),
                    api_key,
                })
            }
            Engine::TensorrtLlm => {
                let endpoint = crate::port::engine_url(work.endpoint()).ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "frozen binding endpoint names no address: {}",
                        work.endpoint()
                    ))
                })?;
                // ADR 0038 §3, §9: no key; the engine listens on loopback.
                let launch = self.tensorrt_llm_plan(work, &self.sized(work)?, &endpoint)?;
                Ok(AdapterSpec::TensorrtLlm {
                    endpoint,
                    fingerprint: profile.build_fingerprint.clone(),
                    // ADR 0038 §5: readiness waits for the route served.
                    model_id: launch.served_model_name.clone(),
                    launch: Some(launch),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests;
