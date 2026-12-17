//! The vLLM adapter: implements the F0 `EngineAdapter` contract over vLLM's
//! OpenAI-compatible HTTP API. Engine-specific endpoints and launch
//! parameters for vLLM live here and only here (SPEC §9).

use async_trait::async_trait;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::policy::ParkPolicy;
use crate::traits::{
    AdapterError, CancellationOutcome, EngineAdapter, EngineState, MemberRef, OwnedProcessLaunch,
    ParkLevel, ParkOutcome, Phase, PlanInput, Quiescence, Readiness, ReloadOutcome,
    RenderedCommand, RequestRef, RestoreOutcome, RuntimeAction, RuntimeCommand, RuntimeError,
    WorkObservation,
};
use crate::vllm::http::{EngineHttp, HttpError};

/// Bytes the adapter reports as retained after a level-2 park (buffers the
/// engine keeps resident). F1: the live value is replaced by observed
/// engine telemetry during Spark hardware verification (design §8 step 4).
pub const LEVEL2_RETAINED_BYTES: i64 = 256;

/// Deep-park level-2 residue mapping (documented; simulator-tier constant
/// until live hardware verification measures real retention).
pub const fn level2_residue() -> i64 {
    LEVEL2_RETAINED_BYTES
}

/// vLLM adapter for one managed member's API surface.
///
/// One instance is built for one incarnation (Spec §3): the coordinator resolves
/// an adapter per `InitializeWork`, and `claim_incarnation` refuses a second claim
/// on the strength of that. Nothing is shared between launches, and a launch's
/// port, key and plan belong to this instance alone.
///
/// Parked-state observability (F1 design §3): the adapter tracks the last
/// known park state locally per member (`parked` flags keyed by
/// `member.member_id`) and reports `Phase::Parked` from it; `/v1/models`
/// alone never establishes Ready after a park. The controller corroborates
/// via operation provenance. The park state is keyed per member because the
/// legacy F1 `Controller` drives several members through one adapter; member
/// A's park must never make member B report Parked or Initializing. That
/// keying retires with the legacy controller.
pub struct VllmAdapter {
    forward: crate::forward::ChatHttp,
    http: EngineHttp,
    endpoint: String,
    fingerprint: String,
    policy: ParkPolicy,
    model_id: String,
    parked: Mutex<HashMap<String, bool>>,
    /// Launch contract (F1 design §4): the concrete vLLM serve command
    /// this adapter renders for managed launches.
    launch: Option<crate::vllm::args::PlanInputVllm>,
    /// Process tools supplied by the director (Spec §3). The builder spawns,
    /// watches and enumerates through them and never learns where the
    /// identities it produces are recorded.
    tools: Option<Arc<dyn OwnedProcessLaunch>>,
    /// The launch this adapter instance owns: the binding and incarnation it
    /// claimed. The claim is taken before a process exists, so a step that failed
    /// mid-launch still holds it and a repeat cannot start a second engine over
    /// the first one's memory. Spec §5 has cleanup take identities from the
    /// execution context, never from adapter memory, so none is kept here.
    launched: Mutex<Option<(String, String)>>,
    /// The per-launch engine credential. It reaches the engine through the
    /// child's environment and appears in no argv, log or receipt (Spec §3).
    engine_key: Option<String>,
    /// SPEC §9.1 / T21: the per-launch admin credential the guard keys the
    /// development routes with, apart from inference. Every new launch, embedded
    /// or remote, has one; `None` is only an engine launched before the admin
    /// role, which keeps its single-key guard until it restarts (ADR 0012).
    admin_key: Option<String>,
    /// The residency-step fence (SPEC §13.2): one step at a time, each recent
    /// step id once, and nothing further after a step whose outcome is unknown.
    residency: Mutex<ResidencyFence>,
    /// ADR 0010, discrete GPU design §5: the sleep level a park uses, from the
    /// deployment's declared residency at launch; never from a command.
    park_level: crate::vllm::residency::ParkLevel,
    /// ADR 0030 §1, §6 (amended 2026-10-21): the API the deployment serves,
    /// which decides how readiness and the wake canary are proven (§§3, 4).
    /// Set by whoever resolved the deployment; `chat` unless set.
    api: keystone_config::effective::DeploymentApi,
    /// ADR 0033 §7: the deployment's residency is `restart_only`: with
    /// LMCache on, a park stops the engine and keeps the server.
    restart_only: bool,
    /// ADR 0034: retained remote launches carry locally re-proven preservation.
    preserve_lmcache: bool,
}

