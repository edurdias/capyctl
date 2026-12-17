//! What the inference router needs from the lifecycle authority.
//!
//! The router named a concrete `Controller`, which is why the coordinator could not
//! be substituted for it. This extracts the surface the router actually calls — four
//! methods — so the authority becomes a choice made once at wiring time.
//!
//! The surface is deliberately identical to what the router calls today. Narrowing
//! it is a separate decision: `idle_stop` and `wait_terminal` together are the
//! router-owned eviction the A2d plan requires be removed at cutover, because
//! selecting a victim and driving its transition is the authority's job, not the
//! router's. Preserving that here is a mechanical extraction, not an endorsement —
//! doing both at once would hide a behaviour change inside a refactor.

use crate::fault::LifecycleFault;
use async_trait::async_trait;
use keystone_adapters::traits::WorkObservation;
use keystone_config::effective::DeploymentApi;
use keystone_domain::LifecycleState;
use keystone_store::deployments::{DeploymentRow, OperationRow, PublicRoute};

use crate::operations::{Controller, ControllerError, OperationHandle};
use keystone_domain::LifecycleAction;

/// Where a deployment's running engine can be reached, and as what.
///
/// Every field belongs to one launch rather than to the deployment. The endpoint is
/// a leased port, the key is minted fresh per launch, and the served name comes from
/// the revision that launch froze. `incarnation` names the launch the other three
/// were read from, so a caller can tell a cached answer apart from a current one
/// instead of discovering the difference as a connection refused or a 401.
///
/// SPEC §13.3: the key authenticates to that engine and nothing else. No Debug is
/// derived, deliberately — a credential that can be formatted is a credential that
/// reaches a log.
#[derive(Clone, PartialEq, Eq)]
pub struct RuntimeEndpoint {
    /// The base URL the engine was leased, without a path.
    pub endpoint: String,
    /// The model name the engine was launched to answer to, which is not
    /// necessarily the public alias a client asked for.
    pub served_model: String,
    /// The key that launch was given, hex-encoded as the engine received it.
    /// `None` when the runtime was started without one.
    pub engine_key: Option<String>,
    /// The launch the fields above were read from.
    pub incarnation: String,
    /// SPEC §10 (`cache_salt`): the engine family the launch's revision froze
    /// (`vllm`, `sglang`, `tensorfold`), or `None` when it is not recorded.
    /// Decides whether a request's prefix-cache partition can be honoured.
    pub engine: Option<String>,
    /// ADR 0033 §5: the durable ID of the deployment this launch serves, read
    /// from the launch's binding. With `revision` it namespaces a request's
    /// `cache_salt` into the effective salt the engine receives.
    pub deployment_id: String,
    /// ADR 0033 §5: the revision this launch runs, read from its binding;
    /// never the deployment's current revision, which may already be newer.
    pub revision: u64,
    /// ADR 0032 §1–§3: this lane carries Keystone's request ID to the engine as
    /// SGLang's `rid` (through the host's ingress for a remote instance), and
    /// the authority can ask the engine to abort that `rid`
    /// ([`LifecyclePort::abort_request`]). Only an SGLang 0.5.22 launch with one
    /// tokenizer worker, on a host whose session declares the abort operation.
    pub request_abort: bool,
    /// ADR 0037 §§6, 7: the launch was started with engine tracing (its
    /// launch-time decision, recorded before Ready, was on). Only such a
    /// launch's engine is sent a trace context.
    pub engine_trace: bool,
    /// SPEC §10: true when this launch proved `cache_salt` prefix-cache
    /// partitioning during readiness (for engines like `llamacpp` whose
    /// support depends on the launched server build).
    pub cache_salt_supported: bool,
}

