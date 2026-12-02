use super::permits_send;
use crate::ownership::SharedCoordinatorState;
use capyctl_adapters::traits::{
    EngineAdapter, OwnedProcessLaunch, RuntimeAction, RuntimeCommand, RuntimeError,
};
use capyctl_adapters::vllm::args::redact_text;
use capyctl_config::engine_policy::Engine;
use capyctl_domain::{
    completion::{CleanupEvidence, CompletionEvidence, OwnedLaunchReceipt},
    resources::{MemoryLimit, MemoryObservation, ProcessResident},
};
use capyctl_launchers::{AssociationError, LaunchAssociation};
use capyctl_store::ordinary_lifecycle::park::{
    PreinitializeReceipt, ResidencyArm, ResidencyKind, ResidencyReceipt, ResidencyWork, WakeScope,
};
use capyctl_store::{
    lifecycle::{DeploymentFence, LifecycleError},
    ordinary_lifecycle::cleanup::CleanupExecutionContext,
    ordinary_lifecycle::cleanup::{OrdinaryCleanupReceipt, OrdinaryCleanupStatus},
    ordinary_lifecycle::unarmed_stop::OrdinaryStopReceipt,
    ordinary_lifecycle::worker::{InitializePoll, InitializeStatus, InitializeWork},
    ordinary_lifecycle::StartReceipt,
};
use futures::FutureExt;
use std::{
    collections::BTreeMap,
    future::Future,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{watch, Notify, OwnedSemaphorePermit, Semaphore};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[path = "native_failure.rs"]
mod native_failure;

#[path = "local_adoption.rs"]
mod local_adoption;

#[path = "cleanup_adoption.rs"]
mod cleanup_adoption;

// ADR 0035 §§5, 6: readiness of an embedded launch on several GPUs.
#[path = "local_ranks.rs"]
mod local_ranks;

// SPEC §10, ADR 0013 §8 (W10): request-driven switching commands.
#[path = "switching.rs"]
mod switching;

// ADR 0015: per-instance concurrent lifecycle work.
#[path = "scheduler.rs"]
mod scheduler;
use scheduler::run;

#[derive(Clone, Debug, thiserror::Error)]
pub enum CoordinatorError {
    #[error("coordinator stopped: {0}")]
    Stopped(String),
    /// SPEC §6.1, §13.2: new activations wait while a stop whose cleanup is
    /// not yet proven, or a launch whose outcome is uncertain, settles. The
    /// worker is running; the same command can be sent again once it settles.
    #[error("new starts are paused: {0}")]
    Paused(String),
    #[error("coordinator observer capacity exhausted")]
    Busy,
    #[error("caller observation deadline elapsed")]
    CallerTimeout,
    /// The enrolled host can publish inventory before the caller retries.
    #[error("placement_inventory_unpublished: no eligible host has published its GPU inventory; retry after inventory publication")]
    PlacementInventoryUnpublished,
    /// Standalone publication is fixed for the lifetime of this role.
    #[error("placement_inventory_unavailable: GPU inventory is unavailable; once NVIDIA inventory is readable, restart the standalone role")]
    PlacementInventoryUnavailable,
    #[error("placement_inventory_changed: selected GPU identities differ from the current inventory; deploy a new revision against the current devices")]
    PlacementInventoryChanged,
    #[error("coordinator service failed: {0}")]
    Service(String),
    #[error("invalid coordinator options")]
    Invalid,
    /// SPEC §6.5 (W5): the step was deferred without any effect (parked
    /// instances are being reclaimed first); it stays planned and is not an
    /// attempt.
    #[error("deferred: {0}")]
    Deferred(String),
}

pub type ObservationFuture =
    Pin<Box<dyn Future<Output = Result<Vec<MemoryObservation>, CoordinatorError>> + Send>>;

/// Observations with the per-process resident memory sampled beside them.
pub type ResidentObservationFuture = Pin<
    Box<
        dyn Future<
                Output = Result<
                    (
                        Vec<MemoryObservation>,
                        Vec<capyctl_domain::resources::ProcessResident>,
                    ),
                    CoordinatorError,
                >,
            > + Send,
    >,
>;

/// Service-owned observation source. Implementations perform observations only;
/// they cannot provide owner residency credit or choose resource limits.
pub trait ServiceObservation: Send + Sync + 'static {
    fn observe(&self, host_id: String) -> ObservationFuture;

    /// ADR 0007: the observations together with the memory each process on
    /// the host held in the same sample, keyed by process identity. Only
    /// evidence: the store attributes it to owners by the identities it
    /// recorded, and credits it as a lower bound. A source that samples no
    /// processes reports none, which credits nothing.
    fn observe_with_residents(&self, host_id: String) -> ResidentObservationFuture {
        let observed = self.observe(host_id);
        Box::pin(async move { Ok((observed.await?, Vec::new())) })
    }

    /// ADR 0013 §4 step 1, W12: the hosts eligible for placement now (a live
    /// reconciled session, not draining, an approved configuration and a
    /// matching profile build). `None` when this source has no notion of
    /// eligibility (the embedded host, which is its own); every allowed host
    /// that resolved is then a candidate.
    fn eligible_hosts(&self) -> Option<std::collections::BTreeSet<String>> {
        None
    }

    /// Owner decision 2026-09-25: why each host this source knows is not
    /// eligible now, one line each for the operator (drain-only after version
    /// skew with both versions, draining, unresponsive, not reconciled, a
    /// placement requirement missing). A host absent here has no live control
    /// session. Diagnostics only: `eligible_hosts` alone decides placement.
    fn ineligible_hosts(&self) -> std::collections::BTreeMap<String, String> {
        Default::default()
    }

    /// Owner decision 4 (2026-09-22): the remote hosts reachable now (a live,
    /// reconciled session). A planned cleanup of a remote binding whose host is
    /// not among them is deferred, unarmed, until it is, instead of timing out
    /// against an offline host. `None` when this source has no notion of
    /// connectivity (the embedded host); nothing is deferred then.
    fn online_hosts(&self) -> Option<std::collections::BTreeSet<String>> {
        None
    }
}

pub type ServiceClock = Arc<dyn Fn() -> Result<i64, CoordinatorError> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct CoordinatorOptions {
    pub poll_interval: Duration,
    pub protocol_timeout: Duration,
    pub max_observers: usize,
    /// ADR 0011 decision 5: how many times one configuration is attempted before the
    /// deployment is given up on. Policy, not a constant; host-published policy
    /// supplies it when remote hosts exist (F3).
    pub max_attempts: u32,
    /// The wait before the first retry. Each later retry doubles it, so a broken
    /// recipe does not burn a GPU in a tight loop and a transient failure does not
    /// wait minutes.
    pub retry_cooldown: Duration,
    /// Spec §4: how long one Initialize may take. It is not `protocol_timeout`: a
    /// cold start reads weights off disk and this project measured a 4B model
    /// taking 27 to 63 seconds, so the 30-second protocol bound would give up on a
    /// healthy engine mid-load and then kill it.
    pub initialize_timeout: Duration,
    /// Spec §5: how long a terminated process group is given to exit after
    /// `SIGTERM` before it is killed.
    pub terminate_grace: Duration,
    /// SPEC §6.5 (W5): the controller-owned idle policy. Disabled by default:
    /// a timer runs only when the server's configuration names one.
    pub idle: capyctl_store::ordinary_lifecycle::park::IdlePolicy,
    /// ADR 0015: how many activation effects (Initialize, park, restore) may be
    /// in flight at once across all instances, and separately how many
    /// cleanups. One instance never has more than one effect in flight;
    /// admission, reservations and the ledger stay serialized in the store.
    pub max_concurrent_effects: usize,
    /// Owner decision 2026-09-23: how often an Initialize samples its host's
    /// published memory availability to measure its startup peak. `None`
    /// measures nothing, and every start keeps its declared or placeholder
    /// startup budget.
    pub startup_sample_interval: Option<Duration>,
    /// SPEC §6.3 ("drain, and terminate engine workers"), §10 ("normal
    /// switches do not kill live requests"): how long a Stop's cleanup waits
    /// for the requests already accepted by its instance to complete before
    /// it terminates the engine. The operator's or policy's Stop is the
    /// authorization to terminate once the bound has passed; the requests'
    /// leases still settle on evidence. The default matches
    /// `switching.drain_timeout`.
    pub stop_drain_timeout: Duration,
    /// ADR 0028 §12 (found live 2026-10-15, MN4): how long a group park's or
    /// wake's member evidence is awaited after the head's reply. ADR 0035 §9:
    /// and a vLLM launch's per-GPU readings on several GPUs of one host.
    pub group_member_evidence: crate::group_residency::MemberEvidence,
    /// ADR 0033 §§9, 10 (lifecycle design §9): the standalone host started
    /// with `lmcache: off` (`HostOff`) or `retention: zero`
    /// (`RetentionZero`): after adoption every instance on this host (by
    /// name) whose launch runs a server is stopped with it, a Ready one
    /// started again without LMCache.
    pub retire_lmcache: Option<(String, capyctl_config::lmcache::LmcacheOffReason)>,
}
impl Default for CoordinatorOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(100),
            protocol_timeout: Duration::from_secs(30),
            max_observers: 256,
            max_attempts: 3,
            retry_cooldown: Duration::from_secs(30),
            // ADR 0014 amendment A1: the step deadline (the deployment's
            // `timeouts.initialize` or an override) governs; this is a ceiling.
            initialize_timeout: Duration::from_secs(3600),
            terminate_grace: Duration::from_secs(15),
            idle: Default::default(),
            max_concurrent_effects: 8,
            startup_sample_interval: Some(Duration::from_secs(1)),
            stop_drain_timeout: Duration::from_secs(30),
            group_member_evidence: Default::default(),
            retire_lmcache: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerStatus {
    Running,
    Stopped,
    Blocked {
        operation_id: String,
        reason: String,
    },
    Uncertain {
        operation_id: String,
        reason: String,
    },
    Failed(String),
}

struct Shared {
    clock: ServiceClock,
    /// The service observation source, also the placement eligibility source.
    observations: Arc<dyn ServiceObservation>,
    start_prerequisites: StartPrerequisites,
    wake: Notify,
    changed: Notify,
    accepting: AtomicBool,
    cleanup_accepting: AtomicBool,
    shutdown_requested: AtomicBool,
    /// Admission was closed by a service fault (a store fault, a poisoned
    /// mutex, a refused binding), not by shutdown. A task that fails after it
    /// reports the worker failed even though the scheduler, leaving on the
    /// closed admission, has meanwhile signalled every task to stop.
    faulted: AtomicBool,
    initializing: AtomicBool,
    /// Retained-only reconstruction, distinct from new remote launch admission.
    remote_adoption: Option<DriverFactory>,
    /// SPEC §4.3 (P3): how an embedded worker rebuilds the runtime of a Ready
    /// launch its retired session left running, so the restarted role re-attaches
    /// it instead of stranding it. Only the resolved embedded worker has one.
    local_adoption: Option<DriverFactory>,
    observers: Arc<Semaphore>,
    store_jobs: Arc<Semaphore>,
    retained: Mutex<BTreeMap<String, Arc<Driver>>>,
    /// ADR 0015: uncertain launches, by binding, that pause new activations
    /// until each is settled on evidence. Changed only under the owner mutex
    /// (lock order: owner, then this), which is where admission reads the
    /// `initializing` flag it drives.
    paused: Mutex<BTreeMap<String, Paused>>,
    /// SPEC §6.5 (W5): the last deferral reason of each deferred start, by
    /// binding, and how many times in a row it repeated.
    deferrals: Mutex<BTreeMap<String, (String, u32)>>,
    /// SPEC §6.5 (W5): the router's last request time per instance incarnation
    /// (`generation` -1: the deployment, instance unknown). Ephemeral: after a
    /// restart idleness counts from the worker's start, never from before it.
    activity: Mutex<BTreeMap<(String, i64), i64>>,
    /// When this worker started, on its own clock: the idle timers' floor.
    started_ms: i64,
    /// When the idle policy last ran.
    idle_checked_ms: std::sync::atomic::AtomicI64,
    /// When cancelling leases were last checked against engine quiescence.
    cancel_checked_ms: std::sync::atomic::AtomicI64,
    options: CoordinatorOptions,
    /// ADR 0028 §8: the transport a group activation reaches its member
    /// hosts through; `None` where no host is enrolled (standalone).
    groups: Option<Arc<dyn crate::group_activation::GroupHosts>>,
    /// ADR 0028 §11 (decided 2026-10-06): the request-stall probes running
    /// now, one per group generation, which concurrent reports share.
    stalls: crate::group_stall::StallChecks,
    /// ADR 0037 §4: the activation traces the worker's steps hang under, and
    /// the role's tracing (off until the lifecycle authority sets it).
    traces: crate::activation_trace::ActivationTraces,
    // Drop retained adapters and queues before releasing process ownership.
    owner: SharedCoordinatorState,
}

/// Application-owned task. Dropping this owner requests shutdown; the task keeps
/// the process lock until its in-flight future has exited and uncertainty has
/// been recorded. Use shutdown() to explicitly join that work before restart.
pub struct OwnedCoordinator {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    status: watch::Receiver<WorkerStatus>,
    task: Option<tokio::task::JoinHandle<WorkerStatus>>,
}

/// Cloneable admission handle for the existing application-owned worker.
/// Handles retain its Store and process lock, but cannot shut down or restart it.
#[derive(Clone)]
pub struct CoordinatorCommands {
    shared: Arc<Shared>,
}