#[derive(Default)]
struct ResidencyFence {
    active: bool,
    uncertain: bool,
    steps: crate::step_fence::RecentSteps,
}

impl VllmAdapter {
    pub fn new(
        base: reqwest::Url,
        api_key: Option<String>,
        fingerprint: String,
        policy: ParkPolicy,
        model_id: String,
    ) -> Self {
        Self {
            forward: crate::forward::ChatHttp::new(
                base.clone(),
                model_id.clone(),
                api_key.clone(),
                // ADR 0033 §5: the adapter's own requests are probes, which
                // carry no salt, and it does not know the launch's deployment
                // and revision; a salt reaching it is refused, never forwarded
                // unchanged. Client requests go through the router's
                // launch-specific forwarder.
                crate::forward::CacheSalt::Refused,
            ),
            endpoint: base.to_string(),
            http: EngineHttp::new(base, api_key),
            fingerprint,
            policy,
            model_id,
            parked: Mutex::new(HashMap::new()),
            launch: None,
            tools: None,
            launched: Mutex::new(None),
            engine_key: None,
            admin_key: None,
            residency: Mutex::new(ResidencyFence::default()),
            park_level: crate::vllm::residency::ParkLevel::Deep,
            api: keystone_config::effective::DeploymentApi::Chat,
            restart_only: false,
            preserve_lmcache: false,
        }
    }

    /// ADR 0030 §1: the API the deployment serves (`chat` unless set).
    pub fn with_api(mut self, api: keystone_config::effective::DeploymentApi) -> Self {
        self.api = api;
        self
    }

    /// ADR 0030 §3: whether readiness, the post-wake probe and the wake
    /// canary are the fixed decision probe rather than a generation.
    pub(super) fn decisions(&self) -> bool {
        self.api == keystone_config::effective::DeploymentApi::Decisions
    }

    pub(super) fn extractions(&self) -> bool {
        self.api == keystone_config::effective::DeploymentApi::Extractions
    }

    /// ADR 0036 §5: whether readiness, the post-wake probe and the wake
    /// canary are the fixed embedding probe, never a generation.
    pub(super) fn embeddings(&self) -> bool {
        self.api == keystone_config::effective::DeploymentApi::Embeddings
    }

    /// ADR 0010, discrete GPU design §5: park at the level the deployment's
    /// declared residency names. `host_backed` sleeps at level 1 (weights kept
    /// in host RAM); every other tier keeps the deep level 2. A `restart_only`
    /// launch never parks: its park policy refuses every sleep call.
    pub fn with_residency(mut self, residency: keystone_config::effective::Residency) -> Self {
        use crate::vllm::residency::ParkLevel;
        self.park_level = match residency {
            keystone_config::effective::Residency::HostBacked => ParkLevel::HostBacked,
            _ => ParkLevel::Deep,
        };
        self.restart_only = residency == keystone_config::effective::Residency::RestartOnly;
        self
    }

    /// ADR 0034 (2026-11-11): a retained host driver sets this only after
    /// proving active LMCache and recognizing its installed sleep chain.
    pub fn with_preserved_lmcache(mut self, recognized_active: bool) -> Self {
        self.preserve_lmcache = recognized_active;
        self
    }

    pub(super) fn preserves_lmcache(&self) -> bool {
        self.preserve_lmcache
            || self
                .launch
                .as_ref()
                .and_then(|launch| launch.lmcache.as_ref())
                .is_some_and(|state| state.vllm_preserves_sleep())
    }

    /// ADR 0033 §7: whether a Park or Restore of this launch is the
    /// restart-park one: LMCache is on, and the launch never sleeps (its
    /// residency is `restart_only`, or the host's deep-park policy is off).
    fn restart_park(&self) -> bool {
        (self.restart_only || !self.deep_park_enabled())
            && self
                .launch
                .as_ref()
                .and_then(|launch| launch.lmcache.as_ref())
                .is_some_and(|state| state.is_on())
    }