/// ADR 0013 §10 (unit I3): one instance of a deployment that holds a runtime,
/// with what the router's choice depends on.
///
/// Everything here is a hint for ranking. The lease grant re-checks the gate in
/// its own transaction, and the forwarder is resolved for exactly `generation`,
/// so a stale hint can cost a failover but never a request sent to the wrong
/// incarnation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServingInstance {
    pub instance_index: u32,
    /// Identifies this incarnation alone (ADR 0013 §5); fences its lease.
    pub generation: i64,
    /// The instance's placed host, for logs.
    pub host_id: Option<String>,
    /// The enrolled host whose ingress serves it; `None` for an engine the
    /// embedded role runs itself.
    pub remote_host: Option<String>,
    /// The launch the host reports this instance's load under.
    pub launch_command_id: Option<String>,
    /// Ready, admission and dispatch open, deployment not suspended.
    pub dispatch_open: bool,
    /// SPEC §13.2: a remote instance's host has a live control session. Always
    /// true for an embedded engine.
    pub host_live: bool,
    /// Owner decision 2026-09-23: the host's session is up but its heartbeats
    /// are silent past the suspend bound. Always false for an embedded engine.
    pub host_unresponsive: bool,
    /// SPEC §13.2 (W13): an owned process of this instance's engine exited;
    /// its dispatch is closed and its cleanup is being settled.
    pub engine_exited: bool,
    /// The latest fresh load sample reported for exactly this instance by the
    /// host that serves it, if any (W8). Absent is unknown load, never zero.
    pub load: Option<crate::load_table::LoadView>,
    /// ADR 0028 §9, §11: this incarnation is a multi-node group served at its
    /// head; the router watches each request it forwards here for its first
    /// token ([`LifecyclePort::report_group_stall`]).
    pub group: bool,
    /// ADR 0035 §§2, 7: the number of GPUs of its host this incarnation runs
    /// on; above 1, the router watches each request it forwards here for its
    /// first token like a group's, and a stall is reported the same way.
    pub local_tensor_parallel: u32,
}

#[async_trait]
pub trait LifecyclePort: Send + Sync {
    // Reads. Named projections rather than a store handle: the coordinator owns
    // its store exclusively behind the controller lock, so an authority cannot
    // hand one out, and a handle hides which state the router actually depends on.

    /// Resolve a public route to its deployment.
    fn find_deployment_by_route(
        &self,
        route: &str,
    ) -> Result<Option<DeploymentRow>, LifecycleFault>;

    /// Public routes currently eligible for admission, each with the API its
    /// deployment answers (ADR 0030 §5).
    fn list_enabled_routes(&self) -> Result<Vec<PublicRoute>, LifecycleFault>;

    /// ADR 0030 §2: the API a deployment's current revision serves. The
    /// router refuses the other endpoint for it before any activation.
    fn deployment_api(&self, deployment: &str) -> Result<DeploymentApi, LifecycleFault>;

    /// SPEC §10, ADR 0014 §2 (#240): the deployment's declared in-flight
    /// bound. `None` keeps the router's default for an undeclared setting or
    /// an authority without managed configuration. This is durable policy,
    /// never an engine-load observation.
    fn deployment_request_limit(&self, _deployment: &str) -> Result<Option<usize>, LifecycleFault> {
        Ok(None)
    }

    /// SPEC §10 (T19, T47): the live durable request-body bound. `None`
    /// leaves an unmanaged authority's router default in force.
    fn inference_body_limit(&self) -> Result<Option<usize>, LifecycleFault> {
        Ok(None)
    }

    /// SPEC §10, ADR 0017: the last acknowledged bound of a remote host.
    /// An older or offline host retains its 8 MiB ingress bound.
    fn host_inference_body_limit(&self, _host: &str) -> u64 {
        keystone_config::inference_limits::LEGACY_BODY_BYTES
    }

    /// The largest applicable bound among this deployment's allowed hosts,
    /// for refusal before activation. Embedded deployments have no host bound.
    fn deployment_inference_body_limit(
        &self,
        _deployment: &str,
    ) -> Result<Option<u64>, LifecycleFault> {
        Ok(None)
    }

    /// ADR 0017: whether this incarnation's ingress understands original-body
    /// accounting and the bounded forwarding rewrite allowance.
    fn inference_body_limits(&self, _deployment: &str, _generation: i64) -> bool {
        false
    }