/// Preserve Store rejection categories for the service's command boundary.
#[derive(Debug, thiserror::Error)]
pub enum CoordinatorCommandError {
    #[error(transparent)]
    Coordinator(#[from] CoordinatorError),
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
}

/// The deadline an instance Stop is accepted with.
#[derive(Clone, Copy)]
enum StopDeadline {
    /// The caller's own deadline, sent as is.
    Exact(i64),
    /// SPEC §4.3: an explicit drain's bound, lowered per instance.
    DrainBound(i64),
}

impl CoordinatorCommands {
    /// Answer a read against the owned store.
    ///
    /// The coordinator owns its store exclusively behind the controller lock, so
    /// callers receive answers rather than a handle. That is what makes a second
    /// authority impossible rather than merely discouraged.
    ///
    /// A poisoned ownership mutex fails the worker: this coordinator is unavailable,
    /// which is a different thing from the caller's question having no answer.
    pub fn read<T>(
        &self,
        query: impl FnOnce(&capyctl_store::Store) -> Result<T, capyctl_store::StoreError>,
    ) -> Result<T, crate::fault::LifecycleFault> {
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            crate::fault::LifecycleFault::from(self.shared.fail("ownership mutex poisoned"))
        })?;
        query(owner.store()).map_err(Into::into)
    }

    /// Lock the owned state for a read whose error type is not a store error.
    ///
    /// `read` covers the common case; this exists for the few store APIs that
    /// report lifecycle errors instead, so neither has to widen to accommodate the
    /// other.
    pub fn owner_for_read(
        &self,
    ) -> Result<
        std::sync::MutexGuard<'_, crate::ownership::OwnedCoordinatorState>,
        crate::fault::LifecycleFault,
    > {
        self.shared.owner.lock().map_err(|error| {
            drop(error);
            crate::fault::LifecycleFault::from(self.shared.fail("ownership mutex poisoned"))
        })
    }

    /// Publish the ceiling admission is judged against.
    ///
    /// Imported with its observations: a ceiling asserted without a reading of the
    /// machine is a guess, and a guess is how a host gets overcommitted.
    pub fn import_resource_policy(
        &self,
        host: &capyctl_config::effective::HostPolicy,
        observations: &[capyctl_domain::resources::MemoryObservation],
        now_ms: i64,
    ) -> Result<(), crate::fault::LifecycleFault> {
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            crate::fault::LifecycleFault::from(self.shared.fail("ownership mutex poisoned"))
        })?;
        owner
            .store()
            .import_resource_policy(owner.session(), host, observations, now_ms)
            .map_err(|error| {
                crate::fault::LifecycleFault::Blocked(format!("resource policy refused: {error}"))
            })?;
        Ok(())
    }

    /// Create a stopped managed configuration.
    ///
    /// This is deployment creation in this model: the record and its effective
    /// revision are written together.
    pub fn create_managed_configuration(
        &self,
        principal: &str,
        key: &str,
        request_json: &str,
        trusted_host: &serde_json::Value,
        now_ms: i64,
    ) -> Result<
        capyctl_store::managed_configuration::ManagedConfigurationReceipt,
        crate::fault::LifecycleFault,
    > {
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            crate::fault::LifecycleFault::from(self.shared.fail("ownership mutex poisoned"))
        })?;
        owner
            .store()
            .create_stopped_managed_configuration(
                owner.session(),
                principal,
                key,
                request_json,
                trusted_host,
                now_ms,
            )
            .map_err(Into::into)
    }

    /// The coordinator's own clock, so a deadline is judged against the same epoch
    /// that records it.
    pub fn now_ms(&self) -> Result<i64, crate::fault::LifecycleFault> {
        (self.shared.clock)().map_err(Into::into)
    }

    /// ADR 0040 §9: read the same physical evidence a start observes, without
    /// accepting work, reserving memory or holding the store lock across I/O.
    pub fn observe_for_check(&self, host: String) -> ResidentObservationFuture {
        self.shared.observations.observe_with_residents(host)
    }

    /// T52: the same fresh memory source a start admits against, without
    /// collecting process residency that fixed-share normalization does not use.
    pub fn observe_for_configuration(&self, host: String) -> ObservationFuture {
        self.shared.observations.observe(host)
    }

    /// Accept a deployment durably and return what was accepted.
    ///
    /// Acceptance is idempotent on the caller's key: a response lost after the
    /// record was written must not produce a second deployment when the caller
    /// retries, which the store enforces on the unique key rather than by the
    /// caller checking first.
    ///
    /// This does not start anything. A deployment exists as durable intent before
    /// any runtime does, which is what lets its id be returned before readiness.
    pub fn accept_deployment(
        &self,
        request: capyctl_store::deployments::AcceptDeployment,
    ) -> Result<capyctl_store::deployments::Accepted, crate::fault::LifecycleFault> {
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            crate::fault::LifecycleFault::from(self.shared.fail("ownership mutex poisoned"))
        })?;
        owner.store().accept_deployment(request).map_err(Into::into)
    }

    /// Verify composition uses the worker's exact owned Store and session.
    pub fn shares_state(&self, state: &SharedCoordinatorState) -> bool {
        Arc::ptr_eq(&self.shared.owner, state)
    }

    /// ADR 0028 §8, §11: what a group's head probe and group stop need from
    /// this coordinator; `None` where no host is enrolled (standalone).
    pub(crate) fn group_ctx(&self) -> Option<crate::group_activation::GroupCtx> {
        let hosts = self.shared.groups.clone()?;
        Some(crate::group_activation::GroupCtx {
            owner: self.shared.owner.clone(),
            hosts,
            observations: self.shared.observations.clone(),
            clock: self.shared.clock.clone(),
        })
    }

    /// ADR 0028 §11 (decided 2026-10-06): the request-stall probes running
    /// now, which concurrent reports for one group generation share.
    pub(crate) fn stall_checks(&self) -> &crate::group_stall::StallChecks {
        &self.shared.stalls
    }

    /// ADR 0037 §4: the activation traces this coordinator's steps hang
    /// under, shared with the lifecycle authority and the switcher.
    pub fn traces(&self) -> &crate::activation_trace::ActivationTraces {
        &self.shared.traces
    }

    /// ADR 0028 §11: the group at `generation` stalled and failed its head
    /// probe: its dispatch closes and `group_stalled` is recorded
    /// ([`capyctl_store::Store::record_group_stall`]). `Ok(false)` when that
    /// generation is no longer the instance's current Ready group.
    pub(crate) fn record_group_stall(
        &self,
        deployment_id: &str,
        instance_index: u32,
        generation: i64,
    ) -> Result<bool, String> {
        let owner = self.owner_for_read().map_err(|error| error.to_string())?;
        owner
            .store()
            .record_group_stall(owner.session(), deployment_id, instance_index, generation)
            .map_err(|error| error.to_string())
    }

    /// ADR 0035 §7: the instance on several GPUs at `generation` stalled
    /// and failed its probe: its dispatch closes and `tp_stalled` is
    /// recorded ([`capyctl_store::Store::record_tp_stall`]). `Ok(false)`
    /// when that generation is no longer its current Ready launch.
    pub(crate) fn record_tp_stall(
        &self,
        deployment_id: &str,
        instance_index: u32,
        generation: i64,
    ) -> Result<bool, String> {
        let owner = self.owner_for_read().map_err(|error| error.to_string())?;
        owner
            .store()
            .record_tp_stall(owner.session(), deployment_id, instance_index, generation)
            .map_err(|error| error.to_string())
    }

    /// ADR 0035 §7: one completion probe of at most `max_tokens` tokens of
    /// the Ready launch `local` names, through the instance's own endpoint:
    /// its retained runtime's probe, on loopback with the launch's key for an
    /// embedded engine and run by the host's agent on its loopback for a
    /// remote one (never through ingress or the router), bounded by `bound`.
    pub(crate) async fn probe_ready_launch(
        &self,
        local: &capyctl_store::ordinary_lifecycle::group_stall::StalledLocal,
        max_tokens: u32,
        bound: Duration,
    ) -> crate::group_stall::LaunchProbe {
        use crate::group_stall::LaunchProbe;
        let driver = match self.shared.retained.lock() {
            Ok(retained) => retained.get(&local.binding_id).cloned(),
            Err(_) => None,
        };
        let Some(driver) = driver else {
            return LaunchProbe::Unavailable(
                "this coordinator retains no runtime for the launch".into(),
            );
        };
        let Ok(now) = (self.shared.clock)() else {
            return LaunchProbe::Unavailable("the coordinator's clock is unreadable".into());
        };
        let context = capyctl_domain::completion::StepExecutionContext {
            token: capyctl_domain::completion::TransitionToken {
                deployment_id: local.deployment_id.clone(),
                revision: local.revision,
                generation: local.generation,
                operation_id: local.operation_id.clone(),
                step_id: local.step_id.clone(),
            },
            binding_id: local.binding_id.clone(),
            incarnation: local.incarnation.clone(),
            issued_at_ms: now,
            deadline_ms: now.saturating_add(i64::try_from(bound.as_millis()).unwrap_or(i64::MAX)),
            identities: capyctl_domain::completion::ExecutionIdentities::Retained(
                local.identities.clone(),
            ),
            completion_target: None,
            grant_id: None,
            launch_settings: None,
        };
        match tokio::time::timeout(
            bound,
            driver.engine.wake_canary(&context, max_tokens, bound),
        )
        .await
        {
            Ok(Ok(_)) => LaunchProbe::Answered,
            Ok(Err(RuntimeError::Unsupported)) => LaunchProbe::Unavailable(
                "the engine offers no completion probe of its launch".into(),
            ),
            Ok(Err(error)) => LaunchProbe::Failed(error.to_string()),
            Err(_) => LaunchProbe::Failed(format!("the probe was not answered within {bound:?}")),
        }
    }

    /// Commit Stop using a service-resolved generation. History is observation only.
    ///
    /// The deployment stays eligible for on-demand activation, which is what SPEC
    /// §6.3 requires of an idle eviction.
    pub fn stop(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<OrdinaryStopReceipt, CoordinatorCommandError> {
        self.stop_inner(
            principal,
            deployment_id,
            expected_revision,
            key,
            requested_deadline_ms,
            false,
        )
    }

    /// An operator's Stop, which also suspends automatic activation (SPEC §6.3).
    pub fn administrative_stop(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<OrdinaryStopReceipt, CoordinatorCommandError> {
        self.stop_inner(
            principal,
            deployment_id,
            expected_revision,
            key,
            requested_deadline_ms,
            true,
        )
    }

    /// Owner decision Q7: stop one instance with verified cleanup. `None` when
    /// the instance holds no runtime (recording the operator's stop was the
    /// whole effect). An ordinary stop: the deployment stays eligible for
    /// on-demand activation of its other instances (SPEC §6.3).
    pub fn stop_instance(
        &self,
        principal: &str,
        deployment_id: &str,
        instance: u32,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<Option<OrdinaryStopReceipt>, CoordinatorCommandError> {
        self.stop_instance_inner(
            principal,
            deployment_id,
            instance,
            expected_revision,
            key,
            StopDeadline::Exact(requested_deadline_ms),
        )
    }

    /// SPEC §4.3: the Stop an explicit drain issues for one instance. The
    /// drain's `bound_ms` is lowered to the instance's own request-deadline
    /// window (SPEC §6: no operation's deadline lies beyond it), and a retry
    /// under the same `key` replays the deadline first accepted
    /// ([`capyctl_store::Store::drain_stop_deadline`]). Otherwise as
    /// [`CoordinatorCommands::stop_instance`].
    pub fn drain_stop_instance(
        &self,
        principal: &str,
        deployment_id: &str,
        instance: u32,
        expected_revision: i64,
        key: &str,
        bound_ms: i64,
    ) -> Result<Option<OrdinaryStopReceipt>, CoordinatorCommandError> {
        self.stop_instance_inner(
            principal,
            deployment_id,
            instance,
            expected_revision,
            key,
            StopDeadline::DrainBound(bound_ms),
        )
    }

    fn stop_instance_inner(
        &self,
        principal: &str,
        deployment_id: &str,
        instance: u32,
        expected_revision: i64,
        key: &str,
        deadline: StopDeadline,
    ) -> Result<Option<OrdinaryStopReceipt>, CoordinatorCommandError> {
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        let store_error = |error: LifecycleError| {
            if matches!(
                error,
                LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
            ) {
                self.shared.fail_locked(&owner, error.to_string());
            }
            CoordinatorCommandError::Lifecycle(error)
        };
        // Resolved under the ownership lock, so a concurrent retry of the same
        // drain sees the Stop this one accepts and replays its deadline.
        let requested_deadline_ms = match deadline {
            StopDeadline::Exact(deadline) => deadline,
            StopDeadline::DrainBound(bound) => {
                let now = (self.shared.clock)()?;
                owner
                    .store()
                    .drain_stop_deadline(
                        owner.session(),
                        principal,
                        deployment_id,
                        instance,
                        key,
                        now,
                        bound,
                    )
                    .map_err(store_error)?
            }
        };
        if let Some(receipt) = owner
            .store()
            .instance_stop_command_receipt(
                owner.session(),
                principal,
                deployment_id,
                instance,
                expected_revision,
                key,
                requested_deadline_ms,
            )
            .map_err(store_error)?
        {
            return Ok(Some(receipt));
        }
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(CoordinatorError::Stopped("worker is not admitting cleanup".into()).into());
        }
        let now = (self.shared.clock)()?;
        let receipt = owner
            .store()
            .accept_instance_stop_command(
                owner.session(),
                principal,
                deployment_id,
                instance,
                expected_revision,
                key,
                now,
                requested_deadline_ms,
            )
            .map_err(store_error)?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(receipt)
    }

    /// ADR 0032 §7 (owner decision 7): when the open leases of `deployment_id`
    /// fill `limit` and every one is a cancellation held until its instance's
    /// next stop (none uncertain, none live), accept a restart of each
    /// instance holding them that is not already stopping: its verified stop,
    /// whose cleanup settles them, then a pending start the reconciliation
    /// places. Classified, accepted and journaled in one store transaction
    /// under the ownership lock, so concurrent callers never stop an instance
    /// twice. Never called on a timer.
    pub fn restart_for_held_requests(
        &self,
        deployment_id: &str,
        limit: usize,
    ) -> Result<
        capyctl_store::ordinary_lifecycle::held_restart::HeldRestartDecision,
        CoordinatorCommandError,
    > {
        use capyctl_store::ordinary_lifecycle::held_restart::HeldRestartDecision;
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(CoordinatorError::Stopped("worker is not admitting cleanup".into()).into());
        }
        let now = (self.shared.clock)()?;
        let decision = owner
            .store()
            .restart_for_held_requests(owner.session(), deployment_id, limit, now)
            .map_err(|error| {
                if matches!(
                    error,
                    LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
                ) {
                    self.shared.fail_locked(&owner, error.to_string());
                }
                CoordinatorCommandError::Lifecycle(error)
            })?;
        drop(owner);
        if matches!(&decision, HeldRestartDecision::Restarting { accepted } if !accepted.is_empty())
        {
            self.shared.wake.notify_one();
        }
        Ok(decision)
    }

    /// ADR 0032 §3: ask the engine of retained binding `binding_id` of
    /// `deployment_id` to abort CapyCTL's request `request_id` (its `rid`),
    /// through the binding's own driver: the SGLang adapter's keyed loopback
    /// `/abort_request` on this machine, the agent's abort operation on a
    /// host (`RemoteEngine::cancel_work`). Bounded; runs on the caller's task,
    /// never on the scheduler loop. Returns whether the abort was sent, which
    /// is never evidence that the engine stopped. The caller decides the lane
    /// is capable first.
    pub(crate) async fn abort_request(
        &self,
        deployment_id: &str,
        binding_id: &str,
        request_id: &str,
    ) -> bool {
        let driver = self
            .shared
            .retained
            .lock()
            .ok()
            .and_then(|retained| retained.get(binding_id).cloned());
        let Some(driver) = driver else {
            return false;
        };
        let member = capyctl_adapters::traits::MemberRef {
            deployment_id: deployment_id.to_owned(),
            member_id: binding_id.to_owned(),
        };
        let request = capyctl_adapters::traits::RequestRef {
            id: request_id.to_owned(),
        };
        matches!(
            tokio::time::timeout(
                REQUEST_ABORT_BOUND,
                driver.engine.cancel_work(&member, &request, false)
            )
            .await,
            Ok(Ok(_))
        )
    }

    /// SPEC §6.3 (W6): `delete deployment` removes a deployment whose cleanup
    /// is already verified, in one store transaction. Nothing is executed and no accounting is
    /// released: a deployment still holding a runtime, reservation, lease or
    /// unresolved step on any instance is refused (`RuntimeRetained`), and the
    /// operator stops it first. An exact retry returns the original receipt.
    pub fn delete(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<capyctl_store::delete::DeleteReceipt, CoordinatorCommandError> {
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        let now = (self.shared.clock)()?;
        owner
            .store()
            .accept_delete_command(
                owner.session(),
                principal,
                deployment_id,
                expected_revision,
                key,
                now,
                requested_deadline_ms,
            )
            .map_err(|error| {
                if matches!(
                    error,
                    LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
                ) {
                    self.shared.fail_locked(&owner, error.to_string());
                }
                CoordinatorCommandError::Lifecycle(error)
            })
    }

    fn stop_inner(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
        administrative: bool,
    ) -> Result<OrdinaryStopReceipt, CoordinatorCommandError> {
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        let store_error = |error: LifecycleError| {
            if matches!(
                error,
                LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
            ) {
                self.shared.fail_locked(&owner, error.to_string());
            }
            CoordinatorCommandError::Lifecycle(error)
        };
        if let Some(receipt) = owner
            .store()
            .ordinary_stop_command_receipt(
                owner.session(),
                principal,
                deployment_id,
                expected_revision,
                key,
                requested_deadline_ms,
            )
            .map_err(store_error)?
        {
            return Ok(receipt);
        }
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(CoordinatorError::Stopped("worker is not admitting cleanup".into()).into());
        }
        let now = (self.shared.clock)()?;
        let store = owner.store();
        let accept = if administrative {
            capyctl_store::Store::accept_administrative_stop_command
        } else {
            capyctl_store::Store::accept_ordinary_stop_command
        };
        let receipt = accept(
            store,
            owner.session(),
            principal,
            deployment_id,
            expected_revision,
            key,
            now,
            requested_deadline_ms,
        )
        .map_err(store_error)?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(receipt)
    }

    /// Accept a scoped command and return observation-only committed history.
    /// Principal authentication belongs to the trusted service caller.
    ///
    /// Owner decision Q5 (ADR 0013 §9): an explicit start targets every
    /// instance of the deployment, each placed on an eligible allowed host.
    pub fn start(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<StartReceipt, CoordinatorCommandError> {
        self.start_scoped(
            principal,
            deployment_id,
            capyctl_store::ordinary_lifecycle::placement::StartScope::All,
            expected_revision,
            key,
            requested_deadline_ms,
        )
    }

    /// Owner decision Q5: on-demand activation brings up one instance (the
    /// lowest-index one the operator did not stop that fits) and the rest only
    /// where they fit now; nothing is evicted.
    pub fn start_on_demand(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<StartReceipt, CoordinatorCommandError> {
        self.start_scoped(
            principal,
            deployment_id,
            capyctl_store::ordinary_lifecycle::placement::StartScope::OnDemand,
            expected_revision,
            key,
            requested_deadline_ms,
        )
    }

    /// Owner decision Q7: `start instance <n>`, placed like any other start.
    pub fn start_instance(
        &self,
        principal: &str,
        deployment_id: &str,
        instance: u32,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<StartReceipt, CoordinatorCommandError> {
        self.start_scoped(
            principal,
            deployment_id,
            capyctl_store::ordinary_lifecycle::placement::StartScope::Instance(instance),
            expected_revision,
            key,
            requested_deadline_ms,
        )
    }

    fn start_scoped(
        &self,
        principal: &str,
        deployment_id: &str,
        scope: capyctl_store::ordinary_lifecycle::placement::StartScope,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<StartReceipt, CoordinatorCommandError> {
        let instance = match scope {
            capyctl_store::ordinary_lifecycle::placement::StartScope::Instance(k) => Some(k),
            _ => None,
        };
        // Read before the owner lock: the source keeps its own state.
        let mut eligible = self.shared.observations.eligible_hosts();
        // Synchronous admission holds one existing observer slot only until the
        // receipt returns. There is no task or unbounded queue per command.
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            // PoisonError owns the guard; release it before fail reacquires.
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        let store_error = |error: LifecycleError| {
            if matches!(
                error,
                LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
            ) {
                self.shared.fail_locked(&owner, error.to_string());
            }
            CoordinatorCommandError::Lifecycle(error)
        };
        if let Some(receipt) = owner
            .store()
            .scoped_start_command_receipt(
                owner.session(),
                principal,
                deployment_id,
                instance,
                expected_revision,
                key,
                requested_deadline_ms,
            )
            .map_err(store_error)?
        {
            return Ok(receipt);
        }
        if !self.shared.accepting.load(Ordering::Acquire)
            || !self.shared.initializing.load(Ordering::Acquire)
        {
            return Err(self
                .shared
                .not_initializing("worker is not admitting Initialize")
                .into());
        }
        if let Some(configuration) = owner
            .store()
            .effective_configuration(deployment_id)
            .map_err(|error| CoordinatorError::Service(error.to_string()))?
        {
            if configuration.revision != expected_revision {
                return Err(LifecycleError::RevisionConflict.into());
            }
            (self.shared.start_prerequisites)(owner.store(), &configuration, &mut eligible)?;
        }
        let receipt = owner
            .store()
            .accept_scoped_start_command(
                owner.session(),
                principal,
                deployment_id,
                scope,
                expected_revision,
                key,
                (self.shared.clock)()?,
                requested_deadline_ms,
                eligible.as_ref(),
            )
            .map_err(store_error)?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(receipt)
    }

    /// SPEC §6.3 `park deployment` (W5): drain and park every READY instance
    /// at the declared tier. Refused (`Unsupported`) for a restart-only
    /// deployment or a host that opted out of deep parking.
    pub fn park(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<ResidencyReceipt, CoordinatorCommandError> {
        self.residency_command(false, |owner, now| {
            owner.store().accept_park_command(
                owner.session(),
                principal,
                deployment_id,
                expected_revision,
                key,
                now,
                requested_deadline_ms,
            )
        })
    }

    /// SPEC §6.3 `start deployment` on parked instances, and on-demand
    /// activation (owner decision Q5): restore the parked instances `scope`
    /// names in place, on the host each parked on. `None` when none is
    /// parked, so the caller starts cold instead.
    pub fn wake(
        &self,
        principal: &str,
        deployment_id: &str,
        scope: WakeScope,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<Option<ResidencyReceipt>, CoordinatorCommandError> {
        self.residency_command(true, |owner, now| {
            owner.store().accept_restore_command(
                owner.session(),
                principal,
                deployment_id,
                scope,
                expected_revision,
                key,
                now,
                requested_deadline_ms,
            )
        })
    }

    /// SPEC §6.3, §6.5 `preinitialize deployment` (W5): start, verify and
    /// park each instance in turn. Refused (`Unsupported`) for a
    /// restart-only deployment: it must fail rather than claim it prewarmed.
    pub fn preinitialize(
        &self,
        principal: &str,
        deployment_id: &str,
        expected_revision: i64,
        key: &str,
        requested_deadline_ms: i64,
    ) -> Result<PreinitializeReceipt, CoordinatorCommandError> {
        self.residency_command(true, |owner, now| {
            owner.store().accept_preinitialize_command(
                owner.session(),
                principal,
                deployment_id,
                expected_revision,
                key,
                now,
                requested_deadline_ms,
            )
        })
    }

    /// SPEC §6.5 (W5): the router saw a request for this instance (or, with
    /// no generation, for the deployment); the ready-idle timer restarts.
    pub fn note_activity(&self, deployment_id: &str, generation: Option<i64>) {
        let Ok(now) = (self.shared.clock)() else {
            return;
        };
        let Ok(mut activity) = self.shared.activity.lock() else {
            return;
        };
        // Bounded: entries a day old say nothing an idle timer needs.
        if activity.len() >= 4096 {
            activity.retain(|_, at| now.saturating_sub(*at) < 86_400_000);
            if activity.len() >= 4096 {
                activity.clear();
            }
        }
        activity.insert((deployment_id.to_owned(), generation.unwrap_or(-1)), now);
    }

    /// One residency command, accepted synchronously under the owned store.
    /// `increases` refuses it while the worker admits no Initialize (it waits
    /// on an uncertain launch), exactly as a start is refused then.
    fn residency_command<T>(
        &self,
        increases: bool,
        accept: impl FnOnce(&crate::ownership::OwnedCoordinatorState, i64) -> Result<T, LifecycleError>,
    ) -> Result<T, CoordinatorCommandError> {
        let _permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        if !self.shared.accepting.load(Ordering::Acquire)
            || (increases && !self.shared.initializing.load(Ordering::Acquire))
        {
            return Err(self
                .shared
                .not_initializing("worker is not admitting this command")
                .into());
        }
        let now = (self.shared.clock)()?;
        let receipt = accept(&owner, now).map_err(|error| {
            if matches!(
                error,
                LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
            ) {
                self.shared.fail_locked(&owner, error.to_string());
            }
            CoordinatorCommandError::Lifecycle(error)
        })?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(receipt)
    }
}

pub type CleanupFuture =
    Pin<Box<dyn Future<Output = Result<CleanupEvidence, CoordinatorError>> + Send>>;
/// Host-specific cleanup must return authenticated physical evidence. An adapter
/// shutdown acknowledgement or a local `/proc` lookup of a remote PID is not proof.
pub type CleanupExecutor = Arc<dyn Fn(CleanupExecutionContext) -> CleanupFuture + Send + Sync>;

/// SPEC §§3, 13: execution transport belongs below the existing durable lifecycle.
/// Construction supplies no arm/send authority; the worker still owns admission,
/// persistence, fencing, dispatch, completion, and uncertainty accounting.
pub struct ExecutionBinding {
    engine: Arc<dyn EngineAdapter>,
    cleanup: CleanupExecutor,
    settle: Option<SettlementExecutor>,
    lmcache: Option<Arc<capyctl_adapters::lmcache::LmcacheState>>,
    engine_tracing: Option<Arc<capyctl_adapters::engine_tracing::TracingReport>>,
}
impl ExecutionBinding {
    /// Remote bindings deliberately have no local process tools. Their cleanup
    /// callback must establish absence on the authenticated assigned host.
    pub fn remote(engine: Arc<dyn EngineAdapter>, cleanup: CleanupExecutor) -> Self {
        Self {
            engine,
            cleanup,
            settle: None,
            lmcache: None,
            engine_tracing: None,
        }
    }

    /// SPEC §§6, 13.2: how a launch that failed or went uncertain after arm is
    /// settled when this binding has no local process tools. Without one, such
    /// a launch pauses uncertain until an operator Stop resolves it.
    pub fn with_settlement(mut self, settle: SettlementExecutor) -> Self {
        self.settle = Some(settle);
        self
    }

    /// ADR 0033 (lifecycle design §10): the state the binding's engine fills
    /// with its host's LMCache report, read at Ready and at failure exactly
    /// as an embedded launch's (the record before Ready, the fallback).
    pub fn with_lmcache(mut self, state: Arc<capyctl_adapters::lmcache::LmcacheState>) -> Self {
        self.lmcache = Some(state);
        self
    }

    /// ADR 0037 §7: the report the binding's engine fills with its host's
    /// engine tracing decision, recorded before Ready.
    pub fn with_engine_tracing(
        mut self,
        report: Arc<capyctl_adapters::engine_tracing::TracingReport>,
    ) -> Self {
        self.engine_tracing = Some(report);
        self
    }
}

/// One armed launch whose outcome was lost, as a settlement must act on it.
///
/// `identities` are exactly what the binding recorded, which is the set the
/// returned evidence must prove gone; the store refuses any other set. The
/// deadline bounds the settlement's own control, not the launch's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettlementContext {
    pub fence: DeploymentFence,
    pub operation_id: String,
    pub step_id: String,
    pub binding_id: String,
    pub incarnation: String,
    pub identities: Vec<capyctl_domain::completion::ProcessIdentity>,
    pub deadline_ms: i64,
}

/// Settles a failed remote launch: terminate it on the authenticated host and
/// return that host's evidence that the owned launch is gone. An error, or no
/// answer, retains everything (SPEC §6.1).
pub type SettlementExecutor = Arc<dyn Fn(SettlementContext) -> CleanupFuture + Send + Sync>;
pub trait ExecutionBindings: Send + Sync {
    /// Check current host publications before any start is recorded. The caller
    /// holds the owner lock; implementations must use this store, not lock it.
    fn validate_start_prerequisites(
        &self,
        _store: &capyctl_store::Store,
        _configuration: &capyctl_store::deployments::EffectiveConfiguration,
        _eligible: &mut Option<std::collections::BTreeSet<String>>,
    ) -> Result<(), CoordinatorError> {
        Ok(())
    }
    fn resolve(&self, work: &InitializeWork) -> Result<ExecutionBinding, CoordinatorError>;
    /// SPEC §13.2 / T33: rebuild only an already-owned runtime for observation
    /// and cleanup. Never authorizes Initialize or a fresh process launch.
    fn resolve_retained(
        &self,
        work: &InitializeWork,
    ) -> Result<ExecutionBinding, CoordinatorError> {
        self.resolve(work)
    }
    /// ADR 0028 §8: the member hosts of a group, through their sessions. A
    /// resolver without enrolled hosts has none, and a group start is then
    /// refused before anything is reserved.
    fn groups(&self) -> Option<Arc<dyn crate::group_activation::GroupHosts>> {
        None
    }
}
impl<F> ExecutionBindings for F
where
    F: Fn(&InitializeWork) -> Result<ExecutionBinding, CoordinatorError> + Send + Sync,
{
    fn resolve(&self, work: &InitializeWork) -> Result<ExecutionBinding, CoordinatorError> {
        self(work)
    }
}

// Private bundle: the callbacks and the process tools belong to one immutable
// runtime binding, so cleanup and the failure path act on exactly the engine that
// was built for it.
struct Driver {
    engine: Arc<dyn EngineAdapter>,
    cleanup: Arc<dyn Fn(CleanupExecutionContext) -> CleanupFuture + Send + Sync>,
    /// Spec §3: the process tools this builder was given, when it owns the
    /// processes it launched. A builder that only talks to an engine somebody else
    /// started has none, and neither terminates anything.
    tools: Option<Arc<dyn OwnedProcessLaunch>>,
    /// SPEC §13.2: a remote builder's way to settle a failed launch through its
    /// authenticated host, in place of local process tools.
    settle: Option<SettlementExecutor>,
    /// ADR 0033 (lifecycle design §2.3): the launch's LMCache state, shared
    /// with its adapter (embedded) or filled from its host's report (remote):
    /// what Initialize did about the server, read at Ready and at failure.
    /// `None` for a launch planned before ADR 0033 and a group.
    lmcache: Option<Arc<capyctl_adapters::lmcache::LmcacheState>>,
    /// ADR 0037 §7: the launch's engine tracing decision, from its spec
    /// (embedded) or its host's result (remote), recorded before Ready so
    /// the router's lane and status read it. `None` when nothing decides it
    /// (an adopted launch, a test driver): nothing is recorded.
    engine_tracing: Option<Arc<capyctl_adapters::engine_tracing::TracingReport>>,
}

/// Builds the process tools for one launch around the association that records its
/// API identity, under the launch's spawn policy (ADR 0033 §10: no core dumps
/// and engine output in memory under `retention: zero`). The director owns
/// both: the builder never learns where identities are written (Spec §3).
pub type ToolsFactory = Arc<
    dyn Fn(
            Arc<dyn LaunchAssociation + Send + Sync>,
            capyctl_launchers::SpawnPolicy,
        ) -> Arc<dyn OwnedProcessLaunch>
        + Send
        + Sync,
>;

/// Records the API identity of a launch under the binding it belongs to, through
/// the coordinator's own owned state.
///
/// Spec §3: the durable launcher holds the child at a gate until this returns, so
/// a process that exists is a process capyctl has on record. Anything that cannot be
/// written is uncertain, never assumed written.
struct StoreAssociation {
    owner: SharedCoordinatorState,
    fence: DeploymentFence,
    binding_id: String,
}

impl LaunchAssociation for StoreAssociation {
    fn persist_api_identity(
        &self,
        identity: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<(), AssociationError> {
        let owner = self.owner.lock().map_err(|error| {
            drop(error);
            AssociationError::Uncertain("owner poisoned".into())
        })?;
        owner
            .store()
            .record_launch_identity(owner.session(), &self.fence, &self.binding_id, identity)
            .map_err(|error| AssociationError::Uncertain(error.to_string()))
    }

    /// ADR 0033 §3: the launch's LMCache server, recorded beside its engine
    /// before the server runs.
    fn persist_lmcache_identity(
        &self,
        identity: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<(), AssociationError> {
        self.persist_api_identity(identity)
    }

    /// ADR 0033 §§3, 9: the launch's server, stopped (proven gone by the
    /// tools) before its engine was spawned, leaves the binding's record.
    fn depart_lmcache_server(
        &self,
        server: &[capyctl_domain::completion::ProcessIdentity],
    ) -> Result<(), AssociationError> {
        let owner = self.owner.lock().map_err(|error| {
            drop(error);
            AssociationError::Uncertain("owner poisoned".into())
        })?;
        owner
            .store()
            .depart_lmcache_server(owner.session(), &self.fence, &self.binding_id, server)
            .map_err(|error| AssociationError::Uncertain(error.to_string()))
    }

    /// ADR 0033 §7 (lifecycle design §4.3): the engine a restart-park's
    /// restore step `wake` starts on the running server, recorded before it
    /// runs.
    fn persist_wake_api_identity(
        &self,
        wake: &str,
        identity: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<(), AssociationError> {
        let owner = self.owner.lock().map_err(|error| {
            drop(error);
            AssociationError::Uncertain("owner poisoned".into())
        })?;
        owner
            .store()
            .record_wake_identity(
                owner.session(),
                &self.fence,
                &self.binding_id,
                wake,
                identity,
            )
            .map_err(|error| AssociationError::Uncertain(error.to_string()))
    }
}

/// ADR 0033 (lifecycle design §2.3): the LMCache state a vLLM or SGLang spec
/// carries to its adapter.
pub(super) fn spec_lmcache(
    spec: &capyctl_adapters::resolve::AdapterSpec,
) -> Option<Arc<capyctl_adapters::lmcache::LmcacheState>> {
    match spec {
        capyctl_adapters::resolve::AdapterSpec::Vllm { lmcache, .. }
        | capyctl_adapters::resolve::AdapterSpec::Sglang { lmcache, .. } => lmcache.clone(),
        _ => None,
    }
}
/// Supplies what the lifecycle must not know: resolved credentials and the frozen
/// launch plan a binding was admitted against. Implemented by the application,
/// which owns credential storage.
pub trait EngineBindings: Send + Sync {
    /// Check boot-scoped launch evidence without constructing a launch or
    /// resolving credentials. Refusal leaves the start entirely unrecorded.
    fn validate_launch_prerequisites(
        &self,
        _effective: &capyctl_config::effective::EffectiveDeployment,
    ) -> Result<(), CoordinatorError> {
        Ok(())
    }
    fn spec(
        &self,
        work: &InitializeWork,
    ) -> Result<capyctl_adapters::resolve::AdapterSpec, CoordinatorError>;

    /// Reconstruct an already-owned runtime even without new-launch evidence.
    /// `local_adoption::NoLaunch` fences ordinary Initialize, but an adopted
    /// restart-parked runtime may relaunch on wake and needs current placement.
    fn spec_retained(
        &self,
        work: &InitializeWork,
    ) -> Result<capyctl_adapters::resolve::AdapterSpec, CoordinatorError> {
        self.spec(work)
    }

    /// The adapter one frozen binding is driven through.
    ///
    /// Resolution is the whole of it in production: the spec is built against the
    /// family the profile declares, and a spec for any other family is refused
    /// rather than quietly resolved. The step is a method rather than a fixed call
    /// so that a test can drive the lifecycle against an engine it controls without
    /// the coordinator gaining a second lane; everything before this point — the
    /// frozen plan, the stored per-launch key, the process tools — is the same work
    /// the product does.
    /// ADR 0014 §7 (WE3): the verifier that measures this host's checkpoints,
    /// when the bindings build engines that read one. A builder that drives no
    /// real engine (a test Fake) reads no checkpoint and has none.
    fn checkpoint_verifier(&self) -> Option<Arc<capyctl_agent::checkpoint::CheckpointVerifier>> {
        None
    }

    /// SPEC §8.2 / T21: called once the launch `incarnation`'s recorded
    /// processes are proved gone, so per-launch host state (its rendezvous
    /// directory) can be removed on verified evidence only.
    fn launch_gone(&self, _incarnation: &str) {}

    /// ADR 0008 (owner decision 2026-09-23): the engine installation the
    /// embedded host registered for `work`'s profile, measured again before
    /// each Initialize for drift. Bindings that keep no registration have none.
    fn installation(
        &self,
        _work: &InitializeWork,
    ) -> Option<Arc<crate::installation_gate::EmbeddedInstallation>> {
        None
    }

    fn adapter(
        &self,
        declared: Engine,
        spec: capyctl_adapters::resolve::AdapterSpec,
        tools: Arc<dyn OwnedProcessLaunch>,
    ) -> Result<Arc<dyn EngineAdapter>, CoordinatorError> {
        Ok(Arc::from(
            capyctl_adapters::resolve::resolve(declared, spec, Some(tools)).map_err(|error| {
                // The mapping must keep the real cause: a family mismatch, a
                // frozen-shape validation refusal and a construction failure
                // all land here, and "family" alone misdiagnoses a validation
                // refusal as a wiring bug (found live: an SGLang start failed
                // three times on a shape the journal could not name).
                CoordinatorError::Service(match error {
                    RuntimeError::Unsupported => {
                        "engine spec does not match the declared family".to_owned()
                    }
                    other => other.to_string(),
                })
            })?,
        ))
    }
}

/// Cleanup evidence for any engine family: the recorded processes are observed
/// gone. Anything short of every identity proven absent retains ownership, because
/// an unreadable or racing observation looks exactly like absence while the process
/// keeps holding device memory.
fn observed_gone(
    context: &CleanupExecutionContext,
    clock: &ServiceClock,
) -> Result<CleanupEvidence, CoordinatorError> {
    use capyctl_launchers::process_absence::{verify_gone, GoneProof};
    let observed_at_ms =
        clock().map_err(|_| CoordinatorError::Service("cleanup clock failed".into()))?;
    match verify_gone(&context.identities) {
        GoneProof::AllGone => Ok(CleanupEvidence {
            binding_id: context.binding_id.clone(),
            incarnation: context.incarnation.clone(),
            identities: context.identities.clone(),
            observed_at_ms,
            receipt: "every recorded process observed gone".into(),
        }),
        GoneProof::SomeAlive => Err(CoordinatorError::Service(
            "a recorded process is still alive; ownership is retained".into(),
        )),
        GoneProof::Indeterminate => Err(CoordinatorError::Service(
            "process absence could not be established; ownership is retained".into(),
        )),
        // SPEC §13.2 / T12: an exited process whose parent never waits for it
        // is reported, never read as alive or as gone.
        GoneProof::Unreaped => Err(CoordinatorError::Service(
            "a recorded process exited but its parent has not reaped it (a zombie); ownership is retained".into(),
        )),
    }
}

/// Cleanup for a builder that owns its processes: terminate the recorded group,
/// then prove it gone the same way every other family is proved.
///
/// Spec §5: the order matters. An engine's own report that it shut down is not
/// evidence, so the proof still runs, and it runs after the signal rather than
/// instead of it. The blocking signal and wait go to a blocking thread, so a slow
/// stop never holds an async worker for the length of a grace period.
fn terminate_then_prove_gone(
    tools: Arc<dyn OwnedProcessLaunch>,
    clock: ServiceClock,
    grace: Duration,
    bindings: Arc<dyn EngineBindings>,
) -> Arc<dyn Fn(CleanupExecutionContext) -> CleanupFuture + Send + Sync> {
    Arc::new(move |context| {
        let tools = tools.clone();
        let clock = clock.clone();
        let bindings = bindings.clone();
        Box::pin(async move {
            let identities = context.identities.clone();
            tokio::task::spawn_blocking(move || tools.terminate_owned(&identities, grace))
                .await
                .map_err(|_| CoordinatorError::Service("terminate task failed".into()))?
                .map_err(|error| CoordinatorError::Service(error.to_string()))?;
            let evidence = observed_gone(&context, &clock)?;
            // SPEC §8.2 / T21: only after every recorded process is proved
            // gone is the launch's per-launch host state removed.
            bindings.launch_gone(&context.incarnation);
            Ok(evidence)
        })
    })
}

type DriverFactory =
    Arc<dyn Fn(&InitializeWork) -> Result<Arc<Driver>, CoordinatorError> + Send + Sync>;

type StartPrerequisites = Arc<
    dyn Fn(
            &capyctl_store::Store,
            &capyctl_store::deployments::EffectiveConfiguration,
            &mut Option<std::collections::BTreeSet<String>>,
        ) -> Result<(), CoordinatorError>
        + Send
        + Sync,
>;

impl OwnedCoordinator {
    pub fn commands(&self) -> CoordinatorCommands {
        CoordinatorCommands {
            shared: self.shared.clone(),
        }
    }

    /// SPEC §§3, 13: share the same lifecycle worker and Store for host-scoped
    /// execution. Never instantiate local launchers or infer remote process absence.
    pub fn spawn_with_execution_bindings(
        owner: SharedCoordinatorState,
        observations: Arc<dyn ServiceObservation>,
        clock: ServiceClock,
        options: CoordinatorOptions,
        bindings: Arc<dyn ExecutionBindings>,
    ) -> Result<Self, CoordinatorError> {
        let groups = bindings.groups();
        let prerequisites = bindings.clone();
        let factory = |retained: bool| -> DriverFactory {
            let bindings = bindings.clone();
            Arc::new(move |work| {
                let binding = if retained {
                    bindings.resolve_retained(work)
                } else {
                    bindings.resolve(work)
                }?;
                Ok(Arc::new(Driver {
                    engine: binding.engine,
                    cleanup: binding.cleanup,
                    tools: None,
                    settle: binding.settle,
                    lmcache: binding.lmcache,
                    engine_tracing: binding.engine_tracing,
                }))
            })
        };
        Self::spawn_with(
            owner,
            observations,
            clock,
            options,
            factory(false),
            Some(factory(true)),
            None,
            groups,
            Arc::new(move |store, configuration, eligible| {
                prerequisites.validate_start_prerequisites(store, configuration, eligible)
            }),
        )
    }

    /// Spawn a coordinator that drives whichever engine family each binding
    /// declares, rather than the single Fake lane.
    ///
    /// The coordinator deliberately does not resolve secrets or frozen launch
    /// plans; `bindings` supplies those, so credential handling stays outside the
    /// lifecycle. Resolution then rejects a spec whose family differs from the one
    /// the runtime profile declares, because a profile's fingerprint, reserved-flag
    /// policy and operational evidence are only meaningful for the engine it names.
    ///
    /// Cleanup is proved the same way for every family: the recorded identities must
    /// be observed gone. An engine's own report that it shut down is not evidence
    /// that its processes released the device.
    pub fn spawn_resolved(
        owner: SharedCoordinatorState,
        observations: Arc<dyn ServiceObservation>,
        clock: ServiceClock,
        options: CoordinatorOptions,
        bindings: Arc<dyn EngineBindings>,
        tools_factory: ToolsFactory,
    ) -> Result<Self, CoordinatorError> {
        let cleanup_clock = clock.clone();
        let grace = options.terminate_grace;
        let factory_owner = owner.clone();
        let prerequisites = bindings.clone();
        let adoption = local_adoption::factory(
            owner.clone(),
            bindings.clone(),
            tools_factory.clone(),
            clock.clone(),
            grace,
        );
        Self::spawn_with(
            owner,
            observations,
            clock,
            options,
            Arc::new(move |work| {
                let declared = work.effective().profile.engine;
                if work.endpoint().is_empty() || work.credential_ref().is_empty() {
                    return Err(CoordinatorError::Service(
                        "frozen binding lacks an endpoint or credential reference".into(),
                    ));
                }
                let mut spec = bindings.spec(work)?;
                // SPEC §13.3: the keys the builder is about to use must already
                // be recoverable from the store, or a restart would leave an
                // engine running that nothing can authenticate against again.
                // The factory runs under the owner, so the same transaction
                // point is where the SGLang launch scope learns the session ULID
                // the private descriptor must name.
                {
                    let owner = factory_owner.lock().map_err(|error| {
                        drop(error);
                        CoordinatorError::Service("ownership mutex poisoned".into())
                    })?;
                    let store = owner.store();
                    if matches!(
                        spec,
                        capyctl_adapters::resolve::AdapterSpec::Tensorfold { .. }
                    ) {
                        let recorded = store.retained_processes().map_err(|error| {
                            CoordinatorError::Service(format!(
                                "retained launches could not be read: {error}"
                            ))
                        })?;
                        crate::engine_bindings::clear_stale_build_locks(&mut spec, &recorded);
                    }
                    match &mut spec {
                        capyctl_adapters::resolve::AdapterSpec::Vllm {
                            engine_key: Some(key),
                            admin_key,
                            ..
                        } => {
                            // SPEC §9.1 / T21, ADR 0012: the admin role is sealed
                            // beside the inference role, before the builder runs,
                            // so an adopted engine can still be parked and woken.
                            // The two keys must differ, or the guard would admit
                            // the inference key on the control routes.
                            if admin_key.as_deref() == Some(key.as_str()) {
                                return Err(CoordinatorError::Service(
                                    "the admin and inference engine keys are the same".into(),
                                ));
                            }
                            let roles =
                                std::iter::once((
                                    key.as_str(),
                                    capyctl_store::secrets::SecretRole::Inference,
                                ))
                                .chain(admin_key.as_deref().map(
                                    |admin| (admin, capyctl_store::secrets::SecretRole::Admin),
                                ));
                            for (key, role) in roles {
                                let sealed: [u8; 32] = hex::decode(key)
                                    .ok()
                                    .and_then(|bytes| bytes.try_into().ok())
                                    .ok_or_else(|| {
                                        CoordinatorError::Service(format!(
                                            "the {role:?} engine key is not 32 bytes"
                                        ))
                                    })?;
                                store
                                    .store_engine_key(
                                        work.binding_id(),
                                        work.incarnation(),
                                        &sealed,
                                        role,
                                    )
                                    .map_err(|error| {
                                        CoordinatorError::Service(format!(
                                            "the engine key was not stored: {error}"
                                        ))
                                    })?;
                            }
                        }
                        capyctl_adapters::resolve::AdapterSpec::Sglang {
                            inference,
                            admin,
                            session,
                            ..
                        } => {
                            *session = Some(owner.session().id().to_owned());
                            for (key, role) in [
                                (
                                    inference.as_str(),
                                    capyctl_store::secrets::SecretRole::Inference,
                                ),
                                (admin.as_str(), capyctl_store::secrets::SecretRole::Admin),
                            ] {
                                let sealed: [u8; 32] = hex::decode(key)
                                    .ok()
                                    .and_then(|bytes| bytes.try_into().ok())
                                    .ok_or_else(|| {
                                        CoordinatorError::Service(format!(
                                            "the {role:?} engine key is not 32 bytes"
                                        ))
                                    })?;
                                store
                                    .store_engine_key(
                                        work.binding_id(),
                                        work.incarnation(),
                                        &sealed,
                                        role,
                                    )
                                    .map_err(|error| {
                                        CoordinatorError::Service(format!(
                                            "the engine key was not stored: {error}"
                                        ))
                                    })?;
                            }
                        }
                        // ADR 0031 §7: a custom engine's one key, only when
                        // its manifest uses `{api_key}`, sealed as the
                        // inference role so adoption gives the running
                        // engine back exactly the key it holds.
                        capyctl_adapters::resolve::AdapterSpec::Custom {
                            api_key: Some(key),
                            ..
                        } => {
                            let sealed: [u8; 32] = hex::decode(key.as_str())
                                .ok()
                                .and_then(|bytes| bytes.try_into().ok())
                                .ok_or_else(|| {
                                    CoordinatorError::Service(
                                        "the custom engine key is not 32 bytes".into(),
                                    )
                                })?;
                            store
                                .store_engine_key(
                                    work.binding_id(),
                                    work.incarnation(),
                                    &sealed,
                                    capyctl_store::secrets::SecretRole::Inference,
                                )
                                .map_err(|error| {
                                    CoordinatorError::Service(format!(
                                        "the engine key was not stored: {error}"
                                    ))
                                })?;
                        }
                        _ => {}
                    }
                }
                // Spec §3: the association is built per launch and captures this
                // binding's own fence, so an identity can only ever be recorded
                // against the launch that produced it.
                let association: Arc<dyn LaunchAssociation + Send + Sync> =
                    Arc::new(StoreAssociation {
                        owner: factory_owner.clone(),
                        fence: work.fence().clone(),
                        binding_id: work.binding_id().to_owned(),
                    });
                // ADR 0033 §10: under `retention: zero` the launch's processes
                // start with no core dumps and their output in memory.
                let retention_zero = work.lmcache().is_some_and(|plan| plan.retention_zero);
                let tools = tools_factory(
                    association,
                    capyctl_launchers::SpawnPolicy {
                        no_core_dumps: retention_zero,
                        memory_logs: retention_zero,
                    },
                );
                // ADR 0033 (lifecycle design §2.3): the one state the adapter,
                // the launch-time check and this driver share.
                let lmcache = spec_lmcache(&spec);
                // ADR 0037 §7: the embedded launch's decision, from its spec.
                let engine_tracing = Some(Arc::new(
                    capyctl_adapters::engine_tracing::TracingReport::of(
                        spec.engine_tracing().outcome(),
                    ),
                ));
                let engine = bindings.adapter(declared, spec, tools.clone())?;
                // ADR 0014 §7 (WE3): the embedded host verifies the checkpoint
                // against the recorded digest before Initialize and Restore,
                // exactly as a remote host agent does.
                let engine = match bindings.checkpoint_verifier() {
                    Some(checkpoints) => crate::checkpoint_digests::CheckpointGate::new(
                        engine,
                        factory_owner.clone(),
                        checkpoints,
                        work,
                    ) as Arc<dyn EngineAdapter>,
                    None => engine,
                };
                // SPEC §§6.2, 9.1 / ADR 0008: a residency the engine cannot
                // honor is refused here, by the decision a host agent makes,
                // after the drift check and before the checkpoint is measured.
                let engine = crate::capability_gate::CapabilityGate::wrap(engine, work.effective());
                // ADR 0008: outermost, so a drifted installation under
                // `installation_drift: refuse` is refused before anything else.
                let engine = match bindings.installation(work) {
                    Some(installation) => crate::installation_gate::InstallationGate::new(
                        engine,
                        factory_owner.clone(),
                        installation,
                        work,
                        lmcache.clone(),
                    ) as Arc<dyn EngineAdapter>,
                    None => engine,
                };
                Ok(Arc::new(Driver {
                    engine,
                    cleanup: terminate_then_prove_gone(
                        tools.clone(),
                        cleanup_clock.clone(),
                        grace,
                        bindings.clone(),
                    ),
                    tools: Some(tools),
                    settle: None,
                    lmcache,
                    engine_tracing,
                }))
            }),
            None,
            Some(adoption),
            None,
            Arc::new(move |_, configuration, _| {
                let effective = capyctl_config::effective::decode_effective_snapshot(
                    &configuration.effective.to_string(),
                )
                .map_err(|_| CoordinatorError::Service("invalid frozen configuration".into()))?;
                prerequisites.validate_launch_prerequisites(&effective)
            }),
        )
    }

    /// A worker over a bare driver factory, with no adoption of either kind.
    #[cfg(test)]
    fn spawn(
        owner: SharedCoordinatorState,
        observations: Arc<dyn ServiceObservation>,
        clock: ServiceClock,
        options: CoordinatorOptions,
        factory: DriverFactory,
    ) -> Result<Self, CoordinatorError> {
        Self::spawn_with(
            owner,
            observations,
            clock,
            options,
            factory,
            None,
            None,
            None,
            Arc::new(|_, _, _| Ok(())),
        )
    }

    /// `remote_adoption` rebuilds retired sessions' remote launches at startup
    /// (SPEC §13.2). `local_adoption` lets an embedded worker adopt
    /// the Ready embedded launches its retired session left running (SPEC §4.3,
    /// P3); their dispatch stays closed until the local readiness supervisor
    /// collects fresh local proof.
    #[allow(clippy::too_many_arguments)]
    fn spawn_with(
        owner: SharedCoordinatorState,
        observations: Arc<dyn ServiceObservation>,
        clock: ServiceClock,
        options: CoordinatorOptions,
        factory: DriverFactory,
        remote_adoption: Option<DriverFactory>,
        local_adoption: Option<DriverFactory>,
        groups: Option<Arc<dyn crate::group_activation::GroupHosts>>,
        start_prerequisites: StartPrerequisites,
    ) -> Result<Self, CoordinatorError> {
        if options.poll_interval.is_zero()
            || options.poll_interval > Duration::from_secs(1)
            || options.protocol_timeout.is_zero()
            || options.protocol_timeout > Duration::from_secs(3600)
            || options.max_observers == 0
            || options.max_observers > 16384
            || options.max_attempts == 0
            || options.max_attempts > 16
            || options.retry_cooldown.is_zero()
            || options.retry_cooldown > Duration::from_secs(3600)
            // Spec §4: an Initialize bound below half a minute would fail every
            // real cold start, and one above two hours is no bound at all.
            || options.initialize_timeout < Duration::from_secs(30)
            || options.initialize_timeout > Duration::from_secs(7200)
            // Spec §5: cleanup terminates and then proves the group gone, all
            // inside `protocol_timeout`. A grace that leaves no room for the
            // proof would turn every Stop into a timeout, so it is refused here
            // rather than discovered on the first Stop.
            || options.terminate_grace < Duration::from_secs(1)
            || options.terminate_grace + Duration::from_secs(5) >= options.protocol_timeout
            // SPEC §6.5: an idle timer, when named, is a positive duration.
            || options.idle.ready_idle_ms.is_some_and(|ms| ms <= 0)
            || options.idle.parked_idle_ms.is_some_and(|ms| ms <= 0)
            // ADR 0015: at least one effect at a time, and a bound.
            // Owner decision 2026-09-23: a sampling period, when named, is
            // positive.
            || options.startup_sample_interval.is_some_and(|d| d.is_zero())
            || options.max_concurrent_effects == 0
            || options.max_concurrent_effects > 256
        {
            return Err(CoordinatorError::Invalid);
        }
        if !owner
            .lock()
            .map_err(|_| CoordinatorError::Service("ownership mutex poisoned".into()))?
            .claim_worker()
        {
            return Err(CoordinatorError::Stopped(
                "session already has an owned worker".into(),
            ));
        }
        // SPEC §6.5: idleness is never counted from before this worker ran.
        let started_ms = clock().unwrap_or(0);
        let shared = Arc::new(Shared {
            owner,
            observations: observations.clone(),
            start_prerequisites,
            clock,
            wake: Notify::new(),
            changed: Notify::new(),
            accepting: AtomicBool::new(true),
            cleanup_accepting: AtomicBool::new(true),
            shutdown_requested: AtomicBool::new(false),
            faulted: AtomicBool::new(false),
            initializing: AtomicBool::new(true),
            remote_adoption,
            local_adoption,
            observers: Arc::new(Semaphore::new(options.max_observers)),
            store_jobs: Arc::new(Semaphore::new(options.max_observers + 1)),
            retained: Mutex::new(BTreeMap::new()),
            paused: Mutex::new(BTreeMap::new()),
            deferrals: Mutex::new(BTreeMap::new()),
            activity: Mutex::new(BTreeMap::new()),
            started_ms,
            idle_checked_ms: std::sync::atomic::AtomicI64::new(i64::MIN),
            cancel_checked_ms: std::sync::atomic::AtomicI64::new(i64::MIN),
            options,
            groups,
            stalls: Default::default(),
            traces: Default::default(),
        });
        let (stop, stop_rx) = watch::channel(false);
        let (status_tx, status) = watch::channel(WorkerStatus::Running);
        let task_shared = shared.clone();
        let task = tokio::spawn(async move {
            let result = AssertUnwindSafe(run(
                task_shared.clone(),
                observations,
                factory,
                stop_rx,
                &status_tx,
            ))
            .catch_unwind()
            .await;
            let status = result.unwrap_or_else(|_| {
                WorkerStatus::Failed("worker panicked; durable arm retained".into())
            });
            task_shared.close_admission();
            status_tx.send_replace(status.clone());
            task_shared.changed.notify_waiters();
            status
        });
        Ok(Self {
            shared,
            stop,
            status,
            task: Some(task),
        })
    }

    /// Acceptance is synchronous and serialized with other Store transactions.
    /// Dropping the returned observer cannot cancel the accepted operation.
    pub fn start(
        &self,
        fence: &DeploymentFence,
        deadline_ms: i64,
    ) -> Result<InitializeObserver, CoordinatorError> {
        let mut eligible = self.shared.observations.eligible_hosts();
        let permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            // PoisonError owns the guard; release it before fail reacquires.
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        if !self.shared.accepting.load(Ordering::Acquire)
            || !self.shared.initializing.load(Ordering::Acquire)
        {
            return Err(CoordinatorError::Stopped(format!("{:?}", self.status())));
        }
        if let Some(configuration) = owner
            .store()
            .effective_configuration(&fence.deployment_id)
            .map_err(|error| CoordinatorError::Service(error.to_string()))?
        {
            (self.shared.start_prerequisites)(owner.store(), &configuration, &mut eligible)?;
        }
        let accepted = owner
            .store()
            .accept_start(owner.session(), fence, (self.shared.clock)()?, deadline_ms)
            .map_err(|error| self.shared.store_error(&owner, error))?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(InitializeObserver {
            operation_id: accepted.operation_id,
            step_id: accepted.step_id,
            shared: self.shared.clone(),
            _permit: permit,
        })
    }

    pub fn status(&self) -> WorkerStatus {
        self.status.borrow().clone()
    }

    /// The service supplies an authenticated principal and the exact accepted
    /// fence. A receipt retry observes its original operation only.
    pub fn stop(
        &self,
        principal: &str,
        fence: &DeploymentFence,
        key: &str,
        deadline_ms: i64,
    ) -> Result<CleanupObserver, CoordinatorError> {
        let permit = self
            .shared
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| CoordinatorError::Busy)?;
        let owner = self.shared.owner.lock().map_err(|error| {
            // PoisonError owns the guard; release it before fail reacquires.
            drop(error);
            self.shared.fail("ownership mutex poisoned")
        })?;
        if !self.shared.accepting.load(Ordering::Acquire) {
            return Err(CoordinatorError::Stopped(format!("{:?}", self.status())));
        }
        let receipt = owner
            .store()
            .accept_ordinary_cleanup(
                owner.session(),
                principal,
                fence,
                key,
                (self.shared.clock)()?,
                deadline_ms,
            )
            .map_err(|e| self.shared.store_error(&owner, e))?;
        drop(owner);
        self.shared.wake.notify_one();
        Ok(CleanupObserver {
            receipt,
            shared: self.shared.clone(),
            _permit: permit,
        })
    }

    pub async fn shutdown(mut self) -> Result<WorkerStatus, CoordinatorError> {
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        self.shared.close_admission();
        self.stop.send_replace(true);
        let status = self
            .task
            .take()
            .expect("owned task")
            .await
            .map_err(|_| CoordinatorError::Stopped("worker task failed".into()));
        // ADR 0015 invariant 6: a cancelled task can leave a Store job queued
        // on the blocking pool, holding the owned state. Wait for every such
        // job, so a returned shutdown holds nothing (a restart in the same
        // process can open the state at once). A closed queue has none left.
        let all = u32::try_from(self.shared.options.max_observers + 1).unwrap_or(u32::MAX);
        let _ = self.shared.store_jobs.acquire_many(all).await;
        status
    }
}
impl Drop for OwnedCoordinator {
    fn drop(&mut self) {
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        self.shared.close_admission();
        self.stop.send_replace(true);
    }
}

pub struct InitializeObserver {
    operation_id: String,
    step_id: String,
    shared: Arc<Shared>,
    _permit: OwnedSemaphorePermit,
}
impl InitializeObserver {
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }
    pub fn step_id(&self) -> &str {
        &self.step_id
    }

    /// Caller timeout affects only this read. The durable operation deadline is
    /// fixed at acceptance and is neither extended nor cancelled by this future.
    pub async fn wait(
        &self,
        caller_timeout: Duration,
    ) -> Result<InitializeStatus, CoordinatorError> {
        tokio::time::timeout(caller_timeout, async {
            loop {
                let step = self.step_id.clone();
                let status = self
                    .shared
                    .read(move |owner, now| {
                        owner.store().initialize_status(owner.session(), &step, now)
                    })
                    .await?;
                if !matches!(
                    status,
                    InitializeStatus::Planned | InitializeStatus::Armed | InitializeStatus::Expired
                ) {
                    return Ok(status);
                }
                if !self.shared.accepting.load(Ordering::Acquire) {
                    return Err(CoordinatorError::Stopped(
                        "worker halted; durable work retained".into(),
                    ));
                }
                tokio::select! {
                    _ = self.shared.changed.notified() => {},
                    _ = tokio::time::sleep(self.shared.options.poll_interval) => {},
                }
            }
        })
        .await
        .map_err(|_| CoordinatorError::CallerTimeout)?
    }
}

pub struct CleanupObserver {
    receipt: OrdinaryCleanupReceipt,
    shared: Arc<Shared>,
    _permit: OwnedSemaphorePermit,
}
impl CleanupObserver {
    pub fn receipt(&self) -> &OrdinaryCleanupReceipt {
        &self.receipt
    }
    pub fn operation_id(&self) -> &str {
        &self.receipt.operation_id
    }
    pub fn step_id(&self) -> &str {
        &self.receipt.step_id
    }

    /// Cancellation and caller deadlines affect observation only.
    pub async fn wait(
        &self,
        caller_timeout: Duration,
    ) -> Result<OrdinaryCleanupStatus, CoordinatorError> {
        tokio::time::timeout(caller_timeout, async {
            loop {
                let step = self.receipt.step_id.clone();
                let status = self
                    .shared
                    .read(move |owner, now| {
                        owner
                            .store()
                            .ordinary_cleanup_status(owner.session(), &step, now)
                    })
                    .await?;
                if !matches!(
                    status,
                    OrdinaryCleanupStatus::Planned | OrdinaryCleanupStatus::Armed
                ) {
                    return Ok(status);
                }
                if !self.shared.accepting.load(Ordering::Acquire) {
                    return Err(CoordinatorError::Stopped(
                        "worker halted; cleanup arm retained".into(),
                    ));
                }
                tokio::select! {
                    _ = self.shared.changed.notified() => {},
                    _ = tokio::time::sleep(self.shared.options.poll_interval) => {},
                }
            }
        })
        .await
        .map_err(|_| CoordinatorError::CallerTimeout)?
    }
}

impl Shared {
    /// Why an activation is not admitted, read under the owner mutex: a
    /// running worker that holds activations for an unproven stop or an
    /// uncertain launch is `Paused` (retry once it settles); otherwise the
    /// worker is closing or closed (`Stopped`).
    fn not_initializing(&self, stopped: &str) -> CoordinatorError {
        if self.accepting.load(Ordering::Acquire)
            && !self.shutdown_requested.load(Ordering::Acquire)
            && !self.paused_is_empty()
        {
            return CoordinatorError::Paused(
                "a stop or launch is not yet confirmed on its host".into(),
            );
        }
        CoordinatorError::Stopped(stopped.into())
    }

    fn close_admission(&self) {
        // Serialize closure with the entire command lookup/check/commit boundary.
        // Recover a poisoned guard only to close admission, never to access Store.
        let _owner = self.owner.lock().unwrap_or_else(|error| error.into_inner());
        self.accepting.store(false, Ordering::Release);
        self.cleanup_accepting.store(false, Ordering::Release);
    }

    fn fail(&self, message: impl Into<String>) -> CoordinatorError {
        let owner = self.owner.lock().unwrap_or_else(|error| error.into_inner());
        self.fail_locked(&owner, message)
    }

    // Callers already holding the owned Store mutex must not acquire it again.
    fn fail_locked(
        &self,
        _owner: &crate::ownership::OwnedCoordinatorState,
        message: impl Into<String>,
    ) -> CoordinatorError {
        self.faulted.store(true, Ordering::Release);
        self.accepting.store(false, Ordering::Release);
        self.cleanup_accepting.store(false, Ordering::Release);
        self.wake.notify_one();
        CoordinatorError::Service(message.into())
    }
    fn store_error(
        &self,
        owner: &crate::ownership::OwnedCoordinatorState,
        error: LifecycleError,
    ) -> CoordinatorError {
        if matches!(
            error,
            LifecycleError::Sql(_) | LifecycleError::CorruptStoredData
        ) {
            self.fail_locked(owner, error.to_string())
        } else {
            CoordinatorError::Service(error.to_string())
        }
    }
    async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        action: impl FnOnce(&crate::ownership::OwnedCoordinatorState, i64) -> Result<T, LifecycleError>
            + Send
            + 'static,
    ) -> Result<T, CoordinatorError> {
        let shared = self.clone();
        self.with_owner(move |owner| {
            let now = (shared.clock)()?;
            action(owner, now).map_err(|error| shared.store_error(owner, error))
        })
        .await
    }

    async fn with_owner<T: Send + 'static>(
        self: &Arc<Self>,
        action: impl FnOnce(&crate::ownership::OwnedCoordinatorState) -> Result<T, CoordinatorError>
            + Send
            + 'static,
    ) -> Result<T, CoordinatorError> {
        // The blocking job keeps its permit even if the awaiting observer is
        // cancelled. Repeated tiny caller timeouts cannot enqueue unlimited jobs.
        let permit = self
            .store_jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| self.fail("Store job queue closed"))?;
        let shared = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Dropped before the permit, so a waiter that holds every permit
            // (shutdown) knows this job no longer holds the owned state.
            let shared = shared;
            let owner = shared.owner.lock().map_err(|error| {
                drop(error);
                shared.fail("ownership mutex poisoned")
            })?;
            action(&owner)
        })
        .await
        .map_err(|_| self.fail("Store task panicked"))?
    }
}

/// A retained uncertain binding this worker waits on before admitting
/// Initialize (ADR 0015: one entry per paused binding).
struct Paused {
    binding: String,
    status: WorkerStatus,
    /// A remote launch the worker keeps settling, and when it next tries.
    retry: Option<(native_failure::LaunchRef, tokio::time::Instant)>,
}
impl Paused {
    fn due(&self) -> Option<native_failure::LaunchRef> {
        self.retry
            .as_ref()
            .filter(|(_, at)| tokio::time::Instant::now() >= *at)
            .map(|(launch, _)| launch.clone())
    }
    fn retry_later(&mut self, after: Duration) {
        if let Some((_, at)) = self.retry.as_mut() {
            *at = tokio::time::Instant::now() + after;
        }
    }
}

/// SPEC §17: what a reconciliation pass did is recorded, one entry each.
async fn journal_reconciled(
    shared: &Arc<Shared>,
    done: &[capyctl_store::ordinary_lifecycle::reconcile::Reconciled],
) {
    use capyctl_store::ordinary_lifecycle::reconcile::Reconciled;
    let entries: Vec<(Option<String>, &'static str, String)> = done
        .iter()
        .map(|action| match action {
            Reconciled::Stopped { deployment_id, instance, operation_id, reason } => (
                Some(operation_id.clone()),
                "instance_stop_requested",
                format!("deployment {deployment_id}: instance {instance} stops ({reason}); cleanup completes only on gone evidence"),
            ),
            Reconciled::Started { deployment_id, instance, operation_id } => (
                Some(operation_id.clone()),
                "instance_start_placed",
                format!("deployment {deployment_id}: pending instance {instance} was placed and started"),
            ),
            Reconciled::Deferred { deployment_id, instance, reason } => (
                None,
                "instance_start_deferred",
                format!("deployment {deployment_id}: instance {instance} fits no allowed host yet ({reason})"),
            ),
            Reconciled::Expired { deployment_id, instance } => (
                None,
                "instance_start_expired",
                format!("deployment {deployment_id}: instance {instance} was not placed before its start deadline"),
            ),
            Reconciled::Retired { deployment_id, instance } => (
                None,
                "instance_retired",
                format!("deployment {deployment_id}: retired instance {instance} holds nothing and was removed"),
            ),
        })
        .collect();
    let _ = shared
        .with_owner(move |owner| {
            for (operation, state, evidence) in &entries {
                owner
                    .store()
                    .record_journal(None, operation.as_deref(), Some(state), evidence)
                    .map_err(|error| CoordinatorError::Service(error.to_string()))?;
            }
            Ok(())
        })
        .await;
}

/// Append one journal entry naming the deployment and why its attempt failed.
///
/// SPEC §17: failures are recorded. The journal is evidence only: it releases
/// nothing, advances no epoch and replays no dispatch, so a journal that cannot
/// be written must not turn a recorded failure into a different outcome.
async fn journal_failure(
    shared: &Arc<Shared>,
    deployment_id: &str,
    operation_id: &str,
    state: &str,
    reason: &str,
) {
    let evidence = format!("deployment {deployment_id}: {reason}");
    let operation = operation_id.to_owned();
    let state = state.to_owned();
    let _ = shared
        .with_owner(move |owner| {
            owner
                .store()
                .record_journal(None, Some(&operation), Some(&state), &evidence)
                .map_err(|error| CoordinatorError::Service(error.to_string()))
        })
        .await;
}

fn remaining(shared: &Shared, deadline: i64) -> Result<Duration, CoordinatorError> {
    let now = (shared.clock)()?;
    if now < 0 || now >= deadline {
        return Err(CoordinatorError::Service(
            "accepted deadline elapsed".into(),
        ));
    }
    Ok(Duration::from_millis((deadline - now) as u64).min(shared.options.protocol_timeout))
}

/// The first device domain of `controls` with no observation in `observed`.
fn unobserved_device<'a>(
    controls: &'a capyctl_config::resource_controls::ResourceControls,
    observed: &[MemoryObservation],
) -> Option<&'a str> {
    controls
        .domains
        .iter()
        .filter(|(_, domain)| domain.memory == capyctl_config::effective::DomainMemory::Device)
        .map(|(id, _)| id.as_str())
        .find(|id| !observed.iter().any(|o| o.domain == *id))
}