    /// ADR 0033 §7: one restart-park step, under the same residency fence
    /// as a sleep step.
    async fn restart_park_step(
        &self,
        command: &RuntimeCommand,
    ) -> Result<keystone_domain::completion::EffectObservation, RuntimeError> {
        let tools = self.tools.clone().ok_or(RuntimeError::Unsupported)?;
        self.begin_residency_step(&command.context.token.step_id)?;
        let member = MemberRef {
            deployment_id: command.context.token.deployment_id.clone(),
            member_id: command.context.binding_id.clone(),
        };
        let result = match command.action {
            RuntimeAction::Park => {
                // vLLM keeps no file rendezvous.
                let parked = crate::lmcache::park_engine(tools, command, None).await;
                if parked.is_ok() {
                    self.set_parked(&member, true);
                }
                parked
            }
            RuntimeAction::Restore => {
                // The new engine's readiness is read like a launch's: the
                // stopped one's parked state does not describe it.
                self.set_parked(&member, false);
                crate::vllm::initialize::restore_engine(self, command).await
            }
            _ => Err(RuntimeError::Unsupported),
        };
        self.end_residency_step(result.is_ok());
        result
    }

    /// The sleep level this launch parks at.
    pub(super) fn park_level(&self) -> crate::vllm::residency::ParkLevel {
        self.park_level
    }

    /// Whether the host's deep-park policy admits sleep, wake and collective
    /// calls for this launch (SPEC §9.1 / T21).
    /// The served model name a fresh probe addresses (SPEC §6.1).
    pub(super) fn served_model(&self) -> &str {
        &self.model_id
    }

    pub(super) fn deep_park_enabled(&self) -> bool {
        self.policy == ParkPolicy::Enabled
    }

    /// The engine control client, keyed with this launch's engine credential.
    pub(super) fn http(&self) -> &EngineHttp {
        &self.http
    }

    pub(super) fn mark_parked(&self, member: &MemberRef, parked: bool) {
        self.set_parked(member, parked);
    }

    /// Admit one residency step: none running, this step id not among the
    /// recent ones, and no earlier step left uncertain. Refusal here precedes
    /// any engine call. The step ids are not bounded over the launch's life: a
    /// launch parks and wakes as often as it is asked to (`step_fence`).
    pub(super) fn begin_residency_step(&self, step_id: &str) -> Result<(), RuntimeError> {
        let mut fence = self
            .residency
            .lock()
            .map_err(|_| RuntimeError::Unsupported)?;
        if fence.active || fence.uncertain || !fence.steps.admit(step_id) {
            return Err(RuntimeError::Unsupported);
        }
        fence.active = true;
        Ok(())
    }

    pub(super) fn end_residency_step(&self, succeeded: bool) {
        if let Ok(mut fence) = self.residency.lock() {
            fence.active = false;
            fence.uncertain |= !succeeded;
        }
    }

    /// Attach the managed-launch contract (F1 design §4): the concrete
    /// serve command this adapter renders in `render_plan`.
    pub fn with_launch(mut self, launch: crate::vllm::args::PlanInputVllm) -> Self {
        self.launch = Some(launch);
        self
    }

