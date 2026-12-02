use async_trait::async_trait;
use std::collections::BTreeMap;

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeAction {
    Initialize,
    Drain,
    Park,
    Restore,
    ReloadWeights,
    InvalidateCache,
    Probe,
    Stop,
    Inspect,
}

#[derive(Clone, Debug)]
pub struct RuntimeCommand {
    pub action: RuntimeAction,
    pub context: capyctl_domain::completion::StepExecutionContext,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    #[error("runtime binding is missing")]
    Missing,
    #[error("runtime binding revision is stale")]
    StaleRevision,
    #[error("runtime operation is unsupported")]
    Unsupported,
    #[error("runtime ownership is uncertain: {0}")]
    Uncertain(String),
    /// SPEC §13: the owning host's policy refused the step before any effect,
    /// with one closed category (for example `checkpoint_mismatch`). Nothing
    /// was started or claimed; this is evidence, not uncertainty.
    #[error("host policy refused the launch before any effect: {0}{hint}", hint = refusal_hint(.0))]
    Refused(String),
    /// SPEC §§6.1, 6.4, 13.2: the engine process exited before readiness. The
    /// text is the launch failure summary (`launch_failure::summary`), then,
    /// on the embedded path only, the redacted log tail on later lines. This
    /// is what happened, not ownership uncertainty; the launch is still
    /// released only on verified absence of the recorded processes.
    #[error("engine launch failed: {0}")]
    LaunchFailed(String),
    /// SPEC §9.1, §13.2 (found live 2026-10-15): a restore's weight reload
    /// ran and the engine answered that it failed (vLLM's `/collective_rpc`
    /// returns an error status when `reload_weights` raises). This is
    /// evidence, not uncertainty: the weights are not usable and nothing
    /// retries the reload in place. The caller fails the wake
    /// `wake_reload_failed` and stops the instance; its accounting is
    /// released only on gone evidence.
    #[error("wake_reload_failed: {0}")]
    ReloadFailed(String),
}

/// ADR 0008 (owner decision 2026-09-23): the operator's next step for a
/// capability or drift refusal, or (#198) an installation the engine's entry
/// cannot load. Fixed text per closed category, never detail.
fn refusal_hint(reason: &str) -> String {
    match reason {
        "capability_missing:deep_park"
        | "capability_missing:core"
        | "installation_drift"
        | "installation_unsupported:editable"
        | "nccl_library_missing"
        | "placement_inventory_unpublished"
        | "placement_mapping_missing"
        | "placement_digest_mismatch"
        | "placement_observation_failed"
        | "placement_failed"
        | "engine_config_file" => capyctl_domain::diagnostics::operator_hint(reason)
            .map(|hint| format!(" ({hint})"))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Identifies one member of a deployment to the engine adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRef {
    pub deployment_id: String,
    pub member_id: String,
}

/// A point-in-time snapshot of an engine member's lifecycle phase and
/// memory-retention state (read by Task 9's tests: `phase`, `retained_bytes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineState {
    pub phase: Phase,
    pub retained_bytes: i64,
    /// Engine build fingerprint captured at launch; adapters that cannot
    /// observe it report `None` (F1 design §3: parked-state observability
    /// contract).
    pub build_fingerprint: Option<String>,
}

/// The shared lifecycle phase of an engine member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Startup,
    Ready,
    Parking,
    Parked,
    Restore,
}

/// A request to render a concrete launch command for a member.
#[derive(Clone, PartialEq, Eq)]
pub struct PlanInput {
    pub deployment_id: String,
    pub member_id: String,
    pub park_level: Option<ParkLevel>,
    /// Per-deployment engine credential, delivered via environment and
    /// redacted from recorded artifacts (F1 design §4).
    pub engine_api_key: Option<String>,
}