fn fresh(observations: &[MemoryObservation], now: i64, ttl: i64) -> bool {
    !observations.is_empty()
        && observations.len() <= 1024
        && ttl > 0
        && observations
            .iter()
            .all(|o| o.sampled_at_ms >= 0 && o.sampled_at_ms <= now && now - o.sampled_at_ms <= ttl)
}

/// SPEC §8.2 / ADR 0014 A25 / T52: a retained remote revision cannot change
/// its denominator. Domain observations cannot identify why capacity changed.
fn check_fixed_share_observation(
    effective: &capyctl_config::effective::EffectiveDeployment,
    observed: &[MemoryObservation],
    now: i64,
    ttl: i64,
) -> Result<(), CoordinatorError> {
    let Some(share) = effective
        .engine_config
        .memory()
        .share
        .filter(|_| effective.ready_device_allocation().is_none())
    else {
        return Ok(());
    };
    let domain = effective
        .resources
        .ready
        .allocations
        .first()
        .map(|allocation| allocation.domain.as_str());
    let mut matching = observed
        .iter()
        .filter(|observation| Some(observation.domain.as_str()) == domain);
    let observation = matching
        .next()
        .filter(|observation| {
            observation.capacity_bytes > 0
                && observation.available_bytes >= 0
                && observation.available_bytes <= observation.capacity_bytes
                && fresh(std::slice::from_ref(*observation), now, ttl)
                && matching.next().is_none()
        })
        .ok_or_else(|| {
            service(
        "fixed_share_capacity_unobserved: a fresh unified memory domain observation is required"
    )
        })?;
    if share.total_bytes != observation.capacity_bytes {
        return Err(service(format!(
            "fixed_share_memory_total_changed: observed memory capacity changed from {} to {} bytes since the deployment was made; deploy it again",
            share.total_bytes, observation.capacity_bytes,
        )));
    }
    Ok(())
}