    /// ADR 0041 §3: field types declared by the current frozen custom manifest.
    fn deployment_field_types(
        &self,
        deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::FieldType>, LifecycleFault>;

    fn deployment_inputs(
        &self,
        deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::InputKind>, LifecycleFault>;

    /// ADR 0053 §5: declared video input modalities from the current frozen
    /// custom manifest (`api: videos`).
    fn deployment_video_inputs(
        &self,
        _deployment: &str,
    ) -> Result<Vec<keystone_config::videos::VideoInputKind>, LifecycleFault> {
        Ok(Vec::new())
    }

    /// ADR 0053 §3: per-deployment video concurrency bound (`max_concurrent_jobs`,
    /// defaulting to 1).
    fn deployment_max_concurrent_jobs(&self, _deployment: &str) -> Result<u32, LifecycleFault> {
        Ok(1)
    }

    /// One deployment's current record.
    fn get_deployment(&self, id: &str) -> Result<Option<DeploymentRow>, LifecycleFault>;

    /// The most recent operation accepted for a deployment.
    fn latest_operation(&self, deployment_id: &str)
        -> Result<Option<OperationRow>, LifecycleFault>;

    /// Deployments currently READY other than this one. One exclusive pool means
    /// any other READY deployment holds it and must be released first.
    fn ready_deployments_excluding(&self, deployment: &str) -> Result<Vec<String>, LifecycleFault>;

    /// Where this deployment's engine is running now, or `None` when no runtime is
    /// retained for it.
    ///
    /// SPEC §3: a port is leased per launch and a key is minted per launch, so this
    /// is a read the caller must repeat rather than a table it may build once. `None`
    /// is "nothing is running", which is a different answer from a failure to look:
    /// a caller that cannot distinguish them would report an unstarted deployment as
    /// a broken one.
    fn runtime_endpoint(&self, deployment: &str)
        -> Result<Option<RuntimeEndpoint>, LifecycleFault>;

    /// SPEC §10 (owner decision 2026-09-22): open a durable request lease for one
    /// dispatch before anything reaches the engine. `Ok(None)` means this
    /// authority keeps no durable request ledger at all; an authority that keeps
    /// one never answers `None`.
    async fn open_request_lease(
        &self,
        deployment: &str,
        max_per_deployment: usize,
    ) -> Result<Option<crate::request_leases::RequestLease>, crate::request_leases::LeaseRefused>;

    /// Close a request lease on evidence, or retain it as uncertain. Never
    /// called on a timer. An error leaves the lease charged.
    async fn close_request_lease(
        &self,
        lease: crate::request_leases::RequestLease,
        end: crate::request_leases::LeaseEnd,
    ) -> Result<(), crate::request_leases::LeaseRefused>;

    /// ADR 0013 §10 (I3): every instance of `deployment` that holds a runtime,
    /// for the router to choose among. `Ok(None)` means this authority has no
    /// instance view at all, and the router dispatches to the deployment as a
    /// whole (`runtime_endpoint`, `open_request_lease`).
    fn serving_instances(
        &self,
        _deployment: &str,
    ) -> Result<Option<Vec<ServingInstance>>, LifecycleFault> {
        Ok(None)
    }

    /// Where exactly the instance incarnation `generation` runs. `None` once it
    /// holds no runtime: a lease granted for it is then closed as not accepted
    /// and the request goes nowhere else under that lease.
    fn instance_endpoint(
        &self,
        deployment: &str,
        _generation: i64,
    ) -> Result<Option<RuntimeEndpoint>, LifecycleFault> {
        self.runtime_endpoint(deployment)
    }

    /// ADR 0036 §§3, 5: the native dimension of the embeddings instance
    /// incarnation `generation`: the length of the vector its embedding
    /// probe answered at readiness, as its recorded wake canary reference
    /// holds it. `None` when that launch recorded no embedding reference yet
    /// (or holds no runtime). The router refuses a llama.cpp request whose
    /// `dimensions` differs from it. The default is an authority that
    /// records no references.
    fn embedding_dimension(
        &self,
        _deployment: &str,
        _generation: i64,
    ) -> Result<Option<usize>, LifecycleFault> {
        Ok(None)
    }

    /// SPEC §10, ADR 0013 §10: open a durable lease charged to exactly the
    /// instance incarnation `generation` names, only while its gate is open.
    async fn open_instance_lease(
        &self,
        deployment: &str,
        _generation: i64,
        max_per_deployment: usize,
    ) -> Result<Option<crate::request_leases::RequestLease>, crate::request_leases::LeaseRefused>
    {
        self.open_request_lease(deployment, max_per_deployment)
            .await
    }

    // Writes. These exist only because the router currently drives eviction: it
    // selects a victim, stops it, and clears its suspension itself. That is the
    // authority's job, and the A2d plan requires it be removed at cutover. They are
    // listed here rather than hidden behind a store handle so the coupling is
    // visible and its removal is a reviewable deletion.

    /// Clear a suspension the router set while switching. To be removed with
    /// router-owned eviction.
    fn clear_suspension(&self, deployment: &str) -> Result<(), LifecycleFault>;

    /// Journal a switch outcome. To be removed with router-owned eviction.
    fn journal(
        &self,
        host_id: Option<&str>,
        operation_id: Option<&str>,
        state: Option<&str>,
        evidence: &str,
    ) -> Result<(), LifecycleFault>;

    /// What the engine can prove about work in flight for this deployment.
    async fn observe_adapter(&self, deployment: &str) -> Result<WorkObservation, LifecycleFault>;

    /// Request an idle stop. Distinct from an administrative stop: the deployment
    /// stays eligible for on-demand activation afterwards.
    async fn idle_stop(&self, deployment: &str) -> Result<OperationHandle, LifecycleFault>;

    /// Await a terminal state for an accepted operation. A caller giving up here
    /// never cancels the operation.
    async fn wait_terminal(
        &self,
        handle: &OperationHandle,
    ) -> Result<LifecycleState, LifecycleFault>;

    /// Activate on demand for an arriving request. Distinct from an administrative
    /// start: it must refuse a deployment that was explicitly stopped, so the next
    /// inference cannot undo that decision.
    async fn auto_activate(&self, deployment: &str) -> Result<OperationHandle, LifecycleFault>;

    /// Request an administrative transition.
    async fn request_transition(
        &self,
        deployment: &str,
        action: LifecycleAction,
    ) -> Result<OperationHandle, LifecycleFault>;

    /// SPEC §10 steps 2–7 (W10): bring `deployment` to a state a queued
    /// request can dispatch to, waiting through any transition in progress
    /// (SPEC §6.1: STARTING, WAKING, DRAINING and PARKING queue) and making
    /// room by switching when its activation does not fit. `Ok` once an
    /// instance serves. The router calls this once per waiting group, from a
    /// task a client disconnect does not cancel.
    ///
    /// The default is an authority without switching: one on-demand
    /// activation, awaited.
    async fn activate_for_request(&self, deployment: &str) -> Result<(), LifecycleFault> {
        let now_ready = self
            .get_deployment(deployment)?
            .is_some_and(|row| row.observed_state == LifecycleState::Ready);
        if now_ready {
            return Ok(());
        }
        let op = self.auto_activate(deployment).await?;
        self.wait_terminal(&op).await.map(|_| ())
    }

    /// ADR 0037 §4: as [`LifecyclePort::activate_for_request`], recording
    /// the activation's steps under `activation`, the root span of its own
    /// trace, which the router opened for the waiting requests to link to.
    /// The authority ends it. The default records no step: it ends the span
    /// with the activation's outcome.
    async fn activate_for_request_traced(
        &self,
        deployment: &str,
        mut activation: keystone_trace::Span,
    ) -> Result<(), LifecycleFault> {
        let result = self.activate_for_request(deployment).await;
        activation.set(keystone_trace::Attr::Outcome(match result {
            Ok(()) => keystone_trace::Outcome::Completed,
            Err(LifecycleFault::Uncertain(_)) => keystone_trace::Outcome::Uncertain,
            Err(_) => keystone_trace::Outcome::Failed,
        }));
        activation.end();
        result
    }

    /// ADR 0037 §6 (ADR 0017): whether the host whose ingress serves this
    /// instance incarnation declared the `trace_context` capability, so the
    /// router may send it trace headers. The default is an authority with no
    /// remote hosts: none.
    fn trace_context(&self, _deployment: &str, _generation: i64) -> bool {
        false
    }

    /// SPEC §6.3, §6.5, §10: the refusal a request gets when nothing runs or
    /// moves for `deployment` and no request may start it (an operator's stop,
    /// an explicit activation), checked without starting anything. The router
    /// asks this before refusing a request it may not hold (a waiting bound of
    /// 0), so such a request answers 409 rather than a retryable 429. The
    /// default is an authority with neither: nothing to refuse.
    fn refuse_inactive(&self, _deployment: &str) -> Result<(), LifecycleFault> {
        Ok(())
    }

    /// ADR 0028 §11 (decided 2026-10-06): how long a request forwarded to a
    /// group's head may go without a first token before the router reports
    /// it (`groups.stall_timeout`, 120 s unless the server states another).
    fn group_stall_timeout(&self) -> std::time::Duration {
        keystone_config::remote_roles::DEFAULT_GROUP_STALL_TIMEOUT
    }

    /// ADR 0028 §11 (decided 2026-10-06): the boundary between the router and
    /// the controller. The router calls it once for a request forwarded to
    /// the head of group `instance` of `deployment_id` at `generation` that
    /// got no first token within [`Self::group_stall_timeout`]; never for a
    /// single-host instance, and never with no request in flight. The
    /// authority probes that generation's head once and stops the group if
    /// the probe fails too; a report for a generation that is no longer
    /// current is ignored. The default is an authority without groups, which
    /// has nothing to probe.
    async fn report_group_stall(&self, _deployment_id: &str, _instance: u32, _generation: i64) {}

    /// ADR 0032 §3: ask the engine of instance incarnation `generation` of
    /// `deployment_id` to abort Keystone's request `request_id` (its `rid`), on
    /// the engine's loopback port with the launch's key: on the router's machine
    /// through the adapter's `cancel_work`, on a host through the agent's abort
    /// operation. Returns whether the abort was sent. A sent abort is never
    /// evidence that the engine stopped; only the request's own final output
    /// is. The default is an authority that cannot abort: nothing is sent.
    async fn abort_request(
        &self,
        _deployment_id: &str,
        _generation: i64,
        _request_id: &str,
    ) -> bool {
        false
    }

    /// ADR 0032 §4–§5: close the cancelling lease `lease_id` on its own
    /// evidence (the engine's final output for the request, read whole after
    /// the abort), journaling `request_cancellation_acknowledged` with the
    /// per-request receipt in the same transaction. `Ok(false)` when the lease
    /// is no longer an open cancelling lease of the current session (already
    /// settled, or uncertain): nothing changes. An error leaves it charged.
    async fn acknowledge_cancelled_request(
        &self,
        _lease_id: &str,
    ) -> Result<bool, crate::request_leases::LeaseRefused> {
        Ok(false)
    }

    /// ADR 0036 §4 (owner decision 2026-10-27, question 7): close the
    /// cancelling lease `lease_id` of a cut embeddings request that the
    /// router read to its end and whose answer was completion, journaling
    /// `request_cancellation_acknowledged` with the embeddings receipt (no
    /// abort was sent). `Ok(false)` when the lease is no longer an open
    /// cancelling lease of the current session (already settled on the
    /// engine's idle reading, or uncertain): nothing changes. An error leaves
    /// it charged. The default is an authority with no ledger to settle.
    async fn settle_answered_cut(
        &self,
        _lease_id: &str,
    ) -> Result<bool, crate::request_leases::LeaseRefused> {
        Ok(false)
    }

    /// ADR 0036 §4: "A complete engine error answer is answered, as today,
    /// and settles on the engine's idle reading." Record the cancelling lease
    /// `lease_id` of a cut embeddings request, cancelled before the engine
    /// answered it, as answered now that its complete error answer was read,
    /// so only an idle reading taken after that answer settles it. `Ok(false)`
    /// when the lease is no longer an open cancelling lease of the current
    /// session: nothing changes, and it keeps today's rule. An error leaves it
    /// charged. The default is an authority with no ledger to record it in.
    async fn answer_cut(
        &self,
        _lease_id: &str,
    ) -> Result<bool, crate::request_leases::LeaseRefused> {
        Ok(false)
    }

    /// ADR 0032 §7: the deployment's durable lease bound refused a grant as
    /// full. When every open lease of `deployment_id` is a cancelled request
    /// that settles only at its instance's next verified stop (and none is
    /// uncertain), restart each instance holding them and journal
    /// `instance_restarted_for_held_requests`; the router then waits for the
    /// restart as for an activation. The default restarts nothing.
    async fn restart_for_held_requests(
        &self,
        _deployment_id: &str,
    ) -> Result<HeldRestart, LifecycleFault> {
        Ok(HeldRestart::NotHeld)
    }
}

/// ADR 0032 §7: what [`LifecyclePort::restart_for_held_requests`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldRestart {
    /// Not every open lease is held until a stop (a live or uncertain lease,
    /// or the deployment is not full): nothing restarts; the refusal stands.
    NotHeld,
    /// A restart of every instance holding them was accepted now, or one was
    /// already under way; their verified exit settles them.
    Restarting,
}

#[async_trait]
impl LifecyclePort for Controller {
    fn find_deployment_by_route(
        &self,
        route: &str,
    ) -> Result<Option<DeploymentRow>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .find_deployment_by_route(route)
            .map_err(Into::into)
    }
    fn list_enabled_routes(&self) -> Result<Vec<PublicRoute>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .list_enabled_routes()
            .map_err(Into::into)
    }
    fn deployment_api(&self, deployment: &str) -> Result<DeploymentApi, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .deployment_api(deployment)?
            .ok_or_else(|| LifecycleFault::NotFound(deployment.to_owned()))
    }
    fn inference_body_limit(&self) -> Result<Option<usize>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .tightest_queue_policy()
            .map(|policy| {
                policy.map(|policy| {
                    usize::try_from(policy.max_buffered_bytes_total)
                        .unwrap_or(0)
                        .min(keystone_config::inference_limits::MAX_BODY_BYTES as usize)
                })
            })
            .map_err(|error| LifecycleFault::Unavailable(error.to_string()))
    }
    fn deployment_field_types(
        &self,
        deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::FieldType>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .deployment_field_types(deployment)
            .map_err(Into::into)
    }
    fn deployment_inputs(
        &self,
        deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::InputKind>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .deployment_inputs(deployment)
            .map_err(Into::into)
    }
    fn deployment_video_inputs(
        &self,
        deployment: &str,
    ) -> Result<Vec<keystone_config::videos::VideoInputKind>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .deployment_video_inputs(deployment)
            .map_err(Into::into)
    }
    fn deployment_max_concurrent_jobs(&self, deployment: &str) -> Result<u32, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .deployment_max_concurrent_jobs(deployment)
            .map_err(Into::into)
    }
    fn get_deployment(&self, id: &str) -> Result<Option<DeploymentRow>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .get_deployment(id)
            .map_err(Into::into)
    }
    fn latest_operation(
        &self,
        deployment_id: &str,
    ) -> Result<Option<OperationRow>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .latest_operation(deployment_id)
            .map_err(Into::into)
    }
    fn ready_deployments_excluding(&self, deployment: &str) -> Result<Vec<String>, LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .ready_deployments_excluding(deployment)
            .map_err(Into::into)
    }
    fn runtime_endpoint(
        &self,
        _deployment: &str,
    ) -> Result<Option<RuntimeEndpoint>, LifecycleFault> {
        // The F1 controller never launches an engine of its own: it drives an adapter
        // it was handed at construction, so there is no leased endpoint or per-launch
        // key for it to report. `None` is the truthful answer — nothing is retained —
        // and it is what keeps this authority from claiming a runtime it does not own.
        Ok(None)
    }
    /// The F1 controller is a test authority with no coordinator session, so it
    /// has no durable request ledger; it says so rather than pretending to one.
    async fn open_request_lease(
        &self,
        _deployment: &str,
        _max_per_deployment: usize,
    ) -> Result<Option<crate::request_leases::RequestLease>, crate::request_leases::LeaseRefused>
    {
        Ok(None)
    }
    async fn close_request_lease(
        &self,
        _lease: crate::request_leases::RequestLease,
        _end: crate::request_leases::LeaseEnd,
    ) -> Result<(), crate::request_leases::LeaseRefused> {
        // Unreachable: this authority never grants a lease to close.
        Ok(())
    }
    fn clear_suspension(&self, deployment: &str) -> Result<(), LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .set_suspended(deployment, false)
            .map_err(Into::into)
    }
    fn journal(
        &self,
        host_id: Option<&str>,
        operation_id: Option<&str>,
        state: Option<&str>,
        evidence: &str,
    ) -> Result<(), LifecycleFault> {
        self.store_ref()
            .lock()
            .unwrap()
            .record_journal(host_id, operation_id, state, evidence)
            .map_err(Into::into)
    }
    async fn observe_adapter(&self, deployment: &str) -> Result<WorkObservation, LifecycleFault> {
        Controller::observe_adapter(self, deployment)
            .await
            .map_err(Into::into)
    }
    async fn idle_stop(&self, deployment: &str) -> Result<OperationHandle, LifecycleFault> {
        Controller::idle_stop(self, deployment)
            .await
            .map_err(Into::into)
    }
    async fn wait_terminal(
        &self,
        handle: &OperationHandle,
    ) -> Result<LifecycleState, LifecycleFault> {
        Controller::wait_terminal(self, handle)
            .await
            .map_err(Into::into)
    }
    async fn auto_activate(&self, deployment: &str) -> Result<OperationHandle, LifecycleFault> {
        Controller::auto_activate(self, deployment)
            .await
            .map_err(|error| match error {
                // SPEC §6.3: a suspended deployment is the operator's stop,
                // not a failed activation.
                ControllerError::OperationFailed { ref code, .. } if code == "suspended" => {
                    crate::fault::operator_stopped(deployment, false)
                }
                other => other.into(),
            })
    }
    async fn request_transition(
        &self,
        deployment: &str,
        action: LifecycleAction,
    ) -> Result<OperationHandle, LifecycleFault> {
        Controller::request_transition(self, deployment, action)
            .await
            .map_err(Into::into)
    }
}