/// SPEC §13.3: the key is never formatted.
impl std::fmt::Debug for PlanInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanInput")
            .field("deployment_id", &self.deployment_id)
            .field("member_id", &self.member_id)
            .field("park_level", &self.park_level)
            .field("engine_api_key", &redacted(self.engine_api_key.is_some()))
            .finish()
    }
}

/// The concrete command a launcher can spawn.
#[derive(Clone, PartialEq, Eq)]
pub struct RenderedCommand {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// SPEC §13.3: a rendered environment carries the engine key (`VLLM_API_KEY`),
/// so Debug names the variables and never their values. ADR 0031 §7: a custom
/// engine's key may sit in an argument, so every value the launch metadata
/// names ([`crate::engine_log::OWNED_VALUES_VARIABLE`]) is redacted from the
/// argv by value.
impl std::fmt::Debug for RenderedCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let owned = self
            .env
            .get(crate::engine_log::OWNED_VALUES_VARIABLE)
            .map(|text| crate::engine_log::decode_owned_values(text))
            .unwrap_or_default();
        let argv: Vec<String> = self
            .argv
            .iter()
            .map(|arg| {
                owned.iter().fold(arg.clone(), |arg, value| {
                    arg.replace(value.as_str(), capyctl_domain::redact::REDACTED)
                })
            })
            .collect();
        f.debug_struct("RenderedCommand")
            .field("argv", &argv)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// How a redacting Debug shows a secret: whether one is set, never its bytes.
pub fn redacted(set: bool) -> &'static str {
    if set {
        "<redacted>"
    } else {
        "none"
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    // T21: SPEC §13.3, no key reaches a formatted value.
    #[test]
    fn debug_never_formats_a_key() {
        let command = RenderedCommand {
            argv: vec!["vllm".into()],
            env: BTreeMap::from([("VLLM_API_KEY".into(), "secret-engine-key".into())]),
        };
        let shown = format!("{command:?}");
        assert!(shown.contains("VLLM_API_KEY"));
        assert!(!shown.contains("secret-engine-key"));
        let plan = PlanInput {
            deployment_id: "d".into(),
            member_id: "m".into(),
            park_level: None,
            engine_api_key: Some("secret-engine-key".into()),
        };
        assert!(!format!("{plan:?}").contains("secret-engine-key"));
    }
}

/// Whether the engine is ready to accept work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Initializing,
    Ready,
}

/// Result of a quiescence check before parking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quiescence {
    pub quiescent: bool,
    /// Why quiescence was not proven, when the adapter knows a closed reason
    /// beyond the engine's own work; `None` otherwise.
    pub unproven: Option<Unproven>,
}

/// SPEC §9.2: a closed reason an engine's quiescence could not be proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unproven {
    /// The launch's saver observation never enrolled in the host's private
    /// directory, so nothing can show its saver fully mapped. Found live
    /// 2026-10-14: such parks read only as "not quiescent".
    ObservationNotEnrolled,
}

impl std::fmt::Display for Unproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unproven::ObservationNotEnrolled => {
                f.write_str("the engine's saver observation is not enrolled")
            }
        }
    }
}

/// How deeply to park a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkLevel {
    /// Park level 1 (e.g. drop KV cache only).
    One,
    /// Park level 2 (e.g. drop KV cache and weights).
    Two,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkOutcome {
    Parked { retained_bytes: i64 },
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    Restored,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadOutcome {
    Reloaded,
    Failed,
}

/// Observation of in-flight work on a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkObservation {
    Idle,
    Streaming { request_ref: String },
    Unknown,
}

/// ADR 0023 §6: what an engine's own work counters say just before a stop
/// signal, after CapyCTL's own drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineWork {
    /// The counters were read and agree that nothing runs.
    Idle,
    /// Nothing listens, or the engine has not loaded its model: it serves
    /// nothing, so no work can be in flight.
    NotListening,
    /// The engine answered that a request runs (`busy`, or a running count).
    Busy,
    /// No usable answer: a read that timed out, an error status, a malformed
    /// body. It reports no work, but proves no idleness either.
    Unanswered,
}