/// Owner decision 2026-09-23: the startup peak of one Initialize, by memory
/// domain. On one pool it is the largest drop in its host's published
/// availability of that pool below what was available when it armed. ADR 0019
/// §3: on a discrete GPU the cold phase charges the card and host RAM apart,
/// so each is measured on its own from what the launch's own processes held:
/// the GPU memory the driver attributes to them on the card, their resident
/// pages (`RssAnon` + `RssShmem`) in host RAM. Other memory on the card or in
/// host RAM is not the launch's, so an availability drop cannot stand in.
///
/// ADR 0014 amendment A12: samples are kept until the engine answers, so that
/// those taken while it reported a kernel build can be left out, and on a
/// discrete GPU so that they can be matched to the processes it reports.
struct StartupPeak {
    measure: Option<capyctl_config::effective::StartupMeasure>,
    /// `(available_bytes, sampled_at_ms)` of the pool when the start armed;
    /// on a discrete GPU, only `sampled_at_ms` (the card's) matters.
    baseline: Option<(i64, i64)>,
    /// One pool: `(sampled_at_ms, available_bytes)`, one per distinct sample.
    samples: Vec<(i64, i64)>,
    /// A discrete GPU: `(sampled_at_ms, processes)`, one per distinct sample.
    residents: Vec<(i64, Vec<ProcessResident>)>,
}

/// Samples one Initialize keeps. The coordinator's 3600 s ceiling at the
/// default 1 s interval stays below it; later samples are dropped.
const MAX_STARTUP_SAMPLES: usize = 8192;
/// Processes one discrete sample keeps. A host reports its GPU processes, a
/// handful; a sample naming more keeps the first ones.
const MAX_SAMPLED_PROCESSES: usize = 64;

impl StartupPeak {
    fn new(work: &InitializeWork, baseline: &[MemoryObservation]) -> Self {
        use capyctl_config::effective::StartupMeasure;
        let effective = work.effective();
        let measure = capyctl_config::effective::startup_measure(effective).or_else(|| {
            // SPEC §8.2 / T52: declared startup bytes are not replaceable, but
            // fixed-share starts still observe their charge before Ready.
            effective.engine_config.memory().share?;
            let allocations = &effective.resources.cold.allocations;
            if let [pool] = allocations.as_slice() {
                return Some(StartupMeasure::Pool {
                    domain: pool.domain.clone(),
                });
            }
            let domain = |memory| {
                allocations
                    .iter()
                    .find(|allocation| {
                        effective
                            .host
                            .domains
                            .get(&allocation.domain)
                            .is_some_and(|policy| policy.memory == memory)
                    })
                    .map(|allocation| allocation.domain.clone())
            };
            Some(StartupMeasure::Domains {
                device: domain(capyctl_config::effective::DomainMemory::Device)?,
                host: domain(capyctl_config::effective::DomainMemory::Distinct)?,
            })
        });
        let timed = match &measure {
            Some(
                StartupMeasure::Pool { domain } | StartupMeasure::Domains { device: domain, .. },
            ) => Some(domain),
            None => None,
        };
        let baseline = timed.and_then(|domain| {
            baseline
                .iter()
                .find(|o| &o.domain == domain)
                .map(|o| (o.available_bytes, o.sampled_at_ms))
        });
        Self {
            measure,
            baseline,
            samples: Vec::new(),
            residents: Vec::new(),
        }
    }

    /// Whether a sample needs the host's processes (a discrete GPU).
    fn by_process(&self) -> bool {
        matches!(
            self.measure,
            Some(capyctl_config::effective::StartupMeasure::Domains { .. })
        )
    }

    /// Take one sample. Only an observation sampled after the baseline counts.
    fn sample(&mut self, observed: &[MemoryObservation], residents: &[ProcessResident]) {
        use capyctl_config::effective::StartupMeasure;
        let (Some(measure), Some((_, since))) = (&self.measure, self.baseline) else {
            return;
        };
        match measure {
            StartupMeasure::Pool { domain } => {
                if let Some(o) = observed.iter().find(|o| {
                    &o.domain == domain && o.sampled_at_ms > since && o.available_bytes >= 0
                }) {
                    // A host that has not published since the last tick repeats it.
                    if self.samples.last() == Some(&(o.sampled_at_ms, o.available_bytes))
                        || self.samples.len() >= MAX_STARTUP_SAMPLES
                    {
                        return;
                    }
                    self.samples.push((o.sampled_at_ms, o.available_bytes));
                }
            }
            StartupMeasure::Domains { device, host } => {
                // A sample needs a card reading taken after the arm. It is
                // dated by the later of the card and host readings: the
                // processes are sampled after the availability they come with
                // (ADR 0007).
                let reading = |domain: &str| {
                    observed
                        .iter()
                        .find(|o| o.domain == domain)
                        .map(|o| o.sampled_at_ms)
                };
                let (Some(card), Some(ram)) = (reading(device), reading(host)) else {
                    return;
                };
                if card <= since {
                    return;
                }
                let at = card.max(ram);
                let processes: Vec<ProcessResident> = residents
                    .iter()
                    .take(MAX_SAMPLED_PROCESSES)
                    .cloned()
                    .collect();
                if self
                    .residents
                    .last()
                    .is_some_and(|(last, held)| *last == at && *held == processes)
                    || self.residents.len() >= MAX_STARTUP_SAMPLES
                {
                    return;
                }
                self.residents.push((at, processes));
            }
        }
    }

    /// ADR 0033 §6 (lifecycle design §7): the most host RAM (anonymous and
    /// shared pages) and GPU memory the LMCache `server` group held in one
    /// sample taken while the engine started (a discrete GPU's samples name
    /// each process); `(0, 0)` with none.
    fn server_residency(
        &self,
        server: &[capyctl_domain::completion::ProcessIdentity],
    ) -> (i64, i64) {
        let ours = |r: &ProcessResident| {
            server
                .iter()
                .any(|i| i.pid == r.pid && i.boot_id == r.boot_id && i.start_ticks == r.start_ticks)
        };
        self.residents
            .iter()
            .map(|(_, processes)| {
                processes
                    .iter()
                    .filter(|r| ours(r))
                    .fold((0_i64, 0_i64), |(h, d), r| {
                        (
                            h.saturating_add(r.host_bytes.max(0)),
                            d.saturating_add(r.device_bytes.max(0)),
                        )
                    })
            })
            .fold((0, 0), |(h, d), (sh, sd)| (h.max(sh), d.max(sd)))
    }

    /// The measured peak of each domain, when a fresh sample outside every
    /// kernel build the engine reported measured one. ADR 0014 amendment A12:
    /// a compiler's memory is the build's, not the engine's. On one pool, the
    /// largest drop in availability; on a discrete GPU, the most the launch's
    /// own processes (`identities`, as the engine reported them at Ready) held
    /// on each domain. ADR 0033 §6 (lifecycle design §7): the LMCache server
    /// is not the engine: on one pool its charge (`server_bytes`, the pool
    /// and device allowance, allocated before it answered) comes off the
    /// drop; on a discrete GPU only the engine's own processes count.
    fn peaks(
        &self,
        builds: &[capyctl_domain::completion::KernelBuild],
        identities: &[capyctl_domain::completion::ProcessIdentity],
        server_bytes: i64,
    ) -> BTreeMap<String, i64> {
        use capyctl_config::effective::StartupMeasure;
        let outside = |at: i64| !builds.iter().any(|build| build.covers(at));
        let mut peaks = BTreeMap::new();
        let (Some(measure), Some((available, _))) = (&self.measure, self.baseline) else {
            return peaks;
        };
        match measure {
            StartupMeasure::Pool { domain } => {
                if let Some(drop) = self
                    .samples
                    .iter()
                    .filter(|(at, _)| outside(*at))
                    .map(|(_, bytes)| *bytes)
                    .min()
                    .and_then(|lowest| available.checked_sub(lowest))
                    .map(|drop| drop.saturating_sub(server_bytes.max(0)))
                    .filter(|drop| *drop > 0)
                {
                    peaks.insert(domain.clone(), drop);
                }
            }
            StartupMeasure::Domains { device, host } => {
                let ours = |r: &&ProcessResident| {
                    identities.iter().any(|i| {
                        !i.is_lmcache()
                            && i.pid == r.pid
                            && i.boot_id == r.boot_id
                            && i.start_ticks == r.start_ticks
                    })
                };
                for (domain, on_card) in [(device, true), (host, false)] {
                    let most = self
                        .residents
                        .iter()
                        .filter(|(at, _)| outside(*at))
                        .filter_map(|(_, processes)| {
                            let held: Vec<&ProcessResident> =
                                processes.iter().filter(ours).collect();
                            if on_card {
                                per_gpu_peak(&held)
                            } else {
                                held.iter()
                                    .try_fold(0_i64, |sum, r| sum.checked_add(r.host_bytes.max(0)))
                            }
                        })
                        .max()
                        .filter(|most| *most > 0);
                    if let Some(most) = most {
                        peaks.insert(domain.clone(), most);
                    }
                }
            }
        }
        peaks
    }
}