    /// Attach the process tools the director supplies for an owned launch
    /// (Spec §3). Without them the adapter answers Initialize with
    /// `Unsupported`: it has no way to spawn anything it could prove it owns.
    pub fn with_tools(mut self, tools: Arc<dyn OwnedProcessLaunch>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Attach the per-launch engine credential (Spec §3). It is delivered to
    /// the child through the environment only, and it is the credential this
    /// adapter then presents on every request of its own: the engine guards
    /// `/v1` with exactly this key, so a readiness probe or an inference probe
    /// sent without it is refused, never merely slow (SPEC §6.1).
    pub fn with_engine_key(mut self, engine_key: String) -> Self {
        let base = reqwest::Url::parse(&self.endpoint)
            .expect("the endpoint this adapter was built from is a URL");
        self.forward = crate::forward::ChatHttp::new(
            base.clone(),
            self.model_id.clone(),
            Some(engine_key.clone()),
            // ADR 0033 §5: refused here, as in the constructor.
            crate::forward::CacheSalt::Refused,
        );
        self.http = EngineHttp::new(base, Some(engine_key.clone()));
        if let Some(admin) = &self.admin_key {
            self.http = self.http.clone().with_admin_key(admin.clone());
        }
        self.engine_key = Some(engine_key);
        self
    }

    /// SPEC §9.1 / T21: a separate per-launch admin credential. It reaches the
    /// child as `KEYSTONE_VLLM_ADMIN_KEY`, the guard keys the development routes
    /// with it, and this adapter presents it on its control calls only; the
    /// engine key stays the inference key.
    pub fn with_admin_key(mut self, admin_key: String) -> Self {
        self.http = self.http.clone().with_admin_key(admin_key.clone());
        self.admin_key = Some(admin_key);
        self
    }

    /// The admin credential an Initialize hands the child, if any.
    pub(super) fn admin_key(&self) -> Option<&str> {
        self.admin_key.as_deref()
    }

    /// The engine's build fingerprint, for the receipt an Initialize records.
    pub(super) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The engine endpoint this adapter talks to, for the same receipt.
    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The three things an owned launch needs. Any one missing makes the step
    /// unsupported rather than partly performed. ADR 0028 §10 / ADR 0012: a
    /// headless group worker serves nothing and is handed no key, so it
    /// needs none (the key is then empty and never rendered).
    pub(super) fn launch_parts(
        &self,
    ) -> Result<
        (
            crate::vllm::args::PlanInputVllm,
            Arc<dyn OwnedProcessLaunch>,
            String,
        ),
        RuntimeError,
    > {
        let worker = |launch: &crate::vllm::args::PlanInputVllm| {
            launch.group.as_ref().is_some_and(|group| !group.is_head())
        };
        match (&self.launch, &self.tools, &self.engine_key) {
            (Some(launch), Some(tools), Some(key)) => {
                Ok((launch.clone(), tools.clone(), key.clone()))
            }
            (Some(launch), Some(tools), None) if worker(launch) => {
                Ok((launch.clone(), tools.clone(), String::new()))
            }
            _ => Err(RuntimeError::Unsupported),
        }
    }

    /// Claim this adapter's one launch. A second claim is refused: the adapter
    /// instance is built for a single incarnation, and a repeat would spawn a
    /// second engine while the first is still recorded as owned.
    pub(super) fn claim_incarnation(
        &self,
        binding_id: &str,
        incarnation: &str,
    ) -> Result<(), RuntimeError> {
        let mut launched = self
            .launched
            .lock()
            .map_err(|_| RuntimeError::Uncertain("launch record is poisoned".into()))?;
        if launched.is_some() {
            return Err(RuntimeError::Unsupported);
        }
        *launched = Some((binding_id.to_string(), incarnation.to_string()));
        Ok(())
    }

    fn require_policy(&self, _what: &str) -> Result<(), AdapterError> {
        // Deep-park security gate (SPEC §9.1 / T21): the profile-level
        // opt-in is required for every sleep/collective operation.
        match self.policy {
            ParkPolicy::Disabled => Err(AdapterError::PolicyDenied),
            ParkPolicy::Enabled => Ok(()),
        }
    }

    fn set_parked(&self, member: &MemberRef, v: bool) {
        self.parked
            .lock()
            .unwrap()
            .insert(member.member_id.clone(), v);
    }

    fn is_parked(&self, member: &MemberRef) -> bool {
        self.parked
            .lock()
            .unwrap()
            .get(&member.member_id)
            .copied()
            .unwrap_or(false)
    }

    fn uncertain_http(what: &str, e: HttpError) -> AdapterError {
        match e {
            HttpError::Uncertain(detail) => AdapterError::Uncertain(format!("{what}: {detail}")),
            other => AdapterError::Uncertain(format!("{what}: {other}")),
        }
    }
}

#[async_trait]
impl EngineAdapter for VllmAdapter {
    /// Spec §4: the builder performs Initialize end to end. SPEC §9.1: a deep
    /// park and its restoration are four persisted steps (`residency.rs`).
    /// Every other action stays refused — an adapter must never appear to
    /// grant a control path it does not have.
    async fn execute_persisted(
        &self,
        command: &RuntimeCommand,
    ) -> Result<keystone_domain::completion::EffectObservation, RuntimeError> {
        match command.action {
            RuntimeAction::Initialize => crate::vllm::initialize::initialize(self, command).await,
            RuntimeAction::Park | RuntimeAction::Restore if self.restart_park() => {
                self.restart_park_step(command).await
            }
            RuntimeAction::Park
            | RuntimeAction::Restore
            | RuntimeAction::ReloadWeights
            | RuntimeAction::InvalidateCache
            | RuntimeAction::Probe => crate::vllm::residency::execute(self, command).await,
            _ => Err(RuntimeError::Unsupported),
        }
    }