impl EngineWork {
    /// Whether the stop signal may be sent without waiting for the bound.
    pub fn signal_now(self) -> bool {
        matches!(self, Self::Idle | Self::NotListening)
    }
}

/// Identifies a request whose work may need cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRef {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancellationOutcome {
    Acknowledged,
    Uncertain,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    /// The operation may or may not have taken effect; the caller must reconcile.
    Uncertain(String),
    /// The operation is denied by policy, deterministically.
    PolicyDenied,
    /// The engine does not implement this capability at all.
    UnsupportedCapability,
    /// The engine crashed while in the given phase.
    Crash(Phase),
    /// The combination of arguments/states is not supported.
    UnsupportedCombination,
    /// SPEC §10: evidence shows the request never reached the engine (a host
    /// ingress refused it before forwarding because it is shutting down). Unlike
    /// `Uncertain`, nothing can be running on its behalf.
    NotAccepted(String),
    /// SPEC §10, ADR 0036 §10: host ingress refused the body before forwarding.
    RequestTooLarge { limit: usize },
    /// SPEC §10: the engine answered the request as invalid (HTTP 400, 413 or
    /// 422 with a JSON body read in full), for example a prompt over its context
    /// or a tool choice it was not launched to serve. The answer is complete, so
    /// nothing runs on the request's behalf; another instance would reject it
    /// the same way. `message` is the engine's own, bounded.
    Rejected { status: u16, message: String },
    /// SPEC §10 (amended 2026-10-17, found live): the engine answered the
    /// request with an error (HTTP 5xx other than 503, with a JSON object body
    /// read in full, or, before any output, a stream error event with such a
    /// code), for example llama.cpp's 500 for an input over its batch size.
    /// The answer is complete, but it does not prove the engine stopped, so
    /// the request is cancelling: charged until the engine reports
    /// quiescence. It reached an engine, so it is never offered to another
    /// instance. `message` is the engine's own, bounded.
    EngineError { status: u16, message: String },
    /// SPEC §10 (`cache_salt_unsupported`): the request asks for a prefix-cache
    /// partition (`cache_salt`) and this engine would ignore it, so forwarding
    /// would silently share its cache. Refused before anything is sent.
    CacheSaltUnsupported,
}

/// Spec §3: an adapter error is quoted into failure reasons that reach a journal,
/// and the caller adds its own prefix when it does. Debug would nest the variant
/// name and its quoting inside that prefix, so `Uncertain` renders as its reason
/// alone and the other variants as the plain thing they mean.
impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdapterError::Uncertain(reason) => f.write_str(reason),
            AdapterError::PolicyDenied => f.write_str("denied by policy"),
            AdapterError::UnsupportedCapability => {
                f.write_str("the engine does not implement this capability")
            }
            AdapterError::Crash(phase) => write!(f, "the engine crashed during {phase:?}"),
            AdapterError::UnsupportedCombination => {
                f.write_str("unsupported combination of arguments or states")
            }
            AdapterError::NotAccepted(reason) => write!(f, "not accepted: {reason}"),
            AdapterError::RequestTooLarge { limit } => {
                write!(
                    f,
                    "inference request exceeds host body limit of {limit} bytes"
                )
            }
            AdapterError::Rejected { status, message } => {
                write!(f, "the engine rejected the request ({status}): {message}")
            }
            AdapterError::EngineError { status, message } => {
                write!(f, "the engine answered with an error ({status}): {message}")
            }
            AdapterError::CacheSaltUnsupported => f.write_str(
                "this deployment's engine does not partition its prefix cache by cache_salt",
            ),
        }
    }
}