/// ADR 0035 §§3, 8: the device figure of one startup sample of the launch's
/// own processes: the most any one GPU held, each GPU's bytes summed over the
/// processes. A launch on N GPUs records the largest per-GPU peak (the GPUs
/// are identical), never their sum. On one GPU this is today's figure; a
/// reading without per-GPU figures (an older host) counts toward one GPU.
fn per_gpu_peak(processes: &[&ProcessResident]) -> Option<i64> {
    let mut per_gpu: BTreeMap<&str, i64> = BTreeMap::new();
    for process in processes {
        if process.per_device.is_empty() {
            let held = per_gpu.entry("").or_default();
            *held = held.checked_add(process.device_bytes.max(0))?;
            continue;
        }
        for reading in &process.per_device {
            let held = per_gpu.entry(reading.device.as_str()).or_default();
            *held = held.checked_add(i64::try_from(reading.bytes).ok()?)?;
        }
    }
    Some(per_gpu.into_values().max().unwrap_or(0))
}

/// ADR 0037 §5: a failed lifecycle effect's closed code, never its text (a
/// host's refusal or an engine's summary may quote what it was given).
fn runtime_code(error: &RuntimeError) -> &'static str {
    match error {
        RuntimeError::Missing => "runtime_missing",
        RuntimeError::StaleRevision => "stale_revision",
        RuntimeError::Unsupported => "unsupported",
        RuntimeError::Uncertain(_) => "uncertain",
        RuntimeError::Refused(_) => "refused",
        RuntimeError::LaunchFailed(_) => "launch_failed",
        RuntimeError::ReloadFailed(_) => crate::wake_canary::WAKE_RELOAD_FAILED,
    }
}

/// ADR 0037 §5: a failed step's closed code, never the error's text.
pub(super) fn step_code(error: &CoordinatorError) -> &'static str {
    match error {
        CoordinatorError::Stopped(_) => "stopped",
        CoordinatorError::Paused(_) => "paused",
        CoordinatorError::Busy => "busy",
        CoordinatorError::CallerTimeout => "caller_timeout",
        CoordinatorError::PlacementInventoryUnpublished => "placement_inventory_unpublished",
        CoordinatorError::PlacementInventoryUnavailable => "placement_inventory_unavailable",
        CoordinatorError::PlacementInventoryChanged => "placement_inventory_changed",
        CoordinatorError::Service(reason)
            if reason.starts_with("fixed_share_memory_total_changed:") =>
        {
            "fixed_share_memory_total_changed"
        }
        CoordinatorError::Service(reason)
            if reason.starts_with("fixed_share_total_exceeds_ceiling:") =>
        {
            "fixed_share_total_exceeds_ceiling"
        }
        CoordinatorError::Service(reason)
            if reason.starts_with("fixed_share_capacity_unobserved:") =>
        {
            "fixed_share_capacity_unobserved"
        }
        CoordinatorError::Service(_) => "service_failed",
        CoordinatorError::Invalid => "invalid",
        CoordinatorError::Deferred(_) => "deferred",
    }
}

async fn drive(
    shared: &Arc<Shared>,
    work: &InitializeWork,
    source: &dyn ServiceObservation,
    factory: &DriverFactory,
    stop: &mut watch::Receiver<bool>,
    contended: &AtomicBool,
    trace: &crate::activation_trace::StepParent,
) -> Result<(), CoordinatorError> {
    // SPEC R01/T49; ADR 0038 amendment: stored pre-holdout revisions still
    // decode, but cannot launch locally or remotely. Refuse before probes,
    // driver construction, reclamation or resource reservation.
    capyctl_config::registration::check_release_availability(work.effective().profile.engine)
        .map_err(|error| {
            CoordinatorError::Service(RuntimeError::Refused(error.to_string()).to_string())
        })?;
    // ADR 0037 §4: `capyctl.reserve` is the start's admission: the host's
    // fresh observation, reclaiming parked instances, and the armed
    // reservation. A step left by an early return ends failed.
    let reserve = trace.step(capyctl_trace::Name::Reserve);
    let bound = remaining(shared, work.deadline_ms())?;
    let (observed, residents) = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown before arm".into())),
        result = tokio::time::timeout(bound, source.observe_with_residents(work.effective().host.name.clone())) => result.map_err(|_| CoordinatorError::Service("observation timeout".into()))??,
    };
    if observed.is_empty()
        || observed.len() > 1024
        || observed
            .iter()
            .any(|o| !work.policy().controls.domains.contains_key(&o.domain))
    {
        return Err(CoordinatorError::Service(
            "invalid bounded service observation".into(),
        ));
    }
    // SPEC §7.2 / ADR 0019 (T29): a device domain whose GPU could not be read
    // has no observation. Its memory is unknown, so admission closes there;
    // it is never admitted against host RAM, and nothing reserved is released.
    if let Some(domain) = unobserved_device(&work.policy().controls, &observed) {
        return Err(CoordinatorError::Service(format!(
            "device_unobserved: device memory domain {domain} has no observation"
        )));
    }
    check_fixed_share_observation(
        work.effective(),
        &observed,
        (shared.clock)()?,
        work.policy().controls.observation_ttl_ms,
    )?;
    remaining(shared, work.deadline_ms())?;
    let driver = factory(work)?;
    let controls = &work.policy().controls;
    let limits: Vec<_> = controls
        .domains
        .iter()
        .map(|(domain, d)| MemoryLimit {
            domain: domain.clone(),
            managed_bytes: d.managed_limit,
            free_reserve_bytes: d.free_reserve,
            reserve_absorbs_unmanaged: d.memory == capyctl_config::effective::DomainMemory::Device,
            host_kv_bytes: d.host_kv_limit,
            parked_bytes: d.parked_limit,
        })
        .collect();
    let step = work.step_id().to_owned();
    let ttl = controls.observation_ttl_ms;
    let max_parked = controls.max_parked as usize;
    // SPEC §6.5 (W5): a start that does not fit first reclaims the least
    // recently parked instances on its host; it waits, planned, meanwhile.
    let (reclaim_step, reclaim_observed, reclaim_limits, reclaim_residents) = (
        step.clone(),
        observed.clone(),
        limits.clone(),
        residents.clone(),
    );
    if let Some(reason) = shared
        .read(move |owner, now| {
            owner.store().reclaim_for_start_with_residents(
                owner.session(),
                &reclaim_step,
                capyctl_scheduler::residency::AdmissionContext::new(
                    &reclaim_observed,
                    &reclaim_limits,
                    now,
                    ttl,
                    max_parked,
                ),
                &reclaim_residents,
            )
        })
        .await?
    {
        reserve.fail("deferred");
        return Err(CoordinatorError::Deferred(reason));
    }
    let arm_observed = observed.clone();
    if *stop.borrow() || !shared.accepting.load(Ordering::Acquire) {
        return Err(CoordinatorError::Stopped("shutdown before arm".into()));
    }
    remaining(shared, work.deadline_ms())?;
    let (result, context) = shared
        .read(move |owner, now| {
            owner.store().arm_initialize_with_residents(
                owner.session(),
                &step,
                capyctl_scheduler::residency::AdmissionContext::new(
                    &arm_observed,
                    &limits,
                    now,
                    ttl,
                    max_parked,
                ),
                &residents,
            )
        })
        .await?;
    if !permits_send(&result) {
        return Err(CoordinatorError::Service(
            "recorded arm is not replay permission".into(),
        ));
    }
    reserve.completed();
    // The immutable runtime survives completion and dropped observers. Cleanup
    // must establish durable release authority before removing it.
    if shared
        .retained
        .lock()
        .map_err(|_| shared.fail("runtime registry poisoned"))?
        .insert(work.binding_id().into(), driver.clone())
        .is_some()
    {
        return Err(shared.fail("immutable runtime binding already retained"));
    }
    let context = context.ok_or_else(|| shared.fail("new arm missing execution context"))?;
    if context.binding_id != work.binding_id()
        || context.incarnation != work.incarnation()
        || context.token.operation_id != work.operation_id()
        || context.token.step_id != work.step_id()
        || context.token.deployment_id != work.fence().deployment_id
        || context.token.revision != work.fence().revision
        || context.token.generation != work.fence().generation
        || context.deadline_ms != work.deadline_ms()
        || context.launch_settings.as_ref() != Some(&work.effective().engine_config)
    {
        return Err(CoordinatorError::Service("frozen binding mismatch".into()));
    }
    let step = work.step_id().to_owned();
    let expected = context.clone();
    let ttl = shared
        .read(move |owner, now| {
            owner
                .store()
                .revalidate_initialize_send(owner.session(), &step, &expected, now)
        })
        .await?;
    // A new clock read after ALL provenance/context/driver validation is required.
    let now = (shared.clock)()?;
    if now >= work.deadline_ms()
        || now < context.issued_at_ms
        || !fresh(&observed, now, ttl)
        || *stop.borrow()
        || !shared.accepting.load(Ordering::Acquire)
    {
        return Err(CoordinatorError::Service(
            "pre-send deadline, observation, or shutdown fence".into(),
        ));
    }
    // Spec §4: Initialize is bounded by its own timeout. `protocol_timeout` bounds a
    // control call to a running engine; a cold start is not one, and giving up on a
    // loading engine after thirty seconds would kill a healthy one.
    let bound = Duration::from_millis((work.deadline_ms() - now) as u64)
        .min(shared.options.initialize_timeout);
    let command = RuntimeCommand {
        action: RuntimeAction::Initialize,
        context,
    };
    // Owner decision 2026-09-23: sample the host's published availability
    // while the engine starts, to measure its startup peak; on a discrete GPU
    // (ADR 0019 §3) with the memory each of its processes holds. SPEC §8.2 /
    // T52: fixed-share starts also refuse an observed peak above their charge.
    let mut peak = StartupPeak::new(work, &observed);
    let host = work.effective().host.name.clone();
    let interval = shared.options.startup_sample_interval;
    let protocol_timeout = shared.options.protocol_timeout;
    let sampling = async {
        let Some(interval) = interval else {
            return std::future::pending::<()>().await;
        };
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if peak.by_process() {
                if let Ok(Ok((observed, residents))) = tokio::time::timeout(
                    protocol_timeout,
                    source.observe_with_residents(host.clone()),
                )
                .await
                {
                    peak.sample(&observed, &residents);
                }
            } else if let Ok(Ok(observed)) =
                tokio::time::timeout(protocol_timeout, source.observe(host.clone())).await
            {
                peak.sample(&observed, &[]);
            }
        }
    };
    // No child task is spawned: timeout/cancellation drops this effect future
    // before recording uncertainty, so an effect task cannot outlive ownership.
    // ADR 0037 §4, §6: `capyctl.launch` is the engine's start; a remote
    // host's launch command carries its context.
    let launch = trace.step(capyctl_trace::Name::Launch);
    let observation = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during Initialize".into())),
        _ = loading_stop(shared, work, &driver) => return Err(CoordinatorError::Stopped("administrative stop during Initialize".into())),
        result = crate::activation_trace::within(launch.cx(), tokio::time::timeout(bound, driver.engine.execute_persisted(&command))) => result.map_err(|_| CoordinatorError::Service("Initialize timeout".into()))?.map_err(|e| CoordinatorError::Service(e.to_string()))?,
        _ = sampling => unreachable!("sampling never ends"),
    };
    launch.completed();
    // ADR 0037 §4: `capyctl.readiness` is the launch's readiness proved and
    // recorded: its ranks and listeners checked, the owned launch and the
    // step's completion to Ready recorded.
    let readiness = trace.step(capyctl_trace::Name::Readiness);
    // ADR 0035 §§5, 6: on several GPUs, the ranks are named and the
    // listeners checked before anything is recorded; a failure here is a
    // failed launch, stopped and settled on gone evidence.
    let mut observation = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during Initialize".into())),
        _ = loading_stop(shared, work, &driver) => return Err(CoordinatorError::Stopped("administrative stop during Initialize".into())),
        result = crate::activation_trace::within(readiness.cx(), local_ranks::at_readiness(shared, work, source, &driver, observation)) => result?,
    };
    let step = work.step_id().to_owned();
    let receipt = OwnedLaunchReceipt {
        binding_id: observation.binding_id,
        incarnation: observation.incarnation,
        identities: observation.identities.clone(),
        observed_at_ms: observation.observed_at_ms,
        receipt: observation.receipt.clone(),
    };
    shared
        .read(move |owner, now| {
            owner
                .store()
                .record_owned_launch(owner.session(), &step, &receipt, now)
        })
        .await?;
    // ADR 0036 §§5–6, EM4: compare a retained embedding baseline before Ready.
    // Extraction evidence stays on its independent, original-answer path below.
    let embedding = work.effective().api == capyctl_config::effective::DeploymentApi::Embeddings;
    if embedding {
        let mut context = command.context.clone();
        context.identities = capyctl_domain::completion::ExecutionIdentities::Retained(
            observation.identities.clone(),
        );
        // SPEC §6.3 / T10: the mandatory embedding canary is still
        // Initialize work and cannot delay an accepted owned-process Stop.
        let answered = tokio::select! {
            biased;
            _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during Initialize".into())),
            _ = loading_stop(shared, work, &driver) => return Err(CoordinatorError::Stopped("administrative stop during Initialize".into())),
            result = embedding_readiness_check(shared, &driver, work.instance_index(), context) => result?,
        };
        engine_processes_alive(&driver, &mut observation.identities).map_err(service)?;
        observation.observed_at_ms = answered;
    }
    // ADR 0041 §§4–5, SPEC §6.1: Ready and successful Initialize require
    // the original fixed extraction answer to be durable. Never ask a
    // second probe to reconstruct evidence that the launch discarded.
    let initial_extraction = match observation.extraction_probe.as_ref() {
        Some(evidence) => Some(
            capyctl_adapters::extraction_probe::relayed_answer(
                evidence.probe_version,
                &evidence.declared_field_types,
                &evidence.answers_json,
            )
            .map_err(|reason| {
                service(format!(
                    "invalid initial extraction readiness answer: {reason}"
                ))
            })?,
        ),
        None if work.effective().api == capyctl_config::effective::DeploymentApi::Extractions => {
            return Err(service(
                "the launch omitted its initial extraction readiness answer",
            ));
        }
        None => None,
    };
    let extraction_reference = initial_extraction.is_some();
    if let Some(answer) = initial_extraction {
        store_wake_canary(
            shared,
            work.instance_index(),
            &command.context,
            &capyctl_adapters::completion_probe::CanaryEvidence::Extraction(answer),
        )
        .await
        .map_err(|error| {
            service(format!(
                "could not persist the initial extraction canary reference: {error}"
            ))
        })?;
    }
    let builds = observation.kernel_builds.clone();
    let identities = observation.identities.clone();
    // ADR 0033 §§3, 8 (lifecycle design §10): what became of the launch's
    // LMCache, recorded before Ready so its steady charge drops LMCache's
    // when the server did not run.
    let lmcache = driver.lmcache.as_ref().and_then(|state| state.report());
    if let Some(outcome) = lmcache.as_ref().map(lmcache_outcome) {
        let binding = work.binding_id().to_owned();
        shared
            .read(move |owner, now| {
                owner
                    .store()
                    .record_launch_lmcache(owner.session(), &binding, &outcome, now)
            })
            .await?;
    }
    // ADR 0037 §7: the launch's engine tracing decision, recorded before
    // Ready so the router's lane and status never see the launch without it.
    if let Some(outcome) = driver
        .engine_tracing
        .as_ref()
        .and_then(|report| report.get())
    {
        let binding = work.binding_id().to_owned();
        shared
            .read(move |owner, _| {
                owner.store().record_launch_engine_tracing(
                    owner.session(),
                    &binding,
                    outcome.code(),
                )
            })
            .await?;
    }
    // ADR 0033 §6 (lifecycle design §7): the server's own charge, kept out
    // of the engine's measured startup peak.
    let server_bytes = match (&lmcache, work.lmcache().and_then(|plan| plan.grant())) {
        (Some(capyctl_adapters::lmcache::LmcacheReport::On { .. }), Some(grant)) => {
            grant.pool_bytes.saturating_add(grant.device_bytes)
        }
        _ => 0,
    };
    let fixed_share = work.effective().engine_config.memory().share.is_some();
    if fixed_share {
        // SPEC §8.2 / T52: do not promote an observed overrun to Ready or
        // silently enlarge its reservation. The ordinary failed-launch path
        // stops the exact owned engine and releases only on gone evidence.
        if let Ok(Ok((observed, residents))) =
            tokio::time::timeout(protocol_timeout, source.observe_with_residents(host)).await
        {
            peak.sample(&observed, &residents);
        }
    }
    let peaks = peak.peaks(&builds, &identities, server_bytes);
    if fixed_share {
        let reservation = work.startup_reservation();
        for (domain, measured) in &peaks {
            let charged = reservation
                .split
                .as_ref()
                .map_or(reservation.bytes, |split| {
                    if work
                        .effective()
                        .host
                        .domains
                        .get(domain)
                        .is_some_and(|policy| {
                            policy.memory == capyctl_config::effective::DomainMemory::Device
                        })
                    {
                        split.device_bytes
                    } else {
                        split.host_bytes
                    }
                });
            if *measured > charged {
                return Err(service(format!(
                    "fixed_share_peak_exceeds_charge: measured {measured} bytes above the charged {charged}-byte ceiling on memory domain {domain}"
                )));
            }
        }
    }
    let evidence = CompletionEvidence {
        token: observation.token,
        identities: observation.identities,
        observed_at_ms: observation.observed_at_ms,
        control_receipt: Some(observation.receipt),
        milestones: observation.facts,
    };
    let step = work.step_id().to_owned();
    shared
        .read(move |owner, now| {
            owner
                .store()
                .complete_step(owner.session(), &step, &evidence, now, ttl)?;
            Ok(())
        })
        .await?;
    readiness.completed();
    // SPEC §6.3 / T10: the optional canary and measurements are still owned
    // by this task; none may outlive an accepted Stop of the launch.
    let follow_up = async {
        // Other APIs retain their existing best-effort readiness canary.
        // Extractions and embeddings already persisted their answer before Ready.
        if !extraction_reference && !embedding {
            record_wake_canary(shared, &driver, work.instance_index(), &command.context).await;
        }
        // Owner decision 2026-09-23: a peak measured while nothing else changed
        // the host's memory (no other activation or cleanup on it) is recorded
        // for later starts of this revision there, per memory domain. A failure
        // to record it costs nothing but the measurement.
        if !peaks.is_empty() && !contended.load(Ordering::Acquire) {
            let step = work.step_id().to_owned();
            let _ = shared
                .read(move |owner, now| {
                    owner
                        .store()
                        .record_startup_peak(owner.session(), &step, &peaks, now)
                })
                .await;
        }
        // ADR 0033 §6, A1 (lifecycle design §7): the server's resident set
        // beyond its pool and its own GPU memory, as measured while the engine
        // started and now; later starts of the revision here charge them in
        // place of the allowances. A failure to record it costs nothing but the
        // measurement. Only an embedded server's resident set is read from this
        // machine's `/proc` (`VmRSS`, the basis of A1's allowance); a startup
        // sample of its anonymous and shared pages counts only beside that
        // reading, never alone. Its GPU memory is what the host's per-process
        // sample attributes to its processes, on unified memory and on a
        // discrete GPU alike (a remote host's sample comes with its
        // observation). A figure nothing read is recorded as zero, which keeps
        // its allowance; a remote server's resident set is measured by its host
        // (its load reports, `agent_sessions`).
        if let Some(capyctl_adapters::lmcache::LmcacheReport::On {
            server, pool_bytes, ..
        }) = &lmcache
        {
            let figure = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
            let (sampled_host, sampled_device) = peak.server_residency(server);
            let overhead = driver
                .tools
                .as_ref()
                .and_then(|_| capyctl_agent::process_residency::group_resident_bytes(server))
                .map_or(0, |resident| {
                    figure(resident)
                        .max(sampled_host)
                        .saturating_sub(*pool_bytes)
                        .max(0)
                });
            let now_device = match tokio::time::timeout(
                shared.options.protocol_timeout,
                source.observe_with_residents(work.effective().host.name.clone()),
            )
            .await
            {
                Ok(Ok((_, residents))) => {
                    capyctl_agent::process_residency::group_device_bytes(&residents, server)
                        .map_or(0, figure)
                }
                _ => 0,
            };
            let device = sampled_device.max(now_device);
            if overhead > 0 || device > 0 {
                let binding = work.binding_id().to_owned();
                let _ = shared
                    .read(move |owner, now| {
                        owner.store().record_lmcache_overhead(
                            owner.session(),
                            &binding,
                            overhead,
                            device,
                            now,
                        )
                    })
                    .await;
            }
        }
    };
    tokio::select! {
        biased;
        _ = loading_stop(shared, work, &driver) => {},
        _ = follow_up => {},
    }
    Ok(())
}

/// ADR 0033 (lifecycle design §10): the host's report as the store records it.
fn lmcache_outcome(
    report: &capyctl_adapters::lmcache::LmcacheReport,
) -> capyctl_store::ordinary_lifecycle::lmcache::LmcacheOutcome {
    use capyctl_store::ordinary_lifecycle::lmcache::LmcacheOutcome;
    match report {
        capyctl_adapters::lmcache::LmcacheReport::On { .. } => LmcacheOutcome::On,
        capyctl_adapters::lmcache::LmcacheReport::Off { reason, detail, .. } => {
            LmcacheOutcome::Off {
                reason: *reason,
                detail: detail.clone(),
            }
        }
    }
}

/// SPEC §6.3 / T10: observe intent while the effect is still running. Dropping
/// the effect cancels its probes before settlement signals the owned group.
/// Nothing is released here; the process tools (or authenticated host) verify
/// boot identity, start ticks and group ownership before any signal.
async fn loading_stop(shared: &Arc<Shared>, work: &InitializeWork, driver: &Driver) {
    owned_stop_intent(shared, work.binding_id(), driver).await;
}