    async fn inspect(&self, member: &MemberRef) -> Result<EngineState, AdapterError> {
        // /v1/models presence tells us the API server is up and serving the
        // model id — but after a park the server stays up (F1 design §3),
        // so the local park tracking decides the phase.
        let serving = self.http.list_models().await.map_err(|e| {
            if matches!(e, HttpError::Unreachable(_)) {
                // The engine process is starting: its HTTP surface listens
                // only after weights are staged (minutes on GB10). Startup
                // non-listening is NOT a crash — the launcher owns crash
                // detection via process exit; readiness polls continue.
                AdapterError::Uncertain("engine not listening yet".into())
            } else {
                Self::uncertain_http("inspect", e)
            }
        })?;
        let phase = if self.is_parked(member) {
            Phase::Parked
        } else if serving.contains(&self.model_id) {
            Phase::Ready
        } else {
            Phase::Startup
        };
        Ok(EngineState {
            phase,
            retained_bytes: if self.is_parked(member) {
                level2_residue()
            } else {
                4096
            },
            build_fingerprint: Some(self.fingerprint.clone()),
        })
    }

    async fn render_plan(&self, plan: &PlanInput) -> Result<RenderedCommand, AdapterError> {
        let Some(spec) = &self.launch else {
            return Err(AdapterError::UnsupportedCapability);
        };
        let mut spec = spec.clone();

        spec.api_key = None; // launch secret rides the env, not argv (redaction)
        let mut cmd = crate::vllm::args::render_command(&spec)
            .map_err(|e| AdapterError::Uncertain(format!("render: {e}")))?;
        // The engine credential is delivered via environment (never argv),
        // redacted from fingerprints and journals (SPEC §8.2/§13.3).
        //
        // Spec §3 retires this name. The only caller left is the legacy F1
        // `Controller`, which the coordinator replaces; a native launch reaches
        // the engine through `initialize`, which sets `VLLM_API_KEY` instead and
        // never comes through here. The branch retires with that controller at S5,
        // and is left alone until then rather than changing behaviour nothing in
        // this slice exercises.
        if let Some(key) = &plan.engine_api_key {
            cmd.env
                .insert("KEYSTONE_ENGINE_API_KEY".into(), key.clone());
        }
        // The engine's runtime PATH carries its own venv bin (the JIT
        // compile step needs the venv's tools, e.g. ninja).
        if let Some(extra) = &spec.engine_path_extra {
            let sys = std::env::var("PATH").unwrap_or_default();
            cmd.env.insert("PATH".into(), format!("{extra}:{sys}"));
        }
        if let Some(log) = &spec.engine_log {
            // One log per deployment member: concurrent/repeat launches
            // must not truncate each other's evidence, but a shared append
            // target for the same member keeps the runbook readable.
            cmd.env.insert(
                "KEYSTONE_ENGINE_LOG".into(),
                format!("{log}.{}", plan.member_id),
            );
        }
        Ok(cmd)
    }

    async fn check_readiness(&self, member: &MemberRef) -> Result<Readiness, AdapterError> {
        // SPEC §6.1: liveness of an HTTP server is not model readiness.
        // A parked engine is never Ready (parked-state observability) —
        // keyed by THIS member: another deployment's park must not make
        // this member read Initializing.
        if self.is_parked(member) {
            return Ok(Readiness::Initializing);
        }
        let ids = match self.http.list_models().await {
            Ok(ids) => ids,
            Err(HttpError::Unreachable(_)) => {
                // Not listening yet: Initializing (the readiness loop
                // polls); crash detection is the launcher's job.
                return Ok(Readiness::Initializing);
            }
            // The stage, not the step: the readiness loop adds "readiness" itself,
            // and naming the same thing twice in one reason helps nobody.
            Err(e) => return Err(Self::uncertain_http("model list", e)),
        };
        if ids.contains(&self.model_id) {
            Ok(Readiness::Ready)
        } else {
            Ok(Readiness::Initializing)
        }
    }

    async fn prepare_park(&self, member: &MemberRef) -> Result<Quiescence, AdapterError> {
        // Quiescence = what the adapter can prove: no live work observed.
        if self.is_parked(member) {
            return Ok(Quiescence {
                quiescent: true,
                unproven: None,
            });
        }
        // SPEC §10 step 4, §9.2: the engine's own running and waiting gauges
        // must both read zero. An unreadable or missing gauge is unknown work,
        // which is never quiescence.
        let quiescent = matches!(self.http.work_counts().await, Ok(Some((running, waiting))) if running == 0.0 && waiting == 0.0);
        Ok(Quiescence {
            quiescent,
            unproven: None,
        })
    }