/// The engine-side contract: inspect state, plan/park/restore, observe work.
///
/// Error semantics are explicit: `Uncertain` means the caller must reconcile;
/// success is only ever reported when the adapter knows it happened.
#[async_trait]
pub trait EngineAdapter: Send + Sync {
    /// SPEC §6.3 / T10: the process owner can interrupt Initialize using
    /// authenticated live ownership without waiting for model readiness.
    fn can_stop_initializing(&self) -> bool {
        false
    }
    /// One persisted child effect only. Implementations must not hide legacy
    /// compound Restore/reload/probe behavior behind this entry point.
    async fn execute_persisted(
        &self,
        _command: &RuntimeCommand,
    ) -> Result<capyctl_domain::completion::EffectObservation, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    async fn inspect(&self, member: &MemberRef) -> Result<EngineState, AdapterError>;
    async fn render_plan(&self, plan: &PlanInput) -> Result<RenderedCommand, AdapterError>;
    async fn check_readiness(&self, member: &MemberRef) -> Result<Readiness, AdapterError>;
    async fn prepare_park(&self, member: &MemberRef) -> Result<Quiescence, AdapterError>;
    async fn park(&self, member: &MemberRef, level: ParkLevel)
        -> Result<ParkOutcome, AdapterError>;
    async fn restore(&self, member: &MemberRef) -> Result<RestoreOutcome, AdapterError>;
    async fn reload_weights(&self, member: &MemberRef) -> Result<ReloadOutcome, AdapterError>;
    async fn observe_work(&self, member: &MemberRef) -> Result<WorkObservation, AdapterError>;
    async fn cancel_work(
        &self,
        member: &MemberRef,
        req: &RequestRef,
        require_ack: bool,
    ) -> Result<CancellationOutcome, AdapterError>;
    /// ADR 0023 §6: the engine's own account of in-flight work, read by the
    /// process owner just before a stop signal. `None`: this engine has no
    /// such account and the router's lease ledger alone decides.
    async fn idle_before_signal(&self, _member: &MemberRef) -> Option<EngineWork> {
        None
    }
    /// SPEC §10 (amended 2026-10-01): the cancellation acknowledgement for a
    /// request whose client hung up. `true` only when the engine's own counters,
    /// observed at or after `after_ms` (Unix ms), show no running and no waiting
    /// request. Unknown, unreadable or busy is `false`.
    async fn engine_quiescent(&self, _member: &MemberRef, _after_ms: i64) -> bool {
        false
    }
    /// Owner decision 2026-10-09: the single-launch wake canary. One
    /// completion probe ([`ChatForward::complete_probe`]) of at most
    /// `max_tokens` tokens against the retained launch `context` names, bounded
    /// by `bound`, and when its answer was observed. `Unsupported` means this
    /// engine has no canary and nothing was sent; any other error is a probe
    /// that was not answered.
    async fn wake_canary(
        &self,
        _context: &capyctl_domain::completion::StepExecutionContext,
        _max_tokens: u32,
        _bound: Duration,
    ) -> Result<crate::completion_probe::CanaryAnswer, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
}

/// A boot-unique handle to a spawned engine process.
///
/// `start_identity` makes PID reuse detectable: it must be drawn from a value
/// that changes across process starts (e.g. procfs starttime + a boot id).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OwnedHandle {
    pub pid: u32,
    pub start_identity: u128,
}

/// How a terminated process exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitReport {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub killed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleStatus {
    /// The handle still refers to the process we spawned.
    Valid,
    /// The PID exists but its start identity differs — PID reuse detected.
    StaleReused,
    /// No such process.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LauncherError {
    SpawnFailed(String),
    TerminateFailed(String),
}

/// The process-side contract: spawn, terminate with grace, verify ownership.
pub trait Launcher: Send + Sync {
    fn spawn(&self, cmd: &RenderedCommand) -> Result<OwnedHandle, LauncherError>;
    fn terminate(&self, h: &OwnedHandle, grace: Duration) -> Result<ExitReport, LauncherError>;
    /// Detects PID reuse by comparing the process's current start identity
    /// with the one recorded in the handle.
    fn verify_handle(&self, h: &OwnedHandle) -> HandleStatus;
}