async fn owned_stop_intent(shared: &Arc<Shared>, binding: &str, driver: &Driver) {
    let binding: Arc<str> = Arc::from(binding);
    loop {
        let binding = binding.clone();
        let owned = shared
            .with_owner(move |owner| {
                Ok(owner.store().stop_requested(&binding).map_err(service)?
                    && !owner
                        .store()
                        .runtime_binding_identities(&binding)
                        .map_err(service)?
                        .is_empty())
            })
            .await
            .unwrap_or(false);
        if owned && (driver.tools.is_some() || driver.engine.can_stop_initializing()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn group_loading_stop(
    shared: &Arc<Shared>,
    ctx: &crate::group_activation::GroupCtx,
    work: &InitializeWork,
) {
    let binding: Arc<str> = Arc::from(work.binding_id());
    loop {
        let binding = binding.clone();
        let stopped = shared
            .with_owner(move |owner| owner.store().stop_requested(&binding).map_err(service))
            .await
            .unwrap_or(false);
        if stopped && crate::group_activation::can_stop_initializing(ctx, work) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
async fn group_retained_stop(
    shared: &Arc<Shared>,
    ctx: &crate::group_activation::GroupCtx,
    deployment: &str,
    binding: &str,
    instance: u32,
    generation: i64,
) {
    let binding: Arc<str> = Arc::from(binding);
    loop {
        let id = binding.clone();
        let stopped = shared
            .with_owner(move |owner| owner.store().stop_requested(&id).map_err(service))
            .await
            .unwrap_or(false);
        if stopped
            && crate::group_activation::can_stop_retained(ctx, deployment, instance, generation)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// ADR 0028 §5–§9: drive one planned group Initialize through its activation.
/// A failure before any member is dispatched leaves the step planned (a
/// closed refusal is classified like a host's refusal); once armed, a launch
/// that does not reach READY records the group failed at its rank
/// (`group_member_failed`) and is a failure of the armed step, which
/// [`native_failure::settle_failed_group`] settles by stopping every member
/// (ADR 0028 §11).
async fn drive_group(
    shared: &Arc<Shared>,
    work: &InitializeWork,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    use crate::group_activation::{
        activate_group, GroupActivation, GroupActivationError, GroupCtx, LaunchFailure,
    };
    let shape = work
        .group()
        .cloned()
        .ok_or_else(|| CoordinatorError::Service("not a group start".into()))?;
    // ADR 0028 §8: a group needs enrolled member hosts.
    let hosts = shared.groups.clone().ok_or_else(|| {
        CoordinatorError::Service(
            RuntimeError::Refused(capyctl_protocol::capabilities::missing(
                capyctl_protocol::capabilities::ENGINE_GROUPS,
            ))
            .to_string(),
        )
    })?;
    if *stop.borrow() || !shared.accepting.load(Ordering::Acquire) {
        return Err(CoordinatorError::Stopped("shutdown before arm".into()));
    }
    let ctx = GroupCtx {
        owner: shared.owner.clone(),
        hosts: hosts.clone(),
        observations: shared.observations.clone(),
        clock: shared.clock.clone(),
    };
    // No child task: shutdown drops the activation; a dispatched member keeps
    // its charge and the armed step is recorded uncertain.
    let outcome = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during group activation".into())),
        _ = group_loading_stop(shared, &ctx, work) => return Err(CoordinatorError::Stopped("administrative stop during group activation".into())),
        outcome = activate_group(&ctx, work, &shape) => outcome,
    };
    hosts.concluded(&work.fence().deployment_id, outcome.as_ref());
    match outcome {
        Ok(GroupActivation::Ready { .. }) => Ok(()),
        Ok(GroupActivation::Failed {
            plan,
            failed_rank,
            failure,
            reason,
        }) => {
            // ADR 0028 §11 (decided 2026-10-06: a failed readiness probe is a
            // launch failure): the group failed at this rank. A member whose
            // Launch went unanswered did not fail: it is uncertain and stays
            // charged, and status says so (`group_member_uncertain`) until
            // the group settles.
            let deployment = work.fence().deployment_id.clone();
            let instance = work.instance_index();
            let uncertain = failure == LaunchFailure::MemberUncertain;
            let _ = shared
                .with_owner(move |owner| {
                    let store = owner.store();
                    store
                        .record_group_failure(&deployment, instance, plan.generation(), failed_rank)
                        .and_then(|()| {
                            if uncertain {
                                store.record_group_status(&deployment, instance, failure.code())
                            } else {
                                Ok(())
                            }
                        })
                        .map_err(|error| CoordinatorError::Service(error.to_string()))
                })
                .await;
            Err(CoordinatorError::Service(format!(
                "{}: rank {failed_rank}: {reason}",
                failure.code()
            )))
        }
        // SPEC §13.2: a closed refusal before any effect is a host refusal.
        Err(GroupActivationError::Refused { code, detail }) => Err(CoordinatorError::Service(
            RuntimeError::Refused(format!("{code}: {detail}")).to_string(),
        )),
        Err(error) => Err(CoordinatorError::Service(error.to_string())),
    }
}

/// SPEC §10 step 5: why an embedded engine's park is refused before any
/// effect, or `None` to proceed. An engine without the check proceeds; its
/// Park step proves its own evidence.
fn quiescence_refusal(
    quiescence: Result<
        capyctl_adapters::traits::Quiescence,
        capyctl_adapters::traits::AdapterError,
    >,
) -> Option<String> {
    match quiescence {
        Ok(quiescence) if quiescence.quiescent => None,
        Err(capyctl_adapters::traits::AdapterError::UnsupportedCapability) => None,
        // Found live 2026-10-14: a launch whose saver observation never
        // enrolled read only as "not quiescent"; its closed reason says so.
        Ok(quiescence) => Some(match quiescence.unproven {
            Some(unproven) => unproven.to_string(),
            None => "the engine is not quiescent".to_string(),
        }),
        Err(error) => Some(format!("engine quiescence is unknown: {error}")),
    }
}

/// SPEC §§6.3, 9.1, 10, 13 (W5): arm and send one planned park or restore.
/// Returns whether anything changed. A step whose runtime this worker does not
/// retain, whose host cannot be observed now, that is still draining or that
/// does not fit yet stays planned for a later pass (its deadline closes it
/// without effect). ADR 0015: each runs on its instance's own task.
async fn drive_residency(
    shared: &Arc<Shared>,
    source: &dyn ServiceObservation,
    work: ResidencyWork,
    stop: &mut watch::Receiver<bool>,
    trace: &crate::activation_trace::StepParent,
) -> Result<bool, CoordinatorError> {
    if *stop.borrow() || !shared.accepting.load(Ordering::Acquire) {
        return Err(CoordinatorError::Stopped(
            "shutdown before a residency arm".into(),
        ));
    }
    // ADR 0028 §12: a group's park or wake goes through its head's agent
    // alone, each member settled on its own host's report.
    if work.group {
        let Some(hosts) = shared.groups.clone() else {
            return Ok(false);
        };
        let step = work.step_id.clone();
        let members = shared
            .read(move |owner, _| {
                owner
                    .store()
                    .group_residency_members(owner.session(), &step)
            })
            .await?;
        // ADR 0037 §6: the head's command carries the activation's (or the
        // release's) context.
        return crate::activation_trace::within(
            trace.cx(),
            drive_group_residency(shared, source, work, members, hosts, stop),
        )
        .await;
    }
    let driver = shared
        .retained
        .lock()
        .map_err(|_| shared.fail("runtime registry poisoned"))?
        .get(&work.binding_id)
        .cloned();
    let Some(driver) = driver else {
        return Ok(false);
    };
    let now = (shared.clock)()?;
    let bound =
        Duration::from_millis(u64::try_from(work.deadline_ms.saturating_sub(now)).unwrap_or(0))
            .min(shared.options.protocol_timeout);
    if bound.is_zero() {
        return Ok(false);
    }
    let (observed, residents) = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown before a residency arm".into())),
        result = tokio::time::timeout(bound, source.observe_with_residents(work.host.clone())) => match result {
            Ok(Ok(observed)) => observed,
            _ => return Ok(false),
        },
    };
    let (step, limits, ttl, max_parked) = (
        work.step_id.clone(),
        work.limits.clone(),
        work.observation_ttl_ms,
        work.max_parked,
    );
    // ADR 0037 §4: a wake's `capyctl.reserve` is its armed reservation on
    // the host's fresh observation. A park has no steps of its own: it is a
    // switch's `capyctl.release`.
    let restore = work.kind == ResidencyKind::Restore;
    let reserve = if restore {
        trace.step(capyctl_trace::Name::Reserve)
    } else {
        Default::default()
    };
    let armed = shared
        .read(move |owner, now| {
            owner.store().arm_residency_with_residents(
                owner.session(),
                &step,
                capyctl_scheduler::residency::AdmissionContext::new(
                    &observed, &limits, now, ttl, max_parked,
                ),
                &residents,
            )
        })
        .await;
    let context = match armed {
        Ok(ResidencyArm::New(context)) => {
            reserve.completed();
            *context
        }
        Ok(ResidencyArm::Reclaiming(_) | ResidencyArm::Refused(_)) => {
            reserve.end(capyctl_trace::Outcome::Refused);
            return Ok(true);
        }
        Ok(ResidencyArm::Draining) => return Ok(false),
        Ok(ResidencyArm::Blocked(why)) => {
            log_blocked_residency(&work.step_id, &why);
            return Ok(false);
        }
        Err(error) => {
            if !shared.accepting.load(Ordering::Acquire) {
                return Err(error);
            }
            return Ok(false);
        }
    };
    // SPEC §10 step 5: an embedded engine must be quiescent before it is
    // parked (a remote host checks its own ingress and gauges, W4). The
    // check is a read: an engine that is not, or cannot say, refuses the
    // park before anything is sent, and the launch serves again.
    if work.kind == ResidencyKind::Park && driver.tools.is_some() {
        let member = capyctl_adapters::traits::MemberRef {
            deployment_id: work.deployment_id.clone(),
            member_id: work.binding_id.clone(),
        };
        let refusal = quiescence_refusal(driver.engine.prepare_park(&member).await);
        if let Some(reason) = refusal {
            let step = work.step_id.clone();
            shared
                .read(move |owner, _| {
                    owner
                        .store()
                        .refuse_residency(owner.session(), &step, &redact_text(&reason))
                })
                .await?;
            return Ok(true);
        }
    }
    // SPEC §6.3 / T10: stopping a wake cancels its reload, readiness and
    // canary future together, before ordinary cleanup takes its claim.
    tokio::select! {
        biased;
        _ = owned_stop_intent(shared, &work.binding_id, &driver) => {
            let step = work.step_id.clone();
            shared.read(move |owner, _| owner.store().mark_residency_uncertain(
                owner.session(), &step, "administrative stop interrupted residency",
            )).await?;
            return Ok(true);
        }
        result = execute_residency(shared, source, &driver, &work, context, stop, trace) => result?,
    }
    if work.kind == ResidencyKind::Park {
        measure_parked(shared, source, &work, stop).await;
    }
    Ok(true)
}

/// ADR 0028 §12: arm one planned group park or wake against every member
/// host and run it through the head ([`crate::group_residency`]). A park
/// arms on each host's ledger; a wake on each member host's own fresh
/// observation, all or nothing. Settled, each member moves on its own host's
/// report; refused before any effect, nothing changed; anything else leaves
/// the step uncertain with every charge as it was and stops the group.
async fn drive_group_residency(
    shared: &Arc<Shared>,
    source: &dyn ServiceObservation,
    work: ResidencyWork,
    members: Vec<capyctl_store::ordinary_lifecycle::park::ArmedMember>,
    hosts: Arc<dyn crate::group_activation::GroupHosts>,
    stop: &mut watch::Receiver<bool>,
) -> Result<bool, CoordinatorError> {
    use crate::group_residency::{park_group, wake_group, GroupResidencyError, ResidencyTarget};
    let now = (shared.clock)()?;
    let bound =
        Duration::from_millis(u64::try_from(work.deadline_ms.saturating_sub(now)).unwrap_or(0))
            .min(shared.options.protocol_timeout);
    if bound.is_zero() {
        return Ok(false);
    }
    // SPEC §7.3: a wake grows memory on every member host, so each host's own
    // fresh observation admits it; a park only releases memory.
    let mut observed = BTreeMap::new();
    if work.kind == ResidencyKind::Restore {
        for member in &members {
            let observations = tokio::select! {
                biased;
                _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown before a residency arm".into())),
                result = tokio::time::timeout(bound, source.observe(member.host_id.clone())) => match result {
                    Ok(Ok(observed)) => observed,
                    _ => return Ok(false),
                },
            };
            let host = member.host_id.clone();
            let controls = shared
                .with_owner(move |owner| {
                    owner
                        .store()
                        .resource_policy(&host)
                        .map_err(|error| CoordinatorError::Service(error.to_string()))
                })
                .await?
                .map(|policy| policy.controls)
                .ok_or_else(|| {
                    CoordinatorError::Service(format!(
                        "host {} has no resource policy",
                        member.host_id
                    ))
                })?;
            let limits = crate::group_activation::host_limits(&controls);
            observed.insert(
                member.host_id.clone(),
                (
                    observations,
                    limits,
                    controls.observation_ttl_ms,
                    controls.max_parked as usize,
                ),
            );
        }
    }
    let step = work.step_id.clone();
    let armed = shared
        .read(move |owner, now| {
            let contexts: BTreeMap<_, _> = observed
                .iter()
                .map(|(host, (observations, limits, ttl, max_parked))| {
                    (
                        host.clone(),
                        capyctl_scheduler::residency::AdmissionContext::new(
                            observations,
                            limits,
                            now,
                            *ttl,
                            *max_parked,
                        ),
                    )
                })
                .collect();
            owner
                .store()
                .arm_group_residency(owner.session(), &step, now, &contexts)
        })
        .await;
    let context = match armed {
        Ok(ResidencyArm::New(context)) => *context,
        Ok(ResidencyArm::Reclaiming(_) | ResidencyArm::Refused(_)) => return Ok(true),
        Ok(ResidencyArm::Draining) => return Ok(false),
        Ok(ResidencyArm::Blocked(why)) => {
            log_blocked_residency(&work.step_id, &why);
            return Ok(false);
        }
        Err(error) => {
            if !shared.accepting.load(Ordering::Acquire) {
                return Err(error);
            }
            return Ok(false);
        }
    };
    let (deployment, instance, generation) = (
        work.deployment_id.clone(),
        work.instance,
        context.token.generation,
    );
    let plan = shared
        .with_owner(move |owner| {
            owner
                .store()
                .group_plan_at(&deployment, instance, generation)
                .map_err(|error| CoordinatorError::Service(error.to_string()))
        })
        .await?
        .map(|(plan, _)| plan)
        .ok_or_else(|| shared.fail("an armed group step has no plan at its generation"))?;
    // ADR 0028 note of 2026-10-16: the TTL the step's commit applies, so the
    // reports handed to it are still fresh by the store's own rule.
    let step = work.step_id.clone();
    let ttl = shared
        .with_owner(move |owner| {
            owner
                .store()
                .group_residency_observation_ttl(owner.session(), &step)
                .map_err(|error| CoordinatorError::Service(error.to_string()))
        })
        .await?;
    let target = ResidencyTarget {
        group: crate::group_settlement::GroupTarget {
            deployment_id: work.deployment_id.clone(),
            instance_index: work.instance,
            revision: context.token.revision,
            operation_id: context.token.operation_id.clone(),
            plan,
        },
        members,
        step_id: work.step_id.clone(),
        deadline_ms: context.deadline_ms,
        evidence: shared.options.group_member_evidence,
        observation_ttl: Duration::from_millis(u64::try_from(ttl).unwrap_or(0)),
    };
    let ctx = crate::group_activation::GroupCtx {
        owner: shared.owner.clone(),
        hosts: hosts.clone(),
        observations: shared.observations.clone(),
        clock: shared.clock.clone(),
    };
    let outcome = tokio::select! {
        biased;
        _ = stop.changed() => None,
        _ = group_retained_stop(shared, &ctx, &work.deployment_id, &work.binding_id, work.instance, context.token.generation) => None,
        outcome = async {
            match work.kind {
                ResidencyKind::Park => park_group(&ctx, &target).await,
                ResidencyKind::Restore => wake_group(&ctx, &target).await,
            }
        } => Some(outcome),
    };
    let step = work.step_id.clone();
    let uncertain = |reason: String| {
        let step = step.clone();
        async move {
            shared
                .read(move |owner, _| {
                    owner.store().mark_residency_uncertain(
                        owner.session(),
                        &step,
                        &redact_text(&reason),
                    )
                })
                .await
                .map(drop)
        }
    };
    let Some(outcome) = outcome else {
        uncertain("the controller stopped during the group's collective".into()).await?;
        return Err(CoordinatorError::Stopped(
            "shutdown during a group park or wake".into(),
        ));
    };
    let outcome = match outcome {
        Ok(reports) => {
            let (step, kind) = (step.clone(), work.kind);
            let completed = shared
                .read(move |owner, now| {
                    owner.store().complete_group_residency(
                        owner.session(),
                        &step,
                        &reports,
                        match kind {
                            ResidencyKind::Park => {
                                "the head's collective, then every member's own host's residency report"
                            }
                            ResidencyKind::Restore => {
                                "the head's collective, the head's readiness probe and the canary, then every member's own host's residency report observed after them"
                            }
                        },
                        now,
                    )
                })
                .await;
            match completed {
                Ok(()) => {
                    if work.kind == ResidencyKind::Restore {
                        // SPEC §13.2 (G2): the head's readiness belongs to its
                        // current session again.
                        hosts
                            .head_ready(&work.binding_id, &target.group.plan.head().member.host_id);
                    }
                    Ok(())
                }
                Err(error) => {
                    if !shared.accepting.load(Ordering::Acquire) {
                        return Err(error);
                    }
                    // Evidence the store did not accept proves nothing of any
                    // one rank: every charge stays and the group stops as
                    // uncertain, naming no rank (ADR 0028 §12).
                    Err(GroupResidencyError::Unproven(error.to_string()))
                }
            }
        }
        Err(error) => Err(error),
    };
    match &outcome {
        Ok(()) => {}
        // SPEC §13 (W4): refused before any effect: settled at once.
        Err(GroupResidencyError::Refused { reason, .. }) => {
            let (step, reason) = (step.clone(), redact_text(reason));
            shared
                .read(move |owner, _| {
                    owner
                        .store()
                        .refuse_residency(owner.session(), &step, &reason)
                })
                .await?;
        }
        Err(error) => {
            // The failure is recorded before the step reads uncertain, so the
            // scheduler's retry of the group stop (R42) never reads the step
            // without it and stops under the wrong principal.
            record_group_residency_failure(shared, &target, error).await;
            uncertain(error.to_string()).await?;
            let owed = capyctl_store::ordinary_lifecycle::park::GroupResidencyStop {
                deployment_id: target.group.deployment_id.clone(),
                instance_index: target.group.instance_index,
                generation: target.group.plan.generation(),
                operation_id: target.group.operation_id.clone(),
                failed: error.failed_rank().is_some(),
            };
            let commands = CoordinatorCommands {
                shared: shared.clone(),
            };
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(reason) = accept_group_residency_stop(&commands, &owed) {
                    capyctl_domain::role_log::notice(
                        capyctl_domain::role_log::Level::Warning,
                        &format!(
                            "deployment {} instance {}: the group stop after its park or wake \
                             was not accepted yet ({reason}); dispatch stays closed, every \
                             member stays charged and the stop is retried",
                            owed.deployment_id, owed.instance_index
                        ),
                    );
                }
            })
            .await;
        }
    }
    hosts.residency_concluded(&work.deployment_id, work.kind, outcome.as_ref().map(drop));
    Ok(true)
}

/// ADR 0028 §11, §12: what a group park or wake that did not settle leaves
/// recorded. A silent member is marked uncertain with its full charge; an
/// uncertainty (a silent member, or evidence the store did not accept) reads
/// `group_member_uncertain`; a failure records the rank it failed at and its
/// closed code (`group_member_failed`, `group_wake_mismatch`).
async fn record_group_residency_failure(
    shared: &Arc<Shared>,
    target: &crate::group_residency::ResidencyTarget,
    error: &crate::group_residency::GroupResidencyError,
) {
    use crate::group_residency::GroupResidencyError;
    let group = target.group.clone();
    let generation = group.plan.generation();
    let code = error.code().to_owned();
    let failed = error.failed_rank();
    let silent = match error {
        GroupResidencyError::MemberSilent { rank } => Some(*rank),
        _ => None,
    };
    let shared = shared.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(owner) = shared.owner.lock() else {
            return;
        };
        let store = owner.store();
        if let Some(rank) = silent {
            let _ = store.mark_member_uncertain(
                &group.deployment_id,
                group.instance_index,
                generation,
                rank,
            );
        }
        match failed {
            Some(rank) => {
                let _ = store.record_group_failure_code(
                    &group.deployment_id,
                    group.instance_index,
                    generation,
                    rank,
                    &code,
                );
            }
            None => {
                let _ = store.record_group_status(
                    &group.deployment_id,
                    group.instance_index,
                    "group_member_uncertain",
                );
            }
        }
    })
    .await;
}

/// ADR 0028 §11, §12 (R42): the group stop a park or wake that did not settle
/// owes. It is an ordinary stop of the instance, whose cleanup is the group
/// stop (every member terminated at once, each released only on its own
/// host's evidence). A recorded failure stops under the failure principal, so
/// `recovery: reconcile` relaunches the group once every member settled, as
/// after a member's exit; an uncertainty alone stops under
/// [`GROUP_RESIDENCY_PRINCIPAL`] and is never relaunched. Keyed by the
/// residency operation, so the first attempt and every retry are one stop.
fn accept_group_residency_stop(
    commands: &CoordinatorCommands,
    owed: &capyctl_store::ordinary_lifecycle::park::GroupResidencyStop,
) -> Result<Option<String>, String> {
    let principal = if owed.failed {
        crate::engine_exit::EXIT_PRINCIPAL
    } else {
        GROUP_RESIDENCY_PRINCIPAL
    };
    crate::engine_exit::accept_instance_stop(
        commands,
        &owed.deployment_id,
        owed.instance_index,
        principal,
        &format!("group-residency:{}:{}", owed.operation_id, owed.generation),
    )
}

/// ADR 0028 §11, §12 (R42): one scheduler pass's retry of every group stop a
/// failed park or wake still owes, read from the store (so a controller
/// restart retries it too). Until one is accepted the group's dispatch stays
/// closed under its recorded reason and every member stays charged. Returns
/// whether any stop was accepted.
async fn retry_group_residency_stops(shared: &Arc<Shared>) -> Result<bool, CoordinatorError> {
    let owed = shared
        .read(|owner, _| owner.store().group_residency_stops_due(owner.session()))
        .await?;
    if owed.is_empty() {
        return Ok(false);
    }
    let commands = CoordinatorCommands {
        shared: shared.clone(),
    };
    Ok(tokio::task::spawn_blocking(move || {
        owed.iter()
            .filter(|owed| accept_group_residency_stop(&commands, owed).is_ok())
            .count()
            > 0
    })
    .await
    .unwrap_or(false))
}

/// ADR 0028 §11 (decided 2026-10-06; R42 pattern): one scheduler pass's retry
/// of every stop a stalled group still owes, read from the store (so a
/// controller restart retries it too). Until one is accepted the group's
/// dispatch stays closed under its recorded reason and every member stays
/// charged. Returns whether any stop was accepted.
async fn retry_group_stall_stops(shared: &Arc<Shared>) -> Result<bool, CoordinatorError> {
    let (mut owed, tp) = shared
        .read(|owner, _| {
            Ok((
                owner.store().group_stall_stops_due(owner.session())?,
                // ADR 0035 §7: and every instance on several GPUs that
                // failed `tp_stalled`.
                owner.store().tp_stall_stops_due(owner.session())?,
            ))
        })
        .await?;
    let groups = owed.len();
    owed.extend(tp);
    if owed.is_empty() {
        return Ok(false);
    }
    let commands = CoordinatorCommands {
        shared: shared.clone(),
    };
    Ok(tokio::task::spawn_blocking(move || {
        owed.iter()
            .enumerate()
            .filter(|(index, owed)| {
                if *index < groups {
                    crate::group_stall::accept_stall_stop(&commands, owed).is_ok()
                } else {
                    crate::group_stall::accept_tp_stall_stop(&commands, owed).is_ok()
                }
            })
            .count()
            > 0
    })
    .await
    .unwrap_or(false))
}

/// The principal a group stops under when a park or wake left a member
/// uncertain (no member failed): it is not relaunched by recovery.
const GROUP_RESIDENCY_PRINCIPAL: &str = "system:group_residency";

/// ADR 0014 amendment A13: once a park completed, sample the host and record
/// what the parked processes still hold, so later parks of the revision are
/// charged it instead of the placeholder. Only a sample taken after the park
/// counts; a host whose report predates it is asked once more. A failure costs
/// nothing but the measurement.
async fn measure_parked(
    shared: &Arc<Shared>,
    source: &dyn ServiceObservation,
    work: &ResidencyWork,
    stop: &mut watch::Receiver<bool>,
) {
    let Ok(since) = (shared.clock)() else {
        return;
    };
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = tokio::time::sleep(PARKED_SAMPLE_RETRY) => {}
            }
        }
        let sampled = tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio::time::timeout(
                shared.options.protocol_timeout,
                source.observe_with_residents(work.host.clone()),
            ) => result,
        };
        let Ok(Ok((observed, residents))) = sampled else {
            return;
        };
        if observed.iter().any(|o| o.sampled_at_ms < since) {
            continue;
        }
        let step = work.step_id.clone();
        let _ = shared
            .read(move |owner, now| {
                owner.store().record_parked_residue(
                    owner.session(),
                    &step,
                    &observed,
                    &residents,
                    since,
                    now,
                )
            })
            .await;
        return;
    }
}