/// The URL of a runtime that recorded its endpoint.
///
/// Spec §3: a binding records the authority it leased — `127.0.0.1:8100` — because
/// what it leases is a port, not a scheme. Everything that speaks to the engine
/// needs a URL, and every engine this project launches is reached over loopback
/// HTTP, so the scheme is supplied in one place rather than guessed by each caller.
/// An endpoint that already names a scheme is taken as written, so an attached
/// runtime someone else recorded is not rewritten.
pub fn engine_url(recorded: &str) -> Option<reqwest::Url> {
    if recorded.contains("://") {
        return recorded.parse().ok();
    }
    format!("http://{recorded}").parse().ok()
}

#[cfg(test)]
mod endpoint_tests {
    use super::engine_url;

    /// The form the store actually records. Parsing it as a URL fails, which is
    /// what made a launched engine unreachable.
    #[test]
    fn a_leased_socket_address_becomes_a_loopback_url() {
        let url = engine_url("127.0.0.1:8100").expect("a leased authority is addressable");
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.port(), Some(8100));
    }

    /// An endpoint that already names a scheme is not rewritten.
    #[test]
    fn a_recorded_url_is_taken_as_written() {
        let url = engine_url("http://127.0.0.1:9100").expect("a URL is a URL");
        assert_eq!(url.port(), Some(9100));
    }

    /// Nothing addressable is nothing to send to, and inventing a default would
    /// point a request at whatever happens to be listening.
    #[test]
    fn an_endpoint_that_names_no_host_is_refused() {
        assert!(engine_url("").is_none());
    }
}