    async fn engine_quiescent(&self, member: &MemberRef, _after_ms: i64) -> bool {
        // SPEC §10 (amended 2026-10-01): read now, so any past `after_ms`
        // holds. A parked member runs nothing, as in `prepare_park`.
        if self.is_parked(member) {
            return true;
        }
        matches!(self.http.work_counts().await, Ok(Some((r, w))) if r == 0.0 && w == 0.0)
    }

    async fn park(
        &self,
        member: &MemberRef,
        level: ParkLevel,
    ) -> Result<ParkOutcome, AdapterError> {
        // Deep-park security gate (SPEC §9.1 / T21): both sleep levels on the
        // vllm-sleep profile require the host-policy opt-in — the profile
        // itself is gated, not just the operations (design §7).
        self.require_policy("park")?;
        let outcome = self
            .http
            .sleep(
                match level {
                    ParkLevel::One => 1,
                    ParkLevel::Two => 2,
                },
                self.preserves_lmcache(),
                std::time::Duration::from_secs(crate::vllm::http::ENGINE_CONTROL_TIMEOUT_SECS),
            )
            .await
            .map_err(|e| Self::uncertain_http("park", e))?;
        match outcome {
            crate::vllm::SleepOutcome::Applied => {
                self.set_parked(member, true);
                Ok(ParkOutcome::Parked {
                    retained_bytes: level2_residue(),
                })
            }
        }
    }

    async fn restore(&self, member: &MemberRef) -> Result<RestoreOutcome, AdapterError> {
        // Waking allocations alone is not successful restoration (SPEC §9.1):
        // wake, then reload weights through the collective, then the caller
        // verifies readiness + generation.
        self.http
            .wake()
            .await
            .map_err(|e| Self::uncertain_http("restore wake", e))?;
        self.reload_weights(member).await?;
        // Discarded KV allocations must never be reused through stale prefix
        // metadata. Require invalidation after reload, before releasing Ready.
        self.http
            .reset_prefix_cache()
            .await
            .map_err(|e| Self::uncertain_http("restore cache reset", e))?;
        self.set_parked(member, false);
        Ok(RestoreOutcome::Restored)
    }

    async fn reload_weights(&self, _member: &MemberRef) -> Result<ReloadOutcome, AdapterError> {
        // Collective control, invoked once through the lead (SPEC §11):
        // gated by the same policy as park.
        self.require_policy("reload_weights")?;
        self.http
            .collective_rpc(std::time::Duration::from_secs(
                crate::vllm::http::WEIGHT_RELOAD_TIMEOUT_SECS,
            ))
            .await
            .map_err(|e| Self::uncertain_http("reload_weights", e))?;
        Ok(ReloadOutcome::Reloaded)
    }

    async fn observe_work(&self, member: &MemberRef) -> Result<WorkObservation, AdapterError> {
        // vLLM exposes no per-request in-flight HTTP surface in the pinned
        // API; accounting rides on stream correlation in the router. The
        // adapter reports what it can prove: nothing observable → Unknown
        // unless parked (a parked engine is provably idle).
        if self.is_parked(member) {
            return Ok(WorkObservation::Idle);
        }
        Ok(WorkObservation::Unknown)
    }