/// How long a host whose report predates a park is given before it is asked
/// again for the parked residue.
const PARKED_SAMPLE_RETRY: Duration = Duration::from_secs(3);

/// Send one armed park or restore exactly once and record what it proved.
async fn execute_residency(
    shared: &Arc<Shared>,
    source: &dyn ServiceObservation,
    driver: &Arc<Driver>,
    work: &ResidencyWork,
    context: capyctl_domain::completion::StepExecutionContext,
    stop: &mut watch::Receiver<bool>,
    trace: &crate::activation_trace::StepParent,
) -> Result<(), CoordinatorError> {
    use crate::wake_canary::{WAKE_MISMATCH, WAKE_RELOAD_FAILED, WAKE_UNCERTAIN};
    let now = (shared.clock)()?;
    // A restore reloads weights and probes the model: the whole restore, its
    // wake canary included, is bounded by its own deadline (the deployment's
    // wake window, ADR 0014 §5 / T14), under the Initialize ceiling.
    let bound =
        Duration::from_millis(u64::try_from(context.deadline_ms.saturating_sub(now)).unwrap_or(0))
            .min(shared.options.initialize_timeout);
    let deadline = tokio::time::Instant::now() + bound;
    let canary_context = context.clone();
    let restore = work.kind == ResidencyKind::Restore;
    // ADR 0037 §4, §6: a wake's `capyctl.wake` is the restore itself; a
    // park's command carries the switch release's context.
    let effect = if restore {
        trace.step(capyctl_trace::Name::Wake)
    } else {
        Default::default()
    };
    let outcome = tokio::select! {
        biased;
        _ = stop.changed() => None,
        result = crate::activation_trace::within(effect.cx().or(trace.cx()), tokio::time::timeout_at(deadline, residency_effect(driver, work.kind, context))) => Some(result),
    };
    match &outcome {
        Some(Ok(Ok(_))) => effect.completed(),
        Some(Ok(Err(error))) => effect.fail(runtime_code(error)),
        Some(Err(_)) => effect.fail("deadline"),
        None => effect.end(capyctl_trace::Outcome::Uncertain),
    }
    let step = work.step_id.clone();
    let verb = match work.kind {
        ResidencyKind::Park => "park",
        ResidencyKind::Restore => "restore",
    };
    let uncertain = |reason: String| {
        let step = step.clone();
        async move {
            shared
                .read(move |owner, _| {
                    owner.store().mark_residency_uncertain(
                        owner.session(),
                        &step,
                        &redact_text(&reason),
                    )
                })
                .await
                .map(|_| ())
        }
    };
    // What did not complete: the wake's closed code and the reason.
    let failed: Option<(&'static str, String)> = match outcome {
        None => {
            if restore {
                // The next scheduler pass (of this controller or the next)
                // stops it, as any wake that ended without its evidence.
                record_wake_failure(shared, work, &canary_context, WAKE_UNCERTAIN).await;
            }
            let reason = format!("the controller stopped during the {verb}");
            uncertain(if restore {
                format!("{WAKE_UNCERTAIN}: {reason}")
            } else {
                reason
            })
            .await?;
            return Err(CoordinatorError::Stopped(format!(
                "shutdown during a {verb}"
            )));
        }
        Some(Err(_)) => Some((WAKE_UNCERTAIN, format!("the {verb} outlived its deadline"))),
        Some(Ok(Ok(observation))) => {
            // Owner decision 2026-10-09: a wake proves the model answers as
            // it did at the launch's first readiness before it completes,
            // within the restore's own deadline (found live 2026-10-15).
            let canary = if restore {
                // ADR 0037 §4: `capyctl.canary`, the wake's canary probe.
                let step = trace.step(capyctl_trace::Name::Canary);
                let canary = crate::activation_trace::within(
                    step.cx(),
                    tokio::time::timeout_at(
                        deadline,
                        wake_canary_check(
                            shared,
                            driver,
                            work,
                            &woken_context(&canary_context, &observation),
                        ),
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    CanaryCheck::Unanswered(
                        "the wake canary was not answered before the wake's deadline".into(),
                    )
                });
                match &canary {
                    CanaryCheck::Passed(_) => step.completed(),
                    CanaryCheck::Differs => step.fail(WAKE_MISMATCH),
                    CanaryCheck::Unanswered(_) => step.end(capyctl_trace::Outcome::Uncertain),
                }
                canary
            } else {
                CanaryCheck::Passed(None)
            };
            match canary {
                CanaryCheck::Unanswered(reason) => Some((WAKE_UNCERTAIN, reason)),
                CanaryCheck::Differs => Some((
                    WAKE_MISMATCH,
                    "the model answered the wake canary differently than at its first \
                     readiness"
                        .to_owned(),
                )),
                CanaryCheck::Passed(answered) => {
                    match after_canary(driver, observation, answered) {
                        Err(reason) => Some((WAKE_UNCERTAIN, reason)),
                        Ok(observation) => {
                            // ADR 0037 §4: a wake's `capyctl.readiness` is its
                            // evidence proved and recorded.
                            let readiness = if restore {
                                trace.step(capyctl_trace::Name::Readiness)
                            } else {
                                Default::default()
                            };
                            let committed =
                                commit_residency(shared, source, work, observation, deadline, stop)
                                    .await?;
                            match &committed {
                                Committed::Done => readiness.completed(),
                                _ => readiness.end(capyctl_trace::Outcome::Uncertain),
                            }
                            match committed {
                                Committed::Done => None,
                                Committed::Unproven(reason) => Some((WAKE_UNCERTAIN, reason)),
                                Committed::Stopped => {
                                    if restore {
                                        record_wake_failure(
                                            shared,
                                            work,
                                            &canary_context,
                                            WAKE_UNCERTAIN,
                                        )
                                        .await;
                                    }
                                    let reason = format!(
                                        "the controller stopped before every GPU's reading proved the {verb}"
                                    );
                                    uncertain(if restore {
                                        format!("{WAKE_UNCERTAIN}: {reason}")
                                    } else {
                                        reason
                                    })
                                    .await?;
                                    return Err(CoordinatorError::Stopped(format!(
                                        "shutdown during a {verb}"
                                    )));
                                }
                            }
                        }
                    }
                }
            }
        }
        // SPEC §13 (W4): refused before any effect: settled at once.
        Some(Ok(Err(
            error @ (RuntimeError::Unsupported
            | RuntimeError::Refused(_)
            | RuntimeError::StaleRevision
            | RuntimeError::Missing),
        ))) => {
            let reason = redact_text(&error.to_string());
            let step = step.clone();
            shared
                .read(move |owner, _| {
                    owner
                        .store()
                        .refuse_residency(owner.session(), &step, &reason)
                })
                .await?;
            // ADR 0037 §4: refused before any effect.
            trace.finish(Some(capyctl_trace::Outcome::Refused));
            None
        }
        Some(Ok(Err(RuntimeError::Uncertain(reason)))) => Some((WAKE_UNCERTAIN, reason)),
        // Found live 2026-10-15: the engine answered that the reload failed.
        Some(Ok(Err(RuntimeError::ReloadFailed(reason)))) => Some((WAKE_RELOAD_FAILED, reason)),
        // A park or restore never launches; an engine reported gone here is
        // an unexplained effect, so it stays uncertain with its accounting.
        Some(Ok(Err(error @ RuntimeError::LaunchFailed(_)))) => {
            Some((WAKE_UNCERTAIN, error.to_string()))
        }
    };
    let Some((code, reason)) = failed else {
        return Ok(());
    };
    // ADR 0037 §4: the activation did not complete; its root says how.
    trace.finish(Some(if code == WAKE_UNCERTAIN {
        capyctl_trace::Outcome::Uncertain
    } else {
        capyctl_trace::Outcome::Failed
    }));
    if !restore {
        // SPEC §13.2, T20: an uncertain park keeps everything until a stop
        // proves the group gone.
        return uncertain(reason).await;
    }
    // Found live 2026-10-15 (the owner decision of 2026-10-09 for
    // `wake_mismatch`, extended): a wake that did not complete is never
    // re-armed, so it owes the instance's ordinary stop. The code is
    // recorded before the step reads uncertain, so the scheduler's retry of
    // the stop never misses it; accounting is released only on gone evidence.
    if code == WAKE_MISMATCH {
        record_wake_mismatch(shared, work, &canary_context).await?;
    } else {
        record_wake_failure(shared, work, &canary_context, code).await;
    }
    uncertain(format!("{code}: {reason}")).await?;
    retry_wake_stops(shared).await?;
    Ok(())
}

/// What committing a park's or wake's evidence came to.
enum Committed {
    Done,
    /// The evidence did not settle the step: it reads uncertain.
    Unproven(String),
    /// The controller is stopping.
    Stopped,
}