/// Process tools a builder uses on Initialize and Cleanup. The director supplies
/// them; the builder never learns where identities are recorded (spec §3).
///
/// Synchronous on purpose: `capyctl-launchers` has no async runtime. Builders call the
/// blocking methods through `tokio::task::spawn_blocking`.
pub trait OwnedProcessLaunch: Send + Sync {
    /// Spawn gated: the child runs only after its identity is durable. The engine's
    /// stdout and stderr go to the file named by `cmd.env["CAPYCTL_ENGINE_LOG"]`.
    /// A child that is never released is disposed of before this returns an error.
    fn spawn_durable(
        &self,
        incarnation: &str,
        cmd: &RenderedCommand,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, RuntimeError>;
    /// Spawn gated like `spawn_durable`, with the three protected descriptors
    /// inherited by this child only. SPEC §13.3: credentials ride protected
    /// descriptors, never argv. The default refuses rather than silently
    /// dropping the descriptors: a launcher without descriptor support must
    /// never run a launch whose credentials went nowhere.
    fn spawn_durable_protected(
        &self,
        _incarnation: &str,
        _cmd: &RenderedCommand,
        _descriptors: &crate::protected::ProtectedLaunchDescriptors,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    /// Live now, with the same start identity: boot id and start ticks, not pid alone.
    fn present(
        &self,
        identity: &capyctl_domain::completion::ProcessIdentity,
    ) -> capyctl_domain::completion::Presence;
    /// Every live member of the process group the recorded API process led: the API
    /// process first when it is still live, workers named `worker-0`, `worker-1`, ...
    /// in start order, and an empty list when no member is live. Empty is an answer,
    /// not an error; cleanup depends on it.
    fn observe_group(
        &self,
        api: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<Vec<capyctl_domain::completion::ProcessIdentity>, RuntimeError>;
    /// ADR 0014 amendment A12: whether a compiler (a kernel build) runs now in
    /// the process group the recorded API process leads. Evidence for the
    /// startup peak only, never for ownership. `false` when the launcher
    /// cannot tell, which leaves the peak measured as before.
    fn building(&self, _api: &capyctl_domain::completion::ProcessIdentity) -> bool {
        false
    }
    /// SIGTERM the owned group, wait `grace`, SIGKILL, then prove every identity gone
    /// and the group itself empty. Refuses to signal a pid whose start identity
    /// differs from the recorded one (SPEC §13.2: never kill a process you cannot
    /// prove you own).
    fn terminate_owned(
        &self,
        identities: &[capyctl_domain::completion::ProcessIdentity],
        grace: std::time::Duration,
    ) -> Result<(), RuntimeError>;
    /// ADR 0033 §3: spawn the launch's LMCache server gated, as a second owned
    /// process group of the same launch (key `"{incarnation}#lmcache"`, role
    /// `lmcache`), its identity recorded before it runs. Its output goes to
    /// the file `cmd.env["CAPYCTL_ENGINE_LOG"]` names through its own
    /// redacting writer; its environment is exactly `PATH`, `HOME` and
    /// `CUDA_VISIBLE_DEVICES`. `Unsupported` where the tools cannot.
    fn spawn_lmcache(
        &self,
        _incarnation: &str,
        _cmd: &RenderedCommand,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    /// ADR 0033 §3: every live member of the server's group: the recorded
    /// `lmcache` leader first while it lives, then `lmcache-0`, `lmcache-1`,
    /// ... in start order; empty when no member is live.
    fn observe_lmcache_group(
        &self,
        _leader: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<Vec<capyctl_domain::completion::ProcessIdentity>, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    /// ADR 0033 §§3, 7: the verified stop of a subset that is exactly one owned
    /// group of the launch (the server's group, or the engine's with its
    /// helpers), as `terminate_owned` stops a launch. The claim and the
    /// accounting stay until the launch's own Terminate (ADR 0031 §7).
    fn stop_group(
        &self,
        _identities: &[capyctl_domain::completion::ProcessIdentity],
        _grace: std::time::Duration,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    /// ADR 0033 §§3, 9: the launch's LMCache server group `server`, stopped
    /// by [`Self::stop_group`] before any engine of the launch was spawned
    /// (`server_start_failed` or `listener_exposed` under `auto`), leaves
    /// the launch's record: every identity is proven gone first, then the
    /// departure is journaled where the record is kept, so the launch's
    /// Ready names the engine it launched without the connector and nothing
    /// else. Refused (and the record kept) when any identity is not proven
    /// gone or the record already names an engine. `Unsupported` where the
    /// tools cannot.
    fn depart_lmcache(
        &self,
        _server: &[capyctl_domain::completion::ProcessIdentity],
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
    /// ADR 0033 §7: a restart-parked launch's engine, spawned again on wake
    /// under the key `"{incarnation}#wake-{wake}"` (one spawn per wake step),
    /// its `api` identity recorded for that wake before it runs.
    fn spawn_durable_wake(
        &self,
        _incarnation: &str,
        _wake: &str,
        _cmd: &RenderedCommand,
        _descriptors: Option<&crate::protected::ProtectedLaunchDescriptors>,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, RuntimeError> {
        Err(RuntimeError::Unsupported)
    }
}

/// How a forwarded stream ended (engine-neutral; mirrors SSE semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnded {
    Completed,
    BackendClosed,
    /// SPEC §10 (amended 2026-10-01): the sink failed, the forwarder stopped
    /// reading and closed the engine connection, and no terminator was
    /// observed. Completion is unproven; the closed socket asked the engine
    /// to abort.
    Cancelled,
}

/// Downstream delivery failed; this says nothing about backend completion.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryFailed;

/// ADR 0037 §6: the W3C trace headers one forward carries, decided by the
/// router: to a host's ingress that declared `trace_context`, or to an engine
/// launched with engine tracing; no other forward carries any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceHeaders {
    pub traceparent: String,
    pub tracestate: Option<String>,
}

/// A bounded, backpressure-aware destination for one decoded payload.
#[async_trait]
pub trait ChatSink: Send {
    async fn send(&mut self, chunk: String) -> Result<(), DeliveryFailed>;
    /// SPEC §10: the backend produced one more event read by the forwarder.
    /// No events are read after a failed delivery. The caller that bounds a
    /// stream measures idleness from these, never from wall time.
    fn progressed(&mut self) {}
    /// SPEC §17 (owner decision 2026-10-09): one decoded chunk a collecting
    /// forwarder kept for its non-streaming answer, lent as it arrives so the
    /// router can time the first generated text. Nothing is delivered.
    fn collected(&mut self, _chunk: &str) {}
    /// ADR 0032 §1: CapyCTL's request ID (the `X-CapyCTL-Request-Id` value,
    /// never the caller's) for a forwarder whose lane carries it to the engine
    /// as SGLang's `rid`. `None` sends no ID.
    fn request_id(&self) -> Option<&str> {
        None
    }
    /// ADR 0037 §6: the trace headers this forward sends. `None` sends none.
    fn trace_headers(&self) -> Option<&TraceHeaders> {
        None
    }
}

/// ADR 0036 §4: where a streamed embeddings answer goes, a backpressure-aware
/// destination for its bytes. `send` relays the next bytes to the client; an
/// `Err(DeliveryFailed)` means the client is gone, and the forwarder then
/// stops calling `send` but keeps reading and checking the answer to its end
/// (owner decision 2026-10-27, question 7).
#[async_trait]
pub trait EmbeddingSink: Send {
    async fn send(&mut self, bytes: Vec<u8>) -> Result<(), DeliveryFailed>;
    /// SPEC §10: the backend produced more of the answer. The caller that
    /// bounds the exchange measures idleness from these, never from wall time.
    fn progressed(&mut self) {}
}

/// ADR 0036 §4: an embeddings answer that passed every check. The forwarder
/// has sent every byte of the answer except the top-level object's closing
/// brace; the caller writes `capyctl.metrics` (§9) and the brace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingAnswered {
    /// The number of inputs the request carried, one `data` entry each.
    pub inputs: usize,
    /// The answer's `usage.prompt_tokens`, when the engine reported it.
    pub prompt_tokens: Option<u64>,
    /// The client went away while the answer was read (§4: the request ran
    /// to its end anyway and settles on this answer).
    pub client_gone: bool,
}

/// SPEC §10: the endpoint whose transport rewrites must be preflighted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferenceKind {
    Chat,
    Decision,
    Extraction,
    Embedding,
}

/// Inference forwarding: how the router reaches a deployment's engine
/// through its adapter (F1 design §5). Streaming chunk accounting lives in
/// the router; forwarders return decoded data payloads.
#[async_trait]
pub trait ChatForward: Send + Sync {
    /// Check host transport bounds before the router commits response headers.
    fn check_request_body(
        &self,
        _body: &crate::request::InferenceRequest,
        _kind: InferenceKind,
    ) -> Result<(), AdapterError> {
        Ok(())
    }
    /// Await delivery in order, reporting each backend event read through
    /// [`ChatSink::progressed`]. On sink failure or timeout, stop reading and
    /// close the backend connection, returning StreamEnded::Cancelled. Completed describes only the backend protocol
    /// terminator, never successful downstream delivery. The caller bounds the
    /// stream (SPEC §10: the router's request deadline and idle bound); this
    /// method adds no wall-clock cap of its own.
    /// No synchronous fallback: implementations must explicitly support this.
    async fn forward_chat_stream_async(
        &self,
        _body: &crate::request::InferenceRequest,
        _sink: &mut dyn ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// Non-streaming chat completion: returns the engine's answer, relayed as
    /// the engine's bytes but the members CapyCTL sets (SPEC §10, #223).
    async fn forward_chat(
        &self,
        body: &crate::request::InferenceRequest,
    ) -> Result<crate::answer::EngineAnswer, AdapterError>;
    /// SPEC §10: non-streaming chat completion whose backend events are
    /// reported through [`ChatSink::progressed`] on `observer` (nothing is sent
    /// to it), so the caller bounds it like a relayed stream: the request
    /// deadline for the first event and an idle bound after it. Adds no
    /// wall-clock cap of its own. The default has no progress to report and
    /// answers as [`ChatForward::forward_chat`].
    async fn forward_chat_observed(
        &self,
        body: &crate::request::InferenceRequest,
        _observer: &mut dyn ChatSink,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        self.forward_chat(body).await
    }
    /// ADR 0030 §2: one decision request (`POST /v1/systemone`), sent as one
    /// JSON body with `model` replaced by the served name, answered whole with
    /// `model` replaced by the public name. The answer is completion evidence
    /// only when it is a whole JSON object with an `answers` object; an
    /// engine 400, 413 or 422 with a complete JSON body is
    /// [`AdapterError::Rejected`]; an engine 5xx other than 503 with a
    /// complete JSON body is [`AdapterError::EngineError`]; anything else that
    /// may follow a sent request is [`AdapterError::Uncertain`]. There is no
    /// first-token event: the caller bounds the whole exchange (SPEC §10: the
    /// request deadline), and this method adds no wall-clock cap of its own.
    /// The default is a forwarder that cannot carry decisions, refused before
    /// sending.
    async fn forward_decision(
        &self,
        _body: &crate::request::InferenceRequest,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0037 §6: as [`ChatForward::forward_decision`], sending `trace` as
    /// the request's W3C trace headers. The default sends none.
    async fn forward_decision_traced(
        &self,
        body: &crate::request::InferenceRequest,
        trace: Option<&TraceHeaders>,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        let _ = trace;
        self.forward_decision(body).await
    }
    /// ADR 0041 §3: one collected extraction exchange; unsupported engines
    /// refuse before sending, never falling back to chat.
    async fn forward_extraction(
        &self,
        _body: &crate::request::InferenceRequest,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0037 §6: carry W3C context on the extraction exchange.
    async fn forward_extraction_traced(
        &self,
        body: &crate::request::InferenceRequest,
        trace: Option<&TraceHeaders>,
    ) -> Result<crate::answer::EngineAnswer, AdapterError> {
        let _ = trace;
        self.forward_extraction(body).await
    }
    /// ADR 0041 §4: readiness uses only the manifest's declared field types.
    async fn extraction_probe(
        &self,
        _served: &str,
        _declared: &[capyctl_config::extractions::FieldType],
        _bound: std::time::Duration,
    ) -> Result<crate::extraction_probe::ExtractionAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// Streaming chat completion: yields data payloads in order; the final
    /// `[DONE]` marker is consumed by the forwarder.
    async fn forward_chat_stream(
        &self,
        body: &crate::request::InferenceRequest,
        _on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<StreamEnded, AdapterError> {
        let _ = body;
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0028 §9 (decided 2026-10-06): the completion probe. One
    /// non-streaming completion of a fixed prompt at temperature 0 of at most
    /// `max_tokens` tokens, through this engine's own loopback endpoint and
    /// launch key, in the engine's own request form, answering the generated
    /// token ids and text (owner decision 2026-10-09: the text, for an engine
    /// that answers no token ids). Bounded by `bound`. A reply with neither is
    /// an error. The host agent calls it for a retained launch only, never
    /// the router.
    async fn complete_probe(
        &self,
        _served: &str,
        _max_tokens: u32,
        _bound: std::time::Duration,
    ) -> Result<crate::completion_probe::ProbeAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0030 §3: the fixed decision probe ([`crate::decision_probe`]) of a
    /// decisions deployment, through this engine's own loopback endpoint and
    /// launch key, answering the served model `served`. Bounded by `bound`.
    /// Only a complete, well-formed answer is `Ok`. Never a chat request: an
    /// engine that cannot answer it is `UnsupportedCapability`.
    async fn decision_probe(
        &self,
        _served: &str,
        _bound: std::time::Duration,
    ) -> Result<crate::decision_probe::DecisionAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0036 §3-§4: one embeddings request (`POST /v1/embeddings`), sent as
    /// one JSON body with `model` replaced by the served name, its answer
    /// streamed into `sink` with `model` replaced by the public name and
    /// every check of §4 applied as the bytes pass. `Ok` only for an answer
    /// that passed them all; the closing brace is then left to the caller.
    /// An engine 400, 413 or 422 with a complete JSON body is
    /// [`AdapterError::Rejected`]; an engine 5xx other than 503 with a
    /// complete JSON body is [`AdapterError::EngineError`]; anything else that
    /// may follow a sent request is [`AdapterError::Uncertain`], including an
    /// answer found malformed after part of it reached the sink. No wall-clock
    /// cap of its own. The default cannot carry embeddings, refused before
    /// sending.
    async fn forward_embedding(
        &self,
        _body: &crate::request::InferenceRequest,
        _sink: &mut dyn EmbeddingSink,
    ) -> Result<EmbeddingAnswered, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    /// ADR 0036 §5: the fixed embedding probe ([`crate::embedding_probe`]) of
    /// an embeddings deployment, through this engine's own loopback endpoint
    /// and launch key, answering the served model `served`. Bounded by
    /// `bound`. Only a complete answer of one finite vector with a norm above
    /// 1e-6 is `Ok`. Never a chat request: an engine that cannot answer it is
    /// `UnsupportedCapability`.
    async fn embedding_probe(
        &self,
        _served: &str,
        _bound: std::time::Duration,
    ) -> Result<crate::embedding_probe::EmbeddingAnswer, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
}
