//! SPEC §§3, 6, 7, 13: native effects are locally resolved and durably owned.
//! The same SGLang and vLLM adapters and guarded recipes serve embedded and
//! remote hosts. Every engine family shares one launch tail (ingress
//! registration, Initialize, durable readiness, gate publication) and one fresh
//! readiness probe, so recovery behaves the same whichever engine is running.
use crate::{
    checkpoint::{CheckpointError, CheckpointVerifier},
    ingress::{Ingress, IngressScope},
    ingress_identity::{IngressIdentities, NativeCredentials},
    journal::{
        Acceptance, ApprovedLaunch, ExecutionTicket, HostJournal, JournalError,
        LocalExecutionPolicy,
    },
    session::{ExecutionFuture, Provisioned, SessionError, SessionExecution},
};
use keystone_adapters::{
    sglang::{frozen_from_effective, SglangAdapter},
    traits::{
        ChatForward, EngineAdapter, MemberRef, OwnedProcessLaunch, Readiness, RuntimeAction,
        RuntimeCommand,
    },
};
use keystone_config::{
    effective::EffectiveDeployment, engine_policy::Engine, remote_roles::HostConfig,
};
use keystone_domain::completion::{ExecutionIdentities, StepExecutionContext, TransitionToken};
use keystone_domain::group::{GroupEngine, GroupPlan, MemberPlan};
use keystone_protocol::{
    execution::{
        DigestCheckpointPlan, EngineLogTailPlan, MemberAction, MemberCommand, SingleLaunchPlan,
    },
    pb,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

// SPEC §3: vLLM's recipe and guard live in their own module.
mod vllm;
// ADR 0023: TensorFold's plan and adapter.
mod tensorfold;
// ADR 0029: llama.cpp's plan and adapter.
mod llamacpp;
// ADR 0031: custom engines' plan, adapter and loopback check.
mod custom;
// ADR 0035 §§5, 6: launches on several GPUs of this host.
mod local_tp;
// ADR 0023 §6, ADR 0029 §10: the engines' own idle check before Terminate.
mod idle_gate;
// SPEC §§9.1, 10 (W4): remote Park and Restore of a retained launch.
mod residency;
pub use residency::{SaverMapped, SaverResidency, SaverScope, SaverUnavailable};
// SPEC §9.2: the enrolled-scheduler saver source and the embedded observer.
mod saver_source;
pub use saver_source::{EnrolledSaver, LaunchSglangObserver};
// SPEC §13 (WE3 limit 1): pre-effect policy refusals are terminal results.
mod refusal;
// Discrete GPU design §4: the launch check the switch planner agrees with.
pub use refusal::{admit_memory_with, LaunchVerdict};
use refusal::{charges_device, lmcache_ports_free};
// SPEC §§3.1, 7.3 (per-launch claims): host-side co-residence admission.
mod coresidence;
// ADR 0028 §12 (R12): each SGLang group member's saver map, reported by its
// own host on its session.
mod member_savers;
// ADR 0033: the host's half of a launch's LMCache.
mod lmcache;
// ADR 0032 §3: the request abort of a retained SGLang launch, on loopback.
mod request_abort;
// ADR 0037 §7: a launch's engine tracing, decided and frozen when it launches.
mod engine_tracing;
// ADR 0037 §4: the host's lifecycle steps as spans under the server's step.
mod host_spans;

/// The longest one fresh `/v1/models` readiness read may take.
const PROBE_MODELS_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest the fresh chat probe may take. A loaded model answers an
/// eight-token completion well inside this; one that does not is not usable.
const PROBE_CHAT_TIMEOUT: Duration = Duration::from_secs(60);
/// The probe ends this far ahead of its command deadline so its result, not a
/// transport timeout, is what the controller receives.
const PROBE_MARGIN_MS: i64 = 1_000;

#[derive(Default)]
struct SessionAuthority {
    session: Option<u64>,
    /// Per-launch claims: the command whose persisted readiness opened each
    /// retained launch's gate in this session, keyed by the launch's owned
    /// handle. Launches co-reside, so one launch's readiness never stands in
    /// for, or revokes, another's.
    ready: std::collections::BTreeMap<String, String>,
}
#[derive(Clone)]
pub struct NativeHostExecution {
    journal: Arc<HostJournal>,
    ingress: Arc<Ingress>,
    identities: Arc<IngressIdentities>,
    host_id: String,
    controller_id: String,
    runtime_dir: PathBuf,
    log_dir: PathBuf,
    /// ADR 0018 §3: the accepted, pending and previous runtime profile sets,
    /// each with its inventory and the installations registered for it
    /// (ADR 0008: installation fingerprints, drift, launch-time probes).
    /// `config` above keeps the role-local settings only.
    profiles: Arc<crate::profiles::HostProfiles>,
    /// ADR 0018 §3; SPEC §13.2: journal-bound approved sets for retained
    /// launches, keyed by their exact command digest. Load before policy
    /// callbacks: admission calls them while holding the journal's DB lock.
    launch_profiles:
        Arc<Mutex<std::collections::BTreeMap<[u8; 32], Arc<crate::profiles::ProfileSet>>>>,
    authority: Arc<Mutex<SessionAuthority>>,
    /// SGLang saver-map observation for residency evidence. Without one the
    /// host cannot prove an SGLang release or restoration and refuses both.
    saver: Option<Arc<dyn SaverResidency>>,
    /// SPEC §10, D9: loopback engine load scrapes of Ready scopes.
    load: Option<Arc<crate::load::LoadReporter>>,
    /// ADR 0014 §7 (WE3): this host's checkpoint digests and stat cache.
    checkpoints: Arc<CheckpointVerifier>,
    /// ADR 0007: per-process resident memory reported beside availability,
    /// so the server can credit resident engines instead of counting them
    /// twice (found live 2026-09-23, matrix M33). `None` reports none.
    residency: Option<Arc<crate::process_residency::ResidencySampler>>,
    /// SPEC §8.2 / T21: the private root SGLang launches keep their file
    /// rendezvous in, removed per launch on gone evidence. `None`: the entry
    /// uses its own temporary directory, removed only at interpreter exit.
    rendezvous: Option<crate::rendezvous::RendezvousRoot>,
    /// ADR 0023 §3: the private root TensorFold launches build extensions in;
    /// ADR 0029 §6: llama.cpp's private configuration and cache directories.
    engine_cache: Option<crate::engine_cache::EngineCacheRoot>,
    /// ADR 0029 §6: the root `/etc/llama.cpp/config.ini` is looked for under
    /// before a llama.cpp launch (`/`; tests name their own).
    llamacpp_system_root: PathBuf,
    /// SPEC §13.2: commands whose slow admission (checkpoint hashing, the
    /// installation measurement, the capability probe) passed just now,
    /// outside the journal's locks, keyed by their canonical digest. Under the
    /// lock such a command is rechecked cheaply; anything else is admitted in
    /// full there.
    pre_admitted: Arc<Mutex<std::collections::HashMap<[u8; 32], std::time::Instant>>>,
    /// ADR 0008: declared remote model sources, materialized into this host's
    /// model store under its own `model_sources` policy. `None` when the host
    /// document states no usable store, which refuses every request.
    sources: Option<Arc<crate::sources::SourceStore>>,
    /// SPEC §7.2 / ADR 0019: where a device domain's memory is read from. It
    /// runs only when the accepted policy declares a device domain, off the
    /// session loop, so a slow collector never delays a heartbeat.
    gpu: Option<Arc<crate::gpu_memory::CachedGpuSampler>>,
    /// SPEC §13.2, §7.2 (review decision, discrete GPU design §4): the GPU
    /// sample each launch took just before the journal was locked, keyed by the
    /// command's canonical digest. A collector run is bounded at seconds, so it
    /// never runs under the journal's locks; the locked recheck reads this.
    lock_samples: Arc<Mutex<std::collections::HashMap<[u8; 32], LockSample>>>,
    /// ADR 0028 §7, §10 (R11): where group checks read this host's
    /// interfaces and probe its ports.
    probes: crate::host_checks::HostProbes,
    /// ADR 0028 §12 (R12): the latest saver-map facts of this host's SGLang
    /// group members, sampled off the session loop and reported with every
    /// availability refresh.
    member_savers: Arc<member_savers::MemberSavers>,
    /// ADR 0033 §4: the private root of each launch's LMCache directory
    /// (SGLang's connector configuration). `None`: no launch starts a server.
    lmcache_dirs: Option<crate::lmcache_dir::LmcacheDirs>,
    /// ADR 0033 §1: the launch-time check's verdict, kept from admission
    /// for the launch that turns LMCache off before Initialize.
    lmcache_verdicts: Arc<lmcache::LmcacheVerdicts>,
    /// ADR 0033 §12: the load source that samples the LMCache servers.
    host_load: Arc<crate::load::HostLoad>,
    /// ADR 0017 / #235: the connected server's advertised refusal support.
    /// Empty until SessionReady; replaced before each session's commands.
    server_capabilities: Arc<Mutex<Vec<String>>>,
    /// ADR 0037 §4: the tracing the host's lifecycle steps are recorded
    /// with; `None` reads the host role's installed tracing.
    tracing: Option<keystone_trace::Tracing>,
    /// #226 (SPEC §7.2): how a launch on unified memory gives back its
    /// checkpoint's page cache before its engine starts.
    page_cache: Arc<dyn crate::page_cache::PageCacheAdvice>,
    memory: crate::memory::MemoryReader,
}

/// A GPU sample taken for one command before the journal was locked, and when.
type LockSample = (std::time::Instant, Option<crate::gpu_memory::GpuSample>);

/// How long a sample taken before the lock stands for the locked recheck. A
/// launch's last check runs when the engine is spawned, after its durable
/// attempt began; an older sample leaves the device unobserved.
const LOCK_SAMPLE_TTL: Duration = Duration::from_secs(60);
/// A sample this recent is reused instead of running the collector again.
const LOCK_SAMPLE_REUSE: Duration = Duration::from_secs(1);

/// Where the memory half of a launch's admission reads the GPU from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuReading {
    /// Outside the journal's locks: sample the card now (bounded), and keep
    /// the sample for the locked recheck of the same command.
    Now,
    /// Under the journal's locks: the sample this command took just before the
    /// lock. Never a collector run: a slow `nvidia-smi` would stall every
    /// other host operation for its whole bound.
    BeforeLock,
}

/// How long a pre-admission stands for the locked recheck.
const PRE_ADMISSION_TTL: Duration = Duration::from_secs(120);
/// The most pre-admissions held at once.
const MAX_PRE_ADMISSIONS: usize = 256;

/// A native engine the host can both drive and question: every supported
/// family's adapter answers the readiness list and the chat probe.
trait NativeEngine: EngineAdapter + ChatForward {}
impl<T: EngineAdapter + ChatForward> NativeEngine for T {}

/// What a completion or decision probe of a retained launch needs: the
/// adapter that can only question it, its deployment's API (ADR 0030 §1), the
/// served name and the probe's bound.
type RetainedProbe = (
    Box<dyn NativeEngine>,
    keystone_config::effective::DeploymentApi,
    String,
    Duration,
    Vec<keystone_config::extractions::FieldType>,
);

/// The engine-specific half of a launch, built from local policy before the
/// durable attempt begins. Building it has no effect.
enum PreparedLaunch {
    Sglang(Box<keystone_domain::launch::NativeLaunch>),
    Vllm(Box<keystone_adapters::vllm::PlanInputVllm>),
    /// The plan and whether its extensions are already built.
    Tensorfold(Box<(keystone_adapters::tensorfold::PlanInputTensorfold, bool)>),
    Llamacpp(Box<keystone_adapters::llamacpp::PlanInputLlamacpp>),
    /// ADR 0031: the plan, keyed when the manifest uses `{api_key}`.
    Custom(Box<keystone_adapters::custom::PlanInputCustom>),
}

impl NativeHostExecution {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        journal: Arc<HostJournal>,
        ingress: Arc<Ingress>,
        identities: Arc<IngressIdentities>,
        config: HostConfig,
        host_id: String,
        controller_id: String,
        runtime_dir: PathBuf,
        log_dir: PathBuf,
        mut inventory: pb::ReportInventory,
    ) -> Arc<Self> {
        // SPEC §§3.1, 7.3: this executor keeps one journal claim per launch
        // and admits each beside the others, so it says so in every
        // publication; the controller then places co-resident launches here.
        // ADR 0013 §5 (journal v5): it also fences each instance of a
        // deployment on its own, so instances of one deployment may share it.
        inventory.launch_claims = crate::journal::PER_INSTANCE_CLAIMS.into();
        // ADR 0018 §3: plans name the document they were approved under by
        // this fingerprint; the role's startup inventory already carries it.
        inventory.policy_fingerprint =
            keystone_config::remote_resources::policy_fingerprint(&config.document);
        let profiles = crate::profiles::HostProfiles::new(crate::profiles::ProfileSet::new(
            config.clone(),
            inventory,
        ));
        let mut launch_profiles = std::collections::BTreeMap::new();
        match journal.claimed_launches("") {
            Ok(claims) => {
                for claim in claims {
                    match journal.launch_profile(&claim.command) {
                        Ok(Some(set)) => {
                            launch_profiles.insert(claim.command.identity.payload_digest, Arc::new(set));
                        }
                        Ok(None) => {}
                        Err(_) => keystone_domain::role_log::notice(
                            keystone_domain::role_log::Level::Notice,
                            &format!("retained launch {}: approved policy snapshot could not be read; readiness stays unproven", claim.command.identity.command_id),
                        ),
                    }
                }
            }
            Err(_) => keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Notice,
                "retained launch policy snapshots could not be read; readiness stays unproven",
            ),
        }
        // The host document's period, bounded when it was parsed (D9: 250 ms
        // to 5 s), so a reporter is never refused for it here. ADR 0031 §6:
        // a custom engine's load is its manifest's idle signal, never a
        // built-in family's `/metrics`; each ingress entry carries the signal
        // frozen with its launch (`Ingress::bind_handle`).
        // ADR 0033 §12: and each Ready or parked launch's LMCache server.
        let host_load = crate::load::HostLoad::new(ingress.clone(), journal.clone());
        let load = crate::load::LoadReporter::new(host_load.clone(), host_id.clone())
            .and_then(|reporter| reporter.with_interval(config.load_report_interval))
            .ok()
            .map(Arc::new);
        // ADR 0008: the store and policy come from this host's own approved
        // document; token references resolve from `<state_dir>/secrets`.
        let sources = keystone_config::remote_resources::local_host_document(&config.document)
            .ok()
            .and_then(|host| keystone_config::effective::normalize_host_policy(&host).ok())
            .map(|policy| {
                crate::sources::SourceStore::new(
                    policy.model_sources.root(&policy.model_store),
                    policy.model_sources.clone(),
                    Some(config.state_dir.join("secrets")),
                )
            });
        // ADR 0014 §7 (amendment of 2026-10-08): this host's own policy on
        // trusting a declared digest, from its approved document (flag > env >
        // YAML > default, resolved at start; off unless stated).
        let checkpoints = CheckpointVerifier::in_memory();
        checkpoints.set_declared_trust(keystone_config::model_settings::trusts_declared_digest(
            &config.document,
        ));
        let this = Arc::new(Self {
            sources,
            load,
            journal,
            ingress,
            identities,
            host_id,
            controller_id,
            runtime_dir,
            log_dir,
            profiles,
            launch_profiles: Arc::new(Mutex::new(launch_profiles)),
            authority: Arc::new(Mutex::new(SessionAuthority::default())),
            saver: None,
            checkpoints: Arc::new(checkpoints),
            residency: None,
            rendezvous: None,
            engine_cache: None,
            llamacpp_system_root: PathBuf::from(keystone_config::llamacpp::SYSTEM_ROOT),
            pre_admitted: Arc::new(Mutex::new(std::collections::HashMap::new())),
            lock_samples: Arc::new(Mutex::new(std::collections::HashMap::new())),
            probes: Default::default(),
            member_savers: Arc::default(),
            gpu: Some(crate::gpu_memory::CachedGpuSampler::new(Arc::new(
                crate::gpu_memory::sample,
            ))),
            lmcache_dirs: None,
            lmcache_verdicts: Arc::default(),
            host_load,
            server_capabilities: Arc::default(),
            tracing: None,
            page_cache: Arc::new(crate::page_cache::Fadvise),
            memory: Arc::new(|| {
                crate::memory::read_host_memory().map_err(|error| error.to_string())
            }),
        });
        this.prime_gpu();
        this
    }

    fn read_host_memory(&self) -> Result<crate::memory::HostMemorySample, String> {
        (self.memory)()
    }

    /// SPEC §7.2: observe physical RAM and the process's bounded capacity
    /// through one source, shared by resolution and native admission.
    pub fn with_memory_reader(
        mut self: Arc<Self>,
        memory: crate::memory::MemoryReader,
    ) -> Arc<Self> {
        Arc::make_mut(&mut self).memory = memory;
        self
    }

    /// Start the first device sample on a host that declares a device
    /// domain, so the session's first inventory is likely to carry it. A
    /// unified host never runs the collector.
    fn prime_gpu(&self) {
        let declared = !device_domains(&self.profiles.accepted().config.document).is_empty();
        if let Some(gpu) = self.gpu.as_ref().filter(|_| declared) {
            let _ = gpu.current();
        }
    }

    /// SPEC §7.2 / ADR 0019: a GPU sample taken now, for a launch's memory
    /// check. The cached reading may predate a victim's verified release by
    /// seconds, and refusing on it would refuse the very launch the switch
    /// planner made room for. `None` (no sampler, a failed or overdue
    /// collector) leaves the device unobserved.
    fn fresh_gpu(&self) -> Option<crate::gpu_memory::GpuSample> {
        self.gpu.as_ref().and_then(|sampler| sampler.fresh())
    }

    /// The GPU sample a launch's memory check reads ([`GpuReading`]). Outside
    /// the journal's locks the card is sampled now and the sample kept for the
    /// command's locked recheck; under the locks only that kept sample is read.
    pub(crate) fn gpu_for(
        &self,
        command: &MemberCommand,
        reading: GpuReading,
    ) -> Option<crate::gpu_memory::GpuSample> {
        let key = command.canonical_digest();
        match reading {
            GpuReading::Now => {
                let sample = self.fresh_gpu();
                if let Ok(mut samples) = self.lock_samples.lock() {
                    samples.retain(|_, (at, _)| at.elapsed() < LOCK_SAMPLE_TTL);
                    if samples.len() < MAX_PRE_ADMISSIONS {
                        samples.insert(key, (std::time::Instant::now(), sample.clone()));
                    }
                }
                sample
            }
            GpuReading::BeforeLock => self.lock_samples.lock().ok().and_then(|samples| {
                samples
                    .get(&key)
                    .filter(|(at, _)| at.elapsed() < LOCK_SAMPLE_TTL)
                    .and_then(|(_, sample)| sample.clone())
            }),
        }
    }

    /// SPEC §13.2 (review decision): sample the GPU for `command` before the
    /// journal is locked, so the locked recheck and the launch it admits read a
    /// sample taken moments ago without running the collector under the lock.
    /// A sample taken within the last second for the same command (its
    /// pre-admission just now) is reused. `None` when the launch charges no
    /// device domain, or when the card is unobserved.
    pub(crate) fn sample_before_lock(
        &self,
        command: &MemberCommand,
    ) -> Option<crate::gpu_memory::GpuSample> {
        command.action.launch_plan()?;
        let effective = self.resolve(command).ok()?;
        if !charges_device(&effective) {
            return None;
        }
        let key = command.canonical_digest();
        if let Some(recent) = self.lock_samples.lock().ok().and_then(|samples| {
            samples
                .get(&key)
                .filter(|(at, _)| at.elapsed() < LOCK_SAMPLE_REUSE)
                .map(|(_, sample)| sample.clone())
        }) {
            return recent;
        }
        self.gpu_for(command, GpuReading::Now)
    }

    /// SPEC §13.2: run the slow half of a command's admission outside the
    /// journal's locks. A launch runs its whole admission; a Park runs the
    /// installation measurement and capability probe its tier depends on. A
    /// pass is remembered for the cheap recheck under the lock.
    fn pre_admit(&self, command: &MemberCommand) -> Result<(), LaunchVerdict> {
        // ADR 0033 §3 (lifecycle design §1.6): the grant's two LMCache ports
        // must be free too. Probed here, before acceptance, and never at the
        // engine's spawn, when the launch's own server already holds them.
        lmcache_ports_free(command)?;
        if self.pre_admitted(command) {
            return Ok(());
        }
        match &command.action {
            MemberAction::LaunchSingle(plan) | MemberAction::Launch { member: plan, .. } => {
                self.admit_launch_full(command, plan, GpuReading::Now)?
            }
            MemberAction::Park { owned_handle } | MemberAction::Restore { owned_handle, .. } => {
                let owner = self
                    .journal
                    .retained_command(owned_handle)
                    .map_err(|_| LaunchVerdict::Refused("unauthorized"))?;
                let Some(plan) = owner
                    .action
                    .launch_plan()
                    .filter(|_| crate::journal::parks_in_place(&owner))
                else {
                    return Err(LaunchVerdict::Refused("unauthorized"));
                };
                let effective = self
                    .resolve_retained(&owner)
                    .map_err(|_| LaunchVerdict::Refused("unauthorized"))?;
                // ADR 0033 §7: a restart-park stops the engine; nothing of
                // a sleep is driven, so no parking capability is needed.
                if let Some(reason) = (!self.restart_parks(&owner, &effective))
                    .then(|| self.park_capability(&effective, &plan.profile_name))
                    .flatten()
                {
                    return Err(LaunchVerdict::Refused(reason));
                }
            }
            _ => return Ok(()),
        }
        let mut admitted = self
            .pre_admitted
            .lock()
            .map_err(|_| LaunchVerdict::Uncertain)?;
        admitted.retain(|_, at| at.elapsed() < PRE_ADMISSION_TTL);
        if admitted.len() >= MAX_PRE_ADMISSIONS {
            return Ok(());
        }
        admitted.insert(command.canonical_digest(), std::time::Instant::now());
        Ok(())
    }

    /// Whether `command` passed its slow admission moments ago.
    fn pre_admitted(&self, command: &MemberCommand) -> bool {
        self.pre_admitted.lock().is_ok_and(|admitted| {
            admitted
                .get(&command.canonical_digest())
                .is_some_and(|at| at.elapsed() < PRE_ADMISSION_TTL)
        })
    }
    /// ADR 0007: report each GPU process's resident memory with every
    /// availability refresh (`process_residency`). ADR 0033 §6: the same
    /// sampler gives the LMCache servers' GPU memory.
    pub fn with_process_residency(
        mut self: Arc<Self>,
        sampler: Arc<crate::process_residency::ResidencySampler>,
    ) -> Arc<Self> {
        let journal = self.journal.clone();
        sampler.set_owned_processes(Arc::new(move || {
            journal.with_claimed_processes(<[_]>::to_vec).ok()
        }));
        self.host_load.set_residency(sampler.clone());
        Arc::make_mut(&mut self).residency = Some(sampler);
        self
    }
    /// ADR 0033 §4: each launch's LMCache keeps SGLang's connector
    /// configuration in `<dir>/<incarnation>` (the role creates `dir` 0700),
    /// removed once the launch is proved gone.
    pub fn with_lmcache_dirs(mut self: Arc<Self>, dir: PathBuf) -> Arc<Self> {
        Arc::make_mut(&mut self).lmcache_dirs = Some(crate::lmcache_dir::LmcacheDirs::new(dir));
        self
    }
    /// SPEC §7.2 / ADR 0019: read device domains through `sampler` instead
    /// of `nvidia-smi`.
    pub fn with_gpu_sampler(
        mut self: Arc<Self>,
        sampler: Arc<crate::gpu_memory::GpuSampler>,
    ) -> Arc<Self> {
        Arc::make_mut(&mut self).gpu = Some(crate::gpu_memory::CachedGpuSampler::new(sampler));
        self.prime_gpu();
        self
    }
    /// ADR 0018 §3: the host's runtime profile sets, shared with the live
    /// session and the local control handler.
    pub fn profiles(&self) -> Arc<crate::profiles::HostProfiles> {
        self.profiles.clone()
    }

    /// ADR 0008: the installations registered for the document `plan` was
    /// approved under; the accepted set's for a plan that names none of the
    /// held documents (a legacy retained launch).
    fn installations_for(
        &self,
        plan: &SingleLaunchPlan,
    ) -> Arc<crate::installation::InstallationRegistry> {
        self.profiles
            .for_fingerprint(&plan.host_policy_fingerprint)
            .unwrap_or_else(|| self.profiles.accepted())
            .installations
            .clone()
    }

    /// ADR 0014 §7, owner decision Q9: keep the per-host checkpoint stat cache
    /// in this private directory, so a restarted agent verifies an unchanged
    /// checkpoint without hashing it in full again.
    pub fn with_checkpoint_cache(mut self: Arc<Self>, dir: PathBuf) -> Arc<Self> {
        let checkpoints = CheckpointVerifier::with_cache_dir(dir);
        checkpoints.set_declared_trust(self.checkpoints.trusts_declared());
        Arc::make_mut(&mut self).checkpoints = Arc::new(checkpoints);
        self
    }

    /// #226: give back a launch's checkpoint page cache through `advice`
    /// instead of `posix_fadvise` (tests observe the files a launch advised).
    #[doc(hidden)]
    pub fn with_page_cache_advice(
        mut self: Arc<Self>,
        advice: Arc<dyn crate::page_cache::PageCacheAdvice>,
    ) -> Arc<Self> {
        Arc::make_mut(&mut self).page_cache = advice;
        self
    }

    /// #226 (SPEC §7.2): right before an engine starts, after its checkpoint
    /// was last read here, give back that checkpoint's page cache when the
    /// engine starts on unified memory (`crate::page_cache`). Best effort: it
    /// never fails or refuses the launch.
    pub(crate) async fn drop_page_cache(&self, effective: &EffectiveDeployment, deployment: &str) {
        let effective = effective.clone();
        let advice = self.page_cache.clone();
        let deployment = deployment.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            crate::page_cache::before_launch(&effective, advice.as_ref(), &deployment)
        })
        .await;
    }
    /// ADR 0008: materialize model sources through this store instead of the
    /// one built from the host document (tests serve a loopback origin).
    pub fn with_model_sources(
        mut self: Arc<Self>,
        store: Arc<crate::sources::SourceStore>,
    ) -> Arc<Self> {
        Arc::make_mut(&mut self).sources = Some(store);
        self
    }
    /// SPEC §8.2 / T21 (found live 2026-09-23): SGLang launches keep their file
    /// rendezvous in `<dir>/<incarnation>` (the role creates `dir` 0700), and
    /// Terminate removes it once the group is proved gone.
    pub fn with_rendezvous_root(mut self: Arc<Self>, dir: PathBuf) -> Arc<Self> {
        Arc::make_mut(&mut self).rendezvous = Some(crate::rendezvous::RendezvousRoot::new(dir));
        self
    }
    /// ADR 0023 §3: where TensorFold launches keep their extension builds;
    /// ADR 0029 §6: and llama.cpp launches their private configuration and
    /// cache directories.
    pub fn with_engine_cache_root(mut self: Arc<Self>, dir: PathBuf) -> Arc<Self> {
        Arc::make_mut(&mut self).engine_cache =
            Some(crate::engine_cache::EngineCacheRoot::new(dir));
        self
    }
    /// ADR 0029 §6: look for `etc/llama.cpp/config.ini` under `root` instead
    /// of `/`. Tests only: the result must not depend on the machine.
    #[doc(hidden)]
    pub fn with_llamacpp_system_root(mut self: Arc<Self>, root: PathBuf) -> Arc<Self> {
        Arc::make_mut(&mut self).llamacpp_system_root = root;
        self
    }
    /// ADR 0028 §7, §10: read interfaces and probe ports through `probes`
    /// instead of the host's own. Tests only: a test host holds documentation
    /// addresses no machine has.
    #[doc(hidden)]
    pub fn with_host_probes(
        mut self: Arc<Self>,
        probes: crate::host_checks::HostProbes,
    ) -> Arc<Self> {
        Arc::make_mut(&mut self).probes = probes;
        self
    }
    /// Attach the SGLang saver observation source residency evidence needs.
    pub fn with_saver_residency(mut self: Arc<Self>, saver: Arc<dyn SaverResidency>) -> Arc<Self> {
        Arc::make_mut(&mut self).saver = Some(saver);
        self
    }
    /// ADR 0037 §4: record the host's lifecycle steps with `tracing` instead
    /// of the host role's installed tracing (a test's capture).
    pub fn with_tracing(mut self: Arc<Self>, tracing: keystone_trace::Tracing) -> Arc<Self> {
        Arc::make_mut(&mut self).tracing = Some(tracing);
        self
    }
    fn tracing(&self) -> keystone_trace::Tracing {
        self.tracing
            .clone()
            .unwrap_or_else(crate::host_tracing::get)
    }
    /// ADR 0037 §§4, 6: a command's effect with its host steps recorded as
    /// children of the server step its envelope named. A launch, wake or
    /// park is one step around the whole effect, ending with the outcome its
    /// result shows; a Terminate records its own steps inside.
    async fn traced_effect(
        self,
        session: u64,
        command: MemberCommand,
        trace_parent: Option<String>,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        let trace = host_spans::StepTrace::new(self.tracing(), trace_parent.as_deref());
        let mut step =
            host_spans::whole_step(&command.action).map(|name| (name, trace.step(name, &command)));
        let result = self
            .interruptible_effect(session, command, trace, None)
            .await;
        if let (Some((name, step)), Ok(result)) = (step.as_mut(), &result) {
            let (outcome, code) = host_spans::whole_outcome(*name, result);
            step.end(outcome, code);
        }
        result
    }

    async fn interruptible_effect(
        self,
        session: u64,
        command: MemberCommand,
        trace: host_spans::StepTrace,
        progress: Option<crate::session::ProgressReporter>,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        let handle = match &command.action {
            MemberAction::LaunchSingle(_) | MemberAction::Launch { .. } => {
                Some(command.identity.command_id.clone())
            }
            MemberAction::Probe { owned_handle, .. }
            | MemberAction::Park { owned_handle }
            | MemberAction::Restore { owned_handle, .. } => Some(owned_handle.clone()),
            _ => None,
        };
        let Some(handle) = handle else {
            return self.effect(session, command, trace).await;
        };
        let journal = self.journal.clone();
        let checked = Arc::new(command.clone());
        let report = progress.filter(|_| {
            command.action.launch_plan().is_some()
                && self.server_capabilities.lock().is_ok_and(|caps| {
                    caps.iter()
                        .any(|cap| cap == keystone_protocol::capabilities::STOP_DURING_INITIALIZE)
                })
        });
        let effect = self.effect(session, command, trace);
        tokio::pin!(effect);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                result = &mut effect => return result,
                _ = tick.tick() => {
                    let inspect_journal = journal.clone();
                    let inspect_command = checked.clone();
                    let inspect_handle = handle.clone();
                    let reporting = report.is_some();
                    let observed = tokio::task::spawn_blocking(move || {
                        let interrupted = inspect_journal.precheck(session, &inspect_command).is_ok_and(|fresh| !fresh)
                            && inspect_journal.initialization_interrupted(&inspect_handle).unwrap_or(false);
                        let ownership = if reporting && !interrupted {
                            inspect_journal.initialization_progress(&inspect_command).ok().flatten()
                        } else {
                            None
                        };
                        (interrupted, ownership)
                    }).await.map_err(|_| SessionError)?;
                    if observed.0 {
                        // Dropping the native future cancels its HTTP readiness
                        // or canary probe. Durable launch tools remain fenced
                        // even if a blocking spawn is still finishing.
                        let mut result = journal.execution_result(
                            &checked.identity.command_id, keystone_protocol::now_unix_ms(),
                        ).map_err(|_| SessionError)?;
                        result.model_usable = false;
                        result.kernel_builds.clear();
                        result.probe_extraction = None;
                        return Ok(result);
                    }
                    if let (Some(report), Some(ownership)) = (&report, observed.1) {
                        report(ownership);
                    }
                }
            }
        }
    }
    /// SPEC §§9.1, 13.2: a launch leaving residency loses its readiness
    /// authority, so no replay of an earlier launch or probe reopens its gate.
    fn revoke_ready(&self, owned_handle: &str) -> Result<(), SessionError> {
        self.authority
            .lock()
            .map_err(|_| SessionError)?
            .ready
            .remove(owned_handle);
        Ok(())
    }
    fn publish_ready(
        &self,
        session: u64,
        owned_handle: &str,
        command: &str,
        scope: &IngressScope,
    ) -> Result<(), SessionError> {
        let mut authority = self.authority.lock().map_err(|_| SessionError)?;
        if authority.session != Some(session)
            || self
                .journal
                .initialization_interrupted(owned_handle)
                .map_err(|_| SessionError)?
        {
            return Err(SessionError);
        }
        self.ingress.open(scope).map_err(|_| SessionError)?;
        authority.ready.insert(owned_handle.into(), command.into());
        Ok(())
    }
    fn resolve(&self, command: &MemberCommand) -> Result<EffectiveDeployment, JournalError> {
        self.resolve_as(command, false)
    }
    /// ADR 0018 §3; SPEC §13.2: persist only the exact locally approved set
    /// the accepted launch names, before its durable process attempt.
    fn record_launch_profile(
        &self,
        session: u64,
        command: &MemberCommand,
    ) -> Result<(), JournalError> {
        let plan = command
            .action
            .launch_plan()
            .ok_or(JournalError::Unauthorized)?;
        let set = self
            .profiles
            .for_fingerprint(&plan.host_policy_fingerprint)
            .ok_or(JournalError::Unauthorized)?;
        self.journal.record_launch_profile(session, command, &set)?;
        self.launch_profiles
            .lock()
            .map_err(|_| JournalError::Storage)?
            .insert(command.identity.payload_digest, set);
        Ok(())
    }

    /// A retained launch may recover its own approved set after the host
    /// loses its accepted/pending/previous sets. Never use this for admission.
    fn retained_profile(
        &self,
        owned: &MemberCommand,
    ) -> Result<Option<Arc<crate::profiles::ProfileSet>>, JournalError> {
        let plan = owned
            .action
            .launch_plan()
            .ok_or(JournalError::Unauthorized)?;
        if owned.identity.controller_id != self.controller_id
            || owned.identity.member.host_id != self.host_id
        {
            return Err(JournalError::Unauthorized);
        }
        if let Some(set) = self.profiles.for_fingerprint(&plan.host_policy_fingerprint) {
            return Ok(Some(set));
        }
        let Some(saved) = self
            .launch_profiles
            .lock()
            .map_err(|_| JournalError::Storage)?
            .get(&owned.identity.payload_digest)
            .cloned()
        else {
            return Ok(None);
        };
        if saved.fingerprint != plan.host_policy_fingerprint {
            return Err(JournalError::Conflict);
        }
        let current = self.profiles.accepted();
        let Some(profile) = saved.config.document["runtime_profiles"].get(&plan.profile_name)
        else {
            return Err(JournalError::Conflict);
        };
        // ADR 0018 §§3–4; ADR 0031 §7: an unrelated profile publication
        // cannot strand this launch, but its active profile, credentials,
        // installation and every outside host policy must still be approved.
        if !keystone_config::registration::only_profiles_differ(
            &saved.config.document,
            &current.config.document,
        ) || current.config.document["runtime_profiles"].get(&plan.profile_name) != Some(profile)
        {
            return Ok(None);
        }
        Ok(Some(saved))
    }

    /// The approved configuration of a launch this host already owns, for
    /// probing, parking or restoring it; never for rendering a launch.
    ///
    /// Owner decision 2026-09-22 (upgrades carry pre-E1 state forward): a launch
    /// journaled before ADR 0014 names no `engine_config`, and the host policy
    /// fingerprint it was approved under covered the profile `launch_settings`
    /// the operator had to remove from the host document, so that fingerprint can
    /// never match again. The journaled command is digest-bound and is never
    /// re-signed. Such a retained launch is resolved against today's approved
    /// document instead, which still has to name the same installation,
    /// checkpoint, device and port range, and whose security policy (deep
    /// parking included) governs what may be done to it. Its KV cache is
    /// declared as the Ready total admission reserved: a bound, never rendered.
    fn resolve_retained(&self, owned: &MemberCommand) -> Result<EffectiveDeployment, JournalError> {
        self.resolve_as(owned, true)
    }
    fn resolve_as(
        &self,
        command: &MemberCommand,
        retained: bool,
    ) -> Result<EffectiveDeployment, JournalError> {
        let Some(plan) = command.action.launch_plan() else {
            return Err(JournalError::Unauthorized);
        };
        let config = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| JournalError::Unauthorized)?;
        let legacy = retained
            .then(|| keystone_config::effective::legacy_retained_deployment(&config))
            .flatten();
        // ADR 0018 §3: new work needs a held approved document; retained
        // work may recover its own exact durable set after a host restart.
        let set = if retained {
            self.retained_profile(command)?
        } else {
            self.profiles.for_fingerprint(&plan.host_policy_fingerprint)
        };
        if command.identity.controller_id != self.controller_id
            || command.identity.member.host_id != self.host_id
            || (legacy.is_none() && set.is_none())
        {
            return Err(JournalError::Unauthorized);
        }
        // A legacy retained launch resolves against today's accepted document.
        let set = set.unwrap_or_else(|| self.profiles.accepted());
        let config = legacy.unwrap_or(config);
        if config["runtime_profile"].as_str() != Some(&plan.profile_name) {
            return Err(JournalError::Unauthorized);
        }
        let host = keystone_config::remote_resources::local_host_document(&set.config.document)
            .map_err(|_| JournalError::Unauthorized)?;
        // ADR 0014 §5, §7: resolve with exactly the checkpoint facts the server
        // resolved this revision with, so both sides derive the same request.
        let facts = keystone_config::effective::CheckpointFacts {
            weights_bytes: plan.checkpoint_weights_bytes,
            state_slot_bytes: plan.checkpoint_state_slot_bytes,
            // ADR 0028 §5: a group member's share is taken with the layout
            // the server resolved it with.
            layout: plan.checkpoint_layout,
            // ADR 0014 amendment A20: and the tables the server resolved an
            // engine that keeps them on disk with.
            disk_tables: plan.checkpoint_tables,
            // ADR 0029 §9: and the GGUF facts a llama.cpp revision was sized
            // with.
            gguf: plan.checkpoint_gguf,
            // The server accepted this revision; it keeps the rules it was
            // accepted under (SPEC §7.3 device coverage applies to writes).
            accepted_revision: true,
            // ADR 0019 §§3–4 / #225: absent on an old server's plan, so an
            // accepted or retained revision keeps its historical derivation.
            legacy_vllm_device_floor: !plan.vllm_device_request_no_floor,
            // SPEC §7.2 / ADR 0014 A25: keep the exact observed capacity
            // the server admitted, including retained claims after restart.
            unified_total_bytes: plan.unified_total_bytes,
            ..Default::default()
        };
        let mut effective =
            keystone_config::effective::resolve_effective_with_checkpoint(&config, &host, facts)
                .map_err(|_| JournalError::Unauthorized)?;
        // Owner decision 2026-09-23: the launch's starting phase is charged the
        // startup peak the server reserved (declared, measured or placeholder),
        // never below the steady request this host resolved itself. ADR 0019
        // §3: on a discrete GPU the card's and host RAM's apart (ADR 0035 §3:
        // per GPU), #219: measured or not.
        keystone_config::effective::apply_planned_startup(
            &mut effective,
            plan.startup_bytes,
            plan.startup_host_bytes,
        );
        // ADR 0033 §§3, 6 (lifecycle design §7): the LMCache grant's ports are
        // this host's to lease, and its charge is laid over the phases after
        // the startup overrides, so admission, co-residence and retained
        // claims see the bytes the store reserved.
        if let Some(grant) = &plan.lmcache {
            if !lmcache::apply_grant(&mut effective, grant, plan.service_port) {
                return Err(JournalError::Unauthorized);
            }
        }
        // ADR 0028 §4, §8: a group member runs on exactly the plan's devices,
        // `local_ranks` of them; a single launch on exactly one. ADR 0035 §4,
        // §11: a single launch on several GPUs of this host runs on exactly
        // its plan's device list, N of them.
        let group = group_member(command);
        let devices = group.map_or(plan.devices.len().max(1), |(plan, _)| {
            plan.topology().local_ranks as usize
        });
        if effective.profile.build_fingerprint != command.identity.profile_fingerprint
            || effective.model.content_fingerprint != plan.checkpoint_fingerprint
            || effective.selected_devices.len() != devices
            || effective.local_tensor_parallel() as usize != devices.max(1)
            // Discrete GPU design §7 (review decision): with a choice of
            // GPU the launch pins the selected one; one it cannot pin (no
            // published UUID, no `gpuN` index) is refused before any effect.
            // ADR 0035 §4: every GPU of a device list, each by its UUID or
            // (every one) by its index.
            || effective.cuda_namespaces().is_err()
            // ADR 0035 §4: the plan's device list is the effective
            // deployment's claims in rank order, each a GPU this host's
            // accepted inventory publishes.
            || !local_devices_match(plan, &effective)
            // ADR 0028 §8: a worker leases no service port; a SGLang worker
            // leases its loopback port from the same range.
            || leased_port(command).is_some_and(|port| {
                port < effective.host.endpoint_port_range.start
                    || port > effective.host.endpoint_port_range.end
            })
        {
            return Err(JournalError::Unauthorized);
        }
        if let Some((plan, member)) = group {
            // ADR 0028 §4: the member's engine and devices are the plan's.
            let engine = match plan.engine() {
                GroupEngine::Vllm => Engine::Vllm,
                GroupEngine::Sglang => Engine::Sglang,
                GroupEngine::Tensorfold => Engine::Tensorfold,
            };
            if effective.profile.engine != engine
                || effective
                    .selected_devices
                    .iter()
                    .map(|device| device.id.as_str())
                    .ne(member.devices.iter().map(String::as_str))
            {
                return Err(JournalError::Unauthorized);
            }
        }
        // ADR 0008: a downloaded checkpoint is inside the sources store.
        let root = effective
            .checkpoint_store()
            .canonicalize()
            .map_err(|_| JournalError::Unauthorized)?;
        let checkpoint = std::path::Path::new(
            effective
                .model
                .require_resolved_path()
                .map_err(|_| JournalError::Unauthorized)?,
        )
        .canonicalize()
        .map_err(|_| JournalError::Unauthorized)?;
        // Found live 2026-10-03: a local model named by an absolute path may
        // lie outside the store (the guides allow it; a Hugging Face cache
        // snapshot is the usual case). Its digest walk confines it to its own
        // root and refuses one other users may write (`verify_checkpoint`).
        let outside_allowed = matches!(
            effective.model.source,
            keystone_config::model_source::ModelSource::Local { .. }
        );
        if !(checkpoint.starts_with(root) || outside_allowed) || !checkpoint.is_dir() {
            return Err(JournalError::Unauthorized);
        }
        // ADR 0008 amendment 2026-10-08: a declared drafter is a directory in
        // the store its source resolved into (a remote one materialized and
        // verified there before the launch was sent), or, when local,
        // wherever a local model may lie.
        if let Some(draft) = &effective.model.draft {
            let store = draft
                .store(&effective.host)
                .canonicalize()
                .map_err(|_| JournalError::Unauthorized)?;
            let directory = draft
                .resolved_path
                .as_deref()
                .map(std::path::Path::new)
                .ok_or(JournalError::Unauthorized)?
                .canonicalize()
                .map_err(|_| JournalError::Unauthorized)?;
            let local = matches!(
                draft.source,
                keystone_config::model_source::ModelSource::Local { .. }
            );
            if !(directory.starts_with(store) || local) || !directory.is_dir() {
                return Err(JournalError::Unauthorized);
            }
        }
        // ADR 0028 §6 (R7): a member loads its own host's path of the
        // checkpoint, the one its plan names.
        if let Some((_, member)) = group {
            if std::path::Path::new(&member.model_path).canonicalize().ok() != Some(checkpoint) {
                return Err(JournalError::Unauthorized);
            }
        }
        // R11: a new member needs its interface; a retained one is resolved
        // to be probed, charged or stopped, never rendered again.
        let args = match self.group_args(command) {
            Ok(args) => args,
            Err(_) if retained => None,
            Err(error) => return Err(error),
        };
        if effective.profile.engine == Engine::Vllm {
            self.admit_vllm(&effective, plan, args.clone())?;
        }
        // ADR 0023 §3: a new launch needs its private build directory; a
        // retained one is never blocked by it (a Terminate must still run).
        if effective.profile.engine == Engine::Tensorfold && !retained {
            self.tensorfold_plan(&effective, plan, args)?;
        }
        // ADR 0029 §6, §9: a new llama.cpp launch needs its private
        // directories, its GGUF picked and its path options inside the
        // approved paths; a retained one is never blocked by them.
        if effective.profile.engine == Engine::Llamacpp && !retained {
            self.llamacpp_plan(&effective, plan)?;
        }
        // ADR 0031 §2: a new custom launch must render: every placeholder
        // filled (the key is the launch's own, minted later, so any value
        // stands for it here) and no name Keystone owns in its environment,
        // checked again at launch. A retained one is never blocked by it.
        if effective.profile.engine == Engine::Custom && !retained {
            let mut custom = self.custom_plan(&effective, plan)?;
            if custom.manifest.uses_api_key() {
                custom.values.api_key = Some(hex::encode([0u8; 32]));
            }
            keystone_adapters::custom::render_command(&custom)
                .map_err(|_| JournalError::Unauthorized)?;
        }
        Ok(effective)
    }
    /// ADR 0014 §7 (WE3): the checkpoint this launch will load must measure to
    /// the digest the server recorded, before anything is journaled or started.
    /// A plan without a recorded digest (journaled before WE3) may be adopted,
    /// probed, parked or terminated, but never launched or woken.
    pub(crate) fn verify_checkpoint(
        &self,
        effective: &EffectiveDeployment,
        plan: &SingleLaunchPlan,
    ) -> Result<(), CheckpointError> {
        if plan.checkpoint_digest.is_empty() {
            return Err(CheckpointError::Mismatch);
        }
        let checkpoint = effective
            .model
            .require_resolved_path()
            .map_err(|_| CheckpointError::InvalidRoot)?;
        // ADR 0014 §7 (amendment of 2026-10-08): a local source's declared
        // digest stands in for a full read only as this host's policy allows.
        let (verified, excluded) = self.checkpoints.verify_declared_with_narrowing(
            effective.checkpoint_store(),
            std::path::Path::new(checkpoint),
            &plan.checkpoint_digest,
            effective.model.trustable_declaration(),
            effective.allows_weight_narrowing(),
        )?;
        // The same manifest yields the same weights; a plan naming others was
        // resolved against something else. ADR 0014 §5 amendment A6: the
        // weights count the draft model too; a revision recorded before they
        // did names the checkpoint's alone, which is what it was sized with.
        let drafter = self
            .checkpoints
            .drafter_weights(effective.drafter_location().as_ref())?;
        if plan.checkpoint_weights_bytes.is_some_and(|recorded| {
            !recorded_weights_match(recorded, verified.manifest.weights_bytes, excluded, drafter)
        }) {
            return Err(CheckpointError::Mismatch);
        }
        // ADR 0014 amendment A16: likewise the hybrid state slot it reads.
        if plan.checkpoint_state_slot_bytes.is_some()
            && plan.checkpoint_state_slot_bytes != effective.state_slot_bytes()
        {
            return Err(CheckpointError::Mismatch);
        }
        // ADR 0028 §5 (amendment of 2026-10-07): and the layout a group
        // member's share of the weights was taken with.
        if plan.checkpoint_layout.is_some()
            && plan.checkpoint_layout != effective.checkpoint_layout()
        {
            return Err(CheckpointError::Mismatch);
        }
        // ADR 0014 amendment A20: and the tables an engine that keeps them on
        // disk was sized without.
        if plan.checkpoint_tables.is_some()
            && plan.checkpoint_tables != effective.checkpoint_tables()
        {
            return Err(CheckpointError::Mismatch);
        }
        // ADR 0029 §9: and the GGUF facts a llama.cpp request was derived
        // from.
        if plan.checkpoint_gguf.is_some() && plan.checkpoint_gguf != effective.gguf_facts() {
            return Err(CheckpointError::Mismatch);
        }
        Ok(())
    }

    /// ADR 0014 §7 (WE3): measure one deployment's checkpoint for the server.
    /// Read-only and never journaled: a redelivery measures again, cheaply once
    /// the stat cache holds it. Refusals are evidence, not session failures.
    async fn digest_checkpoint(
        &self,
        command: &MemberCommand,
        plan: &DigestCheckpointPlan,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        let id = &command.identity;
        if id.controller_id != self.controller_id
            || id.member.host_id != self.host_id
            || id.expected_state != "checkpoint"
            || id.deadline_ms <= keystone_protocol::now_unix_ms()
        {
            return Err(SessionError);
        }
        let refused = |reason: &str| pb::CheckpointDigestEvidence {
            state: "refused".into(),
            reason: reason.into(),
            ..Default::default()
        };
        let evidence = match self.locate(plan) {
            Err(reason) => refused(reason),
            // Owner decision 2026-09-23 (solo first start): a size-only
            // request walks the checkpoint and hashes nothing.
            Ok((location, documents)) if plan.size_only => {
                let checkpoints = self.checkpoints.clone();
                let sized = tokio::task::spawn_blocking(move || {
                    let (size, diagnostics) = checkpoints.size_with_narrowing(
                        &location.model_store,
                        &location.checkpoint,
                        location.allows_weight_narrowing,
                    )?;
                    let (weights, total_bytes) = with_drafter(
                        &checkpoints,
                        &location,
                        size.weights_bytes,
                        size.total_bytes,
                    )?;
                    crate::checkpoint::log_weight_sizing(
                        documents.deployment["name"].as_str().unwrap_or_default(),
                        weights,
                        &diagnostics.other_weight_files,
                    );
                    let excluded_weight_bytes = diagnostics.excluded_weight_files.total_bytes;
                    let excluded_weight_files_json =
                        if diagnostics.excluded_weight_files.file_count > 0 {
                            serde_json::to_string(&diagnostics.excluded_weight_files)
                                .ok()
                                .filter(|s| s.len() <= 4096)
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                    // ADR 0033 amendment A12: the model type the server's
                    // LMCache plan compares, known before the digest, and
                    // ADR 0034 §4: B and C, which its automatic pool is
                    // sized from.
                    let basis = documents.pool_basis(keystone_config::effective::CheckpointFacts {
                        weights_bytes: Some(weights),
                        ..Default::default()
                    });
                    Ok::<_, CheckpointError>((
                        size,
                        weights,
                        total_bytes,
                        location.model_type(),
                        basis,
                        excluded_weight_files_json,
                        excluded_weight_bytes,
                    ))
                })
                .await
                .map_err(|_| SessionError)?;
                match sized {
                    Ok((
                        size,
                        weights_bytes,
                        total_bytes,
                        model_type,
                        (kv_bytes_per_token, pool_context_tokens),
                        excluded_weight_files_json,
                        excluded_weight_bytes,
                    )) => pb::CheckpointDigestEvidence {
                        state: "sized".into(),
                        weights_bytes,
                        file_count: size.file_count,
                        total_bytes,
                        model_type: model_type.unwrap_or_default(),
                        kv_bytes_per_token,
                        pool_context_tokens,
                        excluded_weight_files_json,
                        excluded_weight_bytes,
                        ..Default::default()
                    },
                    Err(error) => refused(error.code()),
                }
            }
            Ok((location, documents)) => {
                let checkpoints = self.checkpoints.clone();
                let measured = tokio::task::spawn_blocking(move || {
                    let (verified, diagnostics) = checkpoints.measure_declared_with_narrowing(
                        &location.model_store,
                        &location.checkpoint,
                        location.trustable_declaration.as_deref(),
                        location.allows_weight_narrowing,
                    )?;
                    let (weights, total_bytes) = with_drafter(
                        &checkpoints,
                        &location,
                        verified.manifest.weights_bytes,
                        verified.manifest.total_bytes,
                    )?;
                    crate::checkpoint::log_weight_sizing(
                        documents.deployment["name"].as_str().unwrap_or_default(),
                        weights,
                        &diagnostics.other_weight_files,
                    );
                    let other_weight_files_json =
                        serde_json::to_string(&diagnostics.other_weight_files).unwrap_or_default();
                    let excluded_weight_bytes = diagnostics.excluded_weight_files.total_bytes;
                    let excluded_weight_files_json =
                        if diagnostics.excluded_weight_files.file_count > 0 {
                            serde_json::to_string(&diagnostics.excluded_weight_files)
                                .ok()
                                .filter(|s| s.len() <= 4096)
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                    // ADR 0014 amendment A16: the hybrid state slot, beside
                    // the weights, from the checkpoint's configuration. ADR
                    // 0028 §5: the layout a group member's share is taken
                    // with, and ADR 0014 amendment A20: the tables an engine
                    // option can keep on disk, from its safetensors headers.
                    let (layout, tables) = location.header_facts();
                    let layout = layout.filter(|layout| layout.sharded_bytes <= weights);
                    let tables = tables.filter(|tables| tables.bytes <= weights);
                    let state_slot_bytes = location.state_slot_bytes();
                    let gguf = location.gguf_facts();
                    // ADR 0034 §4: B and C, resolved with what was measured.
                    let basis = documents.pool_basis(keystone_config::effective::CheckpointFacts {
                        weights_bytes: Some(weights),
                        state_slot_bytes,
                        layout,
                        disk_tables: tables,
                        gguf,
                        ..Default::default()
                    });
                    Ok::<_, CheckpointError>((
                        verified,
                        weights,
                        total_bytes,
                        state_slot_bytes,
                        layout,
                        tables,
                        // ADR 0029 §9: what a llama.cpp launch loads, and
                        // its GGUF header.
                        gguf,
                        // ADR 0033 amendment A12: the model type.
                        location.model_type(),
                        basis,
                        other_weight_files_json,
                        excluded_weight_files_json,
                        excluded_weight_bytes,
                    ))
                })
                .await
                .map_err(|_| SessionError)?;
                match measured {
                    Ok((
                        verified,
                        weights_bytes,
                        total_bytes,
                        state_slot_bytes,
                        layout,
                        tables,
                        gguf,
                        model_type,
                        (kv_bytes_per_token, pool_context_tokens),
                        other_weight_files_json,
                        excluded_weight_files_json,
                        excluded_weight_bytes,
                    )) => {
                        let manifest = verified.manifest;
                        let mismatch = plan
                            .expected_digest
                            .as_ref()
                            .is_some_and(|expected| *expected != manifest.digest);
                        pb::CheckpointDigestEvidence {
                            state: if mismatch { "mismatch" } else { "computed" }.into(),
                            digest: manifest.digest,
                            weights_bytes,
                            file_count: manifest.entries.len() as u64,
                            total_bytes,
                            reason: String::new(),
                            full_rehash: verified.full_rehash,
                            state_slot_bytes,
                            layout: layout
                                .as_ref()
                                .map(keystone_protocol::execution::layout_to_wire),
                            provenance: verified.provenance.code().into(),
                            tables: tables
                                .as_ref()
                                .map(keystone_protocol::execution::tables_to_wire),
                            gguf: gguf
                                .as_ref()
                                .map(keystone_protocol::execution::gguf_to_wire),
                            model_type: model_type.unwrap_or_default(),
                            kv_bytes_per_token,
                            pool_context_tokens,
                            other_weight_files_json,
                            excluded_weight_files_json,
                            excluded_weight_bytes,
                        }
                    }
                    Err(error) => refused(error.code()),
                }
            }
        };
        Ok(pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            observed_at_unix_ms: keystone_protocol::now_unix_ms(),
            checkpoint: Some(evidence),
            ..Default::default()
        })
    }

    /// ADR 0008: start or report the materialization of a deployment's
    /// declared remote source, under this host's own model-source policy. Not
    /// journaled: the store's own files make it idempotent and resumable, and
    /// a redelivery reports the same download. Refusals are evidence.
    fn materialize_source(
        &self,
        command: &MemberCommand,
        plan: &keystone_protocol::execution::MaterializeSourcePlan,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        let id = &command.identity;
        if id.controller_id != self.controller_id
            || id.member.host_id != self.host_id
            || id.expected_state != "source"
            || id.deadline_ms <= keystone_protocol::now_unix_ms()
        {
            return Err(SessionError);
        }
        use crate::sources::{reason, SourceStatus};
        let status = match (&self.sources, plan.source()) {
            // ADR 0018 §3: any document this host holds, as for a launch.
            (Some(store), Some(source))
                if self
                    .profiles
                    .for_fingerprint(&plan.host_policy_fingerprint)
                    .is_some() =>
            {
                store.request(&source)
            }
            _ => SourceStatus::Failed(crate::sources::SourceFailure {
                reason: reason::DENIED,
                detail: String::new(),
                reservation_retained: false,
            }),
        };
        let mut evidence = pb::ModelSourceEvidence {
            source_key: plan.source_key.clone(),
            ..Default::default()
        };
        match status {
            SourceStatus::Pending => evidence.state = "pending".into(),
            SourceStatus::Downloading {
                bytes_done,
                bytes_total,
            } => {
                evidence.state = "downloading".into();
                evidence.bytes_total = bytes_total;
                evidence.bytes_done = if bytes_total == 0 {
                    0
                } else {
                    bytes_done.min(bytes_total)
                };
            }
            SourceStatus::Verified { bytes } => {
                evidence.state = "verified".into();
                evidence.bytes_done = bytes;
                evidence.bytes_total = bytes;
            }
            SourceStatus::Failed(failure) => {
                evidence.state = "failed".into();
                evidence.reason = failure.reason.into();
                evidence.detail = failure.detail;
                evidence.reservation_retained = failure.reservation_retained;
            }
        }
        Ok(pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            observed_at_unix_ms: keystone_protocol::now_unix_ms(),
            source: Some(evidence),
            ..Default::default()
        })
    }

    /// One engine log per incarnation, in this host's log directory. The one
    /// derivation every engine's launch and the log tail use.
    fn engine_log_path(&self, incarnation: &str) -> PathBuf {
        self.log_dir.join(format!("{incarnation}.log"))
    }

    /// SPEC §13.3 / T21: the bounded, redacted end of one launch's engine
    /// log. Not journaled: it reads and changes nothing. The log is derived
    /// from this host's own log directory and only for a launch this host
    /// accepted for the command's deployment: one it still claims, or (#226)
    /// one of the command's generation whose claim was released, such as a
    /// launch that failed before readiness; the wire never names a path. A
    /// failed read is a closed state in a completed result, never native
    /// error text, and never ends the session.
    async fn engine_log_tail(
        &self,
        command: &MemberCommand,
        plan: &EngineLogTailPlan,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        use keystone_adapters::engine_log::TailError;
        let id = &command.identity;
        if id.controller_id != self.controller_id
            || id.member.host_id != self.host_id
            || id.expected_state != "engine_log"
            || id.deadline_ms <= keystone_protocol::now_unix_ms()
        {
            return Err(SessionError);
        }
        let host = self.clone();
        let deployment = id.deployment_id.clone();
        let generation = id.generation;
        let plan = plan.clone();
        let read = tokio::task::spawn_blocking(move || {
            let accepted = host
                .journal
                .accepted_launch(&deployment, generation, &plan.incarnation)
                .map_err(|_| TailError::Unreadable(String::new()))?;
            if !accepted {
                return Err(TailError::Missing);
            }
            keystone_adapters::engine_log::read_tail(
                &host.engine_log_path(&plan.incarnation),
                plan.max_bytes as usize,
            )
        })
        .await
        .map_err(|_| SessionError)?;
        let evidence = match read {
            Ok(tail) => pb::EngineLogTailEvidence {
                state: "served".into(),
                text: tail.text,
                truncated: tail.truncated,
            },
            Err(failure) => pb::EngineLogTailEvidence {
                state: match failure {
                    TailError::Missing => "missing",
                    TailError::Raw => "raw",
                    TailError::Unreadable(_) => "unreadable",
                }
                .into(),
                ..Default::default()
            },
        };
        Ok(pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            observed_at_unix_ms: keystone_protocol::now_unix_ms(),
            engine_log: Some(evidence),
            ..Default::default()
        })
    }

    /// ADR 0028 §7 (owner decision 10): read, never change. A group Prepare
    /// answers whether this host's member of `plan` could launch now. It
    /// journals nothing, spawns nothing and holds no port: every check reads a
    /// file, a syscall or the checkpoint cache, and a port probe binds and
    /// drops. A redelivery checks again. A failed check is a closed refusal in
    /// a completed result, never a session failure.
    async fn prepare_group(
        &self,
        command: &MemberCommand,
        plan: &GroupPlan,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        if self.authorize(command).is_err()
            || command.identity.deadline_ms <= keystone_protocol::now_unix_ms()
        {
            return Err(SessionError);
        }
        let host = self.clone();
        let checked = plan.clone();
        let verdict = tokio::task::spawn_blocking(move || host.check_group(&checked))
            .await
            .map_err(|_| SessionError)?;
        Ok(pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            observed_at_unix_ms: keystone_protocol::now_unix_ms(),
            refused: verdict.err().unwrap_or_default(),
            ..Default::default()
        })
    }

    /// ADR 0028 §7: this host's checks of its member of `plan`, against its
    /// own accepted document: the groups policy (peer address, `require_rdma`),
    /// the profile table's build fingerprint, and the digest the checkpoint
    /// cache already proves for the member's model path (never a full hash: an
    /// unmeasured path is `group_checkpoint_mismatch`). Ports are probed on
    /// the peer address, loopback and both wildcards (R15). Blocking; the `Err`
    /// is one closed code.
    pub(crate) fn check_group(
        &self,
        plan: &GroupPlan,
    ) -> Result<crate::host_checks::CheckVerdict, String> {
        let set = self.profiles.accepted();
        let host =
            keystone_config::remote_resources::local_host_document(&set.config.document).ok();
        // ADR 0028 §3: the host's own resolved settings (flag > env > YAML >
        // default), as written into its document at start.
        let policy = host
            .as_ref()
            .and_then(|host| keystone_config::groups_policy::host_groups_policy(host).ok())
            .unwrap_or_default();
        // The roots a checkpoint is measured under (ADR 0008): the sources
        // store for a materialized source, the model store otherwise.
        let roots = host
            .as_ref()
            .and_then(|host| keystone_config::effective::normalize_host_policy(host).ok())
            .map(|policy| {
                (
                    policy.model_sources.root(&policy.model_store).to_path_buf(),
                    policy.model_store,
                )
            });
        let facts = self.probes.facts(std::path::Path::new("/"));
        crate::host_checks::prepare_member(
            plan,
            &self.host_id,
            &facts,
            &policy,
            |address, port| self.probes.port_free(address, port),
            |path| {
                let (sources, store) = roots.as_ref()?;
                let path = std::path::Path::new(path);
                let root = if path.starts_with(sources) {
                    sources
                } else {
                    store
                };
                self.checkpoints.known_digest(root, path)
            },
            |name| {
                set.config.profiles.get(name)?["build_fingerprint"]
                    .as_str()
                    .map(str::to_owned)
            },
        )
    }

    /// ADR 0028 §8 (R7): a group Launch's host checks, run again just before
    /// it is journaled: the Prepare checks ([`Self::check_group`]) and, on a
    /// SGLang head with DP attention, the ports SGLang derives from the
    /// rendezvous port (R33). Blocking; the `Err` is one closed code.
    pub(crate) fn check_group_launch(&self, command: &MemberCommand) -> Result<(), String> {
        let MemberAction::Launch { plan, member } = &command.action else {
            return Err("unauthorized".into());
        };
        self.check_group(plan)?;
        crate::host_checks::derived_ports_held(
            plan,
            &self.host_id,
            dp_attention(&member.deployment_config),
            |address, port| self.probes.port_free(address, port),
        )
    }

    /// ADR 0028 §10 (R11): this host's arguments for its member of a group
    /// Launch, with the interface holding its peer address, which vLLM and
    /// SGLang render (TensorFold renders none). A member whose address no
    /// local interface holds is refused. `None` for a single launch.
    fn group_args(
        &self,
        command: &MemberCommand,
    ) -> Result<Option<keystone_domain::group::GroupMemberArgs>, JournalError> {
        let Some(plan) = command.action.group_launch() else {
            return Ok(None);
        };
        let mut args = keystone_adapters::group::member_args(plan, &self.host_id)
            .ok_or(JournalError::Unauthorized)?;
        if plan.engine() != GroupEngine::Tensorfold {
            args.own_interface = Some(
                self.probes
                    .interface_for(args.own_address)
                    .ok_or(JournalError::Unauthorized)?,
            );
        }
        Ok(Some(args))
    }

    /// Where a digest request's checkpoint lives on this host, from this host's
    /// approved document only, with the deployment and host documents it was
    /// located from (ADR 0034 §4: the pool basis is computed from them).
    fn locate(
        &self,
        plan: &DigestCheckpointPlan,
    ) -> Result<
        (
            keystone_config::effective::CheckpointLocation,
            DigestDocuments,
        ),
        &'static str,
    > {
        // ADR 0018 §3: the document the plan names, as for a launch.
        let Some(set) = self.profiles.for_fingerprint(&plan.host_policy_fingerprint) else {
            return Err("unauthorized");
        };
        let deployment = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| "unauthorized")?;
        let host = keystone_config::remote_resources::local_host_document(&set.config.document)
            .map_err(|_| "unauthorized")?;
        let location = keystone_config::effective::checkpoint_location(&deployment, &host)
            .map_err(|error| {
                if error.code == keystone_config::ConfigErrorCode::NotMaterializable {
                    "not_materializable"
                } else {
                    "unauthorized"
                }
            })?;
        Ok((location, DigestDocuments { deployment, host }))
    }

    fn scope(&self, command: &MemberCommand) -> Result<IngressScope, JournalError> {
        let Some(plan) = command.action.launch_plan() else {
            return Err(JournalError::Unauthorized);
        };
        Ok(IngressScope {
            host_id: command.identity.member.host_id.clone(),
            member_id: command.identity.member.member_id.clone(),
            deployment_id: command.identity.deployment_id.clone(),
            binding_id: plan.binding_id.clone(),
            incarnation: plan.incarnation.clone(),
            generation: command.identity.generation,
            revision: command.identity.revision,
            // ADR 0013 §5: the gate is this instance's own.
            instance_index: command.identity.instance_index,
        })
    }
    fn endpoint(plan: &SingleLaunchPlan) -> String {
        format!("127.0.0.1:{}", plan.service_port)
    }

    /// The frozen SGLang recipe for this host, from local policy only. ADR
    /// 0028 §10: a group member carries its group arguments, and a worker
    /// names its loopback port as its endpoint.
    fn sglang_frozen(
        &self,
        effective: &EffectiveDeployment,
        plan: &SingleLaunchPlan,
        served: &str,
        group: Option<keystone_domain::group::GroupMemberArgs>,
    ) -> Result<keystone_domain::launch::NativeLaunch, SessionError> {
        let endpoint = match group.as_ref().and_then(|group| group.worker_port) {
            Some(port) => format!("127.0.0.1:{port}"),
            None => Self::endpoint(plan),
        };
        let frozen = frozen_from_effective(
            effective,
            &plan.binding_id,
            &plan.incarnation,
            &endpoint,
            served.into(),
            format!("host-inference-{}", plan.binding_id),
            format!("host-admin-{}", plan.binding_id),
        )
        .map_err(|_| SessionError)?;
        Ok(match group {
            Some(group) => frozen.with_group(group),
            None => frozen,
        })
    }

    /// Resolve the engine-specific launch before anything durable happens.
    /// ADR 0028 §10: `group` is a group member's arguments (`None` for a
    /// single launch), rendered by each engine in its own spelling.
    fn prepare(
        &self,
        effective: &EffectiveDeployment,
        plan: &SingleLaunchPlan,
        served: &str,
        group: Option<keystone_domain::group::GroupMemberArgs>,
    ) -> Result<PreparedLaunch, SessionError> {
        match effective.profile.engine {
            Engine::Sglang => Ok(PreparedLaunch::Sglang(Box::new(
                self.sglang_frozen(effective, plan, served, group)?,
            ))),
            Engine::Vllm => Ok(PreparedLaunch::Vllm(Box::new(
                self.vllm_plan(effective, plan, group)
                    .map_err(|_| SessionError)?,
            ))),
            Engine::Tensorfold => {
                // ADR 0023 §3: a build killed mid way left its lock; cleared
                // only while no claimed launch here may still run. ADR 0039
                // §2: the native line builds nothing, so it has no extensions
                // directory and clears no lock.
                if let Some(cache) = self
                    .engine_cache
                    .as_ref()
                    .filter(|_| effective.profile.line.is_python())
                {
                    let dir = cache
                        .torch_extensions(&effective.profile.build_fingerprint)
                        .map_err(|_| SessionError)?;
                    self.journal
                        .with_claimed_processes(|recorded| {
                            crate::engine_cache::clear_stale_locks(&dir, recorded)
                        })
                        .map_err(|_| SessionError)?;
                }
                Ok(PreparedLaunch::Tensorfold(Box::new(
                    self.tensorfold_plan(effective, plan, group)
                        .map_err(|_| SessionError)?,
                )))
            }
            // ADR 0029 §7: one single-model llama-server; a group member
            // never resolves to llama.cpp (`resolve_as`), and none is built.
            Engine::Llamacpp if group.is_none() => Ok(PreparedLaunch::Llamacpp(Box::new(
                self.llamacpp_plan(effective, plan)
                    .map_err(|_| SessionError)?,
            ))),
            Engine::Llamacpp => Err(SessionError),
            // ADR 0031 §4: one process per instance; a `topology` is refused
            // at resolution, and a group member is never built.
            Engine::Custom if group.is_none() => Ok(PreparedLaunch::Custom(Box::new(
                self.custom_plan(effective, plan)
                    .map_err(|_| SessionError)?,
            ))),
            Engine::Custom => Err(SessionError),
        }
    }

    /// The launching adapter for a prepared launch and its journal-gated tools.
    /// `keys` are the launch's protected credentials: the API keys of a single
    /// launch or a group head; for a deep SGLang group worker, its admin key is
    /// its saver observation credential (ADR 0028 §12, R12); other workers
    /// hold none (ADR 0012: the keyed surfaces are the head's). ADR 0033 §3:
    /// `lmcache` is what a vLLM or SGLang Initialize does about LMCache.
    /// ADR 0037 §7: `tracing` is the launch's engine tracing decision, which
    /// a vLLM or SGLang launch renders when on (`instance` names the
    /// deployment's instance in vLLM's resource attributes).
    #[allow(clippy::too_many_arguments)]
    fn launch_adapter(
        &self,
        prepared: PreparedLaunch,
        effective: &EffectiveDeployment,
        plan: &SingleLaunchPlan,
        keys: Option<&NativeCredentials>,
        served: &str,
        tools: Arc<dyn OwnedProcessLaunch>,
        lmcache: Option<Arc<keystone_adapters::lmcache::LmcacheState>>,
        tracing: &keystone_adapters::engine_tracing::EngineTracing,
        instance: u32,
    ) -> Result<Box<dyn EngineAdapter>, SessionError> {
        Ok(match prepared {
            PreparedLaunch::Sglang(frozen) => {
                // ADR 0030 §3: readiness follows the deployment's API.
                let mut adapter = SglangAdapter::from_frozen(&frozen, None)
                    .map_err(|_| SessionError)?
                    .with_api(effective.api);
                // SPEC §9.2: a memory-saver launch enrolls its saver
                // observation in this host's private directory.
                if let Some(dir) = self.saver.as_ref().and_then(|s| s.observation_dir()) {
                    adapter = adapter.with_observation_dir(dir.to_path_buf());
                }
                // SPEC §8.2 / T21: the host names the launch's rendezvous
                // directory so it can remove it after the group is gone.
                // ADR 0028 §10: a group member has no file rendezvous.
                if let Some(dir) = self
                    .rendezvous
                    .as_ref()
                    .filter(|_| frozen.group().is_none())
                    .and_then(|root| root.launch_dir(&plan.incarnation))
                {
                    adapter = adapter.with_rendezvous_dir(dir);
                }
                // ADR 0014 §8, SPEC §8.2: the host's approvals, which the entry
                // applies to the destinations the extras resolve to.
                let security = &effective.profile.security;
                adapter = adapter.with_extra_approvals(
                    keystone_config::engine_policy::extra_approvals_document(
                        &security.approved_options,
                        &security.approved_paths,
                        security.trust_remote_code,
                    ),
                );
                let worker = frozen.group().is_some_and(|group| !group.is_head());
                match keys {
                    // ADR 0028 §12 (R12): the worker's own saver credential.
                    Some(keys) if worker => {
                        adapter = adapter.with_observation_credential(hex::encode(keys.admin));
                    }
                    Some(keys) => {
                        adapter = adapter
                            .with_credentials(hex::encode(keys.inference), hex::encode(keys.admin));
                    }
                    None => {}
                }
                if let Some(state) = lmcache {
                    adapter = adapter.with_lmcache(state);
                }
                if let Some(endpoint) = tracing.endpoint() {
                    adapter = adapter.with_trace_endpoint(endpoint);
                }
                Box::new(
                    adapter
                        .with_launch(*frozen)
                        .with_tools(tools)
                        .with_session(plan.coordinator_session_id.clone())
                        .with_wrapper(self.runtime_dir.join("sglang_entry.py"))
                        .with_log(self.engine_log_path(&plan.incarnation).to_string_lossy()),
                )
            }
            PreparedLaunch::Vllm(mut launch) => {
                launch.lmcache = lmcache;
                launch.engine_tracing = keystone_adapters::engine_tracing::VllmTrace::for_launch(
                    tracing,
                    &effective.name,
                    instance,
                );
                Box::new(
                    self.vllm_adapter(effective, plan, keys, served)?
                        .with_launch(*launch)
                        .with_tools(tools),
                )
            }
            PreparedLaunch::Tensorfold(prepared) => {
                let (input, built) = *prepared;
                Box::new(
                    self.tensorfold_adapter(effective, plan, served)?
                        .with_launch(input)
                        .with_extensions_built(built)
                        .with_tools(tools),
                )
            }
            PreparedLaunch::Llamacpp(input) => Box::new(
                self.llamacpp_adapter(effective, plan, served)?
                    .with_launch(*input)
                    .with_tools(tools),
            ),
            PreparedLaunch::Custom(input) => {
                // ADR 0031 §7: the plan renders the key the adapter presents.
                let adapter = self.custom_adapter(effective, plan, keys, served)?;
                let mut input = *input;
                input.values.api_key = effective
                    .profile
                    .custom
                    .as_ref()
                    .and_then(|custom| custom::custom_key(custom, keys));
                Box::new(adapter.with_launch(input).with_tools(tools))
            }
        })
    }

    /// An adapter that can only question the retained engine: it carries the
    /// launch's native inference credential and no launch or process tools.
    fn probe_adapter(
        &self,
        effective: &EffectiveDeployment,
        plan: &SingleLaunchPlan,
        keys: &NativeCredentials,
        served: &str,
    ) -> Result<Box<dyn NativeEngine>, SessionError> {
        Ok(match effective.profile.engine {
            Engine::Sglang => Box::new(
                SglangAdapter::from_frozen(
                    &self.sglang_frozen(effective, plan, served, None)?,
                    None,
                )
                .map_err(|_| SessionError)?
                .with_credentials(hex::encode(keys.inference), hex::encode(keys.admin))
                .with_api(effective.api),
            ),
            Engine::Vllm => Box::new(self.vllm_adapter(effective, plan, Some(keys), served)?),
            Engine::Tensorfold => Box::new(self.tensorfold_adapter(effective, plan, served)?),
            Engine::Llamacpp => Box::new(self.llamacpp_adapter(effective, plan, served)?),
            Engine::Custom => Box::new(self.custom_adapter(effective, plan, Some(keys), served)?),
        })
    }

    /// SPEC §6.1: one accepted launch, for any supported engine. Readiness is
    /// published only on the adapter's model probe; a failure after the durable
    /// attempt leaves retained ownership for the controller, never a release.
    ///
    /// ADR 0028 §8, §9, §11: a group member launches through the same durable
    /// path with its group arguments. The head is a single launch's twin
    /// (keys, ingress, readiness). A worker opens no ingress, holds no API key
    /// and never waits for readiness: its step ends once its processes are
    /// recorded, and the reply carries them.
    async fn launch_native(
        &self,
        session: u64,
        ticket: ExecutionTicket,
        command: &MemberCommand,
        plan: &SingleLaunchPlan,
    ) -> Result<(), LaunchError> {
        // SPEC §13.2 (review decision): the durable attempt and the spawn
        // recheck admission under the journal's locks; the GPU is sampled for
        // them now, before either lock is taken.
        let host = self.clone();
        let sampled = command.clone();
        let sample = tokio::task::spawn_blocking(move || host.sample_before_lock(&sampled))
            .await
            .map_err(|_| SessionError)?;
        // Discrete GPU design §6: an engine on a device domain is sized against
        // the card's total, read from the same sample its launch check reads.
        let effective = self
            .resolve(command)
            .map_err(|_| SessionError)?
            .with_device_total(|index| device_total(sample.as_ref(), index))
            .map_err(|_| SessionError)?;
        let scope = self.scope(command).map_err(|_| SessionError)?;
        // ADR 0028 §9: only a launch with a service port serves (a single
        // launch or a group head).
        let serves = plan.service_port != 0;
        let keys = if serves {
            Some(
                self.identities
                    .load(&scope, command.identity.payload_digest)
                    .map_err(|_| SessionError)?,
            )
        } else if worker_observes(&effective) {
            // ADR 0028 §12 (R12): a deep SGLang worker enrolls its saver
            // observation with its own per-launch credential, minted and kept
            // here like every launch secret, never on argv or in the env.
            Some(
                self.identities
                    .provision_worker(&scope, command.identity.payload_digest)
                    .map_err(|_| SessionError)?,
            )
        } else {
            None
        };
        let served = effective.routes.first().cloned().ok_or(SessionError)?;
        let group = self.group_args(command).map_err(|_| SessionError)?;
        // ADR 0037 §§7, 11: the launch's engine tracing, decided once here
        // (the shape check reads the environment) and journaled before
        // anything starts, so its result, a replay and a restarted host's
        // ingress all carry this one answer. A group member never traces.
        let host = self.clone();
        let resolved = effective.clone();
        let grouped = group.is_some();
        let tracing = tokio::task::spawn_blocking(move || host.engine_tracing(&resolved, grouped))
            .await
            .map_err(|_| SessionError)?;
        let journal = self.journal.clone();
        let id = command.identity.command_id.clone();
        let state = tracing.outcome().code();
        tokio::task::spawn_blocking(move || journal.record_launch_engine_tracing(&id, state))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        let prepared = self.prepare(&effective, plan, &served, group)?;
        // ADR 0033 §§1, 3, 9: what Initialize does about LMCache, from the
        // grant and this host's own plan; a launch-time check that failed
        // under `auto` turns it off before Initialize (lifecycle design §2.3).
        let host = self.clone();
        let (checked, granted, resolved) = (command.clone(), plan.clone(), effective.clone());
        let lmcache =
            tokio::task::spawn_blocking(move || host.lmcache_state(&checked, &granted, &resolved))
                .await
                .map_err(|_| SessionError)?
                .map_err(|code| LaunchError {
                    engine: Some(code.into()),
                })?;
        let host = self.clone();
        let approved = command.clone();
        tokio::task::spawn_blocking(move || host.record_launch_profile(session, &approved))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        let tools = self
            .journal
            .launch_tools(
                ticket,
                keystone_protocol::now_unix_ms(),
                Arc::new(self.clone()),
                spawn_policy(&effective),
            )
            .map_err(|_| SessionError)?;
        let adapter = self.launch_adapter(
            prepared,
            &effective,
            plan,
            keys.as_ref(),
            &served,
            tools,
            lmcache.clone(),
            &tracing,
            command.identity.instance_index,
        )?;
        if let Some(keys) = keys.as_ref().filter(|_| serves) {
            self.ingress
                .register(
                    scope.clone(),
                    Self::endpoint(plan).parse().map_err(|_| SessionError)?,
                    served,
                    keys.gate,
                    keys.inference,
                )
                .map_err(|_| SessionError)?;
            // D9: load samples name the launch the controller holds as owned
            // handle. ADR 0031 §6, §7: the entry keeps how this launch's
            // engine is read and keyed, from the document it is approved
            // under, for the launch's whole life.
            self.ingress
                .bind_handle(
                    &scope,
                    &command.identity.command_id,
                    custom::engine_access(
                        effective.profile.engine,
                        effective.profile.line,
                        effective.profile.custom.as_ref(),
                    )
                    .with_api(effective.api)
                    .with_request_abort(request_abort::request_abort_capable(&effective))
                    .with_engine_trace(tracing.is_on()),
                )
                .map_err(|_| SessionError)?;
        }
        // #226 (SPEC §7.2): admission has read the checkpoint (the recheck at
        // the spawn reads its small files at most); on unified memory its page
        // cache is given back before the engine starts.
        self.drop_page_cache(&effective, &command.identity.deployment_id)
            .await;
        let initialized = adapter
            .execute_persisted(&initialize_command(command, plan, &effective))
            .await;
        // ADR 0033 §§8, 9: what became of the launch's LMCache is journaled
        // with the launch, Ready or failed, before its result is sent: an
        // engine that failed with the connector reaches the server as
        // `engine_start_failed`, which relaunches it without LMCache.
        if let Some(report) = lmcache.as_ref().and_then(|state| state.report()) {
            let journal = self.journal.clone();
            let id = command.identity.command_id.clone();
            tokio::task::spawn_blocking(move || {
                journal.record_launch_lmcache(&id, &lmcache::launch_report(&report))
            })
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        }
        let observation = match initialized {
            Ok(observation) => observation,
            Err(keystone_adapters::traits::RuntimeError::LaunchFailed(text)) => {
                if text.starts_with(keystone_config::custom::LISTENER_EXPOSED) {
                    // ADR 0031 §7: an engine listening off loopback is
                    // stopped, with gone evidence, before the failure is
                    // reported. The launch tools confer no cleanup authority,
                    // so the host stops exactly the processes its journal
                    // recorded for this launch; the claim stays until the
                    // controller's Terminate settles it on that evidence.
                    let journal = self.journal.clone();
                    let owner = command.identity.command_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let recorded: Vec<_> = journal
                            .inspect_owned(&owner)
                            .map(|seen| seen.into_iter().map(|(identity, _)| identity).collect())
                            .unwrap_or_default();
                        !recorded.is_empty() && custom::stop_exposed(&recorded)
                    })
                    .await;
                }
                return Err(LaunchError { engine: Some(text) });
            }
            Err(_) => return Err(LaunchError { engine: None }),
        };
        if !serves {
            // ADR 0028 §9: a worker's readiness is the head's; its spawned
            // and recorded processes are its whole answer.
            return Ok(());
        }
        // ADR 0039 §14: a native TensorFold launch checks its listeners once
        // its probe passed, before its readiness is journaled.
        let observation = self
            .tensorfold_native_listeners(command, &effective, observation)
            .await?;
        // ADR 0035 §§5, 6: a launch on several GPUs of this host names its
        // ranks and checks its listeners before its readiness is journaled.
        let observation = self
            .local_tp_readiness(session, command, plan, &effective, observation)
            .await?;
        let id = &command.identity;
        self.journal
            .record_launch_ready(session, &id.command_id, &observation)
            .map_err(|_| SessionError)?;
        Ok(self.publish_ready(session, &id.command_id, &id.command_id, &scope)?)
    }

    /// ADR 0035 §§5, 6: the readiness of a launch on several GPUs of this
    /// host ([`local_tp`]): its rank processes named from this host's own
    /// per-GPU samples and journaled under their roles, the ranks recorded
    /// in its receipt, and its owned listeners checked. A launch that fails
    /// either is stopped here with gone evidence, so its result carries the
    /// closed code (`tp_rank_unobserved`, `engine_listener_exposed`); the
    /// claim stays until the controller's Terminate settles it. A launch on
    /// one GPU is returned as it is.
    async fn local_tp_readiness(
        &self,
        session: u64,
        command: &MemberCommand,
        plan: &SingleLaunchPlan,
        effective: &EffectiveDeployment,
        mut observation: keystone_domain::completion::EffectObservation,
    ) -> Result<keystone_domain::completion::EffectObservation, LaunchError> {
        if plan.devices.len() < 2 {
            return Ok(observation);
        }
        let id = command.identity.command_id.clone();
        let stop_launch = |journal: Arc<HostJournal>, owner: String| {
            let recorded: Vec<_> = journal
                .inspect_owned(&owner)
                .map(|seen| seen.into_iter().map(|(identity, _)| identity).collect())
                .unwrap_or_default();
            !recorded.is_empty() && custom::stop_exposed(&recorded)
        };
        // ADR 0035 §6 and its evidence table: vLLM and SGLang run one
        // process per rank, named here. llama.cpp runs one process across
        // every GPU of its layer split, so it has no rank processes to name
        // (naming would always fail it `tp_rank_unobserved`).
        if keystone_domain::local_tp::names_ranks(effective.profile.engine.name()) {
            let sampler = self.residency.clone();
            let until = command.identity.deadline_ms - PROBE_MARGIN_MS;
            let named =
                local_tp::await_ranks(&observation.identities, &plan.devices, until, || {
                    let sampler = sampler.clone();
                    async move {
                        let sampler = sampler?;
                        tokio::task::spawn_blocking(move || sampler.sample_now())
                            .await
                            .ok()
                            .filter(|sample| !sample.is_empty())
                    }
                })
                .await;
            let (identities, ranks) = match named {
                Ok(named) => named,
                Err(text) => {
                    let journal = self.journal.clone();
                    let owner = id.clone();
                    let _ = tokio::task::spawn_blocking(move || stop_launch(journal, owner)).await;
                    return Err(LaunchError { engine: Some(text) });
                }
            };
            let journal = self.journal.clone();
            let (owner, named) = (id.clone(), ranks.clone());
            tokio::task::spawn_blocking(move || journal.record_rank_roles(session, &owner, &named))
                .await
                .map_err(|_| SessionError)?
                .map_err(|_| SessionError)?;
            observation.identities = identities;
            observation.receipt = format!(
                "{}; {}",
                observation.receipt,
                keystone_domain::local_tp::ranks_receipt(&ranks)
            );
        }
        let journal = self.journal.clone();
        let checked = observation.identities.clone();
        let verdict =
            tokio::task::spawn_blocking(move || match local_tp::check_listeners(&checked) {
                Ok(()) => Ok(()),
                Err(keystone_adapters::custom::ListenerCheck::Exposed(listener)) => {
                    let stopped = stop_launch(journal, id);
                    Err(Some(format!(
                        "{}{}",
                        keystone_adapters::custom::engine_listener_exposed(&listener),
                        if stopped {
                            "; the engine was stopped"
                        } else {
                            ""
                        }
                    )))
                }
                Err(_) => Err(None),
            })
            .await
            .map_err(|_| SessionError)?;
        verdict.map_err(|engine| LaunchError { engine })?;
        observation.receipt = format!(
            "{}; every owned listener is on loopback",
            observation.receipt
        );
        Ok(observation)
    }

    /// Register a retained launch's exact scope with its protected credentials.
    /// A restarted host has no in-memory gate; the entry is created closed.
    fn register_retained(&self, owned: &MemberCommand) -> Result<IngressScope, SessionError> {
        let Some(plan) = owned
            .action
            .launch_plan()
            .filter(|plan| plan.service_port != 0)
        else {
            return Err(SessionError);
        };
        let scope = self.scope(owned).map_err(|_| SessionError)?;
        let keys = self
            .identities
            .load(&scope, owned.identity.payload_digest)
            .map_err(|_| SessionError)?;
        let deployment = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| SessionError)?;
        let served = deployment["routes"]
            .as_array()
            .and_then(|r| r.first())
            .and_then(|r| r.as_str())
            .ok_or(SessionError)?;
        self.ingress
            .register(
                scope.clone(),
                Self::endpoint(plan).parse().map_err(|_| SessionError)?,
                served.into(),
                keys.gate,
                keys.inference,
            )
            .map_err(|_| SessionError)?;
        // ADR 0031 §6, §7: unknown when the launch's approved profile is no
        // longer held; an entry already bound to this launch keeps its own.
        self.ingress
            .bind_handle(
                &scope,
                &owned.identity.command_id,
                self.retained_access(owned),
            )
            .map_err(|_| SessionError)?;
        Ok(scope)
    }

    /// SPEC §§6.1, 13.2 (G2): re-prove a retained launch after a session loss.
    ///
    /// The journaled group must still be exactly the one whose readiness the
    /// launch recorded (PID, boot and start identity), and the engine must answer
    /// a fresh `/v1/models` read and the deployment's own probe (a chat
    /// completion, or ADR 0030 §3's fixed decision) with the launch's own native key.
    /// Only then is the result persisted and the gate reopened for this session.
    /// Any failure leaves the gate closed and claims nothing; ownership stays.
    async fn reprobe(
        &self,
        session: u64,
        command: &MemberCommand,
        owned_handle: &str,
    ) -> Result<(), SessionError> {
        let owned = self
            .journal
            .retained_command(owned_handle)
            .map_err(|_| SessionError)?;
        let MemberAction::LaunchSingle(plan) = &owned.action else {
            return Err(SessionError);
        };
        let journal = self.journal.clone();
        let probe = command.clone();
        let expected = tokio::task::spawn_blocking(move || journal.probe_target(&probe))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        let effective = self.resolve_retained(&owned).map_err(|_| SessionError)?;
        let scope = self.scope(&owned).map_err(|_| SessionError)?;
        let keys = self
            .identities
            .load(&scope, owned.identity.payload_digest)
            .map_err(|_| SessionError)?;
        let served = effective.routes.first().cloned().ok_or(SessionError)?;
        let adapter = self.probe_adapter(&effective, plan, &keys, &served)?;
        let member = MemberRef {
            deployment_id: owned.identity.deployment_id.clone(),
            member_id: plan.binding_id.clone(),
        };
        fresh_probe(
            adapter.as_ref(),
            &member,
            &served,
            effective.api,
            &effective
                .profile
                .custom
                .as_ref()
                .and_then(|custom| custom.manifest.field_types.clone())
                .unwrap_or_default(),
            command.identity.deadline_ms - PROBE_MARGIN_MS,
        )
        .await?;
        // ADR 0031 §7: a custom launch's listeners are checked again
        // whenever this host re-proves it, after the probe and before the
        // gate reopens; one off loopback stops the launch. ADR 0035 §5: so
        // are a built-in engine's on several GPUs. ADR 0039 §14: and a
        // native TensorFold launch's, on every native version.
        let several_gpus = plan.devices.len() >= 2;
        if effective.profile.engine == Engine::Custom
            || several_gpus
            || tensorfold::native_line(&effective)
        {
            let journal = self.journal.clone();
            let owner = owned_handle.to_owned();
            let checked = tokio::task::spawn_blocking(move || {
                let alive: Vec<_> = journal
                    .inspect_owned(&owner)
                    .map_err(|_| SessionError)?
                    .into_iter()
                    .filter(|(_, presence)| {
                        *presence == keystone_domain::completion::Presence::Alive
                    })
                    .map(|(identity, _)| identity)
                    .collect();
                let check = if several_gpus {
                    local_tp::check_listeners(&alive)
                } else {
                    custom::check_listeners(&alive)
                };
                match check {
                    Ok(()) => Ok(()),
                    Err(keystone_adapters::custom::ListenerCheck::Exposed(_)) => {
                        let recorded: Vec<_> = journal
                            .inspect_owned(&owner)
                            .map(|seen| seen.into_iter().map(|(identity, _)| identity).collect())
                            .unwrap_or_default();
                        custom::stop_exposed(&recorded);
                        Err(SessionError)
                    }
                    Err(_) => Err(SessionError),
                }
            })
            .await
            .map_err(|_| SessionError)?;
            checked?;
        }
        // ADR 0033 §§3, 5, 9: a launch with an LMCache server re-proves it
        // too, and is never re-proved while this host forbids LMCache.
        self.reprove_lmcache(plan, &effective, &expected).await?;
        let journal = self.journal.clone();
        let id = command.identity.command_id.clone();
        tokio::task::spawn_blocking(move || {
            journal.record_probe_ready(session, &id, keystone_protocol::now_unix_ms(), &expected)
        })
        .await
        .map_err(|_| SessionError)?
        .map_err(|_| SessionError)?;
        let scope = self.register_retained(&owned)?;
        self.publish_ready(session, owned_handle, &command.identity.command_id, &scope)
    }

    /// ADR 0028 §9 (decided 2026-10-06): the completion probe. The retained
    /// launch it names (a single launch or a group's head, the only member
    /// that serves) must still be the live, ready group its readiness
    /// recorded; the engine is then asked for one completion at temperature 0
    /// of at most `max_tokens` tokens, on its loopback endpoint with the
    /// launch's own inference key (ADR 0012), never through ingress or the
    /// router. The answer is the generated token ids and text (owner decision
    /// 2026-10-09: the text serves a single launch's wake canary when the
    /// engine answers no token ids); nothing is recorded and no gate moves.
    /// Any failure, or an answer with more token ids than were asked for, is
    /// an error, which the result reports as no answer.
    async fn complete(
        &self,
        command: &MemberCommand,
        owned_handle: &str,
        max_tokens: u32,
    ) -> Result<keystone_adapters::completion_probe::ProbeAnswer, SessionError> {
        let (adapter, _, served, bound, _) = self.retained_probe(command, owned_handle).await?;
        let answer =
            tokio::time::timeout(bound, adapter.complete_probe(&served, max_tokens, bound))
                .await
                .map_err(|_| SessionError)?
                .map_err(|_| SessionError)?;
        if answer.tokens.len() > max_tokens as usize
            || answer.text.len() > keystone_protocol::execution::PROBE_TEXT_MAX_BYTES
        {
            return Err(SessionError);
        }
        Ok(answer)
    }

    /// ADR 0030 §4: the decision probe of a retained decisions launch, as
    /// [`Self::complete`] runs a completion: the launch must still be the
    /// live, ready group its readiness recorded, and the engine answers the
    /// fixed decision on loopback with the launch's own key. Nothing is
    /// recorded and no gate moves. A launch that is not a decisions
    /// deployment is never asked (it would answer as chat or not at all); any
    /// failure or malformed answer is an error, which the result reports as
    /// no answer.
    async fn decide(
        &self,
        command: &MemberCommand,
        owned_handle: &str,
    ) -> Result<keystone_adapters::decision_probe::DecisionAnswer, SessionError> {
        let (adapter, api, served, bound, _) = self.retained_probe(command, owned_handle).await?;
        if api != keystone_config::effective::DeploymentApi::Decisions {
            return Err(SessionError);
        }
        tokio::time::timeout(bound, adapter.decision_probe(&served, bound))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)
    }

    /// ADR 0036 §§5, 6: the embedding probe of a retained embeddings launch,
    /// as [`Self::decide`] runs the decision probe: the same live, ready
    /// launch, the fixed embedding on loopback with the launch's own key,
    /// nothing recorded and no gate moved. A launch that is not an embeddings
    /// deployment is never asked; any failure or malformed answer is an
    /// error, which the result reports as no answer.
    async fn embed(
        &self,
        command: &MemberCommand,
        owned_handle: &str,
    ) -> Result<keystone_adapters::embedding_probe::EmbeddingAnswer, SessionError> {
        let (adapter, api, served, bound, _) = self.retained_probe(command, owned_handle).await?;
        if api != keystone_config::effective::DeploymentApi::Embeddings {
            return Err(SessionError);
        }
        let answer = tokio::time::timeout(bound, adapter.embedding_probe(&served, bound))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        // ADR 0036 §6: a vector the protocol would refuse is no answer.
        if answer.dimension() > keystone_protocol::execution::EMBEDDING_PROBE_MAX_DIMENSION {
            return Err(SessionError);
        }
        Ok(answer)
    }

    // ADR 0041 §4: use the retained launch's approved manifest, not the API alone.
    async fn extract(
        &self,
        command: &MemberCommand,
        owned_handle: &str,
    ) -> Result<pb::ExtractionProbeEvidence, SessionError> {
        let (adapter, api, served, bound, declared) =
            self.retained_probe(command, owned_handle).await?;
        if api != keystone_config::effective::DeploymentApi::Extractions || declared.is_empty() {
            return Err(SessionError);
        }
        let answer =
            tokio::time::timeout(bound, adapter.extraction_probe(&served, &declared, bound))
                .await
                .map_err(|_| SessionError)?
                .map_err(|_| SessionError)?;
        let bytes = serde_json::to_vec(&answer.answers).map_err(|_| SessionError)?;
        if bytes.len() > keystone_protocol::execution::EXTRACTION_PROBE_MAX_BYTES {
            return Err(SessionError);
        }
        Ok(pb::ExtractionProbeEvidence {
            probe_version: keystone_adapters::extraction_probe::VERSION,
            declared_field_types: answer
                .declared
                .iter()
                .map(|kind| kind.name().to_owned())
                .collect(),
            answers_json: bytes,
        })
    }

    /// The retained launch a completion, decision or embedding probe names,
    /// bound by the journal's `probe_target`, as an adapter that can only
    /// question it, with its deployment's API, served name and the probe's
    /// bound.
    async fn retained_probe(
        &self,
        command: &MemberCommand,
        owned_handle: &str,
    ) -> Result<RetainedProbe, SessionError> {
        let owned = self
            .journal
            .retained_command(owned_handle)
            .map_err(|_| SessionError)?;
        let plan = owned.action.launch_plan().ok_or(SessionError)?;
        let journal = self.journal.clone();
        let probe = command.clone();
        tokio::task::spawn_blocking(move || journal.probe_target(&probe))
            .await
            .map_err(|_| SessionError)?
            .map_err(|_| SessionError)?;
        let effective = self.resolve_retained(&owned).map_err(|_| SessionError)?;
        let scope = self.scope(&owned).map_err(|_| SessionError)?;
        let keys = self
            .identities
            .load(&scope, owned.identity.payload_digest)
            .map_err(|_| SessionError)?;
        let served = effective.routes.first().cloned().ok_or(SessionError)?;
        let adapter = self.probe_adapter(&effective, plan, &keys, &served)?;
        let bound = Duration::from_millis(
            u64::try_from(
                command.identity.deadline_ms - PROBE_MARGIN_MS - keystone_protocol::now_unix_ms(),
            )
            .unwrap_or(0),
        );
        let declared = effective
            .profile
            .custom
            .as_ref()
            .and_then(|custom| custom.manifest.field_types.clone())
            .unwrap_or_default();
        Ok((adapter, effective.api, served, bound, declared))
    }

    /// SPEC §13 / §13.3: the terminal refusal of a command, and for a launch
    /// the deletion of the credentials its provisioning stored: a launch refused
    /// before any effect keeps no keys behind (T37). `reason` is a closed code
    /// already known (a group Launch's host checks, ADR 0028 §8); without one
    /// the refusal's policy category is recomputed.
    async fn refused_launch(
        &self,
        command: &MemberCommand,
        reason: Option<String>,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        let result = self.refused(command, reason).await?;
        if command.action.launch_plan().is_some() {
            if let Ok(scope) = self.scope(command) {
                let _ = self
                    .identities
                    .retire(&scope, command.identity.payload_digest);
            }
        }
        Ok(result)
    }

    async fn effect(
        self,
        session: u64,
        command: MemberCommand,
        trace: host_spans::StepTrace,
    ) -> Result<pb::MemberExecutionResult, SessionError> {
        if let MemberAction::DigestCheckpoint(plan) = &command.action {
            return self.digest_checkpoint(&command, plan).await;
        }
        if let MemberAction::MaterializeSource(plan) = &command.action {
            return self.materialize_source(&command, plan);
        }
        if let MemberAction::EngineLogTail(plan) = &command.action {
            return self.engine_log_tail(&command, plan).await;
        }
        // ADR 0032 §3: never journaled; bound to its retained launch there.
        if let MemberAction::AbortRequest {
            owned_handle,
            request_id,
        } = &command.action
        {
            return self.abort_request(&command, owned_handle, request_id).await;
        }
        // ADR 0028 §7: a group Prepare is checked here and never journaled.
        if let MemberAction::Prepare(plan) = &command.action {
            return self.prepare_group(&command, plan).await;
        }
        // SPEC §13.2: fence and duplicate checks first (cheap), then the slow
        // half of admission outside the journal's locks. A replay or a fenced
        // command never measures anything; a refusal is the terminal answer.
        let journal = self.journal.clone();
        let checked = command.clone();
        let fresh = tokio::task::spawn_blocking(move || journal.precheck(session, &checked))
            .await
            .map_err(|_| SessionError)?;
        // ADR 0028 §8 (R7, R33): a fresh group Launch runs its Prepare checks
        // again now, before its admission, against the digest its host's
        // DigestCheckpoint measured. One that fails them is refused with the
        // closed code: nothing is journaled or spawned. A replay is never
        // checked again: its own engine holds these ports.
        if matches!(command.action, MemberAction::Launch { .. }) && matches!(fresh, Ok(true)) {
            let host = self.clone();
            let checked = command.clone();
            if let Err(code) =
                tokio::task::spawn_blocking(move || host.check_group_launch(&checked))
                    .await
                    .map_err(|_| SessionError)?
            {
                return self.refused_launch(&command, Some(code)).await;
            }
        }
        if matches!(
            command.action,
            MemberAction::LaunchSingle(_)
                | MemberAction::Launch { .. }
                | MemberAction::Park { .. }
                | MemberAction::Restore { .. }
        ) && matches!(fresh, Ok(true))
        {
            let host = self.clone();
            let admitted = command.clone();
            // SPEC §13.2 (review decision): the GPU is sampled here, before
            // the journal is locked; the locked recheck reads this sample.
            match tokio::task::spawn_blocking(move || {
                host.pre_admit(&admitted)?;
                host.sample_before_lock(&admitted);
                Ok(())
            })
            .await
            .map_err(|_| SessionError)?
            {
                Ok(()) => {}
                Err(LaunchVerdict::Refused(_)) => return self.refused_launch(&command, None).await,
                Err(LaunchVerdict::Uncertain) => return Err(SessionError),
            }
        }
        // ADR 0037 §4: a fresh Terminate's stop, from closing its gate to its
        // signalled processes, as `keystone.host.stop`. One held back by the
        // engine's idle gate signals nothing and ends `uncertain`.
        let mut stop: Option<host_spans::Step> = None;
        if let MemberAction::Terminate { owned_handle, .. } = &command.action {
            match fresh {
                Ok(true) => {
                    stop = Some(trace.step(keystone_trace::Name::HostStop, &command));
                    // A restarted host has no in-memory gate. Re-register the
                    // exact retained scope closed using its protected
                    // credentials. A handle this host never launched has no
                    // scope to close. Admission has already closed at the
                    // controller; close the host gate before termination,
                    // retaining any active stream count. A scope that cannot
                    // be registered has no entry here to forward through, so
                    // there is nothing of it to close.
                    if let Some(scope) = self
                        .journal
                        .retained_command(owned_handle)
                        .ok()
                        .and_then(|owned| self.register_retained(&owned).ok())
                    {
                        self.ingress.close(&scope).map_err(|_| SessionError)?;
                    }
                    // Spec §5, ADR 0023 §6: the engine's own counters are read
                    // before the Terminate is journaled. One held back is
                    // answered unresolved and is gated again when redelivered;
                    // it never ends the session.
                    let interrupting = command.identity.expected_state == "initializing"
                        && self
                            .journal
                            .claimed_launches("")
                            .map_err(|_| SessionError)?
                            .iter()
                            .any(|launch| {
                                launch.command.identity.command_id == *owned_handle
                                    && (matches!(
                                        launch.phase,
                                        crate::journal::ClaimPhase::Starting
                                            | crate::journal::ClaimPhase::Changing
                                    ) || matches!(
                                        launch.command.action,
                                        MemberAction::Launch { .. }
                                    ))
                            });
                    if !interrupting
                        && !self
                            .clear_to_terminate(owned_handle, command.identity.deadline_ms)
                            .await?
                    {
                        return self.unsignalled_terminate(&command, owned_handle);
                    }
                }
                Ok(false) => {}
                // What `accept` would refuse it with; nothing is closed.
                Err(_) => return Err(SessionError),
            }
        }
        let policy = Arc::new(self.clone());
        let journal = self.journal.clone();
        let accepted_command = command.clone();
        // SPEC §§6.4, 13.2: the engine's own account of a launch that exited
        // before readiness; only its bounded summary leaves the host.
        let mut launch_failed: Option<String> = None;
        // ADR 0028 §9 (decided 2026-10-06): what a completion probe generated.
        let mut probe = keystone_adapters::completion_probe::ProbeAnswer::default();
        // ADR 0030 §4: what a decision probe answered.
        let mut decided: Option<keystone_adapters::decision_probe::DecisionAnswer> = None;
        // ADR 0036 §§5, 6: what an embedding probe answered.
        let mut embedded: Option<keystone_adapters::embedding_probe::EmbeddingAnswer> = None;
        let mut extracted: Option<pb::ExtractionProbeEvidence> = None;
        let acceptance = match tokio::task::spawn_blocking(move || {
            journal.accept(
                session,
                &accepted_command,
                keystone_protocol::now_unix_ms(),
                policy.as_ref(),
            )
        })
        .await
        .map_err(|_| SessionError)?
        {
            Ok(acceptance) => acceptance,
            // SPEC §13: local policy refused before anything was journaled.
            // That is terminal evidence, not a reason to end the session.
            Err(JournalError::Unauthorized) => return self.refused_launch(&command, None).await,
            Err(_) => return Err(SessionError),
        };
        if let MemberAction::Terminate { owned_handle, .. } = &command.action {
            self.revoke_ready(owned_handle)?;
            if let Some(scope) = self
                .journal
                .retained_command(owned_handle)
                .ok()
                .and_then(|owned| self.register_retained(&owned).ok())
            {
                self.ingress.close(&scope).map_err(|_| SessionError)?;
            }
        }
        match acceptance {
            // ADR 0028 §9 (decided 2026-10-06, OD6): the journal keeps no
            // token ids, so an exact resend of a completion probe (its first
            // reply lost) runs the bounded completion again. It records
            // nothing and moves no gate, so running it twice is harmless; a
            // reply without tokens would read as a failed probe and tear a
            // healthy group down.
            Acceptance::Replay(_) => match &command.action {
                MemberAction::Probe {
                    owned_handle,
                    max_tokens: Some(max_tokens),
                    ..
                } => {
                    probe = self
                        .complete(&command, owned_handle, *max_tokens)
                        .await
                        .unwrap_or_default();
                }
                // ADR 0030 §4: a decision probe likewise records nothing.
                MemberAction::Probe {
                    owned_handle,
                    decision: true,
                    ..
                } => {
                    decided = self.decide(&command, owned_handle).await.ok();
                }
                // ADR 0036 §§5, 6: and an embedding probe.
                MemberAction::Probe {
                    owned_handle,
                    embedding: true,
                    ..
                } => {
                    embedded = self.embed(&command, owned_handle).await.ok();
                }
                // ADR 0041 §4: a replay questions the retained extraction anew.
                MemberAction::Probe {
                    owned_handle,
                    extraction: true,
                    ..
                } => {
                    extracted = self.extract(&command, owned_handle).await.ok();
                }
                _ => {}
            },
            Acceptance::Fresh(ticket) => match &command.action {
                MemberAction::LaunchSingle(plan) | MemberAction::Launch { member: plan, .. } => {
                    // SPEC §§6.1, 13.2: a launch that fails (an engine that
                    // exits before readiness, an unanswered model probe) is
                    // evidence for the controller, not a lost session. Ending
                    // the session here made the controller wait out the whole
                    // Initialize deadline for an engine that had died at once,
                    // and tore down every other effect on the host (found live,
                    // M16 on host-b). The journal's result below reports the
                    // recorded processes and their presence with the model
                    // unusable and the claim retained, and the controller settles
                    // the launch with a Terminate on gone evidence. A journal
                    // that cannot answer still ends the session there.
                    if let Err(error) = self.launch_native(session, ticket, &command, plan).await {
                        launch_failed = error.engine;
                    }
                }
                // Gated before acceptance, above.
                MemberAction::Terminate { .. } => {
                    let journal = self.journal.clone();
                    let policy = Arc::new(self.clone());
                    tokio::task::spawn_blocking(move || {
                        journal.execute(ticket, keystone_protocol::now_unix_ms(), policy.as_ref())
                    })
                    .await
                    .map_err(|_| SessionError)?
                    .map_err(|_| SessionError)?;
                    if let Some(stop) = stop.as_mut() {
                        stop.end(keystone_trace::Outcome::Completed, None);
                    }
                }
                MemberAction::Inspect => {
                    let journal = self.journal.clone();
                    let policy = Arc::new(self.clone());
                    tokio::task::spawn_blocking(move || {
                        journal.execute(ticket, keystone_protocol::now_unix_ms(), policy.as_ref())
                    })
                    .await
                    .map_err(|_| SessionError)?
                    .map_err(|_| SessionError)?;
                }
                MemberAction::Probe {
                    owned_handle,
                    max_tokens,
                    decision,
                    embedding,
                    extraction,
                } => {
                    let journal = self.journal.clone();
                    let policy = Arc::new(self.clone());
                    tokio::task::spawn_blocking(move || {
                        journal.execute(ticket, keystone_protocol::now_unix_ms(), policy.as_ref())
                    })
                    .await
                    .map_err(|_| SessionError)?
                    .map_err(|_| SessionError)?;
                    match max_tokens {
                        // ADR 0028 §9: a completion that fails or answers no
                        // token ids is ordinary evidence too: the result
                        // carries none, which the controller reads as a
                        // failed probe. Readiness and the gate are untouched.
                        Some(max_tokens) => {
                            probe = self
                                .complete(&command, owned_handle, *max_tokens)
                                .await
                                .unwrap_or_default();
                        }
                        // ADR 0030 §4: likewise a decision probe that fails or
                        // answers malformed carries no answer.
                        None if *decision => {
                            decided = self.decide(&command, owned_handle).await.ok();
                        }
                        // ADR 0036 §§5, 6: and an embedding probe.
                        None if *embedding => {
                            embedded = self.embed(&command, owned_handle).await.ok();
                        }
                        // ADR 0041 §4: failure carries no answer, never a fallback.
                        None if *extraction => {
                            extracted = self.extract(&command, owned_handle).await.ok();
                        }
                        // An engine that does not answer is ordinary evidence:
                        // the result below reports it unusable with ownership
                        // retained.
                        None => {
                            let _ = self.reprobe(session, &command, owned_handle).await;
                        }
                    }
                }
                // SPEC §§9.1, 10 (W4): the outcome, including a refusal or an
                // uncertain engine effect, is persisted evidence in the result.
                MemberAction::Park { .. } | MemberAction::Restore { .. } => {
                    self.residency(session, ticket, &command).await?;
                }
                _ => return Err(SessionError),
            },
        }
        // ADR 0037 §4: a Terminate's (or its resend's) check that the launch's
        // processes are gone, as `keystone.host.verify_release`: `completed`
        // only on gone evidence for every process, `uncertain` otherwise.
        let mut verify = matches!(command.action, MemberAction::Terminate { .. })
            .then(|| trace.step(keystone_trace::Name::HostVerifyRelease, &command));
        let now = keystone_protocol::now_unix_ms();
        let mut result = self
            .journal
            .execution_result(&command.identity.command_id, now)
            .map_err(|_| SessionError)?;
        if result.model_usable && now.saturating_sub(result.observed_at_unix_ms) > 2_000 {
            // A replay after the native probe expired is an owned, unresolved
            // launch. Keep reporting current physical ownership, never Ready.
            result.model_usable = false;
            result.observed_at_unix_ms = now;
        }
        if result.state == "completed" {
            result.probe_tokens = probe.tokens;
            result.probe_text = probe.text;
            result.probe_decision = decided.map(|answer| pb::DecisionProbeEvidence {
                probe_version: keystone_adapters::decision_probe::VERSION,
                choice: answer.choice,
                probabilities: answer
                    .probabilities
                    .into_iter()
                    .map(|(option, probability)| pb::DecisionProbability {
                        option,
                        probability,
                    })
                    .collect(),
            });
            result.probe_embedding = embedded.map(|answer| pb::EmbeddingProbeEvidence {
                probe_version: keystone_adapters::embedding_probe::VERSION,
                vector: answer.vector,
            });
            result.probe_extraction = extracted;
        }
        if command.action.launch_plan().is_some()
            && result.state == "launched"
            && !result.model_usable
            && !result.processes.is_empty()
            && result.processes.iter().all(|p| p.presence == "gone")
        {
            // SPEC §§6.4, 13.2: the engine exited before readiness. Say why in
            // one bounded line: the exit this host reaped and the option names
            // the engine refused, never a value or other engine output.
            result.launch_failure = launch_failure(&result, launch_failed.as_deref());
        }
        if let MemberAction::Terminate { owned_handle, .. } = &command.action {
            // SPEC §§6, 13.3 (U5 recovery live run): the terminated launch's
            // ingress entry outlived it, so the next launch of the same member
            // (a failed launch keeps its generation) was refused as stale and
            // never started. Only this host's own gone evidence retires it.
            let gone = result.state == "completed"
                && !result.claim_retained
                && result.processes.iter().all(|p| p.presence == "gone");
            if let Some(verify) = verify.as_mut() {
                let outcome = if gone {
                    keystone_trace::Outcome::Completed
                } else {
                    keystone_trace::Outcome::Uncertain
                };
                verify.end(outcome, None);
            }
            if gone {
                if let Ok(scope) = self
                    .journal
                    .retained_command(owned_handle)
                    .and_then(|owned| self.scope(&owned))
                {
                    self.ingress.retire(&scope).map_err(|_| SessionError)?;
                    // SPEC §13.3 / T37: a gone launch's credentials go with it.
                    if let Ok(owned) = self.journal.retained_command(owned_handle) {
                        let _ = self
                            .identities
                            .retire(&scope, owned.identity.payload_digest);
                        // SPEC §13.3: only verified release evicts the live
                        // profile cache; the journal keeps its audit evidence.
                        self.launch_profiles
                            .lock()
                            .map_err(|_| SessionError)?
                            .remove(&owned.identity.payload_digest);
                    }
                    // SPEC §9.2: a gone launch's saver enrollment is stale.
                    if let Some(saver) = &self.saver {
                        saver.retire(&scope.binding_id);
                    }
                    // SPEC §8.2 / T21 (found live 2026-09-23): a signalled
                    // stop never ran the entry's exit handler, so the gone
                    // launch's rendezvous directory is removed here.
                    if let Some(rendezvous) = &self.rendezvous {
                        rendezvous.retire(&scope.incarnation);
                    }
                    // ADR 0033 §4: and its LMCache directory.
                    if let Some(dirs) = &self.lmcache_dirs {
                        dirs.retire(&scope.incarnation);
                    }
                }
            }
        }
        let authority = self.authority.lock().map_err(|_| SessionError)?;
        if authority.session != Some(session)
            || !authority
                .ready
                .values()
                .any(|ready| *ready == command.identity.command_id)
        {
            // A previous session's model probe cannot reopen forwarding.
            result.model_usable = false;
            result.observed_at_unix_ms = now;
        }
        if result.model_usable {
            // Exact, still-fresh replay may recover a lost acknowledgement. An
            // in-memory gate lost on host restart is rebuilt only for this scope.
            let owned = match &command.action {
                MemberAction::Probe { owned_handle, .. }
                | MemberAction::Restore { owned_handle, .. } => self
                    .journal
                    .retained_command(owned_handle)
                    .map_err(|_| SessionError)?,
                _ => command.clone(),
            };
            let scope = self.register_retained(&owned)?;
            self.ingress.open(&scope).map_err(|_| SessionError)?;
        }
        // SPEC §§6.1, 13.2; ADR 0041 §4: a stale or previous-session
        // launch reply cannot carry its successful startup reference. A
        // dedicated extraction Probe keeps its answer without moving a gate.
        if command.action.launch_plan().is_some() && !result.model_usable {
            result.probe_extraction = None;
        }
        Ok(result)
    }
}

/// Why a native launch did not reach readiness. `engine` is the adapter's own
/// launch failure text, for this host only: it is reduced to a bounded summary
/// ([`launch_failure`]) before anything leaves the host.
struct LaunchError {
    engine: Option<String>,
}
impl From<SessionError> for LaunchError {
    fn from(_: SessionError) -> Self {
        Self { engine: None }
    }
}

/// ADR 0033 §10: under the host's or the deployment's zero retention every
/// process a launch starts (its engine, its server, a wake's engine) runs
/// with `RLIMIT_CORE` 0 and keeps its output in memory.
fn spawn_policy(effective: &EffectiveDeployment) -> keystone_launchers::SpawnPolicy {
    let zero = effective.retention == keystone_config::lmcache::Retention::Zero
        || effective.host.retention == keystone_config::lmcache::Retention::Zero;
    keystone_launchers::SpawnPolicy {
        no_core_dumps: zero,
        memory_logs: zero,
    }
}

/// ADR 0028 §8: a group Launch's plan and this command's member of it.
fn group_member(command: &MemberCommand) -> Option<(&GroupPlan, &MemberPlan)> {
    let plan = command.action.group_launch()?;
    let member = plan
        .members()
        .iter()
        .find(|member| member.member == command.identity.member)?;
    Some((plan, member))
}

/// ADR 0035 §§4, 11: a single launch's device list corroborated against what
/// this host resolved: empty for a launch on one GPU (and a group member,
/// whose devices its group plan names); otherwise exactly the effective
/// deployment's claims in rank order, each a GPU of this host's accepted
/// inventory (a device whose domain is a device domain) with a published
/// UUID or a `gpuN` index to pin it by.
fn local_devices_match(plan: &SingleLaunchPlan, effective: &EffectiveDeployment) -> bool {
    if plan.devices.is_empty() {
        return effective.selected_devices.len() <= 1;
    }
    plan.devices.len() == effective.selected_devices.len()
        && plan
            .devices
            .iter()
            .zip(&effective.selected_devices)
            .all(|(device, claim)| {
                *device == claim.id
                    && effective.host.devices.get(device).is_some_and(|policy| {
                        let discrete =
                            effective
                                .host
                                .domains
                                .get(&policy.domain)
                                .is_some_and(|domain| {
                                    domain.memory
                                        == keystone_config::effective::DomainMemory::Device
                                });
                        let index = device.strip_prefix("gpu").is_some_and(|n| {
                            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                        });
                        discrete && (policy.physical_gpu_uuid.is_some() || index)
                    })
            })
}

/// SPEC §3.1, ADR 0028 §5: the loopback port a launch leases: a single
/// launch's or a group head's service port, a SGLang worker's loopback port,
/// none for any other group worker (it serves nothing).
fn leased_port(command: &MemberCommand) -> Option<u16> {
    match &command.action {
        MemberAction::LaunchSingle(plan) => Some(plan.service_port),
        MemberAction::Launch { member, .. } if member.service_port != 0 => {
            Some(member.service_port)
        }
        MemberAction::Launch { .. } => group_member(command).and_then(|(_, m)| m.worker_port),
        _ => None,
    }
}

/// ADR 0028 §12 (R12): whether a group worker of `effective` enrolls a saver
/// observation, so needs its own observation credential: a SGLang launch with
/// the memory saver on (a deep one).
fn worker_observes(effective: &EffectiveDeployment) -> bool {
    matches!(
        &effective.engine_config,
        keystone_domain::launch::LaunchSettings::Sglang(settings) if settings.memory_saver
    )
}

/// R33 (ADR 0028 §5, §13): whether a SGLang deployment document turns DP
/// attention on, read from its own `engine_config`: the setting itself, or
/// the flag among its extra arguments (`--enable-dp-attention`, or SGLang
/// 1.0.0's `--attn-dp-size` / `--attention-data-parallel-size` > 1). Both
/// are reserved SGLang fields today, so such a document is refused at
/// resolution; this keeps the head's port checks right if it is ever admitted.
fn dp_attention(deployment_config: &str) -> bool {
    let Ok(document) = serde_json::from_str::<serde_json::Value>(deployment_config) else {
        return false;
    };
    let config = &document["engine_config"];
    if config["enable_dp_attention"].as_bool() == Some(true)
        || config["attn_dp_size"].as_u64().is_some_and(|n| n > 1)
    {
        return true;
    }
    config["extra_args"].as_array().is_some_and(|args| {
        let mut iter = args.iter().filter_map(serde_json::Value::as_str);
        while let Some(arg) = iter.next() {
            if arg == "--enable-dp-attention" || arg.starts_with("--enable-dp-attention=") {
                return true;
            }
            for flag in ["--attn-dp-size", "--attention-data-parallel-size"] {
                if arg == flag {
                    if iter
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_some_and(|n| n > 1)
                    {
                        return true;
                    }
                } else if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
                    if value.parse::<u64>().ok().is_some_and(|n| n > 1) {
                        return true;
                    }
                }
            }
        }
        false
    })
}

/// SPEC §§6.4, 13.2: the bounded summary of a launch whose recorded processes
/// all exited before readiness, with the exit status this host's launcher
/// reaped (the api process first) when it knows it. ADR 0031 §7, §10: a
/// custom launch this host stopped for listening off loopback reports that,
/// with its closed code and the address and port (never a path or a value);
/// ADR 0039 §14, §16: so does a native TensorFold launch.
fn launch_failure(result: &pb::MemberExecutionResult, engine: Option<&str>) -> String {
    use keystone_adapters::launch_failure::{summary, EngineExit};
    if let Some(exposed) = engine
        .and_then(|text| text.lines().next())
        .filter(|line| {
            [
                keystone_config::custom::LISTENER_EXPOSED,
                keystone_config::tensorfold_native::LISTENER_EXPOSED,
                keystone_domain::local_tp::ENGINE_LISTENER_EXPOSED,
                keystone_domain::local_tp::TP_RANK_UNOBSERVED,
            ]
            .iter()
            .any(|code| line.starts_with(&format!("{code}:")))
        })
        .filter(|line| keystone_protocol::execution::is_launch_failure_text(line))
    {
        return exposed.to_owned();
    }
    let mut processes: Vec<&pb::OwnedProcessObservation> = result.processes.iter().collect();
    processes.sort_by_key(|p| p.role != "api");
    let exit = processes.iter().find_map(|p| {
        let identity = keystone_domain::completion::ProcessIdentity {
            role: p.role.clone(),
            pid: p.pid,
            boot_id: p.boot_id.clone(),
            start_ticks: p.start_ticks,
        };
        match keystone_launchers::reaped::status_of(&identity)? {
            keystone_launchers::reaped::ReapedStatus::Code(code) => Some(EngineExit::Code(code)),
            keystone_launchers::reaped::ReapedStatus::Signal(signal) => {
                Some(EngineExit::Signal(signal))
            }
        }
    });
    summary(engine.unwrap_or(""), exit)
}

/// SPEC §6.1: a fresh native model probe, the same evidence a launch's readiness
/// rests on. The served name must be listed, and the model must answer a short
/// completion through the same authenticated path inference uses. HTTP liveness
/// alone is never readiness. ADR 0030 §3: a decisions deployment answers the
/// fixed decision instead, complete and well-formed, and is never sent a
/// chat probe. ADR 0036 §5: an embeddings deployment answers the fixed
/// embedding, and is never sent a chat or decision probe.
async fn fresh_probe(
    engine: &dyn NativeEngine,
    member: &MemberRef,
    served: &str,
    api: keystone_config::effective::DeploymentApi,
    declared: &[keystone_config::extractions::FieldType],
    stop_at_ms: i64,
) -> Result<(), SessionError> {
    let remaining = || {
        Duration::from_millis(
            u64::try_from(stop_at_ms - keystone_protocol::now_unix_ms()).unwrap_or(0),
        )
    };
    let listed = tokio::time::timeout(
        remaining().min(PROBE_MODELS_TIMEOUT),
        engine.check_readiness(member),
    )
    .await
    .map_err(|_| SessionError)?
    .map_err(|_| SessionError)?;
    if listed != Readiness::Ready {
        return Err(SessionError);
    }
    let bound = remaining().min(PROBE_CHAT_TIMEOUT);
    match api {
        // ADR 0041 §4: never replace an extraction probe with a chat probe.
        keystone_config::effective::DeploymentApi::Extractions => {
            return tokio::time::timeout(bound, engine.extraction_probe(served, declared, bound))
                .await
                .map_err(|_| SessionError)?
                .map(|_| ())
                .map_err(|_| SessionError);
        }
        // ADR 0053 §4: video manifests require `health`, which already passed
        // in `check_readiness`; never substitute a chat probe or render job.
        keystone_config::effective::DeploymentApi::Videos => {
            return Ok(());
        }
        keystone_config::effective::DeploymentApi::Chat => {}
        keystone_config::effective::DeploymentApi::Decisions => {
            return tokio::time::timeout(bound, engine.decision_probe(served, bound))
                .await
                .map_err(|_| SessionError)?
                .map(|_| ())
                .map_err(|_| SessionError);
        }
        keystone_config::effective::DeploymentApi::Embeddings => {
            return tokio::time::timeout(bound, engine.embedding_probe(served, bound))
                .await
                .map_err(|_| SessionError)?
                .map(|_| ())
                .map_err(|_| SessionError);
        }
    }
    let body = serde_json::json!({
        "model": served,
        "messages": [{"role": "user", "content": "Say ready."}],
        "max_tokens": 8,
        "temperature": 0,
    });
    let answer = tokio::time::timeout(
        remaining().min(PROBE_CHAT_TIMEOUT),
        engine.forward_chat(&body.into()),
    )
    .await
    .map_err(|_| SessionError)?
    .map_err(|_| SessionError)?;
    if !keystone_adapters::forward::probe_answered(&answer) {
        return Err(SessionError);
    }
    Ok(())
}

/// The adapter's Initialize step for exactly the accepted command's fence.
fn initialize_command(
    command: &MemberCommand,
    plan: &SingleLaunchPlan,
    effective: &EffectiveDeployment,
) -> RuntimeCommand {
    let id = &command.identity;
    RuntimeCommand {
        action: RuntimeAction::Initialize,
        context: StepExecutionContext {
            token: TransitionToken {
                deployment_id: id.deployment_id.clone(),
                revision: id.revision,
                generation: id.generation,
                operation_id: id.operation_id.clone(),
                step_id: id.step_id.clone(),
            },
            binding_id: plan.binding_id.clone(),
            incarnation: plan.incarnation.clone(),
            issued_at_ms: plan.issued_at_ms,
            deadline_ms: id.deadline_ms,
            identities: ExecutionIdentities::OwnedLaunch,
            completion_target: None,
            grant_id: Some(plan.grant_id.clone()),
            launch_settings: Some(effective.engine_config.clone()),
        },
    }
}

impl LocalExecutionPolicy for NativeHostExecution {
    fn authorize(&self, command: &MemberCommand) -> Result<(), JournalError> {
        if command.identity.controller_id != self.controller_id
            || command.identity.member.host_id != self.host_id
        {
            return Err(JournalError::Unauthorized);
        }
        match &command.action {
            // ADR 0028 §8: a group member's launch is admitted exactly as a
            // single launch is, on its own member launch (its host checks ran
            // again just before acceptance, `check_group_launch`). Like a
            // single launch it is sent to a reserved member.
            MemberAction::LaunchSingle(plan) | MemberAction::Launch { member: plan, .. }
                if command.identity.expected_state == "reserved" =>
            {
                // ADR 0014 §7, SPEC §13: checkpoint, pool shape and memory, the
                // same admission provisioning runs and reports when refused.
                // This runs under the journal's locks, so the GPU is read from
                // the sample taken just before them (`sample_before_lock`).
                Ok(self.admit_launch(command, plan, GpuReading::BeforeLock)?)
            }
            MemberAction::Terminate { .. }
                if matches!(
                    command.identity.expected_state.as_str(),
                    "retained" | "initializing"
                ) =>
            {
                Ok(())
            }
            // SPEC §§6.1, 13.2: a probe questions an engine this host already
            // owns; the journal binds it to that exact retained launch.
            MemberAction::Probe { .. } if command.identity.expected_state == "ready" => Ok(()),
            MemberAction::Inspect => Ok(()),
            // ADR 0028 §7: a group Prepare (it always carries a group plan) has
            // no process effect; this host's own checks decide its answer, and
            // it is never journaled.
            MemberAction::Prepare(_) => Ok(()),
            // SPEC §§9.1, 10: Park only a ready launch, Restore only a parked
            // one. The journal binds the named launch and asks
            // `authorize_residency` about its tier before anything is recorded.
            MemberAction::Park { .. } if command.identity.expected_state == "ready" => Ok(()),
            MemberAction::Restore { .. } if command.identity.expected_state == "parked" => Ok(()),
            _ => Err(JournalError::Unauthorized),
        }
    }
    fn authorize_residency(
        &self,
        command: &MemberCommand,
        owner: &MemberCommand,
    ) -> Result<(), JournalError> {
        // ADR 0028 §12: a single launch, or a group's head (vLLM, SGLang),
        // parks under exactly the rules below; a worker never does.
        let Some(plan) = owner
            .action
            .launch_plan()
            .filter(|_| crate::journal::parks_in_place(owner))
        else {
            return Err(JournalError::Unauthorized);
        };
        if command.identity.controller_id != self.controller_id
            || command.identity.member.host_id != self.host_id
        {
            return Err(JournalError::Unauthorized);
        }
        // The owner's approved configuration, resolved from this host's own
        // policy: never the controller's description of it.
        let effective = self.resolve_retained(owner)?;
        // ADR 0033 §7: a `restart_only` launch with its LMCache on parks by
        // stopping its engine and keeping its server; no sleep is driven.
        if self.restart_parks(owner, &effective) {
            return Ok(());
        }
        // Owner decision (ADR 0012): park only at the declared tier. A
        // `restart_only` deployment never parks. `host_backed` is refused on
        // unified pools at resolution (ADR 0010 decision 5), so where it
        // resolved the pools are distinct and it parks to host RAM (discrete
        // GPU design §5); `deep` parks everywhere.
        if !effective.residency.parks() {
            return Err(JournalError::Unauthorized);
        }
        // ADR 0008: a Park needs the internals deep parking drives; a build the
        // launch-time probe found without them is refused, launch unchanged.
        // SPEC §13.2: that measurement ran outside the lock when the command
        // was pre-admitted; only a command that was not runs it here.
        if !self.pre_admitted(command)
            && self
                .park_capability(&effective, &plan.profile_name)
                .is_some()
        {
            return Err(JournalError::Unauthorized);
        }
        match effective.profile.engine {
            // SPEC §9.1 / T21: the host's deep-park policy must admit the
            // sleep and collective controls, and the launch must have been
            // started with sleep mode behind the guard.
            Engine::Vllm => {
                let launch = self.vllm_plan(&effective, plan, None)?;
                if keystone_adapters::vllm::park_policy(&effective)
                    != keystone_adapters::ParkPolicy::Enabled
                    || launch.sleep_flags.is_empty()
                {
                    return Err(JournalError::Unauthorized);
                }
                Ok(())
            }
            Engine::Sglang => Ok(()),
            // ADR 0023 §6: TensorFold never parks. ADR 0028 §2, §12 (OD3): a
            // TensorFold group is restart-only; its head refuses by its tier.
            Engine::Tensorfold => Err(JournalError::Unauthorized),
            // ADR 0029 §1, §10: llama.cpp is restart-only and never parks.
            Engine::Llamacpp => Err(JournalError::Unauthorized),
            // ADR 0031 §4: a custom engine is restart-only and never parks.
            Engine::Custom => Err(JournalError::Unauthorized),
        }
    }
    fn render_launch(&self, _: &MemberCommand) -> Result<ApprovedLaunch, JournalError> {
        // Rendering belongs to the existing guarded native adapter only.
        Err(JournalError::Unauthorized)
    }
    fn admit_beside(
        &self,
        command: &MemberCommand,
        claimed: &[crate::journal::ClaimedLaunch],
    ) -> Result<(), JournalError> {
        // SPEC §§3.1, 7.3 (per-launch claims): this host keeps one claim per
        // launch and admits a new one beside the others from its own policy.
        match &command.action {
            MemberAction::LaunchSingle(_) | MemberAction::Launch { .. } => {
                Ok(self.admit_beside_claims(command, claimed)?)
            }
            _ if claimed.is_empty() => Ok(()),
            _ => Err(JournalError::Uncertain),
        }
    }
    fn admit_wake(
        &self,
        _command: &MemberCommand,
        owner: &MemberCommand,
        claimed: &[crate::journal::ClaimedLaunch],
    ) -> Result<(), JournalError> {
        // SPEC §§3.1, 7.3, 9.1: the woken launch is charged its ready
        // footprint beside every other claim, from this host's own policy.
        Ok(self.admit_wake_beside_claims(owner, claimed)?)
    }
}
impl SessionExecution for NativeHostExecution {
    fn execute(&self, session: u64, command: MemberCommand) -> ExecutionFuture {
        Box::pin(self.clone().interruptible_effect(
            session,
            command,
            host_spans::StepTrace::none(),
            None,
        ))
    }
    fn execute_traced(
        &self,
        session: u64,
        command: MemberCommand,
        trace_parent: Option<String>,
    ) -> ExecutionFuture {
        Box::pin(self.clone().traced_effect(session, command, trace_parent))
    }
    fn execute_reporting(
        &self,
        session: u64,
        command: MemberCommand,
        trace_parent: Option<String>,
        progress: crate::session::ProgressReporter,
    ) -> ExecutionFuture {
        let host = self.clone();
        Box::pin(async move {
            let trace = host_spans::StepTrace::new(host.tracing(), trace_parent.as_deref());
            let mut step = host_spans::whole_step(&command.action)
                .map(|name| (name, trace.step(name, &command)));
            let result = host
                .interruptible_effect(session, command, trace, Some(progress))
                .await;
            if let (Some((name, step)), Ok(result)) = (step.as_mut(), &result) {
                let (outcome, code) = host_spans::whole_outcome(*name, result);
                step.end(outcome, code);
            }
            result
        })
    }
    fn provision(
        &self,
        command: MemberCommand,
        gate_key: [u8; 32],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Provisioned, SessionError>> + Send>,
    > {
        let host = self.clone();
        Box::pin(async move {
            command.verify_digest().map_err(|_| SessionError)?;
            if command.identity.deadline_ms <= keystone_protocol::now_unix_ms()
                || command.identity.controller_id != host.controller_id
                || command.identity.member.host_id != host.host_id
                || command.identity.expected_state != "reserved"
            {
                return Err(SessionError);
            }
            // ADR 0028 §9: a group head is provisioned like a single launch
            // (its keys scoped by its own binding and incarnation); a worker
            // serves nothing and is never provisioned.
            let Some(plan) = command
                .action
                .launch_plan()
                .filter(|plan| plan.service_port != 0)
                .cloned()
            else {
                return Err(SessionError);
            };
            // ADR 0014 §7: admission measures the checkpoint, which on a first
            // placement hashes it in full; keep that off the runtime.
            let authorizer = host.clone();
            let authorized = command.clone();
            // SPEC §§3.1, 7.3: alone, then beside every launch still claimed.
            match tokio::task::spawn_blocking(move || {
                authorizer.admit_launch_here(&authorized, &plan)
            })
            .await
            .map_err(|_| SessionError)?
            {
                Ok(()) => {}
                // SPEC §13: a policy refusal is the answer, not a lost session;
                // no key is stored and nothing else happens.
                Err(LaunchVerdict::Refused(reason)) => return Ok(Provisioned::Refused(reason)),
                Err(LaunchVerdict::Uncertain) => return Err(SessionError),
            }
            // SPEC §13.2: the same command's delivery rechecks this cheaply
            // under the journal's lock instead of measuring again.
            let _ = host.pre_admit(&command);
            let scope = host.scope(&command).map_err(|_| SessionError)?;
            host.identities
                .provision(&scope, command.identity.payload_digest, gate_key)
                .map_err(|_| SessionError)?;
            Ok(Provisioned::Stored)
        })
    }
    fn connected(&self, session: u64) -> Result<(), SessionError> {
        let mut authority = self.authority.lock().map_err(|_| SessionError)?;
        self.ingress.close_all().map_err(|_| SessionError)?;
        authority.session = Some(session);
        authority.ready.clear();
        Ok(())
    }
    fn disconnected(&self, session: u64) {
        // The same mutex guards every gate-open check. A completing Initialize
        // can never reopen forwarding after this disconnect fence has committed.
        let mut authority = self.authority.lock().unwrap_or_else(|e| e.into_inner());
        if authority.session == Some(session) {
            authority.session = None;
            authority.ready.clear();
            let _ = self.ingress.close_all();
        }
    }
    fn server_ready(&self, capabilities: &[String]) {
        *self
            .server_capabilities
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = capabilities.to_vec();
    }
    fn inference_body_limit(&self, limit: u64) -> Result<(), SessionError> {
        self.ingress.set_body_limit(limit).map_err(|_| SessionError)
    }
    fn load_interval(&self) -> std::time::Duration {
        self.load
            .as_ref()
            .map_or(crate::load::DEFAULT_LOAD_INTERVAL, |load| load.interval())
    }
    fn load_reports(&self) -> Option<crate::session::LoadFuture> {
        let load = self.load.clone()?;
        Some(Box::pin(async move { load.reports().await }))
    }
    fn member_exits(&self) -> Option<crate::session::ExitFuture> {
        let host = self.clone();
        Some(Box::pin(async move {
            // `/proc` reads and journal writes are blocking work.
            tokio::task::spawn_blocking(move || {
                let exited = crate::exits::scan(
                    &host.journal,
                    &host.host_id,
                    keystone_protocol::now_unix_ms(),
                );
                for launch in &exited {
                    // SPEC §§6.1, 13.2 (W13): an engine with an exited member
                    // is not the group readiness proved. Its readiness authority
                    // ends and its gate closes now, before the controller acts;
                    // a later probe can only find it unusable. The claim stays.
                    let _ = host.revoke_ready(&launch.exit.owned_handle);
                    if let Ok(scope) = host.scope(&launch.command) {
                        let _ = host.ingress.close(&scope);
                    }
                }
                exited
                    .into_iter()
                    .map(|launch| launch.exit.to_wire())
                    .collect()
            })
            .await
            .unwrap_or_default()
        }))
    }
    fn session_inventory(&self) -> Option<pb::ReportInventory> {
        // SPEC §§4.2, 13: a new session's first inventory waits (bounded) for
        // a device sample, so it never publishes a declared device as
        // unobserved only because the collector was still running. The
        // sample becomes the cached reading `inventory` reports.
        let declared = !device_domains(&self.profiles.accepted().config.document).is_empty();
        if let Some(gpu) = self.gpu.as_ref().filter(|_| declared) {
            let _ = gpu.fresh();
            if let Some(residency) = &self.residency {
                let _ = residency.sample_fresh_with_outside();
            }
        }
        self.inventory()
    }
    fn inventory(&self) -> Option<pb::ReportInventory> {
        // ADR 0018 §3: the accepted set describes what this host publishes.
        let set = self.profiles.accepted();
        let mut inventory = set.publication_inventory();
        // ADR 0008: status carries installation drift and missing capabilities.
        set.installations.overlay(&mut inventory.profiles);
        // SPEC §7.2 / ADR 0019: each domain is refreshed from its own source.
        // A device domain reads its GPU; every other domain reads host memory.
        let devices = device_domains(&set.config.document);
        let (device, host): (Vec<usize>, Vec<usize>) = (0..inventory.domains.len())
            .partition(|i| devices.contains_key(&inventory.domains[*i].domain_id));
        // Startup only publishes measured domains. Refresh exactly the one host
        // pool, preserving its approved name and policy binding; several host
        // pools would need their own observers, never a copied reading.
        let [host] = host[..] else {
            return None;
        };
        let reading = self.read_host_memory().ok()?;
        let memory = reading.memory;
        // ADR 0007: availability first, then the processes still alive, so a
        // process that grew in between is under-credited, never over-credited.
        let (residents, mut outside) = self
            .residency
            .as_ref()
            .map(|sampler| sampler.current_with_outside())
            .unwrap_or_default();
        let domain = &mut inventory.domains[host];
        domain.observed_bytes = memory.available_bytes;
        domain.available_bytes = memory.available_bytes;
        domain.capacity_bytes = memory.capacity_bytes;
        domain.observed_at_unix = memory.sampled_at_ms / 1000;
        domain.observed_at_unix_ms = memory.sampled_at_ms;
        // SPEC §7.2: what bounded the reading, `/proc/meminfo` or a cgroup v2
        // limit (status only).
        domain.memory_source = reading.source.token();
        domain.residents = residents
            .into_iter()
            .map(|p| pb::ProcessResidency {
                pid: p.pid,
                boot_id: p.boot_id,
                start_ticks: p.start_ticks,
                resident_bytes: p.bytes,
                // ADR 0019 (`device_memory_domains`): the split figures, so
                // the server credits each domain with its own memory.
                device_bytes: p.device_bytes,
                host_bytes: p.host_bytes,
                // ADR 0035 §8 (`local_tensor_parallel`): the GPU memory per
                // GPU, so the server credits each GPU's domain with its own.
                per_device: p
                    .per_device
                    .into_iter()
                    .map(|d| pb::DeviceResidency {
                        device_id: d.device,
                        bytes: d.bytes,
                    })
                    .collect(),
            })
            .collect();
        if !device.is_empty() {
            // One sample for every device domain, taken only on a host that
            // declares one. A failed, hung or stale sample leaves every device
            // unobserved; this refresh runs on the session loop and never
            // waits for the collector (heartbeats share that loop).
            let sample = self.gpu.as_ref().and_then(|sampler| sampler.current());
            for i in device {
                let domain = &mut inventory.domains[i];
                let observed = devices[&domain.domain_id].and_then(|index| {
                    let sample = sample.as_ref()?;
                    let memory = sample
                        .devices
                        .iter()
                        .find(|d| d.index == index)?
                        .memory
                        .as_ref()?;
                    Some((memory, sample.sampled_at_ms))
                });
                match observed {
                    Some((memory, sampled_at_ms)) => {
                        domain.observed_bytes = memory.free_bytes;
                        domain.available_bytes = memory.free_bytes;
                        domain.capacity_bytes = memory.total_bytes;
                        domain.observed_at_unix = sampled_at_ms / 1000;
                        domain.observed_at_unix_ms = sampled_at_ms;
                        if let Some(holders) = outside.remove(&domain.device_id) {
                            domain.outside_processes = holders
                                .processes
                                .into_iter()
                                .map(|p| pb::OutsideProcess {
                                    pid: p.pid,
                                    name: p.name,
                                    bytes: p.bytes,
                                    keystone_state_dir: p.keystone_state_dir,
                                    other_keystone: p.other_keystone,
                                })
                                .collect();
                            domain.outside_processes_remainder =
                                holders.remainder.map(|r| pb::OutsideProcessRemainder {
                                    count: r.count,
                                    bytes: r.bytes,
                                });
                        } else {
                            domain.outside_processes.clear();
                            domain.outside_processes_remainder = None;
                        }
                    }
                    // SPEC §7.2: an unobserved device is unknown (`-1`), which
                    // closes admission on its domain; RAM never stands in.
                    None => {
                        domain.observed_bytes = -1;
                        domain.available_bytes = -1;
                        domain.capacity_bytes = -1;
                        domain.outside_processes.clear();
                        domain.outside_processes_remainder = None;
                    }
                }
                domain.residents.clear();
            }
        }
        // ADR 0028 §3, §14: the host's peer address and check findings,
        // read fresh for this report.
        inventory.group = group_inventory(&set.config.document);
        // ADR 0028 §12 (R12): each SGLang group member's saver map, from this
        // host's own observation directory; never waits for a read.
        inventory.member_savers = self.reported_member_savers();
        // ADR 0035 §8: optional diagnostics never crowd out an observation.
        keystone_protocol::reports::bound_outside_processes(&mut inventory);
        Some(inventory)
    }
}

/// ADR 0028 §3, §14: what a host with a peer address publishes about group
/// work: the address, every host tuning finding (warnings, and refusals under
/// `require_rdma`) and `peer_address_not_local` when no local interface holds
/// it. A host that declares no peer address publishes none, exactly as before
/// groups existed. ADR 0028 §7 (owner decision 10): read, never change.
fn group_inventory(document: &serde_json::Value) -> Option<pb::GroupInventory> {
    let host = keystone_config::remote_resources::local_host_document(document).ok()?;
    let policy = keystone_config::groups_policy::host_groups_policy(&host).ok()?;
    let peer = policy.peer_address?;
    let facts = crate::host_checks::read_host_facts(std::path::Path::new("/"));
    // ADR 0028 §7: every tuning finding, not only the first refusal, so status
    // shows each gap at once.
    let mut findings = crate::host_checks::tuning_findings(&facts, &policy);
    // SPEC §3 (ADR 0028 §3): the agent verifies its peer address is on a local
    // interface and reports it in its inventory; a mismatch is a finding here
    // and refuses group work at Prepare.
    if !crate::host_checks::peer_address_local(&facts, &policy) {
        findings.push("peer_address_not_local".into());
    }
    Some(pb::GroupInventory {
        peer_address: peer.to_string(),
        findings,
    })
}

/// The device domains of an approved host document, each with the nvidia-smi
/// index its `gpuN` device names (`None`: a device id with no index, which is
/// never observed). A document whose policy does not resolve declares none, so
/// its domains are refreshed as before.
/// The total memory of GPU `index` in `sample`, when the sample reports it.
fn device_total(sample: Option<&crate::gpu_memory::GpuSample>, index: u32) -> Option<i64> {
    sample?
        .devices
        .iter()
        .find(|device| device.index == index)?
        .memory
        .as_ref()
        .map(|memory| memory.total_bytes)
}

fn device_domains(document: &serde_json::Value) -> std::collections::BTreeMap<String, Option<u32>> {
    crate::device_domains::device_domains(document)
        .into_iter()
        .map(|(id, domain)| (id, domain.index))
        .collect()
}

/// ADR 0014 §5 amendment A6: a checkpoint's weights and total bytes plus those
/// of the draft model its launch loads beside it.
fn with_drafter(
    checkpoints: &crate::checkpoint::CheckpointVerifier,
    location: &keystone_config::effective::CheckpointLocation,
    weights: i64,
    total_bytes: u64,
) -> Result<(i64, u64), CheckpointError> {
    let drafter = checkpoints.drafter_size(location.drafter.as_ref())?;
    let weights = drafter
        .weights_bytes
        .checked_add(weights)
        .ok_or(CheckpointError::TooLarge)?;
    let total_bytes = total_bytes
        .checked_add(drafter.total_bytes)
        .ok_or(CheckpointError::TooLarge)?;
    Ok((weights, total_bytes))
}

/// The deployment and this host's documents a digest request was located
/// from.
struct DigestDocuments {
    deployment: serde_json::Value,
    host: serde_json::Value,
}

impl DigestDocuments {
    /// ADR 0034 §4: B and C of the deployment's automatic LMCache pool as
    /// this host computes them (`lmcache::pool_basis_for_effective`, the
    /// function the store shares), the deployment resolved here with the
    /// facts just measured, as the store re-resolves it; on the wire as
    /// `(kv_bytes_per_token, pool_context_tokens)`, both zero when it does
    /// not resolve or the fit cannot read them. Reads the checkpoint's
    /// configuration: call it off the async runtime.
    fn pool_basis(&self, facts: keystone_config::effective::CheckpointFacts) -> (u64, u64) {
        keystone_protocol::execution::pool_basis_to_wire(
            keystone_config::effective::resolve_effective_with_checkpoint(
                &self.deployment,
                &self.host,
                keystone_config::effective::CheckpointFacts {
                    // The server accepted this revision before asking.
                    accepted_revision: true,
                    ..facts
                },
            )
            .map_err(|error| error.to_string())
            .and_then(|effective| keystone_config::lmcache::pool_basis_for_effective(&effective)),
        )
    }
}

/// Whether the weights a plan recorded are the ones this host measures now.
/// ADR 0014 §5 amendment A6: with or without the draft model's weights. #332:
/// a revision recorded before proven copies were left out of sizing names
/// every weight file, which is the measured count plus what narrowing
/// excludes; it was sized with the larger count and still launches.
fn recorded_weights_match(recorded: i64, measured: i64, excluded: u64, drafter: i64) -> bool {
    let before_narrowing = i64::try_from(excluded)
        .ok()
        .and_then(|excluded| measured.checked_add(excluded));
    [Some(measured), before_narrowing]
        .into_iter()
        .flatten()
        .any(|count| recorded == count || Some(recorded) == count.checked_add(drafter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // #332, ADR 0014 §5 amendment A6: a launch accepts the weights recorded
    // before proven copies were left out of sizing, with or without the draft
    // model's, and nothing else.
    #[test]
    fn recorded_weights_match_the_measured_count_or_the_one_before_narrowing() {
        // measured 100, narrowing left out 40, draft model 7.
        for recorded in [100, 107, 140, 147] {
            assert!(recorded_weights_match(recorded, 100, 40, 7), "{recorded}");
        }
        for recorded in [99, 101, 114, 139, 141, 154] {
            assert!(!recorded_weights_match(recorded, 100, 40, 7), "{recorded}");
        }
        // Nothing left out: only the measured count, with or without the draft.
        assert!(recorded_weights_match(100, 100, 0, 0));
        assert!(!recorded_weights_match(140, 100, 0, 0));
        // Sums that overflow match nothing.
        assert!(!recorded_weights_match(i64::MAX, i64::MAX - 1, u64::MAX, 0));
    }
    fn directory() -> tempfile::TempDir {
        let directory = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }
    // T43 (ADR 0030 §3, SPEC §6.1): a host re-proves a decisions launch (after
    // a reconnect or a restore) with the fixed decision only: a well-formed
    // answer passes, a malformed one or an engine without `/v1/systemone`
    // fails, and no chat probe is ever sent. A chat launch keeps its chat probe.
    #[tokio::test]
    async fn a_decisions_reproof_is_the_fixed_decision_never_chat() {
        use keystone_config::effective::DeploymentApi;
        use keystone_testkit::FakeEngine;
        let member = MemberRef {
            deployment_id: "d".into(),
            member_id: "b".into(),
        };
        let stop = || keystone_protocol::now_unix_ms() + 10_000;
        let decisions = FakeEngine::new().with_decisions();
        fresh_probe(
            &decisions,
            &member,
            "served",
            DeploymentApi::Decisions,
            &[],
            stop(),
        )
        .await
        .unwrap();
        decisions.set_decision(FakeEngine::decision_answer("billing", [0.9, 0.3, 0.1]));
        assert!(fresh_probe(
            &decisions,
            &member,
            "served",
            DeploymentApi::Decisions,
            &[],
            stop()
        )
        .await
        .is_err());
        assert_eq!(decisions.decision_requests(), 2);
        assert_eq!(decisions.chat_requests(), 0);
        let chat = FakeEngine::new();
        assert!(fresh_probe(
            &chat,
            &member,
            "served",
            DeploymentApi::Decisions,
            &[],
            stop()
        )
        .await
        .is_err());
        assert_eq!(chat.chat_requests(), 0);
        fresh_probe(&chat, &member, "served", DeploymentApi::Chat, &[], stop())
            .await
            .unwrap();
        assert_eq!(chat.chat_requests(), 1);
    }
    // T47 (ADR 0036 §5, SPEC §6.1): a host re-proves an embeddings launch
    // (after a reconnect or a wake) with the fixed embedding only: a
    // well-formed vector passes, a malformed answer or an engine without
    // `/v1/embeddings` fails, and no chat or decision probe is ever sent.
    #[tokio::test]
    async fn an_embeddings_reproof_is_the_fixed_embedding_never_chat_or_decision() {
        use keystone_config::effective::DeploymentApi;
        use keystone_testkit::fake_engine::{EmbeddingFault, FakeEmbeddings};
        use keystone_testkit::FakeEngine;
        let member = MemberRef {
            deployment_id: "d".into(),
            member_id: "b".into(),
        };
        let stop = || keystone_protocol::now_unix_ms() + 10_000;
        let embeddings = FakeEngine::new().with_embeddings();
        fresh_probe(
            &embeddings,
            &member,
            "served",
            DeploymentApi::Embeddings,
            &[],
            stop(),
        )
        .await
        .unwrap();
        embeddings.set_embeddings(FakeEmbeddings {
            fault: Some(EmbeddingFault::WrongCount),
            ..Default::default()
        });
        assert!(fresh_probe(
            &embeddings,
            &member,
            "served",
            DeploymentApi::Embeddings,
            &[],
            stop()
        )
        .await
        .is_err());
        assert_eq!(embeddings.embedding_requests(), 2);
        assert_eq!(embeddings.chat_requests(), 0);
        assert_eq!(embeddings.decision_requests(), 0);
        // An engine that serves chat or decisions is never ready as an
        // embeddings deployment, and is sent neither probe.
        let chat = FakeEngine::new();
        let decisions = FakeEngine::new().with_decisions();
        for engine in [&chat, &decisions] {
            assert!(fresh_probe(
                engine,
                &member,
                "served",
                DeploymentApi::Embeddings,
                &[],
                stop()
            )
            .await
            .is_err());
            assert_eq!(engine.chat_requests(), 0);
            assert_eq!(engine.decision_requests(), 0);
        }
        // An embedding model is never ready as a chat or decisions one.
        let embeddings = FakeEngine::new().with_embeddings();
        for api in [DeploymentApi::Chat, DeploymentApi::Decisions] {
            assert!(
                fresh_probe(&embeddings, &member, "served", api, &[], stop())
                    .await
                    .is_err()
            );
        }
        assert_eq!(embeddings.embedding_requests(), 0);
    }
    // T37: the host document's `load_report_interval` sets the period of the
    // agent's engine load reports; omitted, it is the 1 s default.
    #[test]
    fn load_reports_follow_the_host_document_interval() {
        let journal_dir = directory();
        let identity_dir = directory();
        let execution = |document: String| {
            NativeHostExecution::new(
                HostJournal::open(journal_dir.path(), "controller", "host").unwrap(),
                Ingress::new().unwrap(),
                IngressIdentities::new(
                    crate::identity_storage::IdentityDirectory::open(identity_dir.path()).unwrap(),
                ),
                HostConfig::parse(&document).unwrap(),
                "host".into(),
                "controller".into(),
                journal_dir.path().join("runtime"),
                journal_dir.path().join("logs"),
                Default::default(),
            )
        };
        let template = HostConfig::template(journal_dir.path());
        assert_eq!(
            execution(template.clone()).load_interval(),
            crate::load::DEFAULT_LOAD_INTERVAL
        );
        let mut document: serde_json::Value = serde_json::from_str(&template).unwrap();
        document["load_report_interval"] = "500ms".into();
        assert_eq!(
            execution(document.to_string()).load_interval(),
            std::time::Duration::from_millis(500)
        );
    }

    // T13 / T38: a completed old-session probe cannot race disconnect to reopen
    // forwarding. Neither closure nor reconnect releases native ownership.
    #[tokio::test]
    async fn disconnected_session_fences_late_ready_and_closes_http_gate() {
        let journal_dir = directory();
        let identity_dir = directory();
        let journal = HostJournal::open(journal_dir.path(), "controller", "host").unwrap();
        let ingress = Ingress::new().unwrap();
        let executor = NativeHostExecution::new(
            journal,
            ingress.clone(),
            IngressIdentities::new(
                crate::identity_storage::IdentityDirectory::open(identity_dir.path()).unwrap(),
            ),
            HostConfig::parse(&HostConfig::template(journal_dir.path())).unwrap(),
            "host".into(),
            "controller".into(),
            journal_dir.path().join("runtime"),
            journal_dir.path().join("logs"),
            Default::default(),
        );
        let scope = IngressScope {
            host_id: "host".into(),
            deployment_id: "deployment".into(),
            binding_id: "binding".into(),
            incarnation: "incarnation".into(),
            member_id: "head".into(),
            generation: 1,
            revision: 1,
            instance_index: 0,
        };
        ingress
            .register(
                scope.clone(),
                "127.0.0.1:1".parse().unwrap(),
                "model".into(),
                [1; 32],
                [2; 32],
            )
            .unwrap();
        let golden: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let (mut launch, _) = launch_with(&golden["input"]["deployment"], &"a".repeat(64), "");
        launch.identity.command_id = "first".into();
        launch.identity.step_id = "first".into();
        launch.identity.payload_digest = launch.canonical_digest();
        let session = executor.journal.connect().unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Sleeper)
            .unwrap();
        executor.connected(1).unwrap();
        executor.publish_ready(1, "first", "first", &scope).unwrap();
        // Race the two actual authority operations. Both lock orderings must
        // end closed, including completion that starts before disconnect.
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                barrier.wait();
                let _ = executor.publish_ready(1, "first", "racing-first", &scope);
            });
            threads.spawn(|| {
                barrier.wait();
                executor.disconnected(1);
            });
            barrier.wait();
        });
        assert!(executor.authority.lock().unwrap().session.is_none());
        assert!(executor
            .publish_ready(1, "first", "late-first", &scope)
            .is_err());
        executor.connected(2).unwrap();
        assert!(executor
            .publish_ready(1, "first", "late-first", &scope)
            .is_err());
        // A stale disconnect cannot revoke a newer session, but the new session
        // still has no model probe and therefore no forwarding authority.
        executor.disconnected(1);
        assert!(executor.authority.lock().unwrap().ready.is_empty());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, ingress.router()).await.unwrap();
        });
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&serde_json::json!({"model":"model","messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
        // The same mutex guards both orders of completion versus disconnect.
        executor
            .publish_ready(2, "first", "second", &scope)
            .unwrap();
        executor.disconnected(2);
        assert!(executor
            .publish_ready(2, "first", "late-second", &scope)
            .is_err());
        server.abort();
    }

    /// Owner decision 2026-09-22: a launch journaled before ADR 0014 stays this
    /// host's own after the operator moved `launch_settings` out of the host
    /// document. It resolves for probing and parking against today's document;
    /// it never authorizes a launch, and a command already in the E1 shape gets
    /// no such exception.
    // T33 T14
    #[test]
    fn a_pre_e1_retained_launch_resolves_for_probe_and_park_but_never_to_launch() {
        use keystone_domain::group::{CommandIdentity, MemberKey};
        let root = directory();
        let identity_dir = directory();
        std::fs::create_dir_all(root.path().join("models/toy")).unwrap();
        std::fs::create_dir_all(root.path().join("runtime")).unwrap();
        std::fs::write(root.path().join("runtime/keystone_vllm_guard.py"), "").unwrap();
        std::fs::write(
            root.path()
                .join("runtime")
                .join(keystone_adapters::vllm::VLLM_ENTRY),
            "",
        )
        .unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/f2-deployment.json"
        ))
        .unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&HostConfig::template(root.path())).unwrap();
        for field in [
            "hardware_fingerprint",
            "environment_fingerprint",
            "resource_policy",
            "runtime_profiles",
        ] {
            document[field] = fixture["host"][field].clone();
        }
        // Plans lease a free port at runtime (`closed_port`), not the
        // fixture's fixed 8100-8199, which tests running in parallel share.
        document["resource_policy"]["endpoint_port_range"] = wide_ports();
        let config = HostConfig::parse(&document.to_string()).unwrap();
        let executor = NativeHostExecution::new(
            HostJournal::open(root.path(), "controller", "host").unwrap(),
            Ingress::new().unwrap(),
            IngressIdentities::new(
                crate::identity_storage::IdentityDirectory::open(identity_dir.path()).unwrap(),
            ),
            config,
            "host".into(),
            "controller".into(),
            root.path().join("runtime"),
            root.path().join("logs"),
            Default::default(),
        );
        let mut deployment = fixture["deployment"].clone();
        deployment["model"]["path"] = serde_json::json!("toy");
        let current = deployment.clone();
        deployment.as_object_mut().unwrap().remove("engine_config");
        let command = |deployment: &serde_json::Value| MemberCommand {
            identity: CommandIdentity {
                controller_id: "controller".into(),
                member: MemberKey {
                    host_id: "host".into(),
                    member_id: "head".into(),
                },
                deployment_id: "deployment".into(),
                operation_id: "operation".into(),
                command_id: "launch".into(),
                step_id: "launch".into(),
                generation: 1,
                revision: 1,
                deadline_ms: 1000,
                payload_digest: [0; 32],
                expected_state: "reserved".into(),
                profile_fingerprint: "vllm-build-1".into(),
                instance_index: 0,
            },
            action: MemberAction::LaunchSingle(SingleLaunchPlan {
                deployment_config: deployment.to_string(),
                profile_name: "local".into(),
                checkpoint_fingerprint: "sha256:model".into(),
                // What the document hashed to before `launch_settings` left it.
                host_policy_fingerprint: "b".repeat(64),
                binding_id: "01K00000000000000000000001".into(),
                incarnation: "01K00000000000000000000002".into(),
                grant_id: "01K00000000000000000000003".into(),
                service_port: closed_port(),
                issued_at_ms: 1,
                coordinator_session_id: "01K00000000000000000000004".into(),
                checkpoint_digest: String::new(),
                checkpoint_weights_bytes: None,
                checkpoint_state_slot_bytes: None,
                checkpoint_layout: None,
                checkpoint_tables: None,
                checkpoint_gguf: None,
                vllm_device_request_no_floor: false,
                unified_total_bytes: None,
                startup_bytes: None,
                startup_host_bytes: None,
                lmcache: None,
                devices: Vec::new(),
            }),
        };
        let legacy = command(&deployment);
        assert!(executor.resolve(&legacy).is_err());
        let effective = executor.resolve_retained(&legacy).unwrap();
        assert_eq!(effective.profile.engine, Engine::Vllm);
        assert_eq!(effective.engine_config.memory().kv_cache_bytes, 8 << 30);
        assert!(executor.resolve_retained(&command(&current)).is_err());
    }

    /// A vLLM fixture host whose model store holds `models/toy` with files.
    fn checkpoint_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        checkpoint_fixture_with(root, identity_dir, |_| {})
    }

    /// Admission reads real host memory; shrink the 48 GiB fixture to fit it.
    fn host_memory_scale() -> f64 {
        let memory = crate::memory::read_host_memory().unwrap().memory;
        let gib = (1u64 << 30) as f64;
        (memory.capacity_bytes as f64 / 2.0 / (48.0 * gib))
            .min(memory.available_bytes as f64 / 2.0 / (26.0 * gib))
            .min(1.0)
    }

    fn scale_bytes(value: &mut serde_json::Value, scale: f64) {
        let bytes = keystone_config::effective::parse_bytes(value.as_str().unwrap()).unwrap();
        *value = serde_json::json!(format!("{}MiB", (bytes as f64 * scale) as i64 >> 20));
    }

    /// [`checkpoint_fixture`] with an edit of the host document before it is
    /// parsed.
    fn checkpoint_fixture_with(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        std::fs::create_dir_all(root.join("models/toy")).unwrap();
        std::fs::write(root.join("models/toy/config.json"), "{}").unwrap();
        // SPEC §13.3 / T67: a complete local source holds a tokenizer file.
        std::fs::write(root.join("models/toy/tokenizer.json"), "{}").unwrap();
        std::fs::write(root.join("models/toy/model.safetensors"), "weights").unwrap();
        std::fs::create_dir_all(root.join("runtime")).unwrap();
        std::fs::write(root.join("runtime/keystone_vllm_guard.py"), "").unwrap();
        std::fs::write(
            root.join("runtime")
                .join(keystone_adapters::vllm::VLLM_ENTRY),
            "",
        )
        .unwrap();
        // ADR 0008: a sleep-mode vLLM launch also imports the capability probes.
        std::fs::write(root.join("runtime/engine_capabilities.py"), "").unwrap();
        // SPEC §9.1 / T21: a prepared host's runtime directory is private to
        // the agent user whatever the umask that wrote it.
        for path in [
            root.join("runtime"),
            root.join("runtime/keystone_vllm_guard.py"),
            root.join("runtime")
                .join(keystone_adapters::vllm::VLLM_ENTRY),
            root.join("runtime/engine_capabilities.py"),
        ] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/f2-deployment.json"
        ))
        .unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&HostConfig::template(root)).unwrap();
        for field in [
            "hardware_fingerprint",
            "environment_fingerprint",
            "resource_policy",
            "runtime_profiles",
        ] {
            document[field] = fixture["host"][field].clone();
        }
        // Plans lease a free port at runtime (`closed_port`), not the
        // fixture's fixed 8100-8199, which tests running in parallel share.
        document["resource_policy"]["endpoint_port_range"] = wide_ports();
        edit(&mut document);
        let config = HostConfig::parse(&document.to_string()).unwrap();
        let policy = keystone_config::remote_resources::policy_fingerprint(&config.document);
        let executor = NativeHostExecution::new(
            HostJournal::open(root, "controller", "host").unwrap(),
            Ingress::new().unwrap(),
            IngressIdentities::new(
                crate::identity_storage::IdentityDirectory::open(identity_dir).unwrap(),
            ),
            config,
            "host".into(),
            "controller".into(),
            root.join("runtime"),
            root.join("logs"),
            Default::default(),
        );
        let mut deployment = fixture["deployment"].clone();
        deployment["model"]["path"] = serde_json::json!("toy");
        (executor, deployment, policy)
    }

    fn checkpoint_identity(
        id: &str,
        expected_state: &str,
    ) -> keystone_domain::group::CommandIdentity {
        keystone_domain::group::CommandIdentity {
            controller_id: "controller".into(),
            member: keystone_domain::group::MemberKey {
                host_id: "host".into(),
                member_id: "head".into(),
            },
            deployment_id: "deployment".into(),
            operation_id: "operation".into(),
            command_id: id.into(),
            step_id: id.into(),
            generation: 1,
            revision: 1,
            deadline_ms: keystone_protocol::now_unix_ms() + 60_000,
            payload_digest: [0; 32],
            expected_state: expected_state.into(),
            profile_fingerprint: "vllm-build-1".into(),
            instance_index: 0,
        }
    }

    fn launch_with(
        deployment: &serde_json::Value,
        policy: &str,
        digest: &str,
    ) -> (MemberCommand, SingleLaunchPlan) {
        let plan = SingleLaunchPlan {
            deployment_config: deployment.to_string(),
            profile_name: "local".into(),
            checkpoint_fingerprint: "sha256:model".into(),
            host_policy_fingerprint: policy.into(),
            binding_id: "01K00000000000000000000001".into(),
            incarnation: "01K00000000000000000000002".into(),
            grant_id: "01K00000000000000000000003".into(),
            service_port: closed_port(),
            issued_at_ms: 1,
            coordinator_session_id: "01K00000000000000000000004".into(),
            checkpoint_digest: digest.into(),
            checkpoint_weights_bytes: None,
            checkpoint_state_slot_bytes: None,
            checkpoint_layout: None,
            checkpoint_tables: None,
            checkpoint_gguf: None,
            vllm_device_request_no_floor: false,
            unified_total_bytes: None,
            startup_bytes: None,
            startup_host_bytes: None,
            lmcache: None,
            devices: Vec::new(),
        };
        let command = MemberCommand {
            identity: checkpoint_identity("launch", "reserved"),
            action: MemberAction::LaunchSingle(plan.clone()),
        };
        (command, plan)
    }

    // T52 — SPEC §§7.2, 8.2; ADR 0014 A25: an integrated GPU without a
    // per-device counter uses the observed unified pool, not policy limits.
    fn fixed_share_unified_launch(engine: &str) {
        let root = directory();
        let identity_dir = directory();
        let (mut executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                document["resource_policy"]["domains"]["unified"] = serde_json::json!({
                    "memory": "unified", "managed_limit": "100GiB",
                    "free_reserve": "10GiB", "parked_limit": "30GiB"
                });
                document["runtime_profiles"]["local"]["engine"] = engine.into();
                document["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
                document["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
                    "secret://admin".into();
                document["runtime_profiles"]["local"]["security"]["deep_park"] = "disabled".into();
            });
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["residency"] = "restart_only".into();
        deployment["engine_config"] = serde_json::json!({
            "context_length": 4096, "memory": {"share": 0.5}
        });
        let sample = crate::memory::parse_meminfo(
            "MemTotal: 126877696 kB\nMemAvailable: 126877696 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
            keystone_protocol::now_unix_ms(),
        )
        .unwrap();
        executor = executor.with_memory_reader(Arc::new(move || Ok(sample.clone())));
        let (mut command, mut plan) = launch_with(&deployment, &policy, "sha256:model");
        plan.unified_total_bytes = Some(121 << 30);
        command.action = MemberAction::LaunchSingle(plan.clone());
        let observed = 121 << 30;
        let effective = executor.resolve(&command).unwrap();
        let share = effective.engine_config.memory().share.unwrap();
        assert_eq!(
            share.total_bytes, observed,
            "policy budget is not physical capacity"
        );
        assert_eq!(share.pool_bytes(), Some(observed / 2));
        let effective = effective
            .with_device_total(|_| None)
            .expect("integrated GPU has no separate device counter");
        match engine {
            "sglang" => {
                let frozen = executor
                    .sglang_frozen(&effective, &plan, "model", None)
                    .unwrap();
                assert_eq!(frozen.settings().memory.share, Some(share));
            }
            "vllm" => {
                let rendered = keystone_adapters::vllm::render_command(
                    &executor.vllm_plan(&effective, &plan, None).unwrap(),
                )
                .unwrap();
                assert!(rendered.argv.windows(2).any(|pair| {
                    pair[0] == "--gpu-memory-utilization" && pair[1] == "0.5000000000"
                }));
            }
            _ => unreachable!(),
        }
        // A retained claim keeps its charge if the host's capacity changes.
        let mut sample = executor.read_host_memory().unwrap();
        sample.memory.capacity_bytes = 64 << 30;
        executor = executor.with_memory_reader(Arc::new(move || Ok(sample.clone())));
        let retained = executor.resolve_retained(&command).unwrap();
        assert_eq!(retained.engine_config.memory().share, Some(share));
        plan.unified_total_bytes = None;
        command.action = MemberAction::LaunchSingle(plan.clone());
        assert!(
            executor.resolve(&command).is_err(),
            "missing observed total refuses launch"
        );
        for total in [0, -1] {
            plan.unified_total_bytes = Some(total);
            command.action = MemberAction::LaunchSingle(plan.clone());
            assert!(
                executor.resolve(&command).is_err(),
                "invalid observed total refuses launch"
            );
        }
    }

    // T52 — ADR 0014 A25 / ADR 0019: unified capacity never substitutes
    // for a discrete card's independently observed total.
    #[test]
    fn fixed_share_discrete_launch_still_requires_the_matching_card_total() {
        for engine in ["vllm", "sglang"] {
            let root = directory();
            let identity_dir = directory();
            let (executor, mut deployment, policy) =
                checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                    document["resource_policy"]["domains"] = serde_json::json!({
                        "system": {"memory": "distinct", "managed_limit": "100GiB",
                                   "free_reserve": "10GiB"},
                        "gpu0": {"memory": "device", "device": "gpu0",
                                 "managed_limit": "14GiB", "free_reserve": "2GiB"}
                    });
                    document["resource_policy"]["devices"]["gpu0"]["domain"] = "gpu0".into();
                    document["runtime_profiles"]["local"]["engine"] = engine.into();
                    document["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
                    document["runtime_profiles"]["local"]["security"]["deep_park"] =
                        "disabled".into();
                    document["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
                        "secret://admin".into();
                });
            deployment.as_object_mut().unwrap().remove("resources");
            deployment["residency"] = "restart_only".into();
            deployment["engine_config"] = serde_json::json!({
                "context_length": 4096, "memory": {"share": 0.5}
            });
            let (command, _) = launch_with(&deployment, &policy, "sha256:model");
            let effective = executor.resolve(&command).unwrap();
            assert_eq!(
                effective.engine_config.memory().share.unwrap().total_bytes,
                16 << 30
            );
            assert!(effective.clone().with_device_total(|_| None).is_err());
            assert!(effective
                .clone()
                .with_device_total(|_| Some(17 << 30))
                .is_err());
            assert!(effective.with_device_total(|_| Some(16 << 30)).is_ok());
        }
    }

    // T52
    #[test]
    fn fixed_share_unified_sglang_uses_observed_total_without_device_counter() {
        fixed_share_unified_launch("sglang");
    }

    // T52
    #[test]
    fn fixed_share_unified_vllm_uses_observed_total_without_device_counter() {
        fixed_share_unified_launch("vllm");
    }

    // T09 T14 T26 T34 — SPEC §§7.3, 13.2; ADR 0014 §7; ADR 0019
    // §§3–4 (#225): the plan preserves the accepted derivation at both a new
    // start and retained-launch resolution; rendering uses that request's share.
    #[test]
    fn a_vllm_device_plan_preserves_legacy_or_no_floor_derivation() {
        use keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
        use keystone_domain::launch::LaunchSettings;
        let root = directory();
        let identity_dir = directory();
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                document["resource_policy"]["domains"] = serde_json::json!({
                    "system": {"memory": "distinct", "managed_limit": "200GiB",
                               "free_reserve": "8GiB", "parked_limit": "64GiB"},
                    "gpu0": {"memory": "device", "device": "gpu0",
                             "managed_limit": "14.5GiB", "free_reserve": "1.5GiB",
                             "parked_limit": "2GiB"}
                });
                document["resource_policy"]["devices"] = serde_json::json!({
                    "gpu0": {"domain": "gpu0", "sharing": "shared"}
                });
            });
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["residency"] = "restart_only".into();
        deployment["engine_config"] = serde_json::json!({"memory": {"kv_cache": "1GiB"}});
        deployment["devices"] = serde_json::json!([{"id": "gpu0", "sharing": "shared"}]);
        std::fs::File::create(root.path().join("models/toy/model.safetensors"))
            .unwrap()
            .set_len(1 << 20)
            .unwrap();
        let measured = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.path().join("models"), &root.path().join("models/toy"))
            .unwrap()
            .manifest;
        assert_eq!(measured.weights_bytes, 1 << 20);
        for (no_floor, request, utilization) in [
            (false, 12_884_901_825, "0.7499999964"),
            (true, 1_074_895_174, "0.0625671339"),
        ] {
            let (mut command, mut plan) = launch_with(&deployment, &policy, &measured.digest);
            plan.checkpoint_weights_bytes = Some(measured.weights_bytes);
            plan.vllm_device_request_no_floor = no_floor;
            command.action = MemberAction::LaunchSingle(plan.clone());
            command.identity.payload_digest = command.canonical_digest();
            for retained in [false, true] {
                let effective = executor.resolve_as(&command, retained).unwrap();
                executor.verify_checkpoint(&effective, &plan).unwrap();
                assert_eq!(effective.engine_config.memory().request_bytes, request);
                assert_eq!(
                    effective.ready_device_allocation(),
                    Some((Some(0), request + ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES))
                );
                let LaunchSettings::Vllm(settings) = &effective.engine_config else {
                    panic!("vLLM settings");
                };
                assert_eq!(settings.device_request_floor_pct, no_floor.then_some(0));
                let effective = effective.with_device_total(|_| Some(16 << 30)).unwrap();
                let rendered = keystone_adapters::vllm::render_command(
                    &executor.vllm_plan(&effective, &plan, None).unwrap(),
                )
                .unwrap();
                let flag = |name: &str| {
                    rendered
                        .argv
                        .windows(2)
                        .find(|pair| pair[0] == name)
                        .unwrap()[1]
                        .as_str()
                };
                assert_eq!(flag("--gpu-memory-utilization"), utilization);
                assert_eq!(flag("--kv-cache-memory-bytes"), "1073741824");
            }
        }
    }

    /// ADR 0014 §7 (WE3): a launch and a wake verify the recorded digest on
    /// this host; a changed checkpoint, a stale digest, or a plan journaled
    /// before WE3 (no digest) woken without one is refused before any effect.
    // T34 T14 T15
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn launch_and_wake_refuse_a_checkpoint_that_is_not_the_recorded_one() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let recorded = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.path().join("models"), &root.path().join("models/toy"))
            .unwrap()
            .manifest
            .digest;
        let (launch, plan) = launch_with(&deployment, &policy, &recorded);
        let effective = executor.resolve(&launch).unwrap();
        executor.verify_checkpoint(&effective, &plan).unwrap();
        assert!(executor.checkpoint_unchanged(&launch, &plan, "").await);
        // Owner decision 5: a wake may name the same digest, never another.
        assert!(
            executor
                .checkpoint_unchanged(&launch, &plan, &recorded)
                .await
        );
        let other_digest = format!("sha256:{}", "0".repeat(64));
        assert!(
            !executor
                .checkpoint_unchanged(&launch, &plan, &other_digest)
                .await
        );
        // Weights the server did not resolve with are refused as well.
        let weighed = SingleLaunchPlan {
            checkpoint_weights_bytes: Some(1),
            checkpoint_state_slot_bytes: None,
            startup_bytes: None,
            startup_host_bytes: None,
            ..plan.clone()
        };
        let (other, _) = launch_with(&deployment, &policy, &recorded);
        let other = MemberCommand {
            action: MemberAction::LaunchSingle(weighed.clone()),
            ..other
        };
        let effective = executor.resolve(&other).unwrap();
        assert_eq!(
            executor
                .verify_checkpoint(&effective, &weighed)
                .unwrap_err(),
            CheckpointError::Mismatch
        );
        // ADR 0014 amendment A16: so is a state slot this host does not read.
        let stated = SingleLaunchPlan {
            checkpoint_state_slot_bytes: Some(1),
            ..plan.clone()
        };
        assert_eq!(
            executor.verify_checkpoint(&effective, &stated).unwrap_err(),
            CheckpointError::Mismatch
        );
        // ADR 0014 amendment A20: and so are tables its headers do not hold.
        let tabled = SingleLaunchPlan {
            checkpoint_tables: Some(keystone_domain::disk_tables::CheckpointTables {
                bytes: 1,
                count: 1,
                sharded_bytes: 0,
                resident_largest_layer_bytes: 0,
            }),
            ..plan.clone()
        };
        assert_eq!(
            executor.verify_checkpoint(&effective, &tabled).unwrap_err(),
            CheckpointError::Mismatch
        );
        // Pre-WE3 plan: adoptable, never launched, and woken only against the
        // digest the server measured and recorded for it (owner decision 5).
        let (legacy, legacy_plan) = launch_with(&deployment, &policy, "");
        assert!(executor.authorize(&legacy).is_err());
        assert!(
            !executor
                .checkpoint_unchanged(&legacy, &legacy_plan, "")
                .await
        );
        assert!(
            executor
                .checkpoint_unchanged(&legacy, &legacy_plan, &recorded)
                .await
        );
        assert!(
            !executor
                .checkpoint_unchanged(&legacy, &legacy_plan, &other_digest)
                .await
        );
        // The checkpoint changes under the recorded digest.
        std::fs::write(root.path().join("models/toy/model.safetensors"), "swapped").unwrap();
        let effective = executor.resolve(&launch).unwrap();
        assert_eq!(
            executor.verify_checkpoint(&effective, &plan).unwrap_err(),
            CheckpointError::Mismatch
        );
        assert!(executor.authorize(&launch).is_err());
        assert!(!executor.checkpoint_unchanged(&launch, &plan, "").await);
        assert!(
            !executor
                .checkpoint_unchanged(&legacy, &legacy_plan, &recorded)
                .await
        );
    }

    /// ADR 0014 §7 (WE3), owner decision 5: a pre-WE3 launch has no recorded
    /// digest, so its park journals this host's own measurement, and the wake
    /// verifies against that, not against whatever digest the Restore names. A
    /// checkpoint swapped while parked cannot be woken by a controller that
    /// measured the new files.
    // T34 T15
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pre_we3_wake_verifies_the_digest_journaled_at_park() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let measure = || {
            crate::checkpoint::CheckpointVerifier::in_memory()
                .measure(&root.path().join("models"), &root.path().join("models/toy"))
                .unwrap()
                .manifest
                .digest
        };
        let parked_digest = measure();
        let (legacy, legacy_plan) = launch_with(&deployment, &policy, "");
        executor.journal_park_digest(&legacy).await;
        assert_eq!(
            executor.journal.park_digest("launch").unwrap().as_deref(),
            Some(parked_digest.as_str())
        );
        assert!(
            executor
                .checkpoint_unchanged(&legacy, &legacy_plan, "")
                .await
        );
        assert!(
            executor
                .checkpoint_unchanged(&legacy, &legacy_plan, &parked_digest)
                .await
        );
        std::fs::write(root.path().join("models/toy/model.safetensors"), "swapped").unwrap();
        let swapped = measure();
        assert!(
            !executor
                .checkpoint_unchanged(&legacy, &legacy_plan, &swapped)
                .await
        );
        assert!(
            !executor
                .checkpoint_unchanged(&legacy, &legacy_plan, "")
                .await
        );
    }

    /// SPEC §13.2: the slow half of admission (checkpoint hashing, the
    /// installation measurement, the capability probe) runs before the journal
    /// is locked. Under the lock a command admitted that way is rechecked
    /// cheaply, keyed by its own digest; any other command is still admitted in
    /// full, so nothing is ever journaled without its admission.
    // T34 T13
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_admission_runs_before_the_journal_lock() {
        let root = directory();
        let identity_dir = directory();
        let scale = host_memory_scale();
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                let domain = &mut document["resource_policy"]["domains"]["unified"];
                for field in [
                    "managed_limit",
                    "free_reserve",
                    "parked_limit",
                    "host_kv_limit",
                ] {
                    scale_bytes(&mut domain[field], scale);
                }
            });
        for phase in ["cold", "ready", "parking", "parked", "wake"] {
            let allocations = deployment["resources"][phase]["allocations"].as_array_mut();
            for allocation in allocations.into_iter().flatten() {
                scale_bytes(&mut allocation["bytes"], scale);
                scale_bytes(&mut allocation["host_kv_bytes"], scale);
            }
        }
        scale_bytes(
            &mut deployment["engine_config"]["memory"]["kv_cache"],
            scale,
        );
        let recorded = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.path().join("models"), &root.path().join("models/toy"))
            .unwrap()
            .manifest
            .digest;
        let (launch, _) = launch_with(&deployment, &policy, &recorded);
        executor.pre_admit(&launch).unwrap();
        // The slow checks passed moments ago; the locked recheck does not
        // hash the checkpoint again.
        std::fs::write(root.path().join("models/toy/model.safetensors"), "swapped").unwrap();
        executor.authorize(&launch).unwrap();
        // A command that was never pre-admitted gets the whole admission.
        let (other, _) = launch_with(&deployment, &policy, &recorded);
        let mut other = other;
        other.identity.command_id = "other".into();
        other.identity.step_id = "other".into();
        assert!(executor.authorize(&other).is_err());
        // And pre-admission itself refuses what the full admission refuses.
        assert!(matches!(
            executor.pre_admit(&other),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        ));
    }

    /// ADR 0014 §5 amendment A6 (found live 2026-10-02): a host counts the
    /// draft model's weight files with the checkpoint's, sized or measured;
    /// the digest stays the checkpoint's own.
    // T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_counts_the_draft_models_weights() {
        let root = directory();
        let identity_dir = directory();
        let models = root.path().join("models");
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                let security = &mut document["runtime_profiles"]["local"]["security"];
                security["approved_options"] = serde_json::json!(["--speculative-config"]);
                security["approved_paths"] = serde_json::json!([models]);
            });
        std::fs::create_dir_all(models.join("drafter")).unwrap();
        std::fs::write(models.join("drafter/model.safetensors"), "draft-weights").unwrap();
        let config = serde_json::json!({"method": "dflash", "model": models.join("drafter")});
        deployment["engine_config"]["accept_extra_args"] = serde_json::json!(true);
        deployment["engine_config"]["extra_args"] =
            serde_json::json!(["--speculative-config", config.to_string()]);
        for size_only in [false, true] {
            let mut command = MemberCommand {
                identity: checkpoint_identity("digest", "checkpoint"),
                action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                    size_only,
                    deployment_config: deployment.to_string(),
                    host_policy_fingerprint: policy.clone(),
                    expected_digest: None,
                }),
            };
            command.identity.payload_digest = command.canonical_digest();
            let result = executor.execute(1, command.clone()).await.unwrap();
            let evidence = result.checkpoint.unwrap();
            assert_eq!(evidence.weights_bytes, 7 + 13, "size_only {size_only}");
            if !size_only {
                let target = crate::checkpoint::CheckpointVerifier::in_memory()
                    .measure(&models, &models.join("toy"))
                    .unwrap()
                    .manifest;
                assert_eq!(evidence.digest, target.digest);
            }
        }
        // A launch resolved with both weights verifies; so does one recorded
        // before the draft model was counted; any other weights do not.
        let recorded = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&models, &models.join("toy"))
            .unwrap()
            .manifest
            .digest;
        for (weights, verifies) in [(20, true), (7, true), (13, false)] {
            let (launch, plan) = launch_with(&deployment, &policy, &recorded);
            let plan = SingleLaunchPlan {
                checkpoint_weights_bytes: Some(weights),
                checkpoint_state_slot_bytes: None,
                ..plan
            };
            let launch = MemberCommand {
                action: MemberAction::LaunchSingle(plan.clone()),
                ..launch
            };
            let effective = executor.resolve(&launch).unwrap();
            assert_eq!(
                executor.verify_checkpoint(&effective, &plan).is_ok(),
                verifies,
                "{weights}"
            );
        }
    }

    // Issue #474: remote DigestCheckpoint (`sized` and `computed`) for
    // llama.cpp with `model.draft` must include the draft GGUF's total_bytes
    // alongside weights_bytes and pass protocol wire validation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_llamacpp_with_model_draft_passes_wire_validation() {
        let root = directory();
        let identity_dir = directory();
        let models = root.path().join("models");
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                let profile = &mut document["runtime_profiles"]["local"];
                profile["engine"] = serde_json::json!("llamacpp");
                profile["executable"] = serde_json::json!("/opt/llama.cpp/bin/llama-server");
                profile["build_fingerprint"] = serde_json::json!("1.1.0+test");
                profile["args"] = serde_json::json!([]);
                profile["security"]["deep_park"] = serde_json::json!("disabled");
            });
        // Replace toy checkpoint files with a single target GGUF, and add a
        // larger declared draft GGUF directory.
        let toy = models.join("toy");
        for entry in std::fs::read_dir(&toy).unwrap() {
            let _ = std::fs::remove_file(entry.unwrap().path());
        }
        std::fs::write(toy.join("target.gguf"), vec![b'T'; 64]).unwrap();
        let draft_dir = models.join("llamacpp-draft");
        std::fs::create_dir_all(&draft_dir).unwrap();
        std::fs::write(draft_dir.join("drafter.gguf"), vec![b'D'; 4096]).unwrap();

        deployment["residency"] = serde_json::json!("restart_only");
        deployment["model"]["draft"] = serde_json::json!({
            "type": "local",
            "path": draft_dir,
        });
        deployment["engine_config"] = serde_json::json!({
            "context_length": 8192,
            "memory": {"kv_cache": "1GiB"},
        });

        for size_only in [true, false] {
            let mut command = MemberCommand {
                identity: checkpoint_identity("digest-llamacpp-draft", "checkpoint"),
                action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                    size_only,
                    deployment_config: deployment.to_string(),
                    host_policy_fingerprint: policy.clone(),
                    expected_digest: None,
                }),
            };
            command.identity.payload_digest = command.canonical_digest();
            let result = executor.execute(1, command.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&command, &result).unwrap_or_else(
                |err| panic!("llamacpp size_only={size_only} failed wire validation: {err:?}"),
            );
            let evidence = result.checkpoint.unwrap();
            assert_eq!(evidence.weights_bytes, 64 + 4096);
            assert_eq!(evidence.total_bytes, 64 + 4096);
            if size_only {
                assert_eq!(evidence.state, "sized");
                assert!(evidence.gguf.is_none());
            } else {
                assert_eq!(evidence.state, "computed");
                assert_eq!(evidence.gguf.unwrap().weights_bytes, 64 + 4096);
            }
        }
    }

    // Issue #473: when an external drafter (via `model.draft` or
    // `--speculative-config` `"model"`) is larger than the main checkpoint's
    // non-weight files, DigestCheckpoint evidence must include the drafter's
    // total bytes so wire validation (`weights_bytes <= total_bytes`) accepts it
    // instead of terminating the host control session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_with_external_drafter_passes_wire_validation() {
        let root = directory();
        let identity_dir = directory();
        let models = root.path().join("models");
        let (executor, base_deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                let security = &mut document["runtime_profiles"]["local"]["security"];
                security["approved_options"] = serde_json::json!(["--speculative-config"]);
                security["approved_paths"] = serde_json::json!([models]);
            });
        let drafter_dir = models.join("large-drafter");
        std::fs::create_dir_all(&drafter_dir).unwrap();
        let draft_weights = vec![b'd'; 4096];
        std::fs::write(drafter_dir.join("config.json"), "{}").unwrap();
        std::fs::write(drafter_dir.join("model.safetensors"), &draft_weights).unwrap();

        let mut via_spec_config = base_deployment.clone();
        let config = serde_json::json!({
            "method": "dflash",
            "model": drafter_dir,
            "num_speculative_tokens": 7,
        });
        via_spec_config["engine_config"]["accept_extra_args"] = serde_json::json!(true);
        via_spec_config["engine_config"]["extra_args"] =
            serde_json::json!(["--speculative-config", config.to_string()]);

        let mut via_model_draft = base_deployment;
        via_model_draft["model"]["draft"] = serde_json::json!({
            "type": "local",
            "path": drafter_dir,
        });
        let config_without_model = serde_json::json!({
            "method": "dflash",
            "num_speculative_tokens": 7,
        });
        via_model_draft["engine_config"]["accept_extra_args"] = serde_json::json!(true);
        via_model_draft["engine_config"]["extra_args"] =
            serde_json::json!(["--speculative-config", config_without_model.to_string()]);

        let target = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&models, &models.join("toy"))
            .unwrap()
            .manifest;

        for (label, deployment) in [
            ("speculative_config", via_spec_config),
            ("model_draft", via_model_draft),
        ] {
            for size_only in [false, true] {
                let mut command = MemberCommand {
                    identity: checkpoint_identity("digest-drafter", "checkpoint"),
                    action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                        size_only,
                        deployment_config: deployment.to_string(),
                        host_policy_fingerprint: policy.clone(),
                        expected_digest: None,
                    }),
                };
                command.identity.payload_digest = command.canonical_digest();
                let result = executor.execute(1, command.clone()).await.unwrap();
                keystone_protocol::execution::validate_result(&command, &result).unwrap_or_else(
                    |err| panic!("{label} size_only={size_only} failed wire validation: {err:?}"),
                );
                let evidence = result.checkpoint.unwrap();
                assert_eq!(
                    evidence.weights_bytes,
                    target.weights_bytes + draft_weights.len() as i64,
                    "{label} size_only={size_only}"
                );
                assert_eq!(
                    evidence.total_bytes,
                    target.total_bytes + draft_weights.len() as u64 + 2,
                    "{label} size_only={size_only}"
                );
                if !size_only {
                    assert_eq!(evidence.digest, target.digest);
                }
            }
        }
    }

    // T14/T16 (#332): native measurements carry diagnostics, never exclusions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_reports_outside_index_files_without_changing_weights() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |_| {});
        let model = root.path().join("models/toy");
        std::fs::create_dir_all(model.join("metal")).unwrap();
        std::fs::write(model.join("metal/model.bin"), b"extra").unwrap();
        std::fs::write(
            model.join("model.safetensors.index.json"),
            r#"{"weight_map":{"tensor":"model.safetensors"}}"#,
        )
        .unwrap();
        for size_only in [false, true] {
            let mut command = MemberCommand {
                identity: checkpoint_identity("digest", "checkpoint"),
                action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                    size_only,
                    deployment_config: deployment.to_string(),
                    host_policy_fingerprint: policy.clone(),
                    expected_digest: None,
                }),
            };
            command.identity.payload_digest = command.canonical_digest();
            let evidence = executor
                .execute(1, command)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(evidence.state, if size_only { "sized" } else { "computed" });
            assert_eq!(evidence.weights_bytes, 12);
            if size_only {
                assert!(evidence.other_weight_files_json.is_empty());
                continue;
            }
            let report: serde_json::Value =
                serde_json::from_str(&evidence.other_weight_files_json).unwrap();
            assert_eq!(
                report,
                serde_json::json!({
                    "file_count":1,"total_bytes":5,"files":[{"path":"metal/model.bin","bytes":5}],
                })
            );
        }
    }

    /// ADR 0014 §7 (WE3): DigestCheckpoint measures on this host from its own
    /// document, reports only bounded evidence, and refuses without failing
    /// the session.
    // T34 T37
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_reports_bounded_evidence_from_local_policy() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let digest = |deployment: &serde_json::Value, policy: &str, expected: Option<&str>| {
            let mut command = MemberCommand {
                identity: checkpoint_identity("digest", "checkpoint"),
                action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                    size_only: false,
                    deployment_config: deployment.to_string(),
                    host_policy_fingerprint: policy.into(),
                    expected_digest: expected.map(str::to_owned),
                }),
            };
            command.identity.payload_digest = command.canonical_digest();
            command
        };
        let run = |command: MemberCommand| {
            let executor = executor.clone();
            async move {
                let result = executor.execute(1, command.clone()).await.unwrap();
                keystone_protocol::execution::validate_result(&command, &result).unwrap();
                result.checkpoint.unwrap()
            }
        };
        let computed = run(digest(&deployment, &policy, None)).await;
        assert_eq!(computed.state, "computed");
        assert_eq!(computed.weights_bytes, 7);
        assert_eq!(computed.file_count, 3);
        assert!(computed.full_rehash);
        // ADR 0014 §7 (amendment of 2026-10-08): a local checkpoint with no
        // trusted declaration is measured, and says so.
        assert_eq!(computed.provenance, "measured");
        // ADR 0014 amendment A16: no hybrid state slot for a vLLM launch.
        assert_eq!(computed.state_slot_bytes, None);
        // ADR 0028 §5: weights that are not a safetensors file have no layout.
        assert_eq!(computed.layout, None);
        // Owner decision 2026-09-23 (solo first start): a size-only request
        // sizes the weight files with the same confined walk and hashes nothing.
        let mut sizing = digest(&deployment, &policy, None);
        if let MemberAction::DigestCheckpoint(plan) = &mut sizing.action {
            plan.size_only = true;
        }
        sizing.identity.payload_digest = sizing.canonical_digest();
        let sized = run(sizing).await;
        assert_eq!(sized.state, "sized");
        assert_eq!((sized.weights_bytes, sized.file_count), (7, 3));
        assert!(sized.digest.is_empty() && !sized.full_rehash);
        assert!(sized.provenance.is_empty());
        let again = run(digest(&deployment, &policy, Some(&computed.digest))).await;
        assert_eq!(
            (again.state.as_str(), again.full_rehash),
            ("computed", false)
        );
        let other = format!("sha256:{}", "0".repeat(64));
        assert_eq!(
            run(digest(&deployment, &policy, Some(&other))).await.state,
            "mismatch"
        );
        let refused = run(digest(&deployment, &"c".repeat(64), None)).await;
        assert_eq!(
            (refused.state.as_str(), refused.reason.as_str()),
            ("refused", "unauthorized")
        );
        let mut escaping = deployment.clone();
        escaping["model"]["path"] = serde_json::json!("/etc");
        let refused = run(digest(&escaping, &policy, None)).await;
        assert_eq!(
            (refused.state.as_str(), refused.reason.as_str()),
            ("refused", "invalid_root")
        );
        // Another controller's command is not evidence at all.
        let mut foreign = digest(&deployment, &policy, None);
        foreign.identity.controller_id = "other".into();
        foreign.identity.payload_digest = foreign.canonical_digest();
        assert!(executor.execute(1, foreign).await.is_err());
    }

    /// ADR 0028 §5 (amendment of 2026-10-07): the digest evidence carries the
    /// layout read from the checkpoint's safetensors headers, which a group
    /// member's share of the weights is taken with.
    // T03 T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_reports_the_checkpoint_layout() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let header = serde_json::json!({
            "model.layers.0.mlp.down_proj.weight":
                {"dtype": "BF16", "shape": [2, 2], "data_offsets": [0, 8]},
            "model.norm.weight": {"dtype": "BF16", "shape": [2], "data_offsets": [8, 12]},
        })
        .to_string();
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend_from_slice(header.as_bytes());
        file.extend_from_slice(&[0; 12]);
        std::fs::write(root.path().join("models/toy/model.safetensors"), &file).unwrap();
        let mut command = MemberCommand {
            identity: checkpoint_identity("digest", "checkpoint"),
            action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                size_only: false,
                deployment_config: deployment.to_string(),
                host_policy_fingerprint: policy,
                expected_digest: None,
            }),
        };
        command.identity.payload_digest = command.canonical_digest();
        let result = executor.execute(1, command.clone()).await.unwrap();
        keystone_protocol::execution::validate_result(&command, &result).unwrap();
        let evidence = result.checkpoint.unwrap();
        assert_eq!(evidence.state, "computed");
        assert_eq!(evidence.weights_bytes, file.len() as i64);
        assert_eq!(
            evidence.layout,
            Some(keystone_protocol::pb::CheckpointLayout {
                sharded_bytes: 8,
                layer_count: 1,
                largest_layer_bytes: 8,
            })
        );
    }

    /// ADR 0014 §7 (amendment of 2026-10-08): a host whose own document turns
    /// on `checkpoints.trust_declared_digest` answers DigestCheckpoint with a
    /// local checkpoint's declared digest, `declared_trusted`, without a full
    /// read; the stat cache it then moves to keeps the policy. Without the
    /// setting the same declaration is measured.
    // T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn digest_checkpoint_trusts_a_declaration_only_by_host_policy() {
        for trusted in [false, true] {
            let root = directory();
            let identity_dir = directory();
            let (executor, mut deployment, policy) =
                checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                    if trusted {
                        document["checkpoints"] =
                            serde_json::json!({"trust_declared_digest": true});
                    }
                });
            let executor = executor.with_checkpoint_cache(root.path().join("checkpoints"));
            let declared = crate::checkpoint::CheckpointVerifier::in_memory()
                .measure(&root.path().join("models"), &root.path().join("models/toy"))
                .unwrap()
                .manifest
                .digest;
            deployment["model"]["content_fingerprint"] = serde_json::json!(declared);
            let mut command = MemberCommand {
                identity: checkpoint_identity("digest", "checkpoint"),
                action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                    size_only: false,
                    deployment_config: deployment.to_string(),
                    host_policy_fingerprint: policy,
                    expected_digest: None,
                }),
            };
            command.identity.payload_digest = command.canonical_digest();
            let result = executor.execute(1, command.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&command, &result).unwrap();
            let evidence = result.checkpoint.unwrap();
            assert_eq!(evidence.state, "computed");
            assert_eq!(evidence.digest, declared);
            assert_eq!(evidence.weights_bytes, 7);
            if trusted {
                assert_eq!(evidence.provenance, "declared_trusted");
                assert!(!evidence.full_rehash);
            } else {
                assert_eq!(evidence.provenance, "measured");
                assert!(evidence.full_rehash);
            }
        }
    }

    /// ADR 0008: MaterializeSource answers from this host's own policy and
    /// store; a remote source is denied where the host turned it off; once
    /// verified, the WE3 digest measures the materialized directory like any
    /// local checkpoint. Refusals never end the session.
    // T14 T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn materialize_source_downloads_then_the_digest_measures_the_copy() {
        use sha2::Digest as _;
        let root = directory();
        let identity_dir = directory();
        // Owner decision 2026-09-25: sources are allowed by default; this
        // host turns them off explicitly, so nothing is fetched for it.
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |host| {
                host["model_sources"] =
                    serde_json::json!({"huggingface": "disabled", "http": "disabled"});
            });
        let weights = vec![3_u8; 5000];
        let sha = hex::encode(sha2::Sha256::digest(&weights));
        let served = weights.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/model.bin",
            axum::routing::get(move || {
                let served = served.clone();
                async move { served }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let model = deployment["model"].as_object_mut().unwrap();
        model.remove("path");
        model.insert(
            "source".into(),
            serde_json::json!({"http": {"url": "https://weights.example.test/model.bin", "sha256": sha}}),
        );
        let command = |id: &str, policy: &str| {
            let plan = keystone_protocol::execution::MaterializeSourcePlan::new(
                &deployment.to_string(),
                policy,
            )
            .expect("a remote source");
            let mut command = MemberCommand {
                identity: checkpoint_identity(id, "source"),
                action: MemberAction::MaterializeSource(plan),
            };
            command.identity.payload_digest = command.canonical_digest();
            command
        };
        let run = |executor: Arc<NativeHostExecution>, command: MemberCommand| async move {
            let result = executor.execute(1, command.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&command, &result).unwrap();
            result.source.unwrap()
        };
        // The fixture host turned model sources off: denied, nothing fetched.
        let denied = run(executor.clone(), command("s1", &policy)).await;
        assert_eq!(
            (denied.state.as_str(), denied.reason.as_str()),
            ("failed", "denied")
        );
        // A command resolved against another host document is denied too.
        let foreign = run(executor.clone(), command("s2", &"c".repeat(64))).await;
        assert_eq!(foreign.reason, "denied");

        let models = root.path().join("models");
        let store = crate::sources::SourceStore::with_loopback_origin(
            &models,
            keystone_config::effective::ModelSourcePolicy {
                http: keystone_config::effective::SourceSwitch::Allowed,
                max_bytes: Some(1 << 20),
                ..Default::default()
            },
            None,
            &origin,
        );
        let executor = executor.with_model_sources(store);
        let mut evidence = run(executor.clone(), command("s3", &policy)).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for attempt in 0.. {
            if evidence.state == "verified" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            evidence = run(executor.clone(), command(&format!("p{attempt}"), &policy)).await;
        }
        assert_eq!(evidence.state, "verified", "{evidence:?}");
        assert_eq!((evidence.bytes_done, evidence.bytes_total), (5000, 5000));
        assert_eq!(evidence.source_key, format!("sources/http/{sha}"));
        // WE3 over the materialized copy (ADR 0014 §7).
        let mut digest = MemberCommand {
            identity: checkpoint_identity("d", "checkpoint"),
            action: MemberAction::DigestCheckpoint(DigestCheckpointPlan {
                size_only: false,
                deployment_config: deployment.to_string(),
                host_policy_fingerprint: policy.clone(),
                expected_digest: None,
            }),
        };
        digest.identity.payload_digest = digest.canonical_digest();
        let measured = executor
            .execute(1, digest)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(measured.state, "computed", "{measured:?}");
        assert_eq!(measured.total_bytes, 5000);
    }

    /// SPEC §13.3 / T21: an engine log tail reads this host's own log of a
    /// launch it accepted for the command's deployment, bounded and redacted,
    /// while it claims it and (#226) at its generation after the claim is
    /// released. A raw development log, an unknown incarnation, another
    /// generation's read of a released launch and another deployment's launch
    /// carry no text; none ends the session, and no answer names a path.
    // T21 T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_log_tail_serves_an_accepted_launch_bounded_and_redacted() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let (mut launch, plan) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let key = "0123456789abcdef".repeat(4);
        std::fs::create_dir_all(root.path().join("logs")).unwrap();
        let log = root.path().join(format!("logs/{}.log", plan.incarnation));
        let filler = format!("{}\n", "x".repeat(99));
        std::fs::write(
            &log,
            format!(
                "{}engine key={key}\napi_key=s3cr3t-value-here\n\
                 fetch https://h/p?X-Amz-Signature={key}\norigin https://user:pass@h/\nready\n",
                filler.repeat(40)
            ),
        )
        .unwrap();
        let tail = |id: &str, deployment: &str, incarnation: &str, max_bytes: u32| {
            let mut command = MemberCommand {
                identity: checkpoint_identity(id, "engine_log"),
                action: MemberAction::EngineLogTail(EngineLogTailPlan {
                    incarnation: incarnation.into(),
                    max_bytes,
                }),
            };
            command.identity.deployment_id = deployment.into();
            command.identity.payload_digest = command.canonical_digest();
            command
        };
        let run = |command: MemberCommand| {
            let executor = executor.clone();
            async move {
                let result = executor.execute(session, command.clone()).await.unwrap();
                keystone_protocol::execution::validate_result(&command, &result).unwrap();
                result.engine_log.unwrap()
            }
        };
        let served = run(tail("t1", "deployment", &plan.incarnation, 1024)).await;
        assert_eq!(served.state, "served");
        assert!(served.truncated);
        assert!(served.text.len() <= 1024, "{}", served.text.len());
        for secret in [key.as_str(), "s3cr3t-value-here", "user:pass"] {
            assert!(!served.text.contains(secret), "{secret}: {}", served.text);
        }
        assert!(served.text.contains("<redacted>"), "{}", served.text);
        assert!(served.text.ends_with("ready\n"), "{}", served.text);
        // Another deployment's command, or an incarnation this host does not
        // claim, reads nothing.
        for (id, deployment, incarnation) in [
            ("t2", "other", plan.incarnation.as_str()),
            ("t3", "deployment", "01K00000000000000000000009"),
        ] {
            let answer = run(tail(id, deployment, incarnation, 1024)).await;
            assert_eq!(
                (answer.state.as_str(), answer.text.as_str()),
                ("missing", "")
            );
        }
        // #226: a launch whose claim a Terminate released (one that failed
        // before readiness) still serves its log at its own generation, and
        // at no other.
        let mut terminate = MemberCommand {
            identity: checkpoint_identity("terminate", "retained"),
            action: MemberAction::Terminate {
                owned_handle: "launch".into(),
                recorded: Vec::new(),
            },
        };
        terminate.identity.payload_digest = terminate.canonical_digest();
        let terminated = executor.execute(session, terminate).await.unwrap();
        assert!(!terminated.claim_retained, "{terminated:?}");
        let released = run(tail("t7", "deployment", &plan.incarnation, 1024)).await;
        assert_eq!(released.state, "served");
        assert!(released.text.ends_with("ready\n"), "{}", released.text);
        let mut later = tail("t8", "deployment", &plan.incarnation, 1024);
        later.identity.generation = 2;
        later.identity.payload_digest = later.canonical_digest();
        let later = run(later).await;
        assert_eq!((later.state.as_str(), later.text.as_str()), ("missing", ""));
        // SPEC §13.3: a log written under --debug-engine-logs is never served.
        std::fs::write(keystone_adapters::engine_log::raw_marker(&log), "").unwrap();
        let raw = run(tail("t4", "deployment", &plan.incarnation, 1024)).await;
        assert_eq!((raw.state.as_str(), raw.text.as_str()), ("raw", ""));
        // An accepted launch whose log is gone is `missing`.
        std::fs::remove_file(keystone_adapters::engine_log::raw_marker(&log)).unwrap();
        std::fs::remove_file(&log).unwrap();
        let gone = run(tail("t5", "deployment", &plan.incarnation, 1024)).await;
        assert_eq!(gone.state, "missing");
        // A command for another controller is not this host's to answer.
        let mut foreign = tail("t6", "deployment", &plan.incarnation, 1024);
        foreign.identity.controller_id = "other".into();
        foreign.identity.payload_digest = foreign.canonical_digest();
        assert!(executor.execute(session, foreign).await.is_err());
        assert!(keystone_protocol::capabilities::agent_capabilities()
            .contains(&keystone_protocol::capabilities::ENGINE_LOG_TAIL.to_owned()));
    }

    /// SPEC §13 (WE3 limit 1): a launch refused because its checkpoint no
    /// longer measures to the recorded digest is a terminal, typed answer. The
    /// provision stores no key and reports `checkpoint_mismatch`; a delivery of
    /// the launch itself completes refused with no claim and no process, and
    /// nothing is journaled. The session is never ended for it.
    // T14 T20 T34
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkpoint_mismatch_is_a_terminal_refusal_not_a_lost_session() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let recorded = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.path().join("models"), &root.path().join("models/toy"))
            .unwrap()
            .manifest
            .digest;
        std::fs::write(root.path().join("models/toy/model.safetensors"), "swapped").unwrap();
        let (mut launch, _) = launch_with(&deployment, &policy, &recorded);
        launch.identity.payload_digest = launch.canonical_digest();
        assert_eq!(
            executor.provision(launch.clone(), [7; 32]).await.unwrap(),
            Provisioned::Refused("checkpoint_mismatch")
        );
        let scope = executor.scope(&launch).unwrap();
        assert!(
            executor
                .identities
                .load(&scope, launch.identity.payload_digest)
                .is_err(),
            "a refused provision stores no key"
        );
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        for _ in 0..2 {
            let result = executor.execute(session, launch.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&launch, &result).unwrap();
            assert_eq!(result.refused, "checkpoint_mismatch");
            assert_eq!(result.state, "completed");
            assert!(!result.claim_retained && !result.model_usable);
            assert!(result.processes.is_empty());
        }
        assert!(executor.journal.history(0, 100).unwrap().is_empty());
    }

    /// SPEC §13.3 / T67 (issue #371): a launch whose local source has a config
    /// but no tokenizer file is answered at once with the closed code, at
    /// provisioning and at delivery, before anything is accepted: no key is
    /// stored, no ingress entry is registered and nothing is journaled, so the
    /// controller holds terminal evidence instead of an unresolved effect. A
    /// server that does not advertise the code gets the baseline refusal.
    // T67 T34 T37
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_without_a_tokenizer_is_refused_by_name_before_any_effect() {
        const CODE: &str = "source_incomplete:tokenizer";
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let toy = root.path().join("models/toy");
        std::fs::remove_file(toy.join("tokenizer.json")).unwrap();
        // Metadata alone carries no vocabulary.
        std::fs::write(toy.join("tokenizer_config.json"), "{}").unwrap();
        let measure = || {
            crate::checkpoint::CheckpointVerifier::in_memory()
                .measure(&root.path().join("models"), &toy)
                .unwrap()
                .manifest
                .digest
        };
        let (mut launch, plan) = launch_with(&deployment, &policy, &measure());
        launch.identity.payload_digest = launch.canonical_digest();

        // ADR 0017: toward a server without `source_incomplete` the refusal
        // is still terminal, under the baseline category it can decode.
        assert_eq!(
            executor.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("unauthorized"))
        );

        executor.server_ready(&keystone_protocol::capabilities::server_capabilities());
        assert_eq!(
            executor.provision(launch.clone(), [7; 32]).await.unwrap(),
            Provisioned::Refused(CODE)
        );
        let scope = executor.scope(&launch).unwrap();
        assert!(
            executor
                .identities
                .load(&scope, launch.identity.payload_digest)
                .is_err(),
            "a refused provision stores no key"
        );
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        for _ in 0..2 {
            let started = std::time::Instant::now();
            let result = executor.execute(session, launch.clone()).await.unwrap();
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            keystone_protocol::execution::validate_result(&launch, &result).unwrap();
            assert_eq!(result.refused, CODE);
            assert_eq!(result.state, "completed");
            assert!(!result.claim_retained && !result.model_usable);
            assert!(result.processes.is_empty());
        }
        assert!(executor.journal.history(0, 100).unwrap().is_empty());
        assert!(executor.journal.claimed_launches("").unwrap().is_empty());
        assert!(executor.ingress.load_targets().unwrap().is_empty());
        assert!(executor
            .identities
            .load(&scope, launch.identity.payload_digest)
            .is_err());

        // vLLM's `--tokenizer` pass-through names another tokenizer, and a
        // tokenizer file in the source satisfies the check: either way this
        // gate no longer refuses.
        std::fs::write(toy.join("qwen.tiktoken"), "").unwrap();
        let (mut complete, plan) = launch_with(&deployment, &policy, &measure());
        complete.identity.payload_digest = complete.canonical_digest();
        let verdict = executor.admit_launch(&complete, &plan, GpuReading::Now);
        assert!(
            !matches!(verdict, Err(LaunchVerdict::Refused(reason)) if reason.starts_with("source_incomplete")),
            "{verdict:?}"
        );
    }

    /// An SGLang host document from the same lab fixture, with the deployment
    /// declaring `residency`.
    fn sglang_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        residency: &str,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        sglang_fixture_with(root, identity_dir, residency, |_| {})
    }

    /// [`sglang_fixture`] with an edit of the host document before it is
    /// parsed (a `host_backed` launch needs distinct host and device memory).
    fn sglang_fixture_with(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        residency: &str,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        std::fs::create_dir_all(root.join("models/toy")).unwrap();
        std::fs::write(root.join("models/toy/config.json"), "{}").unwrap();
        std::fs::write(root.join("models/toy/tokenizer.json"), "{}").unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/f2-deployment.json"
        ))
        .unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&HostConfig::template(root)).unwrap();
        for field in [
            "hardware_fingerprint",
            "environment_fingerprint",
            "resource_policy",
            "runtime_profiles",
        ] {
            document[field] = fixture["host"][field].clone();
        }
        // Plans lease a free port at runtime (`closed_port`), not the
        // fixture's fixed 8100-8199, which tests running in parallel share.
        document["resource_policy"]["endpoint_port_range"] = wide_ports();
        let profile = &mut document["runtime_profiles"]["local"];
        profile["engine"] = "sglang".into();
        profile["args"] = serde_json::json!([]);
        profile["security"]["admin_credential_ref"] = "secret://admin-key".into();
        edit(&mut document);
        let config = HostConfig::parse(&document.to_string()).unwrap();
        let policy = keystone_config::remote_resources::policy_fingerprint(&config.document);
        let executor = NativeHostExecution::new(
            HostJournal::open(root, "controller", "host").unwrap(),
            Ingress::new().unwrap(),
            IngressIdentities::new(
                crate::identity_storage::IdentityDirectory::open(identity_dir).unwrap(),
            ),
            config,
            "host".into(),
            "controller".into(),
            root.join("runtime"),
            root.join("logs"),
            Default::default(),
        );
        let mut deployment = fixture["deployment"].clone();
        deployment["model"]["path"] = serde_json::json!("toy");
        deployment["residency"] = residency.into();
        (executor, deployment, policy)
    }

    /// Journals an owner launch without running it, as a host that accepted it.
    struct Admit;
    impl LocalExecutionPolicy for Admit {
        fn authorize(&self, _: &MemberCommand) -> Result<(), JournalError> {
            Ok(())
        }
        fn render_launch(&self, _: &MemberCommand) -> Result<ApprovedLaunch, JournalError> {
            Err(JournalError::Unauthorized)
        }
    }

    /// SPEC §§6.2, 9.2: restart-only is first-class for SGLang too. The host
    /// resolves an SGLang `restart_only` launch to settings without the memory
    /// saver or weight backup, and a Park of it (W4) is refused by its declared
    /// tier before anything is journaled: a terminal `unchanged` answer with
    /// the closed reason `residency_tier`, never a park call.
    // T21 T22
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_only_sglang_launch_has_no_saver_and_its_park_is_refused_unchanged() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            sglang_fixture(root.path(), identity_dir.path(), "restart_only");
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let effective = executor.resolve(&launch).unwrap();
        assert_eq!(effective.profile.engine, Engine::Sglang);
        let keystone_domain::launch::LaunchSettings::Sglang(settings) = &effective.engine_config
        else {
            panic!("an SGLang profile resolves SGLang settings");
        };
        assert!(!settings.memory_saver && !settings.cpu_weight_backup);
        assert_eq!(settings.weight_restore, "disk_reload");

        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let mut park = MemberCommand {
            identity: checkpoint_identity("park", "ready"),
            action: MemberAction::Park {
                owned_handle: "launch".into(),
            },
        };
        park.identity.payload_digest = park.canonical_digest();
        let refused = executor.execute(session, park.clone()).await.unwrap();
        keystone_protocol::execution::validate_result(&park, &refused).unwrap();
        assert_eq!(refused.state, "completed");
        assert_eq!(refused.refused, "residency_tier");
        assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
        assert!(!refused.model_usable);
        assert_eq!(
            executor.journal.history(0, 100).unwrap().len(),
            1,
            "the park is not journaled"
        );
        assert_eq!(executor.journal.residency_of("launch").unwrap(), None);

        // The same launch declared `deep` passes the tier gate: the tier, not
        // the engine, is what refused it.
        let root = directory();
        let identity_dir = directory();
        let (deep, deployment, policy) = sglang_fixture(root.path(), identity_dir.path(), "deep");
        let (mut owner, _) = launch_with(&deployment, &policy, "");
        owner.identity.payload_digest = owner.canonical_digest();
        deep.authorize_residency(&park, &owner).unwrap();
    }

    /// The server step a lifecycle command's envelope names (ADR 0037 §6).
    const SERVER_TRACE: [u8; 16] = [0x4b; 16];
    const SERVER_STEP: [u8; 8] = [0x5c; 8];
    fn server_step() -> String {
        keystone_trace::SpanCx {
            trace_id: SERVER_TRACE,
            span_id: SERVER_STEP,
            flags: keystone_trace::SpanCx::SAMPLED,
        }
        .traceparent()
    }
    fn host_capture() -> (keystone_trace::Tracing, keystone_trace::testing::Capture) {
        // Ratio 0: a host step follows its server step's sampled flag.
        keystone_trace::testing::capture(
            0.0,
            keystone_trace::CallerMode::Parent,
            keystone_trace::Service::Host,
        )
    }

    /// ADR 0037 §§4, 6: with host tracing on, a lifecycle command's host step
    /// (`keystone.host.park`) is the child of the server step its envelope
    /// named, with its outcome and closed code; a command whose envelope
    /// carried none (a replay after a restart) records nothing.
    // T48 T21
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_step_span_parents_to_the_envelope_context() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            sglang_fixture(root.path(), identity_dir.path(), "restart_only");
        let (tracing, capture) = host_capture();
        let executor = executor.with_tracing(tracing);
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let mut park = MemberCommand {
            identity: checkpoint_identity("park", "ready"),
            action: MemberAction::Park {
                owned_handle: "launch".into(),
            },
        };
        park.identity.payload_digest = park.canonical_digest();

        let refused = executor
            .execute_traced(session, park.clone(), None)
            .await
            .unwrap();
        assert_eq!(refused.refused, "residency_tier");
        assert!(capture.spans().is_empty(), "no context, no span");

        let refused = executor
            .execute_traced(session, park.clone(), Some(server_step()))
            .await
            .unwrap();
        assert_eq!(refused.refused, "residency_tier");
        let spans = capture.spans();
        assert_eq!(spans.len(), 1, "{spans:?}");
        let step = &spans[0];
        assert_eq!(step.name, "keystone.host.park");
        assert_eq!(step.kind, keystone_trace::Kind::Internal);
        assert_eq!(step.cx.trace_id, SERVER_TRACE);
        assert_eq!(step.parent, Some(SERVER_STEP));
        assert_eq!(step.attr("keystone.outcome"), Some("refused"));
        assert_eq!(step.attr("keystone.code"), Some("residency_tier"));
        assert_eq!(step.error.as_deref(), Some("residency_tier"));
        assert_eq!(
            step.attr("keystone.deployment"),
            Some(park.identity.deployment_id.as_str())
        );
        assert_eq!(step.attr("keystone.host"), Some("host"));
        assert!(capture.disallowed_keys().is_empty());
    }

    /// ADR 0037 §4: a Terminate records `keystone.host.stop` and
    /// `keystone.host.verify_release` under the server's step; the release is
    /// `completed` on gone evidence for every process.
    // T48 T41
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminate_records_its_stop_and_release_check_under_the_server_step() {
        let port = health_stub(false).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        let (tracing, capture) = host_capture();
        let executor = executor.with_tracing(tracing);
        unsafe { libc::kill(api.pid as i32, libc::SIGKILL) };
        let gone_by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // ADR 0037 §4: start from complete reap, not a held exited leader;
        // otherwise Terminate can correctly retain an uncertain presence read.
        while presence_of(&api) != Presence::Gone
            || std::path::Path::new(&format!("/proc/{}", api.pid)).exists()
        {
            assert!(std::time::Instant::now() < gone_by, "the stand-in exits");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let result = executor
            .execute_traced(
                session,
                tensorfold_terminate("terminate", 20_000),
                Some(server_step()),
            )
            .await
            .unwrap();
        assert_eq!(result.state, "completed");
        let names: Vec<_> = capture.spans().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            ["keystone.host.stop", "keystone.host.verify_release"]
        );
        for step in capture.spans() {
            assert_eq!(step.cx.trace_id, SERVER_TRACE);
            assert_eq!(step.parent, Some(SERVER_STEP));
            assert_eq!(step.attr("keystone.outcome"), Some("completed"));
        }
    }

    /// A TensorFold profile on the lab document, restart_only, with a cache root.
    fn tensorfold_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        tensorfold_fixture_on(root, identity_dir, false)
    }

    /// [`tensorfold_fixture`], on the Python line (0.6.0) or, with
    /// `native`, on the native line (ADR 0039: `line: native`, a release
    /// root's `bin/tensorfold-native` at 1.0.0).
    fn tensorfold_fixture_on(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        native: bool,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        let (executor, mut deployment, policy) =
            sglang_fixture_with(root, identity_dir, "restart_only", |document| {
                document["resource_policy"]["endpoint_port_range"] =
                    serde_json::json!({"start": 1024, "end": 65535});
                let profile = &mut document["runtime_profiles"]["local"];
                profile["engine"] = "tensorfold".into();
                if native {
                    profile["line"] = "native".into();
                    profile["executable"] = "/opt/tensorfold-1.0.0/bin/tensorfold-native".into();
                    profile["build_fingerprint"] = "1.0.0".into();
                } else {
                    profile["executable"] = "/opt/tf/bin/tensorfold".into();
                    profile["build_fingerprint"] = "0.6.0".into();
                }
                profile["args"] = serde_json::json!([]);
                profile["security"]["deep_park"] = "disabled".into();
                profile["security"]
                    .as_object_mut()
                    .unwrap()
                    .remove("admin_credential_ref");
            });
        deployment["engine_config"] = serde_json::json!({"context_length": 8192});
        let engines = root.join("engines");
        std::fs::create_dir(&engines).unwrap();
        std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
        let executor = executor.with_engine_cache_root(engines);
        (executor, deployment, policy)
    }

    /// A TensorFold launch command for the fixture, on `port`.
    fn tensorfold_launch(
        deployment: &serde_json::Value,
        policy: &str,
        port: u16,
    ) -> (MemberCommand, SingleLaunchPlan) {
        tensorfold_launch_of(deployment, policy, port, "0.6.0")
    }

    /// [`tensorfold_launch`] for a profile at `fingerprint`.
    fn tensorfold_launch_of(
        deployment: &serde_json::Value,
        policy: &str,
        port: u16,
        fingerprint: &str,
    ) -> (MemberCommand, SingleLaunchPlan) {
        let (mut launch, mut plan) = launch_with(deployment, policy, "");
        plan.service_port = port;
        launch.action = MemberAction::LaunchSingle(plan.clone());
        launch.identity.profile_fingerprint = fingerprint.into();
        launch.identity.payload_digest = launch.canonical_digest();
        (launch, plan)
    }

    // T41 (ADR 0023 §3): the host resolves and prepares a TensorFold launch
    // from its own document; the plan renders with a private extensions
    // directory and no build yet.
    #[test]
    fn a_tensorfold_launch_prepares_from_local_policy() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        let (launch, plan) = tensorfold_launch(&deployment, &policy, closed_port());
        let effective = executor.resolve(&launch).unwrap();
        let (input, built) = executor.tensorfold_plan(&effective, &plan, None).unwrap();
        assert!(!built);
        assert!(input
            .extensions_dir
            .unwrap()
            .ends_with("engines/tensorfold/0.6.0/torch_extensions"));
        assert_eq!(input.context_length, 8192);
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Tensorfold(..))
        ));
    }

    // T41 (ADR 0023 §3, found live 2026-10-02): a build killed mid way left
    // its lock; with no launch claimed here that may still run, preparing the
    // next launch clears it, and the start does not wait on it forever.
    #[test]
    fn a_host_launch_clears_a_killed_builds_lock() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        let (launch, plan) = tensorfold_launch(&deployment, &policy, closed_port());
        let effective = executor.resolve(&launch).unwrap();
        let (input, _) = executor.tensorfold_plan(&effective, &plan, None).unwrap();
        let extension =
            std::path::Path::new(&input.extensions_dir.unwrap()).join("tensorfold_qmm_v5");
        std::fs::create_dir(&extension).unwrap();
        std::fs::write(extension.join("lock"), "").unwrap();
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Tensorfold(..))
        ));
        assert!(!extension.join("lock").exists());
    }

    // T41 (ADR 0023 §3): a host without a private cache root
    // refuses a new TensorFold launch, yet still resolves a retained one so
    // its Terminate can run.
    #[test]
    fn a_missing_cache_root_refuses_launch_but_not_retained() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        std::fs::set_permissions(
            root.path().join("engines"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let (launch, _) = tensorfold_launch(&deployment, &policy, closed_port());
        assert!(matches!(
            executor.resolve(&launch),
            Err(JournalError::Unauthorized)
        ));
        assert!(executor.resolve_retained(&launch).is_ok());
    }

    // T41 T21 (ADR 0023 §6): a Park of a TensorFold launch is refused by its
    // tier before anything is journaled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tensorfold_park_is_refused_unchanged() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        let (launch, _) = tensorfold_launch(&deployment, &policy, closed_port());
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let mut park = MemberCommand {
            identity: checkpoint_identity("park", "ready"),
            action: MemberAction::Park {
                owned_handle: "launch".into(),
            },
        };
        park.identity.payload_digest = park.canonical_digest();
        let refused = executor.execute(session, park).await.unwrap();
        assert_eq!(refused.refused, "residency_tier");
        assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
    }

    // T41 (spec §5): before Terminate the host waits for TensorFold's own
    // counters; busy at the bound is not idle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_waits_for_tensorfold_to_be_idle() {
        // A stub /health on the launch's service port, idle after two reads.
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = reads.clone();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || {
                let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    axum::Json(serde_json::json!({
                        "ok": true, "busy": n < 2, "requests_running": if n < 2 { 1 } else { 0 }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        let (launch, _) = tensorfold_launch(&deployment, &policy, port);
        let deadline = keystone_protocol::now_unix_ms() + 10_000;
        assert!(executor.idle_before_terminate(&launch, deadline).await);
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) >= 3);
        // Busy for good: the wait ends at the command's remaining time.
        let short = keystone_protocol::now_unix_ms() + 1_200;
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"ok": true, "busy": true, "requests_running": 1}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let busy_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (busy_launch, _) = tensorfold_launch(&deployment, &policy, busy_port);
        assert!(!executor.idle_before_terminate(&busy_launch, short).await);
    }

    /// Renders a shell that stands in for the TensorFold process.
    struct Sleeper;
    impl LocalExecutionPolicy for Sleeper {
        fn authorize(&self, _: &MemberCommand) -> Result<(), JournalError> {
            Ok(())
        }
        fn render_launch(&self, _: &MemberCommand) -> Result<ApprovedLaunch, JournalError> {
            Ok(ApprovedLaunch {
                command: keystone_adapters::traits::RenderedCommand {
                    argv: vec!["/bin/sh".into(), "-c".into(), "exec sleep 60".into()],
                    env: Default::default(),
                },
                descriptors: None,
            })
        }
    }

    /// Kills a stand-in process a test left running.
    struct KillOnDrop(u32);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
        }
    }

    /// A `/health` on a fresh port: busy for good, or never answering.
    async fn health_stub(hung: bool) -> u16 {
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || async move {
                if hung {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                }
                axum::Json(serde_json::json!({"ok": true, "busy": true, "requests_running": 1}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    /// An engine port range every [`closed_port`] falls in.
    fn wide_ports() -> serde_json::Value {
        serde_json::json!({"start": 1024, "end": 65535})
    }

    /// A distinct, unbound port below the kernel's ephemeral range.
    fn closed_port() -> u16 {
        keystone_testkit::ports::free_port()
    }

    // T45: the engine and both LMCache grant ports must stay distinct even
    // when the kernel immediately recycles a released ephemeral port.
    #[test]
    fn closed_ports_are_distinct_and_outside_the_ephemeral_pool() {
        let ephemeral_start: u16 =
            std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
        let ports = [closed_port(), closed_port(), closed_port()];
        assert!(ports.iter().all(|port| *port < ephemeral_start));
        assert_ne!(ports[0], ports[1]);
        assert_ne!(ports[0], ports[2]);
        assert_ne!(ports[1], ports[2]);
        let _listeners =
            ports.map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).unwrap());
    }

    /// A TensorFold launch on `port`, accepted with its stand-in process
    /// running and owned by the journal.
    async fn owned_tensorfold(
        port: u16,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<NativeHostExecution>,
        u64,
        keystone_domain::completion::ProcessIdentity,
    ) {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = tensorfold_fixture(root.path(), identity_dir.path());
        let (launch, plan) = tensorfold_launch(&deployment, &policy, port);
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let sleeper = Arc::new(Sleeper);
        let now = keystone_protocol::now_unix_ms();
        let Acceptance::Fresh(ticket) = executor
            .journal
            .accept(session, &launch, now, sleeper.as_ref())
            .unwrap()
        else {
            panic!("a fresh launch");
        };
        let tools = executor
            .journal
            .launch_tools(ticket, now, sleeper.clone(), Default::default())
            .unwrap();
        let command = sleeper.render_launch(&launch).unwrap().command;
        let api = tools.spawn_durable(&plan.incarnation, &command).unwrap();
        (root, identity_dir, executor, session, api)
    }

    fn tensorfold_terminate(id: &str, deadline_in_ms: i64) -> MemberCommand {
        let mut terminate = MemberCommand {
            identity: checkpoint_identity(id, "retained"),
            action: MemberAction::Terminate {
                owned_handle: "launch".into(),
                recorded: Vec::new(),
            },
        };
        terminate.identity.deadline_ms = keystone_protocol::now_unix_ms() + deadline_in_ms;
        terminate.identity.profile_fingerprint = "0.6.0".into();
        terminate.identity.payload_digest = terminate.canonical_digest();
        terminate
    }

    use keystone_domain::completion::Presence;
    fn presence_of(api: &keystone_domain::completion::ProcessIdentity) -> Presence {
        keystone_launchers::process_absence::presence(api)
    }

    // T10: loading is not user work. Its health endpoint may remain busy or
    // never answer; the server-authorized stop still verifies the owned exit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initializing_stop_bypasses_readiness_but_not_verified_exit() {
        let port = health_stub(false).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        let _kill = KillOnDrop(api.pid);
        let mut command = tensorfold_terminate("loading-stop", 5_000);
        command.identity.expected_state = "initializing".into();
        command.identity.payload_digest = command.canonical_digest();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            executor.execute(session, command.clone()),
        )
        .await
        .unwrap()
        .unwrap();
        keystone_protocol::execution::validate_result(&command, &result).unwrap();
        assert_eq!(result.state, "completed");
        assert!(!result.claim_retained);
        assert!(!result.model_usable);
        assert_eq!(presence_of(&api), Presence::Gone);
        assert!(result
            .processes
            .iter()
            .all(|process| process.presence == "gone"));
    }

    // T10: the new marker does not weaken the idle gate of a ready single
    // launch. Only an unfinished launch or residency change bypasses it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_initializing_marker_does_not_bypass_a_ready_engines_idle_gate() {
        use keystone_domain::completion::Milestone;
        let port = health_stub(false).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        let _kill = KillOnDrop(api.pid);
        let mut ready = probed(&api);
        ready.observed_at_ms = keystone_protocol::now_unix_ms();
        ready.facts = vec![
            Milestone::AllocationsRestored,
            Milestone::WeightsUsable,
            Milestone::CacheValid,
            Milestone::ModelUsable,
        ];
        executor
            .journal
            .record_launch_ready(session, "launch", &ready)
            .unwrap();
        let mut command = tensorfold_terminate("ready-stop", 1_200);
        command.identity.expected_state = "initializing".into();
        command.identity.payload_digest = command.canonical_digest();
        let result = executor.execute(session, command).await.unwrap();
        assert_eq!(result.state, "accepted");
        assert!(result.claim_retained);
        assert_eq!(presence_of(&api), Presence::Alive);
    }

    // T41 (spec §5, ADR 0023 §6): a TensorFold launch whose process is gone is
    // terminated at once, whatever answers on its old port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gone_tensorfold_launch_terminates_at_once() {
        let port = health_stub(false).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        unsafe { libc::kill(api.pid as i32, libc::SIGKILL) };
        let gone_by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while presence_of(&api) != Presence::Gone {
            assert!(std::time::Instant::now() < gone_by, "the stand-in exits");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let started = std::time::Instant::now();
        let result = executor
            .execute(session, tensorfold_terminate("terminate", 20_000))
            .await
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(result.state, "completed");
        assert!(!result.claim_retained);
    }

    // T41 (spec §5, ADR 0023 §6): an alive engine that does not listen (still
    // building, or never bound) serves nothing; it is signalled at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tensorfold_launch_that_is_not_listening_terminates_at_once() {
        let (_root, _ids, executor, session, api) = owned_tensorfold(closed_port()).await;
        let _kill = KillOnDrop(api.pid);
        let started = std::time::Instant::now();
        let result = executor
            .execute(session, tensorfold_terminate("terminate", 20_000))
            .await
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(result.state, "completed");
        assert_eq!(presence_of(&api), Presence::Gone);
    }

    // T41 (spec §5, ADR 0023 §6): a hung `/health`
    // is signalled once the bound passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hung_tensorfold_launch_terminates_at_the_bound() {
        let port = health_stub(true).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        let _kill = KillOnDrop(api.pid);
        let started = std::time::Instant::now();
        let result = executor
            .execute(session, tensorfold_terminate("terminate", 9_000))
            .await
            .unwrap();
        // The bound (the deadline less its margin), then the read in flight.
        assert!(started.elapsed() >= std::time::Duration::from_secs(5));
        assert_eq!(result.state, "completed");
        assert_eq!(presence_of(&api), Presence::Gone);
    }

    // T41 (spec §5, ADR 0023 §6): a TensorFold launch that still answers busy
    // at the bound is not signalled. The Terminate is answered unresolved
    // (never ending the session), is not journaled, and runs the gate again
    // when it is redelivered; the launch stays owned and alive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_tensorfold_terminate_signals_nothing() {
        let port = health_stub(false).await;
        let (_root, _ids, executor, session, api) = owned_tensorfold(port).await;
        let _kill = KillOnDrop(api.pid);
        let terminate = tensorfold_terminate("terminate", 2_500);
        for _ in 0..2 {
            let result = executor.execute(session, terminate.clone()).await.unwrap();
            assert_eq!(result.state, "accepted");
            assert_eq!(result.owned_handle, "launch");
            assert!(result.claim_retained);
            assert!(result.refused.is_empty());
            assert!(result.processes.iter().any(|p| p.presence == "alive"));
            keystone_protocol::execution::validate_result(&terminate, &result).unwrap();
            assert!(matches!(
                executor.journal.precheck(session, &terminate),
                Ok(true)
            ));
        }
        assert_eq!(presence_of(&api), Presence::Alive);
        assert!(executor.journal.retained_command("launch").is_ok());
    }

    // T41 (ADR 0039 §2, ADR 0023 §3): a native launch builds nothing. Its
    // plan carries no extensions directory, preparing it creates none and
    // clears no lock (a killed 0.6 build's lock under the same root stays),
    // and it launches without a private root for one.
    #[test]
    fn a_native_launch_creates_no_extensions_directory_and_clears_no_lock() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            tensorfold_fixture_on(root.path(), identity_dir.path(), true);
        let (launch, plan) = tensorfold_launch_of(&deployment, &policy, closed_port(), "1.0.0");
        let effective = executor.resolve(&launch).unwrap();
        assert!(effective.profile.line.is_native());
        let (input, built) = executor.tensorfold_plan(&effective, &plan, None).unwrap();
        assert!(!built);
        assert_eq!(input.extensions_dir, None);
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Tensorfold(..))
        ));
        let tensorfold = root.path().join("engines/tensorfold");
        assert!(!tensorfold.exists(), "no extensions directory");
        // The lock a killed 0.6 build of the same version would leave, in a
        // directory the 0.6 path would clear it from.
        let extensions = tensorfold.join("1.0.0/torch_extensions");
        let extension = extensions.join("tensorfold_qmm_v5");
        std::fs::create_dir_all(&extension).unwrap();
        for dir in [
            tensorfold.clone(),
            tensorfold.join("1.0.0"),
            extensions,
            extension.clone(),
        ] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(extension.join("lock"), "").unwrap();
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Tensorfold(..))
        ));
        assert!(extension.join("lock").exists(), "no lock is cleared");
        // No private root is needed: a widened one refuses 0.6, not native.
        std::fs::set_permissions(
            root.path().join("engines"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(executor.resolve(&launch).is_ok());
    }

    // T41 T37 (ADR 0039 §11): the ingress binds a native launch to be
    // sampled by its `/metrics` alone; a 0.6 launch stays a built-in one,
    // whose sample folds `/health`.
    #[test]
    fn a_native_launch_is_sampled_by_its_metrics_alone() {
        use crate::load::LaunchSignal;
        for (native, fingerprint, signal) in [
            (true, "1.0.0", LaunchSignal::TensorfoldNative),
            (false, "0.6.0", LaunchSignal::Builtin),
        ] {
            let root = directory();
            let identity_dir = directory();
            let (executor, deployment, policy) =
                tensorfold_fixture_on(root.path(), identity_dir.path(), native);
            let (launch, _) =
                tensorfold_launch_of(&deployment, &policy, closed_port(), fingerprint);
            let effective = executor.resolve(&launch).unwrap();
            let access = custom::engine_access(
                effective.profile.engine,
                effective.profile.line,
                effective.profile.custom.as_ref(),
            );
            assert_eq!(access.signal, signal);
            assert!(access.keyed);
            assert_eq!(executor.retained_access(&launch).signal, signal);
        }
    }

    // T41 (ADR 0039 §10): a native launch's stop reads `/metrics`, never
    // `/health`: a refused connection is signalled at once, 0 and 0 at
    // once, work at the bound is not signalled, an unanswered `/metrics` is
    // signalled at the bound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_reads_a_native_engines_metrics() {
        use keystone_testkit::tensorfold_native::{FakeTensorfoldNative, NativeRelease};
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            tensorfold_fixture_on(root.path(), identity_dir.path(), true);
        let engine = FakeTensorfoldNative::new(NativeRelease::V1_0_0, "toy", 8);
        let (launch, _) = tensorfold_launch_of(&deployment, &policy, engine.port(), "1.0.0");
        let quick = std::time::Duration::from_secs(3);
        // Still loading (no listener yet): refused, so signalled at once.
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(&launch, keystone_protocol::now_unix_ms() + 10_000)
                .await
        );
        assert!(started.elapsed() < quick);
        engine.load().await;
        engine.set_work(0, 0);
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(&launch, keystone_protocol::now_unix_ms() + 10_000)
                .await
        );
        assert!(started.elapsed() < quick);
        // Work at the bound: not signalled.
        engine.set_work(1, 2);
        assert!(
            !executor
                .idle_before_terminate(&launch, keystone_protocol::now_unix_ms() + 1_200)
                .await
        );
        // `/metrics` unanswered: signalled once the bound passes.
        engine.set_work(0, 0);
        engine.hold_metrics(true);
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(
                    &launch,
                    keystone_protocol::now_unix_ms() + idle_gate::IDLE_MARGIN_MS + 1_500
                )
                .await
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(1_300));
        assert_eq!(
            engine.health_reads(),
            0,
            "the native stop never reads /health"
        );
    }

    /// The python3 on this test's PATH, for a stand-in that opens sockets.
    fn python3() -> std::path::PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("python3"))
            .find(|candidate| candidate.is_file())
            .expect("python3 on PATH for the stand-in engine")
    }

    /// Renders a stand-in for the TensorFold process that listens on
    /// `address`, writes `ready` once it does, and exits after a minute.
    struct Listens {
        address: &'static str,
        ready: std::path::PathBuf,
    }
    impl LocalExecutionPolicy for Listens {
        fn authorize(&self, _: &MemberCommand) -> Result<(), JournalError> {
            Ok(())
        }
        fn render_launch(&self, _: &MemberCommand) -> Result<ApprovedLaunch, JournalError> {
            let script = format!(
                "import socket, time\ns = socket.socket()\ns.bind(({:?}, 0))\ns.listen()\n\
                 open({:?}, 'w').close()\ntime.sleep(60)\n",
                self.address,
                self.ready.display().to_string()
            );
            Ok(ApprovedLaunch {
                command: keystone_adapters::traits::RenderedCommand {
                    argv: vec![python3().display().to_string(), "-c".into(), script],
                    env: Default::default(),
                },
                descriptors: None,
            })
        }
    }

    /// A TensorFold launch of either line, resolved, accepted and owned by
    /// the journal, its stand-in process listening on `address`.
    async fn owned_listening(
        native: bool,
        address: &'static str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<NativeHostExecution>,
        MemberCommand,
        EffectiveDeployment,
        keystone_domain::completion::ProcessIdentity,
    ) {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            tensorfold_fixture_on(root.path(), identity_dir.path(), native);
        let fingerprint = if native { "1.0.0" } else { "0.6.0" };
        let (launch, plan) = tensorfold_launch_of(&deployment, &policy, closed_port(), fingerprint);
        let effective = executor.resolve(&launch).unwrap();
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let ready = root.path().join("listening");
        let stand_in = Arc::new(Listens {
            address,
            ready: ready.clone(),
        });
        let now = keystone_protocol::now_unix_ms();
        let Acceptance::Fresh(ticket) = executor
            .journal
            .accept(session, &launch, now, stand_in.as_ref())
            .unwrap()
        else {
            panic!("a fresh launch");
        };
        let tools = executor
            .journal
            .launch_tools(ticket, now, stand_in.clone(), Default::default())
            .unwrap();
        let command = stand_in.render_launch(&launch).unwrap().command;
        let api = tools.spawn_durable(&plan.incarnation, &command).unwrap();
        let by = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() {
            assert!(std::time::Instant::now() < by, "the stand-in listens");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        (root, identity_dir, executor, launch, effective, api)
    }

    /// What the adapter's Initialize reports for `api` once its probe passed.
    fn probed(
        api: &keystone_domain::completion::ProcessIdentity,
    ) -> keystone_domain::completion::EffectObservation {
        keystone_domain::completion::EffectObservation {
            token: TransitionToken {
                deployment_id: "deployment".into(),
                revision: 1,
                generation: 1,
                operation_id: "operation".into(),
                step_id: "launch".into(),
            },
            binding_id: "01K00000000000000000000001".into(),
            incarnation: "01K00000000000000000000002".into(),
            identities: vec![api.clone()],
            observed_at_ms: 1,
            receipt: "tensorfold ready; probe answered".into(),
            facts: Vec::new(),
            kernel_builds: Vec::new(),
            extraction_probe: None,
            cache_salt_supported: false,
        }
    }

    // T41 T21 (ADR 0039 §14, ADR 0031 §7): once its probe passed, a native
    // launch whose owned process listens off loopback is stopped with gone
    // evidence and fails `tensorfold_listener_exposed` naming the address,
    // reported as it is; one listening on loopback only passes, the check
    // in its receipt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_native_launch_listening_off_loopback_is_stopped_and_fails() {
        let (_root, _ids, executor, launch, effective, api) =
            owned_listening(true, "0.0.0.0").await;
        let _kill = KillOnDrop(api.pid);
        let Err(failed) = executor
            .tensorfold_native_listeners(&launch, &effective, probed(&api))
            .await
        else {
            panic!("an exposed native launch fails");
        };
        let text = failed.engine.expect("the failure names its reason");
        assert!(
            text.starts_with(&format!(
                "{}: an owned process listens on 0.0.0.0:",
                keystone_config::tensorfold_native::LISTENER_EXPOSED
            )),
            "{text}"
        );
        assert!(
            text.ends_with(", not on loopback; the engine was stopped"),
            "{text}"
        );
        assert_eq!(presence_of(&api), Presence::Gone);
        let reported = launch_failure(&pb::MemberExecutionResult::default(), Some(&text));
        assert_eq!(reported, text);
        assert!(keystone_protocol::execution::is_launch_failure_text(
            &reported
        ));

        let (_root, _ids, executor, launch, effective, api) =
            owned_listening(true, "127.0.0.1").await;
        let _kill = KillOnDrop(api.pid);
        let Ok(ready) = executor
            .tensorfold_native_listeners(&launch, &effective, probed(&api))
            .await
        else {
            panic!("a loopback-only native launch passes");
        };
        assert!(ready
            .receipt
            .ends_with("; every owned listener is on loopback"));
        assert_eq!(presence_of(&api), Presence::Alive);
    }

    // T41 T21 (ADR 0039 §14): the Python line is unchanged: no listener
    // check runs after its probe, or on its re-proof.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_python_line_launch_never_runs_the_listener_check() {
        let (_root, _ids, executor, launch, effective, api) =
            owned_listening(false, "0.0.0.0").await;
        let _kill = KillOnDrop(api.pid);
        assert!(!tensorfold::native_line(&effective));
        let Ok(unchanged) = executor
            .tensorfold_native_listeners(&launch, &effective, probed(&api))
            .await
        else {
            panic!("a 0.6 launch is never checked");
        };
        assert_eq!(unchanged, probed(&api));
        assert_eq!(presence_of(&api), Presence::Alive);
    }

    // T41 (ADR 0039 §15): the session's `Connect` declares what this build
    // implements (`session.rs` sends `agent_capabilities()`), so the server
    // places native-line launches on this host.
    #[test]
    fn the_session_declares_tensorfold_native() {
        assert!(keystone_protocol::capabilities::agent_capabilities()
            .contains(&keystone_protocol::capabilities::TENSORFOLD_NATIVE.to_owned()));
    }

    /// A llama.cpp host document and deployment on the SGLang lab fixture,
    /// its checkpoint holding one GGUF, with a private engine cache root.
    fn llamacpp_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        let (executor, mut deployment, policy) =
            sglang_fixture_with(root, identity_dir, "restart_only", |document| {
                let profile = &mut document["runtime_profiles"]["local"];
                profile["engine"] = "llamacpp".into();
                profile["executable"] = "/opt/llama.cpp/bin/llama-server".into();
                profile["build_fingerprint"] = "0.6.0+d812350".into();
                profile["args"] = serde_json::json!([]);
                profile["security"]["deep_park"] = "disabled".into();
                profile["security"]
                    .as_object_mut()
                    .unwrap()
                    .remove("admin_credential_ref");
            });
        std::fs::write(root.join("models/toy/toy-Q4_K_M.gguf"), "GGUF").unwrap();
        deployment["engine_config"] = serde_json::json!({"context_length": 8192});
        let engines = root.join("engines");
        std::fs::create_dir(&engines).unwrap();
        std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
        // ADR 0029 §6: never the machine's own `/etc/llama.cpp`.
        let system = root.join("system");
        std::fs::create_dir(&system).unwrap();
        let executor = executor
            .with_engine_cache_root(engines)
            .with_llamacpp_system_root(system);
        (executor, deployment, policy)
    }

    /// A llama.cpp launch command for the fixture under `root`, on `port`,
    /// carrying the digest and weights the server recorded (ADR 0029 §9: an
    /// unmeasured llama.cpp revision does not resolve).
    fn llamacpp_launch(
        root: &std::path::Path,
        deployment: &serde_json::Value,
        policy: &str,
        port: u16,
    ) -> (MemberCommand, SingleLaunchPlan) {
        let manifest = crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.join("models"), &root.join("models/toy"))
            .unwrap()
            .manifest;
        let (mut launch, mut plan) = launch_with(deployment, policy, &manifest.digest);
        plan.service_port = port;
        plan.checkpoint_weights_bytes = Some(manifest.weights_bytes);
        launch.action = MemberAction::LaunchSingle(plan.clone());
        launch.identity.profile_fingerprint = "0.6.0+d812350".into();
        launch.identity.payload_digest = launch.canonical_digest();
        (launch, plan)
    }

    // T42 (ADR 0029 §6, §9): the host resolves and prepares a llama.cpp
    // launch from its own document: the checkpoint's one GGUF, the private
    // configuration and cache directories, an adapter for any retained one.
    #[test]
    fn a_llamacpp_launch_prepares_from_local_policy() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = llamacpp_fixture(root.path(), identity_dir.path());
        let (launch, plan) = llamacpp_launch(root.path(), &deployment, &policy, closed_port());
        let effective = executor.resolve(&launch).unwrap();
        let input = executor.llamacpp_plan(&effective, &plan).unwrap();
        assert!(input.model_file.ends_with("models/toy/toy-Q4_K_M.gguf"));
        assert!(input.config_dir.ends_with("engines/llamacpp/config"));
        assert!(input.cache_dir.ends_with("engines/llamacpp/cache"));
        assert_eq!((input.context_length, input.slots), (8192, 4));
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Llamacpp(..))
        ));
        let args = keystone_domain::group::GroupMemberArgs {
            tensor_parallel: 2,
            pipeline_parallel: 1,
            nnodes: 2,
            node_rank: 1,
            head_address: std::net::Ipv4Addr::LOCALHOST.into(),
            rendezvous_port: 29500,
            own_address: std::net::Ipv4Addr::LOCALHOST.into(),
            worker_port: None,
            own_interface: None,
        };
        assert!(
            executor
                .prepare(&effective, &plan, "toy", Some(args))
                .is_err(),
            "no llama.cpp group member"
        );
    }

    // T42 T21 (ADR 0029 §10): a Park of a llama.cpp launch is refused by its
    // tier before anything is journaled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_llamacpp_park_is_refused_unchanged() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = llamacpp_fixture(root.path(), identity_dir.path());
        let (launch, _) = llamacpp_launch(root.path(), &deployment, &policy, closed_port());
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &launch, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let mut park = MemberCommand {
            identity: checkpoint_identity("park", "ready"),
            action: MemberAction::Park {
                owned_handle: "launch".into(),
            },
        };
        park.identity.payload_digest = park.canonical_digest();
        let refused = executor.execute(session, park).await.unwrap();
        assert_eq!(refused.refused, "residency_tier");
        assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
    }

    // T42 T37 (ADR 0029 §6): `/etc/llama.cpp/config.ini` appearing after
    // registration refuses the launch `engine_config_file` before anything is
    // journaled, keyed or started: a terminal refusal, no claim kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_system_config_file_refuses_a_llamacpp_launch() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = llamacpp_fixture(root.path(), identity_dir.path());
        let file = keystone_config::llamacpp::system_config_file(&root.path().join("system"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "[server]\nport = 1\n").unwrap();
        let (launch, _) = llamacpp_launch(root.path(), &deployment, &policy, closed_port());
        assert_eq!(
            executor.provision(launch.clone(), [7; 32]).await.unwrap(),
            Provisioned::Refused("engine_config_file")
        );
        let scope = executor.scope(&launch).unwrap();
        assert!(executor
            .identities
            .load(&scope, launch.identity.payload_digest)
            .is_err());
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let result = executor.execute(session, launch.clone()).await.unwrap();
        keystone_protocol::execution::validate_result(&launch, &result).unwrap();
        assert_eq!(result.refused, "engine_config_file");
        assert_eq!(result.state, "completed");
        assert!(!result.claim_retained && !result.model_usable);
        assert!(result.processes.is_empty());
        assert!(executor.journal.history(0, 100).unwrap().is_empty());
    }

    /// llama-server's `/metrics` on a fresh port, with `processing` requests.
    async fn metrics_stub(processing: u64) -> u16 {
        let app = axum::Router::new().route(
            "/metrics",
            axum::routing::get(move || async move {
                format!("llamacpp:requests_processing {processing}\nllamacpp:requests_deferred 0\n")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    // T42 (ADR 0029 §10): before Terminate the host reads llama-server's
    // `/metrics`; idle is signalled at once, busy at the bound is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_waits_for_llamacpp_to_be_idle() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = llamacpp_fixture(root.path(), identity_dir.path());
        let (idle, _) = llamacpp_launch(root.path(), &deployment, &policy, metrics_stub(0).await);
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(&idle, keystone_protocol::now_unix_ms() + 10_000)
                .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let (busy, _) = llamacpp_launch(root.path(), &deployment, &policy, metrics_stub(1).await);
        assert!(
            !executor
                .idle_before_terminate(&busy, keystone_protocol::now_unix_ms() + 1_200)
                .await
        );
    }

    /// ADR 0031: the fixture host with its `local` profile a custom engine
    /// whose manifest is `manifest`, written by hand in the role document
    /// (§1), and a restart-only chat deployment of it.
    fn custom_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        manifest: &str,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        let custom = keystone_config::custom::CustomProfile::new(
            keystone_config::custom::CustomManifest::parse(manifest).unwrap(),
        );
        let (executor, mut deployment, policy) =
            sglang_fixture_with(root, identity_dir, "restart_only", |document| {
                let profile = &mut document["runtime_profiles"]["local"];
                profile["engine"] = "custom".into();
                profile["executable"] = "/opt/basal/bin/basal-serve".into();
                profile["build_fingerprint"] = custom.manifest.build_fingerprint().into();
                profile["args"] = serde_json::json!([]);
                profile["env"] = serde_json::json!({});
                profile["security"]["deep_park"] = "disabled".into();
                profile["security"]
                    .as_object_mut()
                    .unwrap()
                    .remove("admin_credential_ref");
                profile["custom"] = serde_json::to_value(&custom).unwrap();
            });
        deployment["engine_config"] = serde_json::json!({"context_length": 4096});
        (executor, deployment, policy)
    }

    /// A custom launch command for the fixture under `root`, on `port`, with
    /// the checkpoint's recorded digest and the profile's fingerprint.
    fn custom_launch(
        root: &std::path::Path,
        deployment: &serde_json::Value,
        policy: &str,
        port: u16,
    ) -> (MemberCommand, SingleLaunchPlan) {
        let (mut launch, plan) = llamacpp_launch(root, deployment, policy, port);
        launch.identity.profile_fingerprint = keystone_config::custom::UNVERSIONED.into();
        launch.identity.payload_digest = launch.canonical_digest();
        (launch, plan)
    }

    const CUSTOM_IDLE: &str = "kind: custom_engine\nschema_version: 1\napi: chat\n\
        args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\", \"--ctx={context_length}\"]\n\
        env: {SERVE_AUTH: \"{api_key}\"}\n\
        idle: {url: /metrics, gauges: [requests_running]}\n";
    const CUSTOM_NO_IDLE: &str = "kind: custom_engine\nschema_version: 1\napi: chat\n\
        args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n";

    // T44 (ADR 0031 §2, §4): the host resolves and prepares a custom launch
    // from its own document: the manifest's command with the leased port,
    // the absolute checkpoint and the context; never a group member; an
    // adapter for a retained one.
    #[test]
    fn a_custom_launch_prepares_from_local_policy() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            custom_fixture(root.path(), identity_dir.path(), CUSTOM_IDLE);
        let port = closed_port();
        let (launch, plan) = custom_launch(root.path(), &deployment, &policy, port);
        let effective = executor.resolve(&launch).unwrap();
        assert_eq!(effective.profile.engine, Engine::Custom);
        let input = executor.custom_plan(&effective, &plan).unwrap();
        assert_eq!(input.values.port, port);
        assert!(input.values.model_dir.ends_with("models/toy"));
        assert!(std::path::Path::new(&input.values.model_dir).is_absolute());
        assert_eq!(input.values.served_name, "toy");
        assert_eq!(input.values.context_length, Some(4096));
        assert_eq!(
            input.values.api_key, None,
            "the key is the adapter's to give"
        );
        assert!(matches!(
            executor.prepare(&effective, &plan, "toy", None),
            Ok(PreparedLaunch::Custom(..))
        ));
        let args = keystone_domain::group::GroupMemberArgs {
            tensor_parallel: 2,
            pipeline_parallel: 1,
            nnodes: 2,
            node_rank: 1,
            head_address: std::net::Ipv4Addr::LOCALHOST.into(),
            rendezvous_port: 29500,
            own_address: std::net::Ipv4Addr::LOCALHOST.into(),
            worker_port: None,
            own_interface: None,
        };
        assert!(executor
            .prepare(&effective, &plan, "toy", Some(args))
            .is_err());
        let keys = NativeCredentials {
            gate: [1; 32],
            inference: [2; 32],
            admin: [3; 32],
        };
        assert!(executor
            .probe_adapter(&effective, &plan, &keys, "toy")
            .is_ok());
        // ADR 0031 §7: the launch's own inference key, for a manifest that
        // places `{api_key}` only.
        let custom = effective.profile.custom.as_ref().unwrap();
        assert_eq!(
            custom::custom_key(custom, Some(&keys)),
            Some(hex::encode([2u8; 32]))
        );
        let unkeyed = keystone_config::custom::CustomProfile::new(
            keystone_config::custom::CustomManifest::parse(CUSTOM_NO_IDLE).unwrap(),
        );
        assert_eq!(custom::custom_key(&unkeyed, Some(&keys)), None);
    }

    // T50 (SPEC §§6.1, 13.2; ADR 0041 §4; ADR 0031 §§5, 7): a restarted
    // host reopens its gate only after an all-false readiness Probe re-proves
    // the retained launch with its own key, health path and declared fields.
    // A malformed answer or mismatched owner stays closed without releasing
    // the claim; neither a replay nor HTTP liveness grants readiness.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_host_reproves_retained_custom_extraction_before_opening_its_gate() {
        use keystone_adapters::extraction_probe;
        use keystone_config::extractions::FieldType;
        use keystone_domain::completion::Milestone;
        use keystone_testkit::FakeEngine;
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = directory();
        let identity_dir = directory();
        let (executor, mut deployment, policy) = custom_fixture(
            root.path(),
            identity_dir.path(),
            "kind: custom_engine\nschema_version: 1\napi: extractions\n\
             field_types: [number]\nhealth: /health\n\
             args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n\
             env: {SERVE_AUTH: \"{api_key}\"}\n",
        );
        deployment["api"] = "extractions".into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (launch, _) = custom_launch(root.path(), &deployment, &policy, port);
        let scope = executor.scope(&launch).unwrap();
        executor
            .identities
            .provision(&scope, launch.identity.payload_digest, [7; 32])
            .unwrap();
        let keys = executor
            .identities
            .load(&scope, launch.identity.payload_digest)
            .unwrap();
        let authorization = format!("Bearer {}", hex::encode(keys.inference));
        let answer = serde_json::json!({"answers": {"amount_paid": {
            "type": "number", "value": 649, "guess": 649,
            "p_null": 0.01, "confidence": 0.99
        }}});
        let engine =
            Arc::new(FakeEngine::new().with_extractions(vec![FieldType::Number], answer.clone()));
        let healthy = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend = engine.clone();
        let health = healthy.clone();
        let requests = seen.clone();
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                let engine = backend.clone();
                let healthy = health.clone();
                let authorized = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .is_some_and(|header| header == authorization.as_str());
                requests.lock().unwrap().push(uri.path().to_owned());
                async move {
                    use axum::http::StatusCode;
                    let (status, body) = if !authorized {
                        (StatusCode::UNAUTHORIZED, serde_json::json!({}))
                    } else if method == axum::http::Method::GET && uri.path() == "/health" {
                        let status = if healthy.load(Ordering::SeqCst) {
                            StatusCode::OK
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        };
                        (status, serde_json::json!({}))
                    } else if method == axum::http::Method::POST && uri.path() == "/v1/systemone" {
                        let body = serde_json::from_slice(&body).unwrap();
                        assert_eq!(
                            body,
                            extraction_probe::request(
                                "toy",
                                &[FieldType::Number],
                                &keystone_config::extractions::InputKind::ALL
                            )
                        );
                        (StatusCode::OK, engine.extraction_response(&body).unwrap())
                    } else {
                        (StatusCode::NOT_FOUND, serde_json::json!({}))
                    };
                    (status, axum::Json(body))
                }
            },
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // The startup evidence and exact process identity survive the host,
        // while its in-memory ingress and readiness authority do not.
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let now = keystone_protocol::now_unix_ms();
        let Acceptance::Fresh(ticket) = executor
            .journal
            .accept(session, &launch, now, &Sleeper)
            .unwrap()
        else {
            panic!("a fresh launch");
        };
        executor.record_launch_profile(session, &launch).unwrap();
        executor.journal.execute(ticket, now, &Sleeper).unwrap();
        let processes: Vec<_> = executor
            .journal
            .inspect_owned("launch")
            .unwrap()
            .into_iter()
            .map(|(identity, _)| identity)
            .collect();
        let _kill = KillOnDrop(processes[0].pid);
        let mut ready = probed(&processes[0]);
        ready.identities = processes.clone();
        ready.observed_at_ms = keystone_protocol::now_unix_ms();
        ready.facts = vec![
            Milestone::AllocationsRestored,
            Milestone::WeightsUsable,
            Milestone::CacheValid,
            Milestone::ModelUsable,
        ];
        ready.extraction_probe = Some(
            extraction_probe::evidence(
                &extraction_probe::well_formed(&answer, &[FieldType::Number]).unwrap(),
            )
            .unwrap(),
        );
        executor
            .journal
            .record_launch_ready(session, "launch", &ready)
            .unwrap();
        let startup = executor
            .journal
            .execution_result("launch", keystone_protocol::now_unix_ms())
            .unwrap()
            .probe_extraction
            .expect("the startup answer is persisted with native readiness");
        let mut conflicting = launch.clone();
        conflicting.identity.profile_fingerprint = "another-approved-build".into();
        conflicting.identity.payload_digest = conflicting.canonical_digest();
        assert!(executor.journal.launch_profile(&conflicting).is_err());
        executor.register_retained(&launch).unwrap();
        executor
            .publish_ready(session, "launch", "launch", &scope)
            .unwrap();
        // ADR 0018 §3: publishing an unrelated profile keeps this launch's
        // approved document as the previous set only until the host restarts.
        let approved = executor.profiles.accepted();
        let mut changed = approved.config.document.clone();
        changed["runtime_profiles"]["unrelated"] = changed["runtime_profiles"]["local"].clone();
        let mut inventory = approved.inventory.clone();
        inventory.policy_fingerprint =
            keystone_config::remote_resources::policy_fingerprint(&changed);
        executor
            .profiles
            .stage(
                "unrelated-profile",
                crate::profiles::ProfileSet::new(
                    HostConfig::parse(&changed.to_string()).unwrap(),
                    inventory,
                ),
            )
            .unwrap();
        assert!(executor.profiles.settle("unrelated-profile", true));
        assert!(executor.resolve_retained(&launch).is_ok());
        let config = executor.profiles.accepted().config.document.to_string();
        executor.disconnected(session);
        executor.journal.disconnect(session).unwrap();
        drop(executor);

        let restarted = NativeHostExecution::new(
            HostJournal::open(root.path(), "controller", "host").unwrap(),
            Ingress::new().unwrap(),
            IngressIdentities::new(
                crate::identity_storage::IdentityDirectory::open(identity_dir.path()).unwrap(),
            ),
            HostConfig::parse(&config).unwrap(),
            "host".into(),
            "controller".into(),
            root.path().join("runtime"),
            root.path().join("logs"),
            Default::default(),
        );
        let fresh_session = restarted.journal.connect().unwrap();
        assert_ne!(session, fresh_session);
        restarted.connected(fresh_session).unwrap();
        assert_eq!(
            restarted
                .journal
                .execution_result("launch", keystone_protocol::now_unix_ms())
                .unwrap()
                .probe_extraction,
            Some(startup),
            "reopening the journal retains the same startup answer"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ingress_address = listener.local_addr().unwrap();
        let ingress = restarted.ingress.clone();
        let ingress_server =
            tokio::spawn(async move { axum::serve(listener, ingress.router()).await.unwrap() });
        let client = reqwest::Client::new();
        let request = || {
            client
                .post(format!("http://{ingress_address}/v1/systemone"))
                .bearer_auth(hex::encode([7; 32]))
                .json(&extraction_probe::request(
                    "toy",
                    &[FieldType::Number],
                    &keystone_config::extractions::InputKind::ALL,
                ))
        };
        let replay = restarted
            .execute(fresh_session, launch.clone())
            .await
            .unwrap();
        assert!(!replay.model_usable);
        assert!(replay.probe_extraction.is_none());
        keystone_protocol::execution::validate_result(&launch, &replay).unwrap();
        assert_eq!(
            request().send().await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        let probe = |id: &str| {
            let mut command = MemberCommand {
                identity: checkpoint_identity(id, "ready"),
                action: MemberAction::Probe {
                    owned_handle: "launch".into(),
                    max_tokens: None,
                    decision: false,
                    embedding: false,
                    extraction: false,
                },
            };
            command.identity.deadline_ms = keystone_protocol::now_unix_ms() + 90_000;
            command.identity.profile_fingerprint = launch.identity.profile_fingerprint.clone();
            command.identity.payload_digest = command.canonical_digest();
            command
        };
        engine.set_extraction(vec![FieldType::Number], serde_json::json!({"answers": {}}));
        let failed = restarted
            .execute(fresh_session, probe("malformed"))
            .await
            .unwrap();
        assert!(!failed.model_usable && failed.claim_retained);
        assert_eq!(
            request().send().await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert_eq!(
            engine.extraction_requests(),
            1,
            "reproof must retain the launch's approved profile across restart"
        );
        engine.set_extraction(vec![FieldType::Number], answer);
        healthy.store(false, Ordering::SeqCst);
        let failed = restarted
            .execute(fresh_session, probe("unhealthy"))
            .await
            .unwrap();
        assert!(!failed.model_usable && failed.claim_retained);
        assert_eq!(
            engine.extraction_requests(),
            1,
            "health precedes extraction"
        );
        healthy.store(true, Ordering::SeqCst);
        let mut wrong_owner = probe("wrong-owner");
        wrong_owner.identity.profile_fingerprint = "another-profile".into();
        wrong_owner.identity.payload_digest = wrong_owner.canonical_digest();
        let failed = restarted.execute(fresh_session, wrong_owner).await.unwrap();
        assert!(!failed.model_usable && failed.claim_retained);
        assert_eq!(engine.extraction_requests(), 1, "ownership precedes HTTP");
        let command = probe("reprove");
        let result = tokio::time::timeout(
            Duration::from_secs(90),
            restarted.execute(fresh_session, command.clone()),
        )
        .await
        .expect("a retained extraction is re-proven within the normal readiness bound")
        .unwrap();
        assert!(result.model_usable && result.claim_retained);
        keystone_protocol::execution::validate_result(&command, &result).unwrap();
        assert_eq!(result.binding_id, scope.binding_id);
        assert_eq!(result.incarnation, scope.incarnation);
        assert!(
            restarted
                .journal
                .execution_result("reprove", keystone_protocol::now_unix_ms())
                .unwrap()
                .model_usable
        );
        assert_eq!(engine.extraction_requests(), 2);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "/health",
                "/v1/systemone",
                "/health",
                "/health",
                "/v1/systemone"
            ]
        );
        assert_eq!(
            request().send().await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(engine.chat_requests(), 0);
        assert_eq!(engine.decision_requests(), 0);
        assert_eq!(
            restarted.journal.inspect_owned("launch").unwrap(),
            processes
                .into_iter()
                .map(|identity| (identity, Presence::Alive))
                .collect::<Vec<_>>()
        );
        restarted.disconnected(fresh_session);
        assert_eq!(
            request().send().await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert!(
            restarted
                .journal
                .execution_result("launch", keystone_protocol::now_unix_ms())
                .unwrap()
                .claim_retained
        );
        restarted.journal.disconnect(fresh_session).unwrap();
        // A durable document is not a policy bypass: a changed active key,
        // a changed host safety setting, or removal of this profile refuses
        // reproof before HTTP while preserving the launch's charge.
        let published = restarted.profiles.accepted();
        let mut changed_key = published.config.document.clone();
        changed_key["runtime_profiles"]["local"]["security"]["credential_ref"] =
            "secret://changed-engine-key".into();
        let mut changed_host = published.config.document.clone();
        changed_host["resource_policy"]["max_parked"] = 3.into();
        let mut removed = published.config.document.clone();
        removed["runtime_profiles"]
            .as_object_mut()
            .unwrap()
            .remove("local");
        let extraction_requests = engine.extraction_requests();
        for (id, document) in [
            ("changed-active-key", changed_key),
            ("changed-host-policy", changed_host),
            ("removed-active-profile", removed),
        ] {
            let mut inventory = published.inventory.clone();
            inventory.policy_fingerprint =
                keystone_config::remote_resources::policy_fingerprint(&document);
            restarted
                .profiles
                .stage(
                    id,
                    crate::profiles::ProfileSet::new(
                        HostConfig::parse(&document.to_string()).unwrap(),
                        inventory,
                    ),
                )
                .unwrap();
            assert!(restarted.profiles.settle(id, true));
            assert!(
                restarted.resolve(&launch).is_err(),
                "no new launch from a snapshot"
            );
            let session = restarted.journal.connect().unwrap();
            restarted.connected(session).unwrap();
            let denied = restarted.execute(session, probe(id)).await.unwrap();
            assert!(!denied.model_usable && denied.claim_retained, "{id}");
            assert_eq!(engine.extraction_requests(), extraction_requests, "{id}");
            assert_eq!(
                request().send().await.unwrap().status(),
                reqwest::StatusCode::FORBIDDEN,
                "{id}"
            );
            restarted.disconnected(session);
            restarted.journal.disconnect(session).unwrap();
        }
        ingress_server.abort();
        server.abort();
    }

    // T50: a valid answer may retain unknown members, but the host must not
    // turn more than 256 KiB of extraction evidence into a protocol result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn extraction_evidence_over_the_protocol_bound_is_refused() {
        use keystone_domain::completion::Milestone;
        let answer = Arc::new(std::sync::Mutex::new(serde_json::json!({
            "answers": {"amount_paid": {
                "type": "number", "value": 649, "guess": 649,
                "p_null": 0.01, "confidence": 0.99
            }}
        })));
        let reply = answer.clone();
        let app = axum::Router::new().route(
            "/v1/systemone",
            axum::routing::post(move || {
                let body = reply.lock().unwrap().clone();
                async move { axum::Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = directory();
        let identity_dir = directory();
        let (executor, mut deployment, policy) = custom_fixture(
            root.path(),
            identity_dir.path(),
            "kind: custom_engine\nschema_version: 1\napi: extractions\n\
             field_types: [number]\n\
             args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n",
        );
        deployment["api"] = "extractions".into();
        let (launch, _) = custom_launch(root.path(), &deployment, &policy, port);
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let now = keystone_protocol::now_unix_ms();
        let Acceptance::Fresh(ticket) = executor
            .journal
            .accept(session, &launch, now, &Sleeper)
            .unwrap()
        else {
            panic!("a fresh launch");
        };
        executor.journal.execute(ticket, now, &Sleeper).unwrap();
        let processes: Vec<_> = executor
            .journal
            .inspect_owned("launch")
            .unwrap()
            .into_iter()
            .map(|(identity, _)| identity)
            .collect();
        let _kill = KillOnDrop(processes[0].pid);
        let mut ready = probed(&processes[0]);
        ready.identities = processes;
        ready.facts = vec![
            Milestone::AllocationsRestored,
            Milestone::WeightsUsable,
            Milestone::CacheValid,
            Milestone::ModelUsable,
        ];
        executor
            .journal
            .record_launch_ready(session, "launch", &ready)
            .unwrap();
        executor
            .identities
            .provision(
                &executor.scope(&launch).unwrap(),
                launch.identity.payload_digest,
                [7; 32],
            )
            .unwrap();
        let mut probe = MemberCommand {
            identity: checkpoint_identity("extraction-probe", "ready"),
            action: MemberAction::Probe {
                owned_handle: "launch".into(),
                max_tokens: None,
                decision: false,
                embedding: false,
                extraction: true,
            },
        };
        probe.identity.profile_fingerprint = launch.identity.profile_fingerprint.clone();
        probe.identity.payload_digest = probe.canonical_digest();
        let small = executor.extract(&probe, "launch").await.unwrap();
        assert!(
            small.answers_json.len() < keystone_protocol::execution::EXTRACTION_PROBE_MAX_BYTES
        );
        answer.lock().unwrap()["answers"]["amount_paid"]["extra"] =
            serde_json::json!("x".repeat(keystone_protocol::execution::EXTRACTION_PROBE_MAX_BYTES));
        assert!(matches!(
            executor.extract(&probe, "launch").await,
            Err(SessionError)
        ));
        server.abort();
    }

    async fn gauge_stub(running: u64) -> u16 {
        let app = axum::Router::new().route(
            "/metrics",
            axum::routing::get(move || async move { format!("requests_running {running}\n") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    // T44 (ADR 0031 §6): before Terminate the host reads a custom engine's
    // idle signal: idle is signalled at once, busy at the bound is not;
    // without an idle signal the stop proceeds on Keystone's own drain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_reads_a_custom_engine_idle_signal() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            custom_fixture(root.path(), identity_dir.path(), CUSTOM_IDLE);
        let (idle, _) = custom_launch(root.path(), &deployment, &policy, gauge_stub(0).await);
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(&idle, keystone_protocol::now_unix_ms() + 10_000)
                .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let (busy, _) = custom_launch(root.path(), &deployment, &policy, gauge_stub(1).await);
        assert!(
            !executor
                .idle_before_terminate(&busy, keystone_protocol::now_unix_ms() + 1_200)
                .await
        );
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            custom_fixture(root.path(), identity_dir.path(), CUSTOM_NO_IDLE);
        let (busy, _) = custom_launch(root.path(), &deployment, &policy, gauge_stub(1).await);
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(&busy, keystone_protocol::now_unix_ms() + 10_000)
                .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    const CUSTOM_NEXT: &str = "kind: custom_engine\nschema_version: 1\napi: chat\n\
        args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n\
        idle: {url: /next-idle, gauges: [next_running]}\n";

    /// A custom engine whose approved idle signal (`/metrics`) reads busy and
    /// whose republished one (`/next-idle`) would read idle. It records the
    /// path of every request.
    async fn republished_stub() -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let captured = seen.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let seen = captured.clone();
            async move {
                seen.lock().unwrap().push(uri.path().to_owned());
                match uri.path() {
                    "/next-idle" => "next_running 0\n",
                    _ => "requests_running 1\n",
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, seen)
    }

    /// Whether each sample of one load tick of `ingress` carries engine
    /// figures (the only figures that can read quiescent).
    async fn engine_figures(ingress: &Arc<crate::ingress::Ingress>) -> Vec<bool> {
        let reporter = crate::load::LoadReporter::new(ingress.clone(), "host".into()).unwrap();
        reporter
            .reports()
            .await
            .into_iter()
            .flat_map(|r| {
                keystone_protocol::reports::LoadReport::try_from(r)
                    .unwrap()
                    .samples
            })
            .map(|sample| sample.engine.is_some())
            .collect()
    }

    // T44 T17 (ADR 0031 §6; AGENTS.md: uncertainty must retain accounting): a
    // profile removed and re-added under the same name with another idle
    // signal takes two publications, after which the running launch's own
    // document is no longer held. The launch is never sampled with the new
    // manifest: an ingress entry keeps the signal frozen with its launch; one
    // bound without it reads nothing and carries no engine figures, so its
    // cancelling requests are never settled on a sample (only at the
    // verified stop); and the stop gate waits its bound instead of skipping.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_republished_profile_never_supplies_a_running_launch_idle_signal() {
        use crate::ingress::{EngineAccess, Ingress, IngressScope};
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            custom_fixture(root.path(), identity_dir.path(), CUSTOM_IDLE);
        let (port, seen) = republished_stub().await;
        let (launch, plan) = custom_launch(root.path(), &deployment, &policy, port);
        let approved = EngineAccess::custom(&keystone_config::custom::CustomProfile::new(
            keystone_config::custom::CustomManifest::parse(CUSTOM_IDLE).unwrap(),
        ));
        assert_eq!(executor.retained_access(&launch), approved);
        let scope = |deployment: &str| IngressScope {
            host_id: "host".into(),
            deployment_id: deployment.into(),
            binding_id: "binding".into(),
            incarnation: "incarnation".into(),
            member_id: "head".into(),
            generation: 1,
            revision: 1,
            instance_index: 0,
        };
        let target: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let handle = launch.identity.command_id.clone();
        // The launch path binds the access it was approved with.
        let bound = Ingress::new().unwrap();
        bound
            .register(scope("bound"), target, "toy".into(), [1; 32], [2; 32])
            .unwrap();
        bound
            .bind_handle(&scope("bound"), &handle, executor.retained_access(&launch))
            .unwrap();
        bound.open(&scope("bound")).unwrap();
        // Removed, then added again with another idle signal: two publications.
        let next = keystone_config::custom::CustomProfile::new(
            keystone_config::custom::CustomManifest::parse(CUSTOM_NEXT).unwrap(),
        );
        let republish = |request: &str, fingerprint: &str| {
            let accepted = executor.profiles.accepted();
            let mut document = accepted.config.document.clone();
            document["runtime_profiles"]["local"]["custom"] = serde_json::to_value(&next).unwrap();
            let config = HostConfig::parse(&document.to_string()).unwrap();
            let mut inventory = accepted.inventory.clone();
            inventory.policy_fingerprint = fingerprint.into();
            executor
                .profiles
                .stage(request, crate::profiles::ProfileSet::new(config, inventory))
                .unwrap();
            assert!(executor.profiles.settle(request, true));
        };
        republish("r1", "republished-1");
        // The previous document is still held: still the approved manifest.
        assert_eq!(executor.retained_access(&launch), approved);
        republish("r2", "republished-2");
        assert!(executor.frozen_engine(&launch, &plan).is_none());
        assert_eq!(executor.retained_access(&launch), EngineAccess::unknown());
        // A later registration of the same launch (`register_retained`) keeps
        // the access bound with it, so it is still read by its own signal:
        // `/metrics` reads busy, never the new `/next-idle`.
        bound
            .bind_handle(&scope("bound"), &handle, executor.retained_access(&launch))
            .unwrap();
        assert_eq!(engine_figures(&bound).await, [false]);
        assert_eq!(*seen.lock().unwrap(), ["/metrics"]);
        // A launch first bound now (a restarted host) is unknown: nothing is
        // read and no engine figures are published, so it never reads idle.
        let unknown = Ingress::new().unwrap();
        unknown
            .register(scope("unknown"), target, "toy".into(), [3; 32], [4; 32])
            .unwrap();
        unknown
            .bind_handle(
                &scope("unknown"),
                &handle,
                executor.retained_access(&launch),
            )
            .unwrap();
        unknown.open(&scope("unknown")).unwrap();
        let targets = unknown.load_targets().unwrap();
        assert_eq!(targets[0].signal, crate::load::LaunchSignal::Unknown);
        assert!(
            targets[0].native.is_none(),
            "no manifest shows it takes the key"
        );
        assert_eq!(engine_figures(&unknown).await, [false]);
        assert_eq!(*seen.lock().unwrap(), ["/metrics"]);
        // The stop gate does not skip its wait as it would for a manifest
        // without an idle signal: it waits the bound, then proceeds, having
        // read nothing.
        let started = std::time::Instant::now();
        assert!(
            executor
                .idle_before_terminate(
                    &launch,
                    keystone_protocol::now_unix_ms() + idle_gate::IDLE_MARGIN_MS + 1_500
                )
                .await
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(1_300));
        assert_eq!(*seen.lock().unwrap(), ["/metrics"]);
    }

    /// A prepared host's runtime directory for SGLang: the agent user's
    /// modules, not writable by group or other.
    fn sglang_runtime(root: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        for module in crate::runtime_integrity::SGLANG_RUNTIME_FILES {
            let path = runtime.join(module);
            std::fs::write(&path, "# module\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    /// ADR 0008 (owner decision 2026-09-23): a launch that finds its
    /// installation no longer measuring to the fingerprint registered at agent
    /// start flags the drift in the host's published status; the default
    /// `warn` policy launches on (here it reaches the next gate, the fixture's
    /// unrecorded checkpoint), and `installation_drift: refuse` refuses it
    /// before any effect with the closed reason `installation_drift`.
    // T21 T22
    #[test]
    fn installation_drift_is_flagged_and_refused_only_by_host_policy() {
        for (policy_value, expected) in [
            (None, "checkpoint_mismatch"),
            (Some("warn"), "checkpoint_mismatch"),
            (Some("refuse"), "installation_drift"),
        ] {
            let root = directory();
            let identity_dir = directory();
            let (executor, deployment, _) =
                sglang_fixture(root.path(), identity_dir.path(), "restart_only");
            sglang_runtime(root.path());
            let accepted = executor.profiles.accepted();
            let mut document = accepted.config.document.clone();
            if let Some(value) = policy_value {
                document["runtime_profiles"]["local"]["security"]["installation_drift"] =
                    value.into();
            }
            let config = HostConfig::parse(&document.to_string()).unwrap();
            let policy = keystone_config::remote_resources::policy_fingerprint(&config.document);
            // Registered at agent start with a digest this installation no
            // longer measures to (the fixture's has no package tree at all).
            let mut inventory = accepted.inventory.clone();
            inventory.policy_fingerprint = policy.clone();
            inventory.profiles = vec![pb::RuntimeProfileStatus {
                name: "local".into(),
                installation_version: "0.5.20".into(),
                installation_digest: format!("sha256:{}", "a".repeat(64)),
                installation_state: "measured".into(),
                ..Default::default()
            }];
            executor
                .profiles
                .replace(crate::profiles::ProfileSet::new(config, inventory));
            let (mut launch, _) = launch_with(&deployment, &policy, "");
            launch.identity.payload_digest = launch.canonical_digest();
            let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
                panic!("a launch");
            };
            assert_eq!(
                executor.admit_launch(&launch, &plan, GpuReading::Now),
                Err(LaunchVerdict::Refused(expected)),
                "{policy_value:?}"
            );
            let accepted = executor.profiles.accepted();
            let mut profiles = accepted.inventory.profiles.clone();
            accepted.installations.overlay(&mut profiles);
            assert_eq!(profiles[0].installation_state, "drifted");
            assert_eq!(
                profiles[0].installation_observed_digest,
                crate::installation::UNMEASURED
            );
        }
    }

    /// T21 T34 — ADR 0017 / #235: editable SGLang is refused only toward a
    /// server advertising the code. No SessionReady and every 0.1.x server
    /// keep the import-failure path; a reconnect replaces the capability list.
    #[test]
    fn an_editable_sglang_is_refused_only_toward_a_server_that_takes_the_code() {
        use keystone_protocol::capabilities;
        for (server, expected) in [
            (None, "checkpoint_mismatch"),
            (
                Some(vec![
                    capabilities::LIVE_PROFILE_UPDATE.to_owned(),
                    capabilities::LMCACHE.to_owned(),
                ]),
                "checkpoint_mismatch",
            ),
            (
                Some(capabilities::server_capabilities()),
                crate::installation::EDITABLE_REFUSAL,
            ),
        ] {
            for policy in ["warn", "refuse"] {
                let root = directory();
                let identity_dir = directory();
                let venv = root.path().join("opt/sglang");
                let site = venv.join("lib/python3.12/site-packages");
                std::fs::create_dir_all(site.join("sglang-0.5.22.dist-info")).unwrap();
                std::fs::write(
                site.join("__editable__.sglang-0.5.22.pth"),
                "import __editable___sglang_0_5_22_finder; __editable___sglang_0_5_22_finder.install()\n",
            )
            .unwrap();
                std::fs::create_dir_all(venv.join("bin")).unwrap();
                std::fs::write(venv.join("bin/python3"), "").unwrap();
                let executable = venv.join("bin/python3");
                assert_eq!(
                    crate::installation::unsupported_installation(Engine::Sglang, &executable),
                    Some(crate::installation::EDITABLE_REFUSAL)
                );
                let (executor, deployment, policy_fingerprint) = sglang_fixture_with(
                    root.path(),
                    identity_dir.path(),
                    "restart_only",
                    |document| {
                        let profile = &mut document["runtime_profiles"]["local"];
                        profile["executable"] = executable.to_string_lossy().into_owned().into();
                        profile["security"]["installation_drift"] = policy.into();
                    },
                );
                sglang_runtime(root.path());
                if let Some(server) = &server {
                    executor.server_ready(server);
                }
                let (mut launch, _) = launch_with(&deployment, &policy_fingerprint, "");
                launch.identity.payload_digest = launch.canonical_digest();
                let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
                    panic!("a launch");
                };
                let verdict = executor.admit_launch(&launch, &plan, GpuReading::Now);
                assert_eq!(verdict, Err(LaunchVerdict::Refused(expected)), "{policy}");
                if let Err(LaunchVerdict::Refused(reason)) = verdict {
                    assert!(keystone_protocol::execution::is_policy_refusal(reason));
                }
                executor.server_ready(&[]);
                assert_eq!(
                    executor.admit_launch(&launch, &plan, GpuReading::Now),
                    Err(LaunchVerdict::Refused("checkpoint_mismatch")),
                    "a newer session's capabilities never leak into an older one"
                );
            }
        }
    }

    // T52 T34 / ADR 0014 A25, ADR 0017: an older server receives a terminal
    // baseline refusal, not an unknown code that would poison its session.
    #[tokio::test]
    async fn fixed_share_changed_total_refusal_is_closed_toward_older_servers() {
        let root = directory();
        let identity = directory();
        let (executor, deployment, fingerprint) =
            sglang_fixture_with(root.path(), identity.path(), "restart_only", |_| {});
        let (launch, _) = launch_with(&deployment, &fingerprint, "");
        for (server, expected) in [
            (
                keystone_protocol::capabilities::server_capabilities(),
                "fixed_share_memory_total_changed",
            ),
            (Vec::new(), "unauthorized"),
        ] {
            executor.server_ready(&server);
            let result = executor
                .refused(&launch, Some("fixed_share_memory_total_changed".into()))
                .await
                .unwrap();
            assert_eq!(result.refused, expected);
            assert_eq!(result.state, "completed");
            keystone_protocol::execution::validate_result(&launch, &result).unwrap();
        }
    }

    /// A launch-time probe report with `deep_park` missing, as a build without
    /// the memory saver hooks answers (`runtime/engine_capabilities.py`).
    fn without_saver_hooks() -> crate::installation::CapabilityReport {
        crate::installation::CapabilityReport {
            missing: [
                ("core", vec![]),
                ("deep_park", vec!["torch_memory_saver".to_owned()]),
                ("metrics", vec![]),
                ("observation", vec!["TorchMemorySaver".to_owned()]),
            ]
            .into_iter()
            .map(|(name, labels)| (name.to_owned(), labels))
            .collect(),
        }
    }

    /// ADR 0008 (owner decision 2026-09-23): a build the launch-time probe
    /// found without the memory saver hooks refuses a `deep` launch with the
    /// typed reason `capability_missing:deep_park` before any effect, and a
    /// Park of a `deep` launch with the same reason, `unchanged`. The same
    /// build admits a `restart_only` launch past the capability gate (it then
    /// stops at the fixture's unrecorded checkpoint, the next gate).
    // T21 T22
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_without_saver_hooks_refuses_deep_and_park_but_not_restart_only() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            sglang_fixture(root.path(), identity_dir.path(), "deep");
        sglang_runtime(root.path());
        let (mut owner, _) = launch_with(&deployment, &policy, "");
        owner.identity.payload_digest = owner.canonical_digest();
        let MemberAction::LaunchSingle(plan) = owner.action.clone() else {
            panic!("a launch");
        };
        // The fixture's installation has no package tree: unmeasured, keyed "".
        executor
            .profiles
            .accepted()
            .installations
            .record_capabilities(&plan.profile_name, "", without_saver_hooks());
        assert_eq!(
            executor.admit_launch(&owner, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("capability_missing:deep_park"))
        );

        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        executor
            .journal
            .accept(session, &owner, keystone_protocol::now_unix_ms(), &Admit)
            .unwrap();
        let mut park = MemberCommand {
            identity: checkpoint_identity("park", "ready"),
            action: MemberAction::Park {
                owned_handle: "launch".into(),
            },
        };
        park.identity.payload_digest = park.canonical_digest();
        let refused = executor.execute(session, park.clone()).await.unwrap();
        keystone_protocol::execution::validate_result(&park, &refused).unwrap();
        assert_eq!(refused.state, "completed");
        assert_eq!(refused.refused, "capability_missing:deep_park");
        assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
        assert_eq!(
            executor.journal.history(0, 100).unwrap().len(),
            1,
            "the park is not journaled"
        );

        let root = directory();
        let identity_dir = directory();
        let (restart, deployment, policy) =
            sglang_fixture(root.path(), identity_dir.path(), "restart_only");
        sglang_runtime(root.path());
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        restart
            .profiles
            .accepted()
            .installations
            .record_capabilities(&plan.profile_name, "", without_saver_hooks());
        assert_eq!(
            restart.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );
    }

    /// ADR 0010 decision 5: `host_backed` resolves only where host and device
    /// memory are distinct.
    fn distinct_memory(document: &mut serde_json::Value) {
        document["resource_policy"]["domains"]["unified"]["memory"] = "distinct".into();
    }

    /// ADR 0008 (review decision, discrete GPU design §5): the launch-time
    /// capability gate covers both parking tiers. A `host_backed` launch parks
    /// with SGLang's memory saver and weights CPU backup, or vLLM's sleep mode,
    /// which the probe's `deep_park` capability covers; a build the probe found
    /// without it refuses the launch before any effect with the typed reason
    /// `capability_missing:deep_park` (its hint names `restart_only`). With
    /// the capability available the launch passes the gate and stops at the
    /// fixture's unrecorded checkpoint, the next gate.
    // T21 T22
    #[test]
    fn a_build_without_the_park_capability_refuses_a_host_backed_launch() {
        let report =
            |names: &[&str], missing: &str, label: &str| crate::installation::CapabilityReport {
                missing: names
                    .iter()
                    .map(|name| {
                        let labels = if *name == missing {
                            vec![label.to_owned()]
                        } else {
                            vec![]
                        };
                        ((*name).to_owned(), labels)
                    })
                    .collect(),
            };
        let sglang = ["core", "deep_park", "metrics", "observation"];
        let vllm = ["core", "deep_park", "metrics"];

        // SGLang: without the memory saver hooks, then with them.
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = sglang_fixture_with(
            root.path(),
            identity_dir.path(),
            "host_backed",
            distinct_memory,
        );
        sglang_runtime(root.path());
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        assert_eq!(
            executor.resolve(&launch).unwrap().residency,
            keystone_config::effective::Residency::HostBacked
        );
        let installations = executor.profiles.accepted().installations.clone();
        installations.record_capabilities(&plan.profile_name, "", without_saver_hooks());
        assert_eq!(
            executor.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("capability_missing:deep_park"))
        );
        installations.record_capabilities(&plan.profile_name, "", report(&sglang, "", ""));
        assert_eq!(
            executor.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );

        // vLLM: without sleep mode, then with it.
        let root = directory();
        let identity_dir = directory();
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), distinct_memory);
        deployment["residency"] = "host_backed".into();
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        assert_eq!(
            executor.resolve(&launch).unwrap().residency,
            keystone_config::effective::Residency::HostBacked
        );
        let installations = executor.profiles.accepted().installations.clone();
        installations.record_capabilities(
            &plan.profile_name,
            "",
            report(&vllm, "deep_park", "destination:enable_sleep_mode"),
        );
        assert_eq!(
            executor.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("capability_missing:deep_park"))
        );
        installations.record_capabilities(&plan.profile_name, "", report(&vllm, "", ""));
        assert_eq!(
            executor.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );
    }

    /// SPEC §§6.2, 9.1 / ADR 0010: a residency tier the engine cannot honor
    /// fails closed. SGLang 0.5.20 cannot reload modelopt (NVFP4) weights from
    /// disk, which every deep wake does, so a `deep` SGLang launch declaring a
    /// modelopt quantization is refused `capability_missing:deep_park` before
    /// any effect even with no probe report, and a Park of one already
    /// journaled is refused the same way, `unchanged`. `restart_only` on the
    /// same checkpoint and a `deep` vLLM launch with the same quantization pass
    /// the gate (they stop at the fixture's unrecorded checkpoint).
    // T22 T21
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sglang_modelopt_quantization_refuses_deep_but_not_restart_only_or_vllm() {
        for quantization in ["modelopt_fp4", "modelopt", "MODELOPT_FP8", "nvfp4"] {
            let root = directory();
            let identity_dir = directory();
            let (executor, mut deployment, policy) =
                sglang_fixture(root.path(), identity_dir.path(), "deep");
            sglang_runtime(root.path());
            deployment["engine_config"]["quantization"] = quantization.into();
            let (mut owner, _) = launch_with(&deployment, &policy, "");
            owner.identity.payload_digest = owner.canonical_digest();
            let MemberAction::LaunchSingle(plan) = owner.action.clone() else {
                panic!("a launch");
            };
            assert_eq!(
                executor.admit_launch(&owner, &plan, GpuReading::Now),
                Err(LaunchVerdict::Refused("capability_missing:deep_park")),
                "{quantization}"
            );

            let session = executor.journal.connect().unwrap();
            executor.connected(session).unwrap();
            executor
                .journal
                .accept(session, &owner, keystone_protocol::now_unix_ms(), &Admit)
                .unwrap();
            let mut park = MemberCommand {
                identity: checkpoint_identity("park", "ready"),
                action: MemberAction::Park {
                    owned_handle: "launch".into(),
                },
            };
            park.identity.payload_digest = park.canonical_digest();
            let refused = executor.execute(session, park.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&park, &refused).unwrap();
            assert_eq!(
                refused.refused, "capability_missing:deep_park",
                "{quantization}"
            );
            assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
        }

        let root = directory();
        let identity_dir = directory();
        let (restart, mut deployment, policy) =
            sglang_fixture(root.path(), identity_dir.path(), "restart_only");
        sglang_runtime(root.path());
        deployment["engine_config"]["quantization"] = "modelopt_fp4".into();
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        assert_eq!(
            restart.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );

        // vLLM behavior is unchanged: the rule is SGLang's.
        let root = directory();
        let identity_dir = directory();
        let (vllm, mut deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        deployment["engine_config"]["quantization"] = "modelopt_fp4".into();
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        assert_eq!(
            vllm.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );
    }

    /// SPEC §§6.2, 9.1 / ADR 0010: a parked gpt-oss cannot be woken on vLLM
    /// 0.30.0 or SGLang 0.5.21 (`DEEP_WAKE_BROKEN_FAMILIES`), so a `deep`
    /// launch of a checkpoint whose `config.json` names the family is refused
    /// `capability_missing:deep_park` on both engines before any effect, and a
    /// Park of one already journaled is refused `unchanged`. `restart_only`
    /// on the same checkpoint passes the gate (it stops at the fixture's
    /// unrecorded checkpoint).
    // T22 T21
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gpt_oss_checkpoint_refuses_deep_on_vllm_and_sglang_but_not_restart_only() {
        const GPT_OSS: &str = r#"{"architectures":["GptOssForCausalLM"],"model_type":"gpt_oss"}"#;
        for engine in ["vllm", "sglang"] {
            let root = directory();
            let identity_dir = directory();
            let (executor, deployment, policy) = if engine == "vllm" {
                checkpoint_fixture(root.path(), identity_dir.path())
            } else {
                let fixture = sglang_fixture(root.path(), identity_dir.path(), "deep");
                sglang_runtime(root.path());
                fixture
            };
            std::fs::write(root.path().join("models/toy/config.json"), GPT_OSS).unwrap();
            assert_eq!(deployment["residency"], "deep");
            let (mut owner, _) = launch_with(&deployment, &policy, "");
            owner.identity.payload_digest = owner.canonical_digest();
            let MemberAction::LaunchSingle(plan) = owner.action.clone() else {
                panic!("a launch");
            };
            assert_eq!(
                executor.admit_launch(&owner, &plan, GpuReading::Now),
                Err(LaunchVerdict::Refused("capability_missing:deep_park")),
                "{engine}"
            );

            let session = executor.journal.connect().unwrap();
            executor.connected(session).unwrap();
            executor
                .journal
                .accept(session, &owner, keystone_protocol::now_unix_ms(), &Admit)
                .unwrap();
            let mut park = MemberCommand {
                identity: checkpoint_identity("park", "ready"),
                action: MemberAction::Park {
                    owned_handle: "launch".into(),
                },
            };
            park.identity.payload_digest = park.canonical_digest();
            let refused = executor.execute(session, park.clone()).await.unwrap();
            keystone_protocol::execution::validate_result(&park, &refused).unwrap();
            assert_eq!(refused.refused, "capability_missing:deep_park", "{engine}");
            assert_eq!(refused.residency.as_ref().unwrap().state, "unchanged");
        }

        let root = directory();
        let identity_dir = directory();
        let (restart, mut deployment, policy) =
            checkpoint_fixture(root.path(), identity_dir.path());
        std::fs::write(root.path().join("models/toy/config.json"), GPT_OSS).unwrap();
        deployment["residency"] = "restart_only".into();
        let (mut launch, _) = launch_with(&deployment, &policy, "");
        launch.identity.payload_digest = launch.canonical_digest();
        let MemberAction::LaunchSingle(plan) = launch.action.clone() else {
            panic!("a launch");
        };
        assert_eq!(
            restart.admit_launch(&launch, &plan, GpuReading::Now),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );
    }

    /// SPEC §§6.4, 13.2: a launch whose recorded processes all exited before
    /// readiness is reported with one bounded line that names the option the
    /// engine refused and never its value or any other engine output; one the
    /// engine said nothing about still says what happened. The line is one the
    /// wire validation accepts.
    // T20 T29
    #[test]
    fn an_exited_launch_reports_a_bounded_summary() {
        let gone = |role: &str, pid| pb::OwnedProcessObservation {
            role: role.into(),
            pid,
            boot_id: "boot-that-never-reaped".into(),
            start_ticks: 7,
            presence: "gone".into(),
            rank: None,
        };
        let result = pb::MemberExecutionResult {
            state: "launched".into(),
            processes: vec![gone("worker-0", 11), gone("api", 10)],
            ..Default::default()
        };
        let engine = "the engine exited before readiness; log tail:\nerror: argument --moe-backend: invalid choice: 'bogus-m53' (choose from 'a')";
        let text = launch_failure(&result, Some(engine));
        assert_eq!(
            text,
            "the engine exited before readiness; it rejected argument --moe-backend"
        );
        assert!(keystone_protocol::execution::is_launch_failure_text(&text));
        assert_eq!(
            launch_failure(&result, None),
            "the engine exited before readiness"
        );
    }

    /// ADR 0031 §7, §10: a custom launch this host stopped for listening off
    /// loopback reports `custom_listener_exposed` with the address and port,
    /// in one line the wire validation accepts, never the exit summary.
    // T44
    #[test]
    fn an_exposed_custom_launch_reports_its_closed_code() {
        let result = pb::MemberExecutionResult {
            state: "launched".into(),
            processes: vec![pb::OwnedProcessObservation {
                role: "api".into(),
                pid: 10,
                boot_id: "boot-that-never-reaped".into(),
                start_ticks: 7,
                presence: "gone".into(),
                rank: None,
            }],
            ..Default::default()
        };
        let engine = "custom_listener_exposed: an owned process listens on 0.0.0.0:8081, not on loopback\nmore";
        let text = launch_failure(&result, Some(engine));
        assert_eq!(
            text,
            "custom_listener_exposed: an owned process listens on 0.0.0.0:8081, not on loopback"
        );
        assert!(keystone_protocol::execution::is_launch_failure_text(&text));
    }

    /// ADR 0035 §§5, 6, 13: a launch on several GPUs this host stopped at
    /// readiness reports its closed code (`engine_listener_exposed` naming
    /// the process, address and port, or `tp_rank_unobserved`) in one line
    /// the wire validation accepts, never the exit summary.
    // T46
    #[test]
    fn a_stopped_launch_on_several_gpus_reports_its_closed_code() {
        let result = pb::MemberExecutionResult {
            state: "launched".into(),
            processes: vec![pb::OwnedProcessObservation {
                role: "api".into(),
                pid: 10,
                boot_id: "boot-that-never-reaped".into(),
                start_ticks: 7,
                presence: "gone".into(),
                rank: None,
            }],
            ..Default::default()
        };
        for engine in [
            "engine_listener_exposed: the rank-1 process 13 listens on address 0.0.0.0 port \
             29500, not on loopback; the engine was stopped",
            "tp_rank_unobserved: no distinct rank process per GPU by the initialize timeout \
             (no owned process holds memory on gpu1 (rank 1))",
        ] {
            let text = launch_failure(&result, Some(engine));
            assert_eq!(text, engine);
            assert!(keystone_protocol::execution::is_launch_failure_text(&text));
        }
    }

    /// ADR 0035 §§4, 11: a vLLM fixture host with two identical discrete
    /// GPUs named `names`, each its own `device` domain beside host RAM, and
    /// the fixture deployment restart-only with a 12 GiB request and no
    /// stated resources (the host and the topology decide). `uuids` publishes
    /// each GPU's physical UUID; without them a `gpuN` GPU is pinned by its
    /// index.
    fn two_gpu_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        names: [&str; 2],
        uuids: bool,
    ) -> (Arc<NativeHostExecution>, serde_json::Value, String) {
        let (executor, mut deployment, policy) =
            checkpoint_fixture_with(root, identity_dir, |document| {
                let mut domains = serde_json::json!({
                    "system": {"memory": "distinct", "managed_limit": "200GiB",
                               "free_reserve": "8GiB", "parked_limit": "64GiB"}
                });
                let mut devices = serde_json::json!({});
                for (n, id) in names.into_iter().enumerate() {
                    domains[id] = serde_json::json!({"memory": "device", "device": id,
                        "managed_limit": "40GiB", "free_reserve": "1GiB", "parked_limit": "4GiB"});
                    devices[id] = serde_json::json!({"domain": id, "sharing": "shared",
                        "product_name": "NVIDIA RTX A6000"});
                    if uuids {
                        devices[id]["physical_gpu_uuid"] =
                            format!("GPU-0000000{n}-0000-0000-0000-000000000000").into();
                    }
                }
                document["resource_policy"]["domains"] = domains;
                document["resource_policy"]["devices"] = devices;
            });
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["residency"] = "restart_only".into();
        deployment["engine_config"] =
            serde_json::json!({"memory": {"request": "12GiB", "kv_cache": "4GiB"}});
        (executor, deployment, policy)
    }

    /// The fixture deployment pinned to `gpus`; on more than one, with the
    /// `topology` that runs it on all of them (ADR 0035 §1).
    fn pinned_to(deployment: &serde_json::Value, gpus: &[&str]) -> serde_json::Value {
        let mut deployment = deployment.clone();
        deployment["devices"] = serde_json::Value::Array(
            gpus.iter()
                .map(|id| serde_json::json!({"id": id, "sharing": "shared"}))
                .collect(),
        );
        if gpus.len() > 1 {
            deployment["topology"] = serde_json::json!({"tensor_parallel": gpus.len()});
        }
        deployment
    }

    /// The digest the fixture checkpoint measures to, so a launch is refused
    /// only for what the test changes (ADR 0014 §7).
    fn recorded_digest(root: &std::path::Path) -> String {
        crate::checkpoint::CheckpointVerifier::in_memory()
            .measure(&root.join("models"), &root.join("models/toy"))
            .unwrap()
            .manifest
            .digest
    }

    /// A single Launch of `deployment` whose plan names `devices` in rank
    /// order (ADR 0035 §§2, 11), its payload digest sealed.
    fn launch_on(
        deployment: &serde_json::Value,
        policy: &str,
        digest: &str,
        devices: &[&str],
    ) -> MemberCommand {
        let (mut command, _) = launch_with(deployment, policy, digest);
        if let MemberAction::LaunchSingle(plan) = &mut command.action {
            plan.devices = devices.iter().map(|id| (*id).to_owned()).collect();
        }
        command.identity.payload_digest = command.canonical_digest();
        command
    }

    /// ADR 0035 §§4, 11: `command` is refused before any effect: this host
    /// does not authorize it, and the real entry answers a terminal
    /// `unauthorized` refusal with nothing journaled, claimed or spawned.
    async fn refused_before_any_effect(
        executor: &Arc<NativeHostExecution>,
        session: u64,
        command: &MemberCommand,
    ) {
        let devices = command
            .action
            .launch_plan()
            .map(|plan| plan.devices.clone());
        assert!(executor.resolve(command).is_err(), "{devices:?}");
        let result = executor.execute(session, command.clone()).await.unwrap();
        keystone_protocol::execution::validate_result(command, &result).unwrap();
        assert_eq!(result.refused, "unauthorized", "{devices:?}");
        assert_eq!(result.state, "completed");
        assert!(!result.claim_retained && !result.model_usable);
        assert!(result.processes.is_empty());
        assert!(executor.journal.history(0, 100).unwrap().is_empty());
        assert!(executor.journal.claimed_launches("").unwrap().is_empty());
    }

    /// ADR 0035 §§4, 11: on a host with two GPUs a single launch runs on
    /// exactly its plan's device list, and that list is the effective
    /// deployment's claims in rank order. The matching list is authorized,
    /// each GPU pinned by its UUID. A list of the wrong length (none or one
    /// GPU for a deployment on two, two for one on one), the right GPUs in the
    /// wrong rank order, and a GPU this host does not publish are refused
    /// before any effect. A plan on one GPU with no list is authorized as
    /// before.
    // T46 T26
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_single_launch_runs_on_exactly_its_resolved_device_list() {
        use keystone_config::effective::CudaNamespace;
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            two_gpu_fixture(root.path(), identity_dir.path(), ["gpu0", "gpu1"], true);
        let digest = recorded_digest(root.path());
        let two = pinned_to(&deployment, &["gpu0", "gpu1"]);
        let one = pinned_to(&deployment, &["gpu0"]);
        let effective = executor
            .resolve(&launch_on(&two, &policy, &digest, &["gpu0", "gpu1"]))
            .unwrap();
        let claims: Vec<&str> = effective
            .selected_devices
            .iter()
            .map(|claim| claim.id.as_str())
            .collect();
        assert_eq!(claims, ["gpu0", "gpu1"]);
        assert_eq!(effective.local_tensor_parallel(), 2);
        assert_eq!(
            effective.cuda_namespaces().ok().flatten(),
            Some(vec![
                CudaNamespace::Uuid("GPU-00000000-0000-0000-0000-000000000000".into()),
                CudaNamespace::Uuid("GPU-00000001-0000-0000-0000-000000000000".into()),
            ])
        );
        // ADR 0035 §11: a launch on one GPU names no list, exactly as before.
        let effective = executor
            .resolve(&launch_on(&one, &policy, &digest, &[]))
            .unwrap();
        assert_eq!(effective.local_tensor_parallel(), 1);
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let refused: [(&serde_json::Value, &[&str]); 6] = [
            // Count: the plan's list is not the N GPUs the host resolved.
            (&two, &[]),
            (&two, &["gpu0"]),
            (&one, &["gpu0", "gpu1"]),
            // Rank order: the right GPUs, rank 0 on the wrong one.
            (&two, &["gpu1", "gpu0"]),
            // A GPU this host's accepted inventory does not publish.
            (&two, &["gpu0", "gpu7"]),
            (&two, &["gpu0", "gpu1", "gpu7"]),
        ];
        for (deployment, devices) in refused {
            let command = launch_on(deployment, &policy, &digest, devices);
            refused_before_any_effect(&executor, session, &command).await;
        }
    }

    /// ADR 0035 §4: GPUs published without UUIDs are pinned by their `gpuN`
    /// indices, every one of them, so the matching list is authorized.
    // T46 T26
    #[test]
    fn a_device_list_without_uuids_is_pinned_by_index() {
        use keystone_config::effective::CudaNamespace;
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            two_gpu_fixture(root.path(), identity_dir.path(), ["gpu0", "gpu1"], false);
        let digest = recorded_digest(root.path());
        let two = pinned_to(&deployment, &["gpu0", "gpu1"]);
        let effective = executor
            .resolve(&launch_on(&two, &policy, &digest, &["gpu0", "gpu1"]))
            .unwrap();
        assert_eq!(effective.local_tensor_parallel(), 2);
        assert_eq!(
            effective.cuda_namespaces().ok().flatten(),
            Some(vec![CudaNamespace::PciIndex(0), CudaNamespace::PciIndex(1)])
        );
    }

    /// ADR 0035 §4, discrete GPU design §7: a device list naming GPUs this
    /// host cannot pin (no published UUID, no `gpuN` index) is refused before
    /// any effect, and so is a device whose domain is not a `device` domain
    /// (the GPU of a unified-memory host), while that host's one-GPU launch
    /// with no list keeps today's authorization.
    // T46 T26
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_device_list_the_host_cannot_pin_is_refused_before_any_effect() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = two_gpu_fixture(
            root.path(),
            identity_dir.path(),
            ["accel0", "accel1"],
            false,
        );
        let digest = recorded_digest(root.path());
        let two = pinned_to(&deployment, &["accel0", "accel1"]);
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let command = launch_on(&two, &policy, &digest, &["accel0", "accel1"]);
        refused_before_any_effect(&executor, session, &command).await;
        // The fixture's unified host: `gpu0` lives in the `unified` domain.
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let digest = recorded_digest(root.path());
        executor
            .resolve(&launch_on(&deployment, &policy, &digest, &[]))
            .unwrap();
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let command = launch_on(&deployment, &policy, &digest, &["gpu0"]);
        refused_before_any_effect(&executor, session, &command).await;
    }

    /// ADR 0035 §§4, 11: `local_devices_match` alone, against one resolved
    /// two-GPU deployment edited to isolate each rule: the list is the claims
    /// in rank order, each a GPU the accepted inventory publishes, in a
    /// `device` domain, with a UUID or a `gpuN` index; an empty list is a
    /// launch on one GPU only.
    // T46 T26
    #[test]
    fn the_device_list_is_the_claims_each_a_published_pinnable_gpu() {
        use keystone_config::effective::DomainMemory;
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) =
            two_gpu_fixture(root.path(), identity_dir.path(), ["gpu0", "gpu1"], true);
        let two = pinned_to(&deployment, &["gpu0", "gpu1"]);
        let command = launch_on(&two, &policy, "", &["gpu0", "gpu1"]);
        let effective = executor.resolve(&command).unwrap();
        let base = command.action.launch_plan().unwrap().clone();
        let plan = |devices: &[&str]| SingleLaunchPlan {
            devices: devices.iter().map(|id| (*id).to_owned()).collect(),
            ..base.clone()
        };
        assert!(local_devices_match(&plan(&["gpu0", "gpu1"]), &effective));
        // Count and rank order.
        let wrong: [&[&str]; 4] = [&[], &["gpu0"], &["gpu1", "gpu0"], &["gpu0", "gpu1", "gpu1"]];
        for devices in wrong {
            assert!(
                !local_devices_match(&plan(devices), &effective),
                "{devices:?}"
            );
        }
        // A claim the accepted inventory does not publish, then published.
        let mut unpublished = effective.clone();
        unpublished.selected_devices[1].id = "gpu7".into();
        assert!(!local_devices_match(&plan(&["gpu0", "gpu7"]), &unpublished));
        let gpu1 = unpublished.host.devices["gpu1"].clone();
        unpublished.host.devices.insert("gpu7".into(), gpu1);
        assert!(local_devices_match(&plan(&["gpu0", "gpu7"]), &unpublished));
        // A GPU whose domain is host RAM, a unified domain, or no domain.
        let mut system = effective.clone();
        system.host.devices.get_mut("gpu1").unwrap().domain = "system".into();
        let mut unified = effective.clone();
        unified.host.domains.get_mut("gpu1").unwrap().memory = DomainMemory::Unified;
        let mut nowhere = effective.clone();
        nowhere.host.devices.get_mut("gpu1").unwrap().domain = "nowhere".into();
        for edited in [&system, &unified, &nowhere] {
            assert!(!local_devices_match(&plan(&["gpu0", "gpu1"]), edited));
        }
        // A GPU with neither a published UUID nor a `gpuN` index; the same
        // GPU with a UUID is pinnable.
        for name in ["accel1", "gpu", "gpu1a", "gpu-1"] {
            let mut renamed = effective.clone();
            let mut device = renamed.host.devices["gpu1"].clone();
            device.physical_gpu_uuid = None;
            renamed.host.devices.insert(name.into(), device.clone());
            renamed.selected_devices[1].id = name.into();
            assert!(
                !local_devices_match(&plan(&["gpu0", name]), &renamed),
                "{name}"
            );
            device.physical_gpu_uuid = Some("GPU-00000007-0000-0000-0000-000000000000".into());
            renamed.host.devices.insert(name.into(), device);
            assert!(
                local_devices_match(&plan(&["gpu0", name]), &renamed),
                "{name}"
            );
        }
        // `gpuN` indices stand in for UUIDs.
        let mut indexed = effective.clone();
        for device in indexed.host.devices.values_mut() {
            device.physical_gpu_uuid = None;
        }
        assert!(local_devices_match(&plan(&["gpu0", "gpu1"]), &indexed));
        // An empty list is a launch on one GPU, never on two.
        let mut one = effective.clone();
        one.selected_devices.truncate(1);
        assert!(local_devices_match(&plan(&[]), &one));
        assert!(!local_devices_match(&plan(&[]), &effective));
    }

    /// ADR 0028 §7 (owner decision 10): a group Prepare answers from this
    /// host's own groups policy, profile table and checkpoint cache. A failed
    /// check is a closed refusal in a valid completed result, a port held
    /// outside Keystone is named, and nothing is journaled or claimed.
    // T30 T29, Review Focus 2
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn group_prepare_refuses_with_closed_codes_and_journals_nothing() {
        use keystone_domain::group::{
            member_id, GroupEngine, GroupTopology, MemberKey, MemberPlan, MemberRole,
        };
        use std::net::IpAddr;
        // A non-loopback IPv4 address this machine holds stands for host A's
        // peer address; without one only the address refusal is exercised.
        let local = crate::host_checks::read_host_facts(std::path::Path::new("/"))
            .local_addresses
            .into_iter()
            .find(|a| a.is_ipv4() && !a.is_loopback() && !a.is_unspecified());
        let peer = local.unwrap_or_else(|| "192.0.2.10".parse().unwrap());
        let root = directory();
        let identity_dir = directory();
        let (executor, _, _) =
            checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                document["resource_policy"]["groups"] =
                    serde_json::json!({"peer_address": peer.to_string()});
            });
        let models = root.path().join("models");
        let digest = executor
            .checkpoints
            .measure(&models, &models.join("toy"))
            .unwrap()
            .manifest
            .digest;
        let model_path = models.join("toy").to_string_lossy().into_owned();
        let plan = |peer: IpAddr, digest: &str, rendezvous: u16| {
            let member = |rank: u32, host: &str, address: IpAddr| MemberPlan {
                member: MemberKey {
                    host_id: host.into(),
                    member_id: member_id(rank),
                },
                rank,
                role: if rank == 0 {
                    MemberRole::Head
                } else {
                    MemberRole::Worker
                },
                profile_name: "local".into(),
                profile_fingerprint: "vllm-build-1".into(),
                checkpoint_fingerprint: digest.into(),
                model_path: model_path.clone(),
                devices: vec!["gpu0".into()],
                peer_address: address,
                service_port: (rank == 0).then(closed_port),
                worker_port: None,
            };
            GroupPlan::new(
                GroupEngine::Vllm,
                vec![
                    member(0, "host", peer),
                    member(1, "host-b", "198.51.100.11".parse().unwrap()),
                ],
                GroupTopology {
                    tensor_parallel: 2,
                    pipeline_parallel: 1,
                    local_ranks: 1,
                },
                rendezvous,
                1,
            )
            .unwrap()
        };
        let run = |plan: GroupPlan| {
            let executor = executor.clone();
            async move {
                let mut command = MemberCommand {
                    identity: checkpoint_identity("prepare", "reserved"),
                    action: MemberAction::Prepare(plan),
                };
                command.identity.payload_digest = command.canonical_digest();
                let result = executor.execute(1, command.clone()).await.unwrap();
                keystone_protocol::execution::validate_result(&command, &result).unwrap();
                result.refused
            }
        };
        let free = closed_port();
        assert_eq!(
            run(plan("192.0.2.200".parse().unwrap(), &digest, free)).await,
            "peer_address_not_local"
        );
        if local.is_some() {
            let other = format!("sha256:{}", "0".repeat(64));
            assert_eq!(
                run(plan(peer, &other, free)).await,
                "group_checkpoint_mismatch"
            );
            // Review Focus 2: held on the wildcard by something else.
            let holder = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
            let held = holder.local_addr().unwrap().port();
            assert_eq!(
                run(plan(peer, &digest, held)).await,
                format!("rendezvous_port_in_use:{held}")
            );
            drop(holder);
            // Without require_rdma the tuning only warns: the member passes.
            assert_eq!(run(plan(peer, &digest, held)).await, "");
        }
        assert!(executor.journal.claimed_launches("").unwrap().is_empty());
        // Another controller's Prepare is not answered at all.
        let mut foreign = MemberCommand {
            identity: checkpoint_identity("prepare", "reserved"),
            action: MemberAction::Prepare(plan(peer, &digest, free)),
        };
        foreign.identity.controller_id = "other".into();
        foreign.identity.payload_digest = foreign.canonical_digest();
        assert!(executor.execute(1, foreign).await.is_err());
    }

    /// ADR 0028 §3, §14: only a host with a peer address publishes group
    /// inventory; an address no local interface holds is a finding.
    // T39 T29
    #[test]
    fn group_inventory_is_published_only_with_a_peer_address() {
        let root = directory();
        let mut document: serde_json::Value =
            serde_json::from_str(&HostConfig::template(root.path())).unwrap();
        assert_eq!(group_inventory(&document), None);
        document["resource_policy"]["groups"] = serde_json::json!({"require_rdma": true});
        assert_eq!(group_inventory(&document), None);
        document["resource_policy"]["groups"]["peer_address"] = "192.0.2.10".into();
        let group = group_inventory(&document).unwrap();
        assert_eq!(group.peer_address, "192.0.2.10");
        assert!(group
            .findings
            .contains(&"peer_address_not_local".to_string()));
        assert!(group.findings.iter().all(|finding| {
            finding == "peer_address_not_local"
                || finding == "host_tuning_warning:compaction"
                || finding.starts_with("host_tuning_missing:")
        }));
    }

    /// ADR 0033 §§3, 6: a grant on two free ports with a 1 GiB pool.
    fn grant() -> keystone_protocol::execution::LmcacheGrant {
        keystone_protocol::execution::LmcacheGrant {
            rpc_port: closed_port(),
            http_port: closed_port(),
            pool_bytes: 1 << 30,
            overhead_bytes: 1280 << 20,
            device_bytes: 512 << 20,
            held_kv_bytes: 256 << 20,
        }
    }

    fn granted(
        deployment: &serde_json::Value,
        policy: &str,
        grant: keystone_protocol::execution::LmcacheGrant,
    ) -> (MemberCommand, SingleLaunchPlan) {
        let (mut command, mut plan) = launch_with(deployment, policy, "");
        plan.lmcache = Some(grant);
        command.action = MemberAction::LaunchSingle(plan.clone());
        command.identity.payload_digest = command.canonical_digest();
        (command, plan)
    }

    /// ADR 0033 §§6, 7 (lifecycle design §7): the host charges a granted
    /// launch exactly what `apply_charge` lays over its phases, the bytes the
    /// store reserved; ports outside the range, equal, or the service port's
    /// are refused.
    // T45 T24
    #[test]
    fn a_grant_is_charged_as_apply_charge_lays_it() {
        let root = directory();
        let identity_dir = directory();
        let (executor, deployment, policy) = checkpoint_fixture(root.path(), identity_dir.path());
        let (plain, _) = launch_with(&deployment, &policy, "");
        let mut expected = executor.resolve(&plain).unwrap();
        let grant = grant();
        let domains =
            keystone_config::lmcache::charge_domains(&expected.host, &expected.selected_devices)
                .unwrap();
        keystone_config::lmcache::apply_charge(
            &mut expected.resources,
            &grant.charge(),
            expected.residency == keystone_config::effective::Residency::RestartOnly,
            &domains,
        );
        let (launch, _) = granted(&deployment, &policy, grant);
        assert_eq!(
            executor.resolve(&launch).unwrap().resources,
            expected.resources
        );
        assert_ne!(
            executor.resolve(&plain).unwrap().resources,
            expected.resources
        );
        for bad in [
            keystone_protocol::execution::LmcacheGrant {
                http_port: grant.rpc_port,
                ..grant
            },
            keystone_protocol::execution::LmcacheGrant {
                rpc_port: 80,
                ..grant
            },
        ] {
            let (launch, _) = granted(&deployment, &policy, bad);
            assert!(executor.resolve(&launch).is_err(), "{bad:?}");
        }
        let (mut launch, mut plan) = granted(&deployment, &policy, grant);
        plan.service_port = grant.http_port;
        launch.action = MemberAction::LaunchSingle(plan);
        assert!(executor.resolve(&launch).is_err(), "the service port");
    }

    /// A vLLM 0.32.0 launch of `residency` whose environment holds LMCache
    /// 0.5.6, registered, but none of the shape the check reads.
    fn lmcache_check_fixture(
        root: &std::path::Path,
        identity_dir: &std::path::Path,
        mode: &str,
        residency: &str,
    ) -> (Arc<NativeHostExecution>, MemberCommand, SingleLaunchPlan) {
        let venv = root.join("venv");
        let site = venv.join("lib/python3.12/site-packages");
        for package in ["lmcache", "vllm", "lmcache-0.5.6.dist-info"] {
            std::fs::create_dir_all(site.join(package)).unwrap();
        }
        std::fs::write(site.join("lmcache/__init__.py"), "").unwrap();
        std::fs::write(site.join("vllm/__init__.py"), "").unwrap();
        std::fs::write(
            site.join("lmcache-0.5.6.dist-info/METADATA"),
            "Name: lmcache\nVersion: 0.5.6\n",
        )
        .unwrap();
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(venv.join("bin/python3"), "").unwrap();
        let executable = venv.join("bin/python3");
        let (executor, mut deployment, _) =
            checkpoint_fixture_with(root, identity_dir, |document| {
                let profile = &mut document["runtime_profiles"]["local"];
                profile["executable"] = executable.to_string_lossy().into_owned().into();
                profile["build_fingerprint"] = "0.32.0".into();
                profile["lmcache"] = serde_json::json!({
                    "version": "0.5.6",
                    "digest": format!("sha256:{}", "a".repeat(64)),
                });
            });
        let policy = keystone_config::remote_resources::policy_fingerprint(
            &executor.profiles.accepted().config.document,
        );
        let lmcache = root.join("lmcache");
        std::fs::create_dir_all(&lmcache).unwrap();
        std::fs::set_permissions(&lmcache, std::fs::Permissions::from_mode(0o700)).unwrap();
        let executor = executor.with_lmcache_dirs(lmcache);
        deployment["residency"] = residency.into();
        deployment["lmcache"] = mode.into();
        let (mut launch, plan) = granted(&deployment, &policy, grant());
        launch.identity.profile_fingerprint = "0.32.0".into();
        launch.identity.payload_digest = launch.canonical_digest();
        (executor, launch, plan)
    }

    /// ADR 0033 §§1, 9, 14: under `lmcache: required` a failed launch-time
    /// check refuses the launch `lmcache_unavailable:check_failed` before
    /// anything is journaled or started; under `auto` the verdict is kept
    /// and the launch's LMCache is off with the check's reason.
    // T45 T24 T37
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_lmcache_check_refuses_required_and_turns_auto_off() {
        let root = directory();
        let identity_dir = directory();
        let (executor, launch, _) =
            lmcache_check_fixture(root.path(), identity_dir.path(), "required", "restart_only");
        assert_eq!(
            executor.pre_admit(&launch),
            Err(LaunchVerdict::Refused("lmcache_unavailable:check_failed"))
        );
        let session = executor.journal.connect().unwrap();
        executor.connected(session).unwrap();
        let refused = executor.execute(session, launch.clone()).await.unwrap();
        assert_eq!(refused.refused, "lmcache_unavailable:check_failed");
        assert_eq!(refused.state, "completed");
        assert!(refused.processes.is_empty() && !refused.claim_retained);
        assert!(executor.journal.history(0, 10).unwrap().is_empty());

        let root = directory();
        let identity_dir = directory();
        let (executor, launch, plan) =
            lmcache_check_fixture(root.path(), identity_dir.path(), "auto", "restart_only");
        // The launch goes on (refused here only by the fixture's checkpoint).
        assert_eq!(
            executor.pre_admit(&launch),
            Err(LaunchVerdict::Refused("checkpoint_mismatch"))
        );
        let effective = executor.resolve(&launch).unwrap();
        let state = executor
            .lmcache_state(&launch, &plan, &effective)
            .unwrap()
            .expect("a granted launch has LMCache state");
        assert!(state.launch().is_none(), "no server starts");
        assert!(matches!(
            state.report(),
            Some(keystone_adapters::lmcache::LmcacheReport::Off {
                reason: keystone_config::lmcache::LmcacheOffReason::CheckFailed,
                connector_failed: false,
                ..
            })
        ));
    }

    /// ADR 0034 §1, §3a (owner rule of 2026-10-27): this host's own plan
    /// runs a deep `lmcache: required` launch outside the qualified table as
    /// an uncertified setup with engine-driven transfer: it is not refused
    /// for being uncertified, its server plan renders engine-driven
    /// transfer, and only the launch-time check (here, an environment
    /// without the shape) can still refuse it. Under `auto` the same launch
    /// runs without LMCache, `park_unqualified`.
    // T45
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_required_deep_launch_outside_the_table_runs_uncertified() {
        use keystone_config::lmcache::{LmcacheOffReason, TransferMode};
        let root = directory();
        let identity_dir = directory();
        let (executor, launch, plan) =
            lmcache_check_fixture(root.path(), identity_dir.path(), "required", "deep");
        let effective = executor.resolve(&launch).unwrap();
        let host = executor.lmcache_plan(&effective, false);
        assert!(host.is_on(), "{host:?}");
        assert_eq!(host.transfer, TransferMode::EngineDriven);
        assert_eq!(
            host.uncertified.map(|uncertified| uncertified.reasons),
            Some(vec![LmcacheOffReason::ParkUnqualified])
        );
        assert_eq!(
            executor.server_plan(&effective, &plan).unwrap().transfer,
            TransferMode::EngineDriven
        );
        // Not `park_unqualified`: the check, which also reads what
        // engine-driven transfer needs, is what refuses it here.
        assert_eq!(
            executor.pre_admit(&launch),
            Err(LaunchVerdict::Refused("lmcache_unavailable:check_failed"))
        );

        let root = directory();
        let identity_dir = directory();
        let (executor, launch, plan) =
            lmcache_check_fixture(root.path(), identity_dir.path(), "auto", "deep");
        let effective = executor.resolve(&launch).unwrap();
        let state = executor
            .lmcache_state(&launch, &plan, &effective)
            .unwrap()
            .expect("a granted launch has LMCache state");
        assert!(state.launch().is_none(), "no server starts");
        assert!(matches!(
            state.report(),
            Some(keystone_adapters::lmcache::LmcacheReport::Off {
                reason: LmcacheOffReason::ParkUnqualified,
                ..
            })
        ));
    }

    /// ADR 0033 §§9, 10: a launch with a server is never re-proved while
    /// this host's approved document turns LMCache off or keeps zero
    /// retention, so its dispatch stays closed; one without a server is.
    // T45 T37
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reproof_is_refused_while_the_host_forbids_lmcache() {
        let server = keystone_domain::completion::ProcessIdentity {
            role: "lmcache".into(),
            pid: std::process::id(),
            boot_id: "boot".into(),
            start_ticks: 1,
        };
        for (key, value) in [
            ("lmcache", "auto"),
            ("retention", "standard"),
            ("lmcache", "off"),
            ("retention", "zero"),
        ] {
            let root = directory();
            let identity_dir = directory();
            let (executor, deployment, policy) =
                checkpoint_fixture_with(root.path(), identity_dir.path(), |document| {
                    document[key] = value.into();
                    if let Some(host) = document.as_object_mut() {
                        host.remove("engine_logs");
                    }
                });
            let (launch, plan) = granted(&deployment, &policy, grant());
            let effective = executor.resolve_retained(&launch).unwrap();
            let forbidden = matches!(value, "off" | "zero");
            assert_eq!(
                executor.lmcache_forbidden(&effective),
                forbidden,
                "{key}: {value}"
            );
            if forbidden {
                assert!(executor
                    .reprove_lmcache(&plan, &effective, std::slice::from_ref(&server))
                    .await
                    .is_err());
            }
            // A launch without a server has nothing of LMCache to prove.
            assert!(executor
                .reprove_lmcache(&plan, &effective, &[])
                .await
                .is_ok());
        }
    }
}

// T50
#[cfg(test)]
mod extraction_reproof_tests {
    use super::*;

    #[tokio::test]
    async fn extraction_reproof_uses_only_the_declared_types() {
        // ADR 0041 §4: neither API alone nor a chat answer proves extraction ready.
        use keystone_config::{effective::DeploymentApi, extractions::FieldType};
        use keystone_testkit::FakeEngine;
        let member = MemberRef {
            deployment_id: "model".into(),
            member_id: "binding".into(),
        };
        let declared = [FieldType::Number];
        let engine = FakeEngine::new().with_extractions(
            declared.to_vec(),
            serde_json::json!({
                "answers": {"amount_paid": {
                    "type": "number", "value": 649.0, "guess": 649.0,
                    "p_null": 0.01, "confidence": 0.99
                }}
            }),
        );
        let stop = || keystone_protocol::now_unix_ms() + 10_000;
        fresh_probe(
            &engine,
            &member,
            "served",
            DeploymentApi::Extractions,
            &declared,
            stop(),
        )
        .await
        .unwrap();
        assert!(fresh_probe(
            &engine,
            &member,
            "served",
            DeploymentApi::Extractions,
            &[],
            stop()
        )
        .await
        .is_err());
        let chat = FakeEngine::new();
        assert!(fresh_probe(
            &chat,
            &member,
            "served",
            DeploymentApi::Extractions,
            &declared,
            stop()
        )
        .await
        .is_err());
        assert_eq!(chat.chat_requests(), 0);
        assert_eq!(engine.chat_requests(), 0);
    }
}