/// Commit a park's or wake's `observation` (the engine's reply, a wake's
/// after its canary). ADR 0035 §9: a vLLM launch on several GPUs of its host
/// settles only on a host sample, taken after this, in which every chosen
/// GPU's bytes held by the launch's processes are at or below that GPU's
/// parked budget (a park) or above it (a wake). The host is asked again
/// until a sample proves it or the evidence window passes (the one a group
/// member's evidence has, within the step's deadline); a GPU never read, or
/// read on the wrong side of its budget, leaves the step unproven: uncertain,
/// with every charge kept (AGENTS.md: uncertainty retains accounting).
async fn commit_residency(
    shared: &Arc<Shared>,
    source: &dyn ServiceObservation,
    work: &ResidencyWork,
    observation: capyctl_domain::completion::EffectObservation,
    deadline: tokio::time::Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<Committed, CoordinatorError> {
    let accepted = |completed: Result<(), CoordinatorError>| match completed {
        Ok(()) => Ok(Committed::Done),
        Err(error) if !shared.accepting.load(Ordering::Acquire) => Err(error),
        Err(error) => Ok(Committed::Unproven(format!(
            "its evidence was not accepted: {error}"
        ))),
    };
    let step = work.step_id.clone();
    let evidence = shared
        .read(move |owner, _| {
            owner
                .store()
                .residency_device_evidence(owner.session(), &step)
        })
        .await;
    let evidence = match evidence {
        Ok(evidence) => evidence,
        Err(error) if !shared.accepting.load(Ordering::Acquire) => return Err(error),
        Err(error) => {
            return Ok(Committed::Unproven(format!(
                "its per-GPU evidence could not be read: {error}"
            )))
        }
    };
    let Some(evidence) = evidence else {
        let step = work.step_id.clone();
        let completed = shared
            .read(move |owner, now| {
                owner
                    .store()
                    .complete_residency(owner.session(), &step, &observation, now)
            })
            .await;
        return accepted(completed);
    };
    let timing = shared.options.group_member_evidence;
    // A host's process sample may predate its report by up to `sample_lag`:
    // only a reading observed that long after now was sampled after the
    // engine's reply (and a wake's canary).
    let not_before = (shared.clock)()?
        .saturating_add(i64::try_from(timing.sample_lag.as_millis()).unwrap_or(i64::MAX));
    let until = (tokio::time::Instant::now() + timing.window).min(
        deadline
            .checked_sub(crate::group_residency::EVIDENCE_MARGIN)
            .unwrap_or(deadline),
    );
    let mut why = "no GPU was read".to_owned();
    loop {
        let sampled = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(Committed::Stopped),
            result = tokio::time::timeout_at(until, source.observe_with_residents(work.host.clone())) => result,
        };
        if let Ok(Ok((observed, residents))) = sampled {
            let now = (shared.clock)()?;
            match evidence.judge(&observed, &residents, not_before, now) {
                Ok(_) => {
                    let step = work.step_id.clone();
                    let completed = shared
                        .read(move |owner, now| {
                            owner.store().complete_residency_on_gpus(
                                owner.session(),
                                &step,
                                &observation,
                                &capyctl_store::ordinary_lifecycle::park::GpuReadings {
                                    observations: &observed,
                                    residents: &residents,
                                    since_ms: not_before,
                                },
                                now,
                            )
                        })
                        .await;
                    return accepted(completed);
                }
                Err(reason) => why = reason,
            }
        }
        let poll = crate::group_residency::MEMBER_EVIDENCE_POLL;
        if tokio::time::Instant::now() + poll >= until {
            return Ok(Committed::Unproven(format!(
                "not every GPU proved it within its evidence window: {why}"
            )));
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(Committed::Stopped),
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

/// Owner decision 2026-10-09: what a wake's canary proved.
enum CanaryCheck {
    /// It matched the launch's reference or recorded one, its answer observed
    /// at the time it carries; or the engine has no canary (TensorFold, an
    /// older host), `None`.
    Passed(Option<i64>),
    /// The probe was not answered, or the reference could not be read: the
    /// wake's outcome is unknown, as after a failed fresh probe.
    Unanswered(String),
    /// The model answered differently than at its first readiness.
    Differs,
}

/// ADR 0028 note of 2026-10-16, ADR 0033 A14: the wake canary's context, the
/// restore's own with the processes its evidence names. A remote host's
/// answer counts only with the engine the context names alive, and a
/// restart-park's restore (which records the server alone) starts a new
/// engine beside it, so the restore's recorded processes name no engine and
/// every such wake failed its canary (found live 2026-10-23, vLLM 0.32.0 with
/// LMCache on an enrolled host). Any other restore's evidence names the
/// engine it recorded.
fn woken_context(
    restore: &capyctl_domain::completion::StepExecutionContext,
    observation: &capyctl_domain::completion::EffectObservation,
) -> capyctl_domain::completion::StepExecutionContext {
    let mut context = restore.clone();
    context.identities =
        capyctl_domain::completion::ExecutionIdentities::Retained(observation.identities.clone());
    context
}

/// ADR 0028 note of 2026-10-16: what a wake commits once its canary passed.
/// The store accepts evidence only within the host's observation TTL and a
/// canary can outlast it, so the restore's own evidence, observed before the
/// canary, would be stale by the commit (the cause of the 2026-10-15 MN4
/// group wake failure, and the same order here). The wake commits it as
/// observed with the canary's answer (`answered`): the canary ran on the
/// launch's own key, a remote host's answer names the launch's engine alive
/// ([`crate::remote_execution`]), and an embedded engine's processes are
/// checked alive here. An engine without a canary keeps the restore's own.
fn after_canary(
    driver: &Driver,
    mut observation: capyctl_domain::completion::EffectObservation,
    answered: Option<i64>,
) -> Result<capyctl_domain::completion::EffectObservation, String> {
    if let Some(observed_at_ms) = answered {
        engine_processes_alive(driver, &mut observation.identities)?;
        observation.observed_at_ms = observed_at_ms;
    }
    Ok(observation)
}

fn service(error: impl std::fmt::Display) -> CoordinatorError {
    CoordinatorError::Service(error.to_string())
}

/// ADR 0036 §§5, 6: a complete embedding answer and its durable reference
/// comparison are prerequisites of Ready, never best-effort after it.
async fn embedding_readiness_check(
    shared: &Arc<Shared>,
    driver: &Arc<Driver>,
    instance: u32,
    context: capyctl_domain::completion::StepExecutionContext,
) -> Result<i64, CoordinatorError> {
    use crate::wake_canary::{CANARY_DEADLINE, CANARY_TOKENS};
    let bound = remaining(shared, context.deadline_ms)?.min(CANARY_DEADLINE);
    let answer = tokio::time::timeout(
        bound,
        driver.engine.wake_canary(&context, CANARY_TOKENS, bound),
    )
    .await
    .map_err(|_| service("the embedding readiness canary timed out"))?
    .map_err(service)?;
    let capyctl_store::wake_canary::WakeCanaryReference::Embedding(reference) =
        crate::wake_canary::reference(&answer.answer)
    else {
        return Err(service(
            "the embedding readiness canary answered another probe kind",
        ));
    };
    let now = (shared.clock)()?;
    let outcome = shared
        .with_owner(move |owner| {
            owner
                .store()
                .record_embedding_readiness(owner.session(), &context, instance, reference, now)
                .map_err(service)
        })
        .await?;
    if outcome == capyctl_store::wake_canary::EmbeddingCanaryOutcome::Differs {
        return Err(service(
            "wake_mismatch: the restarted embedding differs from its reference",
        ));
    }
    Ok(answer.observed_at_ms)
}

/// Owner decision 2026-10-09: record the launch `context` names' wake canary
/// reference at its first readiness. Nothing is recorded when the engine has
/// no canary or its probe fails.
async fn record_wake_canary(
    shared: &Arc<Shared>,
    driver: &Arc<Driver>,
    instance: u32,
    context: &capyctl_domain::completion::StepExecutionContext,
) {
    use crate::wake_canary::{CANARY_DEADLINE, CANARY_TOKENS};
    // Bounded here too: an engine that never answers must not hold the
    // worker (found live 2026-10-15 for the wake's own canary).
    if let Ok(Ok(answer)) = tokio::time::timeout(
        CANARY_DEADLINE,
        driver
            .engine
            .wake_canary(context, CANARY_TOKENS, CANARY_DEADLINE),
    )
    .await
    {
        let _ = store_wake_canary(shared, instance, context, &answer.answer).await;
    }
}

async fn store_wake_canary(
    shared: &Arc<Shared>,
    instance: u32,
    context: &capyctl_domain::completion::StepExecutionContext,
    answer: &capyctl_adapters::completion_probe::CanaryEvidence,
) -> Result<(), CoordinatorError> {
    let reference = crate::wake_canary::reference(answer);
    let (deployment, generation, incarnation) = (
        context.token.deployment_id.clone(),
        context.token.generation,
        context.incarnation.clone(),
    );
    shared
        .with_owner(move |owner| {
            let now = capyctl_protocol::now_unix_ms();
            owner
                .store()
                .record_wake_canary(
                    &deployment,
                    instance,
                    generation,
                    &incarnation,
                    &reference,
                    now,
                )
                .map(|_| ())
                .map_err(service)
        })
        .await
}

/// Owner decision 2026-10-09: after a wake's own steps succeeded, the same
/// probe as at first readiness, compared with the launch's reference. Bounded
/// by the wake's own deadline and the canary's bound.
async fn wake_canary_check(
    shared: &Arc<Shared>,
    driver: &Arc<Driver>,
    work: &ResidencyWork,
    context: &capyctl_domain::completion::StepExecutionContext,
) -> CanaryCheck {
    use crate::wake_canary::{verdict, Verdict, CANARY_DEADLINE, CANARY_TOKENS};
    let now = (shared.clock)().unwrap_or(context.deadline_ms);
    let bound =
        Duration::from_millis(u64::try_from(context.deadline_ms.saturating_sub(now)).unwrap_or(0))
            .min(CANARY_DEADLINE);
    let answer = match driver
        .engine
        .wake_canary(context, CANARY_TOKENS, bound)
        .await
    {
        Ok(answer) => answer,
        Err(RuntimeError::Unsupported) => return CanaryCheck::Passed(None),
        Err(error) => {
            return CanaryCheck::Unanswered(format!("the wake canary was not answered: {error}"))
        }
    };
    let (deployment, instance, generation, incarnation) = (
        context.token.deployment_id.clone(),
        work.instance,
        context.token.generation,
        context.incarnation.clone(),
    );
    let stored = shared
        .with_owner(move |owner| {
            owner
                .store()
                .wake_canary(&deployment, instance, generation, &incarnation)
                .map_err(service)
        })
        .await;
    let stored = match stored {
        Ok(stored) => stored,
        Err(error) => {
            return CanaryCheck::Unanswered(format!(
                "the wake canary's reference could not be read: {error}"
            ))
        }
    };
    match verdict(stored.as_ref(), &answer.answer) {
        Verdict::Matches => CanaryCheck::Passed(Some(answer.observed_at_ms)),
        Verdict::Differs => CanaryCheck::Differs,
        // The first readiness recorded none: this wake's answer becomes the
        // reference, as at first readiness (ADR 0028 §12's rule for groups).
        Verdict::Unreferenced => {
            let _ = store_wake_canary(shared, work.instance, context, &answer.answer).await;
            CanaryCheck::Passed(Some(answer.observed_at_ms))
        }
    }
}

/// Owner decision 2026-10-09: the wake `work` failed `wake_mismatch`; record
/// it, which names the code in the instance's status and owes its stop.
async fn record_wake_mismatch(
    shared: &Arc<Shared>,
    work: &ResidencyWork,
    context: &capyctl_domain::completion::StepExecutionContext,
) -> Result<(), CoordinatorError> {
    let (deployment, instance, generation, operation) = (
        work.deployment_id.clone(),
        work.instance,
        context.token.generation,
        work.operation_id.clone(),
    );
    shared
        .with_owner(move |owner| {
            owner
                .store()
                .record_wake_mismatch(&deployment, instance, generation, &operation)
                .map_err(service)
        })
        .await
}

/// Found live 2026-10-15: the wake `work` did not complete for a reason
/// other than its canary (`code` is `wake_reload_failed` or
/// `wake_uncertain`); name it in the instance's status. The code only names
/// the failure: the stop it owes is read from the wake's uncertain step
/// ([`retry_wake_stops`]), so a code that cannot be recorded (the instance
/// was stopped meanwhile) never keeps the step from reading uncertain.
async fn record_wake_failure(
    shared: &Arc<Shared>,
    work: &ResidencyWork,
    context: &capyctl_domain::completion::StepExecutionContext,
    code: &'static str,
) {
    let (deployment, instance, generation) = (
        work.deployment_id.clone(),
        work.instance,
        context.token.generation,
    );
    let _ = shared
        .with_owner(move |owner| {
            owner
                .store()
                .record_wake_failure(&deployment, instance, generation, code)
                .map_err(service)
        })
        .await;
}

/// Owner decision 2026-10-09 (R42 pattern), extended to every wake that did
/// not complete (found live 2026-10-15): one scheduler pass's retry of every
/// stop a single launch's uncertain wake still owes (`wake_mismatch`,
/// `wake_reload_failed`, `wake_uncertain`), read from the store (so a
/// controller restart retries it too). It is an ordinary stop of the
/// instance under the engine-exit principal: the host terminates the
/// recorded engine and everything is released only on its gone evidence;
/// the status names the code as its last error, and the next request starts
/// the instance fresh. Until one is accepted the instance's dispatch stays
/// closed and its memory charged. Returns whether any stop was accepted.
async fn retry_wake_stops(shared: &Arc<Shared>) -> Result<bool, CoordinatorError> {
    let owed = shared
        .with_owner(|owner| owner.store().wake_stops_due().map_err(service))
        .await?;
    if owed.is_empty() {
        return Ok(false);
    }
    let commands = CoordinatorCommands {
        shared: shared.clone(),
    };
    Ok(tokio::task::spawn_blocking(move || {
        owed.iter()
            .filter(|owed| {
                crate::engine_exit::accept_instance_stop(
                    &commands,
                    &owed.deployment_id,
                    owed.instance_index,
                    crate::engine_exit::EXIT_PRINCIPAL,
                    &format!("wake-stop:{}:{}", owed.operation_id, owed.generation),
                )
                .is_ok()
            })
            .count()
            > 0
    })
    .await
    .unwrap_or(false))
}

/// The engine effect of one park or restore. A remote host runs the whole
/// restore contract as one command (W4) and answers with all four facts; an
/// embedded vLLM engine runs SPEC §9.1's steps one persisted call each, then a
/// fresh model probe, and any failure after the first effect is uncertain,
/// never retried (T20). An embedded group must still be every recorded engine
/// process (SPEC §13.2); a helper may have exited (ADR 0027).
async fn residency_effect(
    driver: &Arc<Driver>,
    kind: ResidencyKind,
    context: capyctl_domain::completion::StepExecutionContext,
) -> Result<capyctl_domain::completion::EffectObservation, RuntimeError> {
    use capyctl_domain::completion::Milestone;
    let action = match kind {
        ResidencyKind::Park => RuntimeAction::Park,
        ResidencyKind::Restore => RuntimeAction::Restore,
    };
    let mut observation = driver
        .engine
        .execute_persisted(&RuntimeCommand {
            action,
            context: context.clone(),
        })
        .await?;
    if kind == ResidencyKind::Restore && observation.facts != kind.facts() {
        if observation.facts != [Milestone::AllocationsRestored] {
            return Err(RuntimeError::Uncertain(
                "the restore reported unexpected evidence".into(),
            ));
        }
        for (next, suffix) in [
            (RuntimeAction::ReloadWeights, "reload"),
            (RuntimeAction::InvalidateCache, "cache"),
            (RuntimeAction::Probe, "probe"),
        ] {
            let mut sub = context.clone();
            sub.token.step_id = format!("{}:{suffix}", context.token.step_id);
            let step = driver
                .engine
                .execute_persisted(&RuntimeCommand {
                    action: next,
                    context: sub,
                })
                .await
                .map_err(|error| match error {
                    error @ (RuntimeError::Uncertain(_) | RuntimeError::ReloadFailed(_)) => error,
                    other => RuntimeError::Uncertain(format!(
                        "the restore stopped after its first effect: {other}"
                    )),
                })?;
            observation.facts.extend(step.facts);
            observation.observed_at_ms = step.observed_at_ms;
            observation.receipt = step.receipt;
        }
        observation.token = context.token.clone();
    }
    engine_processes_alive(driver, &mut observation.identities).map_err(RuntimeError::Uncertain)?;
    Ok(observation)
}

/// SPEC §13.2: an embedded engine's evidence still names every recorded
/// engine process, each the one alive; ADR 0027: a helper may have exited,
/// and the evidence then names only what is alive. A remote host's evidence
/// is its own, unchanged here.
fn engine_processes_alive(
    driver: &Driver,
    identities: &mut Vec<capyctl_domain::completion::ProcessIdentity>,
) -> Result<(), String> {
    // SPEC §6.1: use the immutable binding's process observer. Native
    // tools check the recorded boot, PID and start time, as at launch.
    let Some(tools) = driver.tools.as_ref() else {
        return Ok(());
    };
    identities.retain(|identity| {
        !identity.is_helper()
            || tools.present(identity) == capyctl_domain::completion::Presence::Alive
    });
    match identities
        .iter()
        .find(|identity| tools.present(identity) != capyctl_domain::completion::Presence::Alive)
    {
        Some(identity) => Err(format!(
            "recorded {} process {} is not the one alive",
            identity.role, identity.pid
        )),
        None => Ok(()),
    }
}

/// SPEC §6.5 (W5): advance open preinitializes and, at most once a second,
/// the idle policy. Returns whether anything was accepted.
async fn residency_policy(shared: &Arc<Shared>) -> Result<bool, CoordinatorError> {
    if !shared.initializing.load(Ordering::Acquire) {
        return Ok(false);
    }
    let eligible = shared.observations.eligible_hosts();
    let progress = shared
        .read(move |owner, now| {
            owner
                .store()
                .advance_preinitialize(owner.session(), now, eligible.as_ref())
        })
        .await?;
    let mut changed = !progress.is_empty();
    let idle = shared.options.idle;
    if idle.ready_idle_ms.is_none() && idle.parked_idle_ms.is_none() {
        return Ok(changed);
    }
    let now = (shared.clock)()?;
    let last = shared.idle_checked_ms.load(Ordering::Acquire);
    if last != i64::MIN && now.saturating_sub(last) < 1_000 {
        return Ok(changed);
    }
    shared.idle_checked_ms.store(now, Ordering::Release);
    let activity = shared
        .activity
        .lock()
        .map_err(|_| shared.fail("activity registry poisoned"))?
        .clone();
    let floor = shared.started_ms;
    let actions = shared
        .read(move |owner, now| {
            let last = |deployment: &str, generation: i64| {
                [generation, -1]
                    .iter()
                    .filter_map(|g| activity.get(&(deployment.to_owned(), *g)).copied())
                    .max()
            };
            owner
                .store()
                .apply_idle_policy(owner.session(), now, idle, &last, floor)
        })
        .await?;
    changed |= !actions.is_empty();
    Ok(changed)
}

/// The receipt a local engine's quiescence leaves on a cancelling lease: a
/// client hang-up, a cut, or (SPEC §10, amended 2026-10-17) an engine's error
/// answer.
const LOCAL_CANCELLATION_RECEIPT: &str = "the engine's own counters read no running and no waiting request after the request was cancelled or answered with an error";
/// The receipt a remote host's load report leaves on a cancelling lease.
const REMOTE_CANCELLATION_RECEIPT: &str = "the host reported the launch's engine with 0 running and 0 waiting and 0 in flight at its ingress after the request was cancelled or answered with an error";
/// One quiescence question may take no longer than this.
const QUIESCENCE_QUESTION_BOUND: Duration = Duration::from_secs(3);
/// ADR 0032 §3: one abort may take no longer than this, a margin above the
/// drivers' own bounds (the local SGLang post at 3 s, a host's AbortRequest
/// at `remote_execution::ABORT_BOUND`).
const REQUEST_ABORT_BOUND: Duration =
    crate::remote_execution::ABORT_BOUND.saturating_add(Duration::from_secs(1));

fn lease_store_error(error: capyctl_store::StoreError) -> LifecycleError {
    match error {
        capyctl_store::StoreError::Sql(error) => LifecycleError::Sql(error),
        _ => LifecycleError::CorruptStoredData,
    }
}

/// The longest a binding waits before it is asked again after its engine
/// left a quiescence question unanswered.
const QUIESCENCE_BACKOFF_CAP: Duration = Duration::from_secs(30);

/// After `timeouts` unanswered questions in a row, how long the binding waits
/// before it is asked again: one second, doubling, up to the cap.
fn quiescence_backoff(timeouts: u32) -> Duration {
    Duration::from_secs(1)
        .saturating_mul(
            1u32.checked_shl(timeouts.saturating_sub(1).min(16))
                .unwrap_or(u32::MAX),
        )
        .min(QUIESCENCE_BACKOFF_CAP)
}

/// One quiescence question's answer, applied by the scheduler on a later pass.
struct QuiescenceAnswer {
    binding_id: String,
    /// The newest hang-up the question was about; only leases cancelled at
    /// or before it close.
    cutoff_ms: i64,
    remote: bool,
    /// `None` when the engine did not answer within the bound.
    quiescent: Option<bool>,
}

/// SPEC §10 (amended 2026-10-01): at most every 250 ms, the retained bindings
/// with a cancelling lease, each with its driver. Reading them waits for no
/// engine. ADR 0031 §6, SPEC §10 (amended 2026-10-21): a cancellation settled
/// at stop (on an engine that reports no idle signal, or of a request the
/// engine never answered) is never listed (`cancelling_bindings`), so no
/// engine is asked about it; it settles only at its instance's verified exit,
/// in the stop's cleanup.
async fn cancelling_drivers(
    shared: &Arc<Shared>,
) -> Result<
    Vec<(
        capyctl_store::request_lease_cancellations::CancellingBinding,
        Arc<Driver>,
    )>,
    CoordinatorError,
> {
    // The lease ledger stamps a cancellation on the wall clock, so the
    // questions are paced on that same clock.
    let now = capyctl_protocol::now_unix_ms();
    let last = shared.cancel_checked_ms.load(Ordering::Acquire);
    if last != i64::MIN && now.saturating_sub(last) < 250 {
        return Ok(vec![]);
    }
    shared.cancel_checked_ms.store(now, Ordering::Release);
    let cancelling = shared
        .read(|owner, _| {
            owner
                .store()
                .cancelling_bindings(owner.session())
                .map_err(lease_store_error)
        })
        .await?;
    if cancelling.is_empty() {
        return Ok(vec![]);
    }
    let retained = shared
        .retained
        .lock()
        .map_err(|_| shared.fail("runtime registry poisoned"))?;
    Ok(cancelling
        .into_iter()
        .filter_map(|c| retained.get(&c.binding_id).cloned().map(|d| (c, d)))
        .collect())
}

/// SPEC §10 (amended 2026-10-01): ask one engine, bounded, whether it has
/// been quiescent since the binding's newest hang-up. Quiescence is
/// engine-wide: another request on the engine keeps the cancelled one charged.
async fn ask_quiescence(
    cancelling: capyctl_store::request_lease_cancellations::CancellingBinding,
    driver: Arc<Driver>,
) -> QuiescenceAnswer {
    let member = capyctl_adapters::traits::MemberRef {
        deployment_id: cancelling.deployment_id.clone(),
        member_id: cancelling.binding_id.clone(),
    };
    // A remote sample is clamped to the time it reached the controller, so
    // the question is about the hang-up, not about the time it is asked.
    let cutoff_ms = cancelling.newest_cancelled_at_ms;
    let quiescent = tokio::time::timeout(
        QUIESCENCE_QUESTION_BOUND,
        driver.engine.engine_quiescent(&member, cutoff_ms),
    )
    .await
    .ok();
    QuiescenceAnswer {
        binding_id: cancelling.binding_id,
        cutoff_ms,
        remote: driver.settle.is_some(),
        quiescent,
    }
}

/// Close the binding's leases cancelled at or before the answer's cutoff.
/// Returns whether any closed.
async fn settle_quiescent(
    shared: &Arc<Shared>,
    answer: QuiescenceAnswer,
) -> Result<bool, CoordinatorError> {
    let receipt = if answer.remote {
        REMOTE_CANCELLATION_RECEIPT
    } else {
        LOCAL_CANCELLATION_RECEIPT
    };
    let binding = answer.binding_id.clone();
    let before = cancelling_leases(shared, &binding).await;
    let settled = shared
        .read(move |owner, _| {
            owner
                .store()
                .settle_cancelled_leases(
                    owner.session(),
                    &answer.binding_id,
                    answer.cutoff_ms,
                    receipt,
                )
                .map_err(lease_store_error)
        })
        .await?;
    if settled > 0 && !before.is_empty() {
        // ADR 0037 §3: the engine's idle reading settled these cancellations.
        let after = cancelling_leases(shared, &binding).await;
        settled_leases(shared, before.into_iter().filter(|l| !after.contains(l)));
    }
    Ok(settled > 0)
}

/// ADR 0037 §3: the cancelling leases on `binding`'s lane, read beside a
/// settlement only while tracing is on (nothing is read otherwise).
async fn cancelling_leases(shared: &Arc<Shared>, binding: &str) -> Vec<String> {
    if !shared.traces.is_on() {
        return Vec::new();
    }
    let binding = binding.to_owned();
    shared
        .read(move |owner, _| {
            owner
                .store()
                .cancelling_lease_ids(&binding)
                .map_err(lease_store_error)
        })
        .await
        .unwrap_or_default()
}

/// ADR 0037 §3 (ADR 0032 settlement): these requests' cancellations settled
/// (the engine's idle reading, or the instance's verified exit): the router's
/// held `capyctl.settle` span of each ends now.
fn settled_leases(shared: &Arc<Shared>, leases: impl IntoIterator<Item = String>) {
    let tracing = shared.traces.tracing();
    for lease in leases {
        tracing.settled(&lease, capyctl_trace::Outcome::Completed);
    }
}

/// SPEC §6.3: a Stop drains before it terminates. Admission to the instance
/// closed when the Stop was accepted; this waits, bounded by
/// `stop_drain_timeout` and by the time the cleanup itself still needs before
/// its deadline, for the requests already accepted to complete (their leases
/// close). SPEC §10: live requests are not killed while the bound runs. When it
/// passes with requests still charged, the Stop terminates anyway: an explicit
/// or policy Stop is the separate authorization force termination needs. Their
/// leases keep their accounting until they settle on evidence. ADR 0031 §6,
/// SPEC §10 (amended 2026-10-21): a cancelling lease settled at stop is not
/// waited for (`binding_outstanding_leases`); this stop's verified exit
/// settles it.
async fn drain_before_terminate(
    shared: &Arc<Shared>,
    work: &OrdinaryCleanupReceipt,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    let now = (shared.clock)()?;
    // Leave the cleanup its protocol bound before its deadline.
    let budget = u64::try_from(work.deadline_ms.saturating_sub(now).saturating_sub(
        i64::try_from(shared.options.protocol_timeout.as_millis()).unwrap_or(i64::MAX),
    ))
    .unwrap_or(0);
    let bound = shared
        .options
        .stop_drain_timeout
        .min(Duration::from_millis(budget));
    let until = tokio::time::Instant::now() + bound;
    let poll = shared.options.poll_interval.min(Duration::from_millis(100));
    loop {
        let binding = work.binding_id.clone();
        let outstanding = shared
            .read(move |owner, _| owner.store().binding_outstanding_leases(&binding))
            .await?
            .unwrap_or(0);
        if outstanding == 0 || tokio::time::Instant::now() >= until {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = stop.changed() => {
                return Err(CoordinatorError::Stopped("shutdown while draining before cleanup".into()))
            }
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

/// Spec §5, ADR 0023 §6, ADR 0029 §10: after the drain, an engine with its own
/// work counters (TensorFold's `/health`, llama.cpp's `/metrics`) is read
/// before the stop signal. Idle, exited or not listening,
/// it is signalled at once; hung, once the bound passes. Still answering busy
/// at the bound, nothing is sent: the cleanup stays uncertain and keeps its
/// accounting.
async fn idle_before_terminate(
    shared: &Arc<Shared>,
    work: &OrdinaryCleanupReceipt,
    driver: &Driver,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    let binding = work.binding_id.clone();
    let deployment_id = shared
        .read(move |owner, _| owner.store().binding_lane(&binding))
        .await?
        .map(|(deployment, _)| deployment)
        .unwrap_or_default();
    let member = capyctl_adapters::traits::MemberRef {
        deployment_id,
        member_id: work.binding_id.clone(),
    };
    // An engine without its own counters answers `None` at once; the lease
    // drain above alone decides for it.
    let now = (shared.clock)()?;
    let budget = u64::try_from(work.deadline_ms.saturating_sub(now).saturating_sub(
        i64::try_from(shared.options.protocol_timeout.as_millis()).unwrap_or(i64::MAX),
    ))
    .unwrap_or(0);
    let idle = capyctl_adapters::tensorfold::wait_idle(
        driver.engine.as_ref(),
        &member,
        Duration::from_millis(budget),
        crate::supervised::cancelled(stop),
    )
    .await;
    if idle {
        Ok(())
    } else if *stop.borrow() {
        Err(CoordinatorError::Stopped(
            "shutdown while waiting for the engine to be idle".into(),
        ))
    } else {
        Err(CoordinatorError::Service(
            "the engine still reports work in flight; the stop was not sent".into(),
        ))
    }
}

/// ADR 0028 §11: the Stop of a Ready group. The head's ingress closed when
/// the Stop was accepted and its requests drain as for any Stop; then every
/// member is terminated at once and settled on its own host's evidence
/// ([`crate::group_settlement::stop_group`]). The cleanup completes, freeing
/// the head's binding and endpoint, only once every member has settled; a
/// member left uncertain keeps its charge and the cleanup unproven, retried
/// like any unproven cleanup.
async fn drive_group_cleanup(
    shared: &Arc<Shared>,
    work: &OrdinaryCleanupReceipt,
    hosts: Arc<dyn crate::group_activation::GroupHosts>,
    bound: capyctl_store::groups::BoundGroup,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    use crate::group_settlement::{recorded_reason, stop_group, GroupTarget};
    remaining(shared, work.deadline_ms)?;
    if *stop.borrow() || !shared.accepting.load(Ordering::Acquire) {
        return Err(CoordinatorError::Stopped(
            "shutdown before cleanup arm".into(),
        ));
    }
    drain_before_terminate(shared, work, stop).await?;
    let step = work.step_id.clone();
    let (arm, context) = shared
        .read(move |owner, now| {
            owner
                .store()
                .arm_ordinary_cleanup_with_context(owner.session(), &step, now)
        })
        .await?;
    if !permits_send(&arm) {
        return Err(CoordinatorError::Service(
            "recorded cleanup arm is not replay permission".into(),
        ));
    }
    let context = context.ok_or_else(|| shared.fail("new cleanup arm missing context"))?;
    if context.binding_id != work.binding_id
        || context.operation_id != work.operation_id
        || context.step_id != work.step_id
        || context.deadline_ms != work.deadline_ms
    {
        return Err(shared.fail("cleanup binding mismatch"));
    }
    let step = work.step_id.clone();
    let expected = context.clone();
    let ttl = shared
        .read(move |owner, now| {
            owner
                .store()
                .revalidate_ordinary_cleanup_send(owner.session(), &step, &expected, now)
        })
        .await?;
    let ctx = crate::group_activation::GroupCtx {
        owner: shared.owner.clone(),
        hosts,
        observations: shared.observations.clone(),
        clock: shared.clock.clone(),
    };
    let reason = recorded_reason(
        &ctx,
        &bound.deployment_id,
        bound.instance_index,
        bound.plan.generation(),
    );
    let target = GroupTarget {
        deployment_id: bound.deployment_id,
        instance_index: bound.instance_index,
        revision: work.revision,
        operation_id: work.operation_id.clone(),
        plan: bound.plan,
    };
    // ADR 0037 §6: a switch release's stop carries the release's context.
    let release = shared.traces.bound(&target.deployment_id);
    let settlement = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during group stop".into())),
        settlement = crate::activation_trace::within(release, stop_group(&ctx, &target, reason)) => settlement,
    };
    if let capyctl_store::groups::GroupSettlement::Partial { unsettled } = settlement {
        return Err(CoordinatorError::Service(format!(
            "group_member_uncertain: ranks {unsettled:?} are not proven gone"
        )));
    }
    // Every member, the head included, was proven gone by its own host; the
    // head's binding records the head's identities.
    let binding = work.binding_id.clone();
    let identities = shared
        .read(move |owner, _| owner.store().runtime_binding_identities(&binding))
        .await?;
    let evidence = CleanupEvidence {
        binding_id: work.binding_id.clone(),
        incarnation: work.incarnation.clone(),
        identities,
        observed_at_ms: (shared.clock)()?,
        receipt: "every group member settled on its own host's gone evidence".into(),
    };
    let step = work.step_id.clone();
    let cancelling = cancelling_leases(shared, &work.binding_id).await;
    shared
        .read(move |owner, now| {
            owner
                .store()
                .complete_cleanup(owner.session(), &step, &evidence, now, ttl)
        })
        .await?;
    // ADR 0037 §3: the verified exit settled every cancellation on the head's
    // lane.
    settled_leases(shared, cancelling);
    Ok(())
}

async fn drive_cleanup(
    shared: &Arc<Shared>,
    work: &OrdinaryCleanupReceipt,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), CoordinatorError> {
    // ADR 0028 §11: a group head's binding is stopped as its whole group.
    if let Some(hosts) = shared.groups.clone() {
        let binding = work.binding_id.clone();
        let bound = shared
            .with_owner(move |owner| {
                owner
                    .store()
                    .group_of_binding(&binding)
                    .map_err(|error| CoordinatorError::Service(error.to_string()))
            })
            .await?;
        if let Some(bound) = bound {
            return drive_group_cleanup(shared, work, hosts, bound, stop).await;
        }
    }
    // ADR 0015: the scheduler hands a cleanup to its instance's lane only after
    // the predecessor's effect task has exited. Generation fencing or claim
    // handoff never cancels that future.
    let driver = shared
        .retained
        .lock()
        .map_err(|_| shared.fail("runtime registry poisoned"))?
        .get(&work.binding_id)
        .cloned()
        .ok_or_else(|| {
            // Review finding: not a shutdown. The cleanup is unclassifiable
            // here; its binding stays uncertain and pauses activations.
            CoordinatorError::Service("original runtime is not retained by this worker".into())
        })?;
    remaining(shared, work.deadline_ms)?;
    if *stop.borrow() || !shared.accepting.load(Ordering::Acquire) {
        return Err(CoordinatorError::Stopped(
            "shutdown before cleanup arm".into(),
        ));
    }
    drain_before_terminate(shared, work, stop).await?;
    idle_before_terminate(shared, work, &driver, stop).await?;
    let step = work.step_id.clone();
    let (arm, context) = shared
        .read(move |owner, now| {
            owner
                .store()
                .arm_ordinary_cleanup_with_context(owner.session(), &step, now)
        })
        .await?;
    if !permits_send(&arm) {
        return Err(CoordinatorError::Service(
            "recorded cleanup arm is not replay permission".into(),
        ));
    }
    let context = context.ok_or_else(|| shared.fail("new cleanup arm missing context"))?;
    if context.binding_id != work.binding_id
        || context.incarnation != work.incarnation
        || context.operation_id != work.operation_id
        || context.step_id != work.step_id
        || context.fence.revision != work.revision
        || context.fence.generation != work.generation
        || context.deadline_ms != work.deadline_ms
        || context.mode != capyctl_store::ordinary_lifecycle::cleanup::CleanupMode::TerminateOwned
    {
        return Err(shared.fail("cleanup binding mismatch"));
    }
    let step = work.step_id.clone();
    let expected = context.clone();
    let ttl = shared
        .read(move |owner, now| {
            owner
                .store()
                .revalidate_ordinary_cleanup_send(owner.session(), &step, &expected, now)
        })
        .await?;
    let now = (shared.clock)()?;
    if now < context.issued_at_ms
        || now >= context.deadline_ms
        || *stop.borrow()
        || !shared.accepting.load(Ordering::Acquire)
    {
        return Err(CoordinatorError::Service(
            "pre-send cleanup deadline or shutdown fence".into(),
        ));
    }
    let bound = Duration::from_millis((context.deadline_ms - now) as u64)
        .min(shared.options.protocol_timeout);
    // ADR 0037 §6: a switch release's stop carries the release's context.
    let release = shared.traces.bound(&context.fence.deployment_id);
    let evidence = tokio::select! {
        biased;
        _ = stop.changed() => return Err(CoordinatorError::Stopped("shutdown during cleanup".into())),
        result = crate::activation_trace::within(release, tokio::time::timeout(bound, (driver.cleanup)(context))) => result.map_err(|_| CoordinatorError::Service("cleanup timeout".into()))??,
    };
    let step = work.step_id.clone();
    let cancelling = cancelling_leases(shared, &work.binding_id).await;
    shared
        .read(move |owner, now| {
            owner
                .store()
                .complete_cleanup(owner.session(), &step, &evidence, now, ttl)
        })
        .await?;
    // ADR 0037 §3, ADR 0032: the instance's verified exit settled every
    // cancellation on its lane; their held settle spans end.
    settled_leases(shared, cancelling);
    shared
        .retained
        .lock()
        .map_err(|_| shared.fail("runtime registry poisoned"))?
        .remove(&work.binding_id);
    Ok(())
}

/// Found live 2026-09-23 (matrix M33): a wake held for capacity waited out its
/// whole deadline with no trace of why. The reason (a fixed resource-policy
/// message, never a credential) is logged once per step and reason.
fn log_blocked_residency(step_id: &str, why: &str) {
    static SEEN: std::sync::OnceLock<Mutex<std::collections::BTreeSet<(String, String)>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()));
    let Ok(mut seen) = seen.lock() else {
        return;
    };
    if seen.len() > 4096 {
        seen.clear();
    }
    if seen.insert((step_id.to_owned(), why.to_owned())) {
        capyctl_domain::role_log::event(
            serde_json::json!({"event": "residency_blocked", "step": step_id, "reason": why}),
        );
    }
}