    async fn cancel_work(
        &self,
        _member: &MemberRef,
        _req: &RequestRef,
        require_ack: bool,
    ) -> Result<CancellationOutcome, AdapterError> {
        // vLLM exposes no cancellation-ack API (F1 design §3): the adapter
        // reports uncertainty unless a stream closed cleanly (router-side).
        let _ = require_ack;
        Ok(CancellationOutcome::Uncertain)
    }
    /// Owner decision 2026-10-09: the wake canary of an embedded launch, the
    /// completion probe on this engine's own loopback endpoint and key,
    /// observed when its answer arrived. ADR 0030 §4: a decisions launch's
    /// canary is the fixed decision probe instead (a decision model's
    /// reference is its answer, never a generation), and ADR 0036 §6 an
    /// embeddings launch's the fixed embedding probe; neither ever answers
    /// `Unsupported` (that would pass a wake unchecked).
    async fn wake_canary(
        &self,
        _context: &keystone_domain::completion::StepExecutionContext,
        max_tokens: u32,
        bound: std::time::Duration,
    ) -> Result<crate::completion_probe::CanaryAnswer, RuntimeError> {
        use crate::completion_probe::{CanaryAnswer, CanaryEvidence};
        use keystone_config::effective::DeploymentApi;
        let answer = match self.api {
            DeploymentApi::Decisions => CanaryEvidence::Decision(
                crate::traits::ChatForward::decision_probe(self, self.served_model(), bound)
                    .await
                    .map_err(|e| {
                        RuntimeError::Uncertain(crate::vllm::args::redact_text(&format!(
                            "vLLM did not answer the decision probe: {e}"
                        )))
                    })?,
            ),
            DeploymentApi::Embeddings => CanaryEvidence::Embedding(
                crate::traits::ChatForward::embedding_probe(self, self.served_model(), bound)
                    .await
                    .map_err(|e| {
                        RuntimeError::Uncertain(crate::vllm::args::redact_text(&format!(
                            "vLLM did not answer the embedding probe: {e}"
                        )))
                    })?,
            ),
            DeploymentApi::Extractions | DeploymentApi::Videos => {
                return Err(RuntimeError::Unsupported)
            }
            DeploymentApi::Chat => CanaryEvidence::Generated(
                crate::traits::ChatForward::complete_probe(
                    self,
                    self.served_model(),
                    max_tokens,
                    bound,
                )
                .await
                .map_err(|e| {
                    RuntimeError::Uncertain(crate::vllm::args::redact_text(&format!(
                        "vLLM did not answer the wake canary: {e}"
                    )))
                })?,
            ),
        };
        let observed_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .ok_or_else(|| {
                RuntimeError::Uncertain("the system clock is before the epoch".into())
            })?;
        Ok(CanaryAnswer {
            answer,
            observed_at_ms,
        })
    }
}
#[async_trait]
impl crate::traits::ChatForward for VllmAdapter {
    async fn forward_chat_stream_async(
        &self,
        body: &crate::request::InferenceRequest,
        sink: &mut dyn crate::traits::ChatSink,
    ) -> Result<crate::traits::StreamEnded, AdapterError> {
        self.forward.stream_async(body, sink).await
    }
    async fn forward_chat(
        &self,
        body: &crate::request::InferenceRequest,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        self.forward.collect(body).await
    }
    async fn forward_chat_observed(
        &self,
        body: &crate::request::InferenceRequest,
        observer: &mut dyn crate::traits::ChatSink,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        self.forward.collect_observed(body, observer, None).await
    }
    async fn forward_chat_stream(
        &self,
        body: &crate::request::InferenceRequest,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<crate::traits::StreamEnded, AdapterError> {
        self.forward.stream(body, on_chunk).await
    }
    async fn complete_probe(
        &self,
        served: &str,
        max_tokens: u32,
        bound: std::time::Duration,
    ) -> Result<crate::completion_probe::ProbeAnswer, AdapterError> {
        self.http.complete_probe(served, max_tokens, bound).await
    }
    /// ADR 0030 §3, §6 (amended 2026-10-21: resolution still refuses vLLM
    /// decisions; this probe is ready for the release that admits them): the
    /// fixed decision on this
    /// engine's loopback endpoint with its inference key, which the guard
    /// admits on `/v1`, as the completion probe.
    async fn decision_probe(
        &self,
        served: &str,
        bound: std::time::Duration,
    ) -> Result<crate::decision_probe::DecisionAnswer, AdapterError> {
        self.http.decision_probe(served, bound).await
    }
    /// ADR 0036 §3-§4: an embeddings request, streamed through the shared
    /// forwarder's incremental checks with `model` rewritten both ways.
    async fn forward_embedding(
        &self,
        body: &crate::request::InferenceRequest,
        sink: &mut dyn crate::traits::EmbeddingSink,
    ) -> Result<crate::traits::EmbeddingAnswered, AdapterError> {
        self.forward.embed(body, sink).await
    }
    /// ADR 0036 §5: the fixed embedding on this engine's loopback endpoint
    /// with its inference key, which the guard admits on `/v1`, as the
    /// completion probe.
    async fn embedding_probe(
        &self,
        served: &str,
        bound: std::time::Duration,
    ) -> Result<crate::embedding_probe::EmbeddingAnswer, AdapterError> {
        self.http.embedding_probe(served, bound).await
    }
}
