//! Read-only durable-state projection, not a readiness or mutation authority.
//!
//! The cursor and every collection share one SQLite read transaction. No engine,
//! credential provider, event pruning, or coordinator action is invoked. This is
//! the Store foundation, not the complete management API snapshot: capability
//! hints, trusted live observations and missing lifecycle timestamps still need
//! coordinator integration. Recorded identities are historical facts, not fresh
//! proof of process ownership. Callers must never turn these DTOs into authority.

use crate::development_controls::{from_stored, DevelopmentControls};
use crate::{events::EventCursor, Store};
use keystone_domain::resources::{ResourcePhase, Sharing};
use rusqlite::{types::ValueRef, Row, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize, Serializer};

const MAX_ROWS: usize = 4096;
const MAX_FIELD_BYTES: usize = 16 * 1024;
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot exceeds bounded read limits")]
    TooLarge,
    #[error("invalid durable snapshot data")]
    CorruptData,
    // Do not reflect SQLite messages or stored data through public diagnostics.
    #[error("snapshot database read failed")]
    Sql(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub api_version: &'static str,
    /// Explicitly identifies this partial Store projection to API integrators.
    pub scope: &'static str,
    #[serde(serialize_with = "serialize_cursor")]
    pub cursor: EventCursor,
    pub ledger_epoch: String,
    pub session_epoch: String,
    pub deployments: Vec<DeploymentSnapshot>,
    pub routes: Vec<RouteSnapshot>,
    pub operations: Vec<OperationSnapshot>,
    pub runs: Vec<RunSnapshot>,
    pub steps: Vec<StepSnapshot>,
    pub claims: Vec<ClaimSnapshot>,
    pub bindings: Vec<BindingSnapshot>,
    pub reservations: Vec<ReservationSnapshot>,
    pub legacy_reservations: Vec<LegacyReservationSnapshot>,
    pub grants: Vec<GrantSnapshot>,
    pub host_policy_revisions: Vec<HostPolicyRevision>,
    pub observations: Vec<DomainObservation>,
}

fn serialize_cursor<S: Serializer>(cursor: &EventCursor, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(cursor)
}

/// ADR 0046: whether a frozen revision parks, from its resolved residency and
/// the host's deep-parking policy (`ordinary_lifecycle::park::parks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionParks {
    /// The engine parks at the declared tier.
    Engine,
    /// `restart_only`: a park is accepted only for a group (a group stop) or
    /// a launch whose LMCache server keeps its cache across the engine stop.
    RestartOnly,
    /// Not `restart_only`, but the host's deep parking is off: a park is refused.
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentSnapshot {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub legacy_route: Option<String>,
    pub revision: String,
    pub generation: String,
    pub desired_state: String,
    pub observed_state: String,
    pub admission_enabled: bool,
    pub dispatch_enabled: bool,
    pub suspended: bool,
    /// Current revision fingerprint only; never the raw effective configuration.
    pub effective_fingerprint: Option<String>,
    /// SPEC §9.1 / T21 / P4: whether this revision's launch enables vLLM
    /// development mode, derived from its effective configuration. Additive.
    pub development_controls: DevelopmentControls,
    /// Owner decision 2026-09-22 (schema v19): set when the upgrade could not
    /// carry this revision's pre-E1 engine settings forward. Everything the
    /// deployment owns is retained; the text says what the operator must do.
    /// Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_action: Option<String>,
    /// ADR 0014 §7 (WE3): the current revision's checkpoint digest record;
    /// `state: pending` is the `checkpoint_digest_pending` condition. Absent
    /// for a revision accepted before WE3 whose digest is not yet recorded.
    /// Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<crate::checkpoint_digests::CheckpointDigest>,
    /// ADR 0008: the current revision's declared remote model source, per
    /// host: `pending`, `downloading` with its bytes, `verified`, or `failed`
    /// with a closed reason. Absent for a local source. Additive.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub model_sources: Vec<crate::model_sources::ModelSourceRecord>,
    /// ADR 0013 §6: the current revision's declared instance count. Additive.
    pub desired_instances: u32,
    /// ADR 0013 §6: instances whose derived state is `ready`. Additive.
    pub ready_instances: u32,
    /// `degraded` when some but not all desired instances are Ready (ADR 0013
    /// §6); the named engine refusal when this release cannot activate the
    /// revision.
    pub conditions: Vec<&'static str>,
    /// ADR 0013 §6: every instance: index, placement, generation, derived state,
    /// reservation owner and its own development-control mark. Additive.
    pub instances: Vec<InstanceSnapshot>,
    /// ADR 0013 §3: every allowed host the current revision was resolved
    /// against, and the reason each refusing host refused. A refusing host is
    /// never a placement candidate. Additive.
    pub hosts: Vec<HostResolutionSnapshot>,
    /// ADR 0014 amendment A1: the current revision's timeouts and the windows
    /// a start or stop that names no deadline is given. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<crate::lifecycle_windows::LifecycleWindows>,
    /// Owner decision 2026-09-23: the current revision's startup reservation
    /// with its provenance (`declared`, `default`, `resources`, `request`, or
    /// `measured` once a peak is recorded on its host and installation, owner
    /// decision 2026-10-07: the figure admission reserves) and every startup
    /// peak measured for it. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup: Option<crate::ordinary_lifecycle::startup::StartupStatus>,
    /// ADR 0014 amendment A13: what a park of the current revision is
    /// charged on the memory that holds the engine's device allocations, and
    /// every parked residue measured for it. Absent for a deployment that
    /// never parks or declares its resources. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked: Option<crate::ordinary_lifecycle::parked_charge::ParkedStatus>,
    /// W10 (owner decision 2026-09-23): the switch in progress that names this
    /// deployment as its target or a victim: target, host, victims and phase.
    /// Additive; absent when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch: Option<crate::switch_state::SwitchStatus>,
    /// SPEC §6.5 (ADR 0013 amendment 2026-09-23): the current revision
    /// declares a warm-residency commitment. Additive; absent when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub warm: bool,
    /// SPEC §6.5, §10: `explicit` when the deployment moves only on an
    /// operator's action, by its own `lifecycle.activation` or a host's.
    /// Additive; absent when on demand.
    #[serde(skip_serializing_if = "keystone_config::instances::Activation::is_on_demand")]
    pub activation: keystone_config::instances::Activation,
    /// SPEC §6.4: the deployment's most recently accepted operation, with its
    /// closed error code, the recorded reason and a fixed operator hint.
    /// Additive; absent when the deployment has no operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_operation: Option<LatestOperation>,
    /// ADR 0014 §5 (owner decision 2026-09-25): the current revision's
    /// effective context, its source (`declared`, `host_fixed`, `fitted`,
    /// `fallback`, or `on_host` when a remote host fits it at launch) and why.
    /// Additive; absent when the revision does not decode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<keystone_config::context_fit::ContextFit>,
    /// ADR 0024 (owner decision 2026-10-03): the tool-call and reasoning
    /// parsers the current revision's launch passes and where they came from
    /// (`on_host` for a choice a remote host makes at launch). Additive; absent
    /// for an engine without a parser setting or a revision that does not decode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parsers: Option<keystone_config::parsers::Parsers>,
    /// ADR 0030 §1: the API the current revision serves. Additive; absent
    /// for `chat` and for a revision that does not decode.
    #[serde(skip_serializing_if = "keystone_config::effective::DeploymentApi::is_chat")]
    pub api: keystone_config::effective::DeploymentApi,
    /// ADR 0046: closed summaries from the same typed current frozen revision.
    /// Internal projection metadata, never the raw revision or a guessed API.
    #[serde(skip)]
    pub revision_summary: Option<(
        keystone_config::engine_policy::Engine,
        keystone_config::effective::DeploymentApi,
    )>,
    /// ADR 0046: how the current frozen revision parks, by the same rule
    /// `park deployment` admits with. `None` when the revision does not decode.
    /// Internal projection metadata.
    #[serde(skip)]
    pub revision_parks: Option<RevisionParks>,
    /// ADR 0035 §1, §1a: the current revision on several GPUs of one host or
    /// under `topology: auto`, as resolved on its first host: its GPUs, the
    /// charge on each GPU and on host RAM, and under `auto` the candidate
    /// table and the size that host would choose now. Additive; absent on one
    /// GPU without `auto`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topology: Option<serde_json::Value>,
    /// ADR 0039 §3, §7: what the current revision runs as when it is not a
    /// certified combination (a TensorFold native version or checkpoint the
    /// owner has not certified). Notes, never a refusal. Additive; absent
    /// when there is none or the revision does not decode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// ADR 0040 §8: each lifecycle action the management API takes on this
    /// deployment, whether the current state lets it through and, when not,
    /// why ([`deployment_actions`]). Additive; absent for a kind the
    /// lifecycle actions refuse whatever its state.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ActionHint>,
}

/// ADR 0014 §5 (owner decision 2026-09-25): the effective context of the
/// current revision. An embedded (standalone) checkpoint is read here, where
/// the launch reads it; a revision placed on enrolled remote hosts is fitted by
/// the host, so a host's path is never read on this machine.
type LaunchStatus = (
    Option<keystone_config::context_fit::ContextFit>,
    Option<keystone_config::parsers::Parsers>,
    keystone_config::effective::DeploymentApi,
    Vec<String>,
    Option<(
        keystone_config::engine_policy::Engine,
        keystone_config::effective::DeploymentApi,
    )>,
    Option<RevisionParks>,
);

/// ADR 0024: the parsers are chosen where the context is fitted, the same way.
/// ADR 0030 §1: the revision's API is read from the same decode. ADR 0039 §7:
/// so are the native TensorFold notes; a remote host's checkpoint is never
/// read here, so its notes say nothing of the checkpoint's `config.json`.
fn context_status(
    conn: &rusqlite::Connection,
    deployment_id: &str,
) -> rusqlite::Result<LaunchStatus> {
    let Some((effective, remote)) = current_effective(conn, deployment_id)? else {
        let notes = crate::ordinary_lifecycle::retired_profile(conn, deployment_id, None)?
            .map(|error| error.detail)
            .into_iter()
            .collect();
        return Ok((None, None, Default::default(), notes, None, None));
    };
    let summary = Some((effective.profile.engine, effective.api));
    let parks = Some(if crate::ordinary_lifecycle::park::parks(&effective) {
        RevisionParks::Engine
    } else if effective.residency == keystone_config::effective::Residency::RestartOnly {
        RevisionParks::RestartOnly
    } else {
        RevisionParks::Never
    });
    Ok(if remote {
        (
            Some(keystone_config::context_fit::fit_on_remote_host(&effective)),
            keystone_config::parsers::parsers_on_remote_host(&effective),
            effective.api,
            keystone_config::tensorfold_native::deployment_notes(&effective, false),
            summary,
            parks,
        )
    } else {
        (
            Some(keystone_config::context_fit::fit_for_effective(&effective)),
            keystone_config::parsers::parsers_for_effective(&effective),
            effective.api,
            keystone_config::tensorfold_native::deployment_notes(&effective, true),
            summary,
            parks,
        )
    })
}

/// The current revision's effective configuration, and whether it was
/// resolved on an enrolled remote host (which then fits it from its own
/// checkpoint). `None` when the revision does not decode.
fn current_effective(
    conn: &rusqlite::Connection,
    deployment_id: &str,
) -> rusqlite::Result<Option<(keystone_config::effective::EffectiveDeployment, bool)>> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, bool)> = conn
        .query_row(
            "SELECT e.effective_json,EXISTS(SELECT 1 FROM host_effective_revisions h JOIN enrolled_hosts x ON x.host_id=h.host_id WHERE h.deployment_id=d.id AND h.revision=d.revision)
               FROM deployments d JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision WHERE d.id=?1",
            [deployment_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(raw, remote)| {
        keystone_config::effective::decode_effective_snapshot(&raw)
            .ok()
            .map(|effective| (effective, remote))
    }))
}

/// SPEC §§10, 17 (owner decision 2026-10-08): one deployment as the
/// management load read names it: its instances and the running limit
/// Keystone derives for its current revision. Live figures (router counts,
/// host samples) are joined by the service; nothing here is an observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentCapacity {
    pub id: String,
    pub name: String,
    /// `None` when the current revision does not decode.
    pub max_running: Option<keystone_config::context_fit::MaxRunning>,
    /// SPEC §10 (#240): the current revision's declared router bound.
    /// `None` keeps the router default, independently of engine running limits.
    pub request_limit: Option<usize>,
    pub instances: Vec<InstanceCapacity>,
}

/// ADR 0013 §6: one instance of a [`DeploymentCapacity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCapacity {
    pub index: u32,
    pub host_id: Option<String>,
    /// The generation its last activation drew; `None` until activated.
    pub generation: Option<i64>,
    /// As status derives it (`ready`, `parked`, `starting`, ...).
    pub observed_state: String,
}

impl Store {
    /// SPEC §§10, 17 (owner decision 2026-10-08): the deployments the
    /// management load read reports, every one or the one `deployment` names
    /// (empty when it names none), with their instances and derived running
    /// limit. One bounded read transaction; no engine is touched. The limit is
    /// fitted as status fits it, so only for the deployments returned.
    pub fn capacity(
        &self,
        deployment: Option<&str>,
    ) -> Result<Vec<DeploymentCapacity>, SnapshotError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let mut budget = Budget::default();
        let mut deployments: Vec<DeploymentCapacity> = budget
            .read(
                &tx,
                "SELECT d.id,d.name FROM deployments d WHERE d.kind!='deleted' ORDER BY d.id",
                |r| {
                    Ok(DeploymentCapacity {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        max_running: None,
                        request_limit: None,
                        instances: Vec::new(),
                    })
                },
            )?
            .into_iter()
            .filter(|d| deployment.is_none_or(|wanted| d.id == wanted))
            .collect();
        if deployments.is_empty() {
            return Ok(deployments);
        }
        let instances_sql = format!(
            "SELECT i.deployment_id,i.instance_index,i.host_id,i.generation,{INSTANCE_OBSERVED_STATE} FROM deployment_instances i ORDER BY i.deployment_id,i.instance_index"
        );
        let instances = budget.read(&tx, &instances_sql, |r| {
            let generation: Option<i64> = r.get(3)?;
            if generation.is_some_and(|g| g < 0) {
                return Err(SnapshotError::CorruptData);
            }
            Ok((
                r.get::<_, String>(0)?,
                InstanceCapacity {
                    index: r.get(1)?,
                    host_id: r.get(2)?,
                    generation,
                    observed_state: r.get(4)?,
                },
            ))
        })?;
        for (id, instance) in instances {
            if let Some(entry) = deployments.iter_mut().find(|d| d.id == id) {
                entry.instances.push(instance);
            }
        }
        for entry in &mut deployments {
            // SPEC §10 / #240: project the declared bound independently of
            // snapshot decoding, in the same lookup already needed for capacity.
            use rusqlite::OptionalExtension;
            let row: Option<(Option<String>, bool, Option<u32>)> = tx
                .query_row(
                    "SELECT e.effective_json,EXISTS(SELECT 1 FROM host_effective_revisions h JOIN enrolled_hosts x ON x.host_id=h.host_id WHERE h.deployment_id=d.id AND h.revision=d.revision),
                            CASE WHEN json_valid(e.effective_json) THEN json_extract(e.effective_json,'$.engine_config.common.max_concurrent_requests') END
                       FROM deployments d LEFT JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision WHERE d.id=?1",
                    [&entry.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (raw, remote, declared) = row.unwrap_or((None, false, None));
            entry.request_limit = declared.map(|count| count as usize);
            entry.max_running = raw
                .and_then(|raw| keystone_config::effective::decode_effective_snapshot(&raw).ok())
                .map(|effective| {
                    let fit = if remote {
                        keystone_config::context_fit::fit_on_remote_host(&effective)
                    } else {
                        keystone_config::context_fit::fit_for_effective(&effective)
                    };
                    keystone_config::context_fit::max_running_for_effective(
                        &effective, &fit, remote,
                    )
                });
        }
        Ok(deployments)
    }
}

/// SPEC §6.4: an operation and its error as status shows them. The reason is
/// the latest journal evidence of an operation that did not succeed, redacted
/// (`keystone_domain::diagnostics::public_text`) and bounded (`bound_bytes`):
/// one line, never an engine log tail, an option value or a credential. The
/// hint is fixed text for the closed category the error belongs to. Recorded
/// history, not proof of what runs now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatestOperation {
    pub id: String,
    pub kind: String,
    pub state: String,
    /// ADR 0046: exact durable acceptance time, including time queued.
    #[serde(skip)]
    pub accepted_at_ms: Option<i64>,
    /// Only a closed code (`[a-z0-9_:.]`); anything else is not shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    /// Found live 2026-10-04: the start gave up (its retries are spent, or its
    /// failure may not be replayed) and closed its own admission; the
    /// operation stays pending until its deadline, but nothing more is
    /// attempted for it. A waiting client ends its wait on it. Additive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub given_up: bool,
}

/// ADR 0013 §3: one allowed host's resolution of the current revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostResolutionSnapshot {
    pub host_id: String,
    /// `resolved` or `refused`.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// ADR 0017: the release version the host declared on its latest control
    /// session. Absent for a host that has not connected since v34. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_version: Option<String>,
    /// ADR 0017: the version skew verdict on that version: `supported`,
    /// `upgrade_recommended`, `upgrade_required` (drain-only) or `refused`.
    /// Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    /// ADR 0017: why, when not supported on the server's own line. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility_reason: Option<String>,
}

/// ADR 0013 §6: one instance of a deployment. Recorded placement and identity
/// are historical facts, not proof that a process runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstanceSnapshot {
    pub index: u32,
    /// The placed host; absent until an activation places the instance.
    pub host_id: Option<String>,
    /// The devices chosen at placement; absent until placed.
    pub devices: Option<serde_json::Value>,
    /// The generation its last activation drew; absent until activated.
    pub generation: Option<String>,
    /// Derived per instance (SPEC §6.1, ADR 0013 §6): `uncertain`, `starting`,
    /// `queued` (accepted, or waiting for a host to fit), `stopping`,
    /// `reconciling`, `ready`, `parking`, `parked`, `waking` (W5), `failed`
    /// (it gave up and closed its own admission) or `stopped`. A runtime
    /// nothing can interpret reads `uncertain`, never `stopped`.
    pub observed_state: String,
    /// The revision its current incarnation was admitted against; absent
    /// until it first starts. A count-only revision leaves it unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The closed placement or start diagnostic, when it has one (for
    /// example no allowed host fits without eviction). Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// `active`, or `retiring` while a count decrease drains it.
    pub lifecycle: String,
    /// Owner decision Q7: stopped by `stop instance`.
    pub operator_stopped: bool,
    /// The resource owner charged for this instance, when it holds a reservation.
    pub reservation_owner: Option<String>,
    /// SPEC §9.1 / T21 / P4 (W14): the mark of the revision as resolved on
    /// this instance's host, or the deployment's revision while unplaced.
    pub development_controls: DevelopmentControls,
    /// Owner decision 2026-09-23: the startup reservation its start in
    /// flight holds (armed) or will hold (queued) until Ready, with its
    /// provenance (`measured` when a first run's peak replaced the default).
    /// Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup: Option<crate::ordinary_lifecycle::startup::StartupReservation>,
    /// SPEC §6.4: this instance's most recently accepted operation and its
    /// error (see [`LatestOperation`]). Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_operation: Option<LatestOperation>,
    /// ADR 0028 §15: a group instance's plan and members, flattened into the
    /// instance. Absent for a single-host instance (T39). Additive.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupStatus>,
    /// ADR 0031 §6, SPEC §10: the instance's cancelling requests and what
    /// settles them. Additive.
    pub requests: InstanceRequests,
    /// ADR 0033 §9: the LMCache of the instance's current incarnation, as
    /// the store planned it and its host reported it. Absent for a launch
    /// planned before ADR 0033 and an instance never started. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lmcache: Option<InstanceLmcache>,
    /// ADR 0037 §13: the engine tracing of the instance's retained launch,
    /// as decided when it launched: `on`, or `off` with its reason. Absent
    /// for a launch recorded before engine tracing, a group instance and an
    /// instance not running. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_tracing: Option<crate::engine_tracing::InstanceEngineTracing>,
    /// ADR 0035 §1a, §5: an instance on several GPUs of one host, or under
    /// `topology: auto`: what was asked for (`requested`: `"auto"` or N),
    /// and once placed the size it runs at and its GPUs in rank order
    /// (host-local ids). Absent on one GPU without `auto` and for a group,
    /// so their JSON is unchanged. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topology: Option<InstanceTopology>,
    /// ADR 0035 §5 (owner decision 7): `loopback` for an instance on two or
    /// more GPUs, whose ranks' collectives listen on loopback only and are
    /// unauthenticated there. Absent otherwise. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collectives: Option<&'static str>,
    /// ADR 0040 §8: `start` and `stop` of this instance, as for its
    /// deployment ([`instance_actions`]). Additive.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ActionHint>,
}

/// ADR 0040 §8: an action the management API takes on a deployment (all of
/// them) or on one instance (`start` and `stop`). Suspend and resume, which
/// the API refuses as unsupported, are not among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HintedAction {
    Start,
    Stop,
    Park,
    Preinitialize,
    Delete,
}

/// ADR 0040 §8: why the current state alone refuses an action, named by the
/// store refusal the action's acceptance returns for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionRefusal {
    /// `LifecycleError::Conflict`: the lifecycle state does not permit it.
    Conflict,
    /// `LifecycleError::RuntimeRetained`: ownership still needs cleanup or
    /// reconciliation; a delete waits for verified cleanup.
    RuntimeRetained,
    /// `LifecycleError::AlreadyRunning`: every target is already Ready.
    AlreadyRunning,
    /// `LifecycleError::Stale`: the instance's incarnation is already being
    /// replaced by a stop in flight.
    Stale,
}

/// ADR 0040 §8: one action and whether the current state lets it through.
/// Serialized as `action`, `available` and, when refused, `reason`. A hint is
/// not authority: refusals that depend on runtime conditions (room, sources,
/// the worker) are left to the handlers, which still decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionHint {
    pub action: HintedAction,
    /// `None` when the state alone does not refuse it.
    pub refusal: Option<ActionRefusal>,
    /// The management API's error code for `refusal`, the one the action's
    /// handler answers with. The store leaves it unset; the API fills it in.
    pub reason: Option<&'static str>,
}

impl ActionHint {
    fn new(action: HintedAction, refusal: Option<ActionRefusal>) -> Self {
        Self {
            action,
            refusal,
            reason: None,
        }
    }
}

impl Serialize for ActionHint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut hint = serializer.serialize_struct("ActionHint", 3)?;
        hint.serialize_field("action", &self.action)?;
        hint.serialize_field("available", &self.refusal.is_none())?;
        match self.reason {
            Some(reason) => hint.serialize_field("reason", reason)?,
            None => hint.skip_field("reason")?,
        }
        hint.end()
    }
}

/// ADR 0035 §1a, §5: an instance's tensor-parallel size on one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstanceTopology {
    /// `"auto"`, or the stated `tensor_parallel` N; absent for a revision on
    /// one GPU that is not `auto`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested: Option<serde_json::Value>,
    /// The size it was placed at; absent until placed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tensor_parallel: Option<u32>,
    /// Its GPUs in rank order, by their host-local ids; absent until placed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<String>>,
}

/// ADR 0033 §9: one instance's LMCache in status. The figures are the charge
/// the store reserved; the cache figures a server reports (used bytes,
/// lookups, hits) come from the load read and are merged by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstanceLmcache {
    /// `on` or `off`: what the host reported, else what the store planned.
    pub state: String,
    /// Off only: the closed reason (ADR 0033 §14).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Off only: the sentence status shows after "LMCache off: ".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// On only: `starting` (planned, not yet reported), `running`,
    /// `exited` (it exited on its own; the instance failed) or `stopped`
    /// (the launch is released).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// On only: the L1 pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_bytes: Option<i64>,
    /// On only: the server's memory beyond its pool the launch is charged,
    /// measured or the allowance (`measured`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_bytes: Option<i64>,
    /// On only: the server's own GPU memory the launch is charged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_bytes: Option<i64>,
    /// On only, `restart_only`: the engine KV cache the server keeps mapped
    /// once a restart-park stopped the engine, charged while parked and,
    /// after the wake, until a GPU reading of the server shows it released
    /// (ADR 0033 amendment A13).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_kv_bytes: Option<i64>,
    /// On only: the charge the launch holds for its server now (the pool,
    /// the overhead and the device memory, and the engine KV cache it keeps
    /// mapped while restart-parked and after the wake until released), never
    /// below the largest GPU reading of the server above that (ADR 0033
    /// amendment A15).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_bytes: Option<i64>,
    /// On only: the overhead and device figures were measured for the
    /// revision on its host rather than the allowances.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<bool>,
    /// On only, ADR 0034 §3a, §6: `false` for a `lmcache: required` launch
    /// run outside the certified (qualified) set, `true` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certified: Option<bool>,
    /// On and uncertified only: why, as status shows it after
    /// "uncertified: ".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncertified: Option<String>,
    /// On only, ADR 0034 §4: where the pool's size came from (`auto`,
    /// `stated`, `default`); absent for a launch planned before ADR 0034.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_source: Option<String>,
    /// On only: the tokens the pool keeps for sure after an eviction, when
    /// the model's KV bytes per token is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_tokens: Option<u64>,
    /// On only: how the pool was sized, as status shows it (`auto: one
    /// 32,768-token context of qwen3 at 144 KiB per token`, `stated`,
    /// `default: <why>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_basis: Option<String>,
    /// On only: the pool keeps fewer tokens than one full context, or
    /// admission shrank it to the host-KV room left; the remedy included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// ADR 0031 §6, SPEC §10: requests whose client hung up, whose deadline cut
/// them, or whose engine answered an error, still charged until settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstanceRequests {
    /// How many, as a decimal string (the snapshot's counter convention).
    pub cancelling: String,
    /// `idle_signal` when the engine reports an idle signal, which settles
    /// the cancelled requests it answered; `stop` when the engine reports none
    /// and only the verified exit at the next stop or restart settles any.
    /// Read from the instance's retained revision.
    pub cancelling_settles: CancellingSettles,
    /// SPEC §10 (amended 2026-10-21): of `cancelling`, how many settle on the
    /// engine's idle reading: the engine answered them before they were
    /// cancelled, and it reports an idle signal. Additive.
    pub settle_when_idle: String,
    /// SPEC §10 (amended 2026-10-21): of `cancelling`, how many settle only
    /// at the instance's next verified stop or restart: the engine did not
    /// answer them before they were cancelled, or reports no idle signal.
    /// Additive.
    pub settle_at_stop: String,
}

/// ADR 0031 §6: what settles an instance's cancelling requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellingSettles {
    IdleSignal,
    Stop,
}

/// ADR 0028 §15: a group instance as status shows it, read from its newest
/// group plan (the unsettled one while any member is unsettled; a group
/// never records a placed host). Recorded facts, not proof that a rank runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupStatus {
    /// `vllm`, `sglang` or `tensorfold`.
    pub engine: &'static str,
    pub topology: GroupTopologyStatus,
    /// The head's peer address and the plan's rendezvous port.
    pub rendezvous: String,
    /// ADR 0028 §13: always `unauthenticated`. The engines' rendezvous,
    /// broadcast and collective ports take no credential.
    pub peer_transport: &'static str,
    /// The generation the plan was drawn for; the instance's own
    /// `generation` moves on while a stopped plan's members still settle.
    pub plan_generation: String,
    /// In node-rank order, the head first.
    pub members: Vec<GroupMemberStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupTopologyStatus {
    pub tensor_parallel: u32,
    pub pipeline_parallel: u32,
}

/// ADR 0028 §11, §15: one member of a group instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupMemberStatus {
    /// The member's host id.
    pub host: String,
    pub node_rank: u32,
    /// `head` or `worker`.
    pub role: &'static str,
    /// `reserved`, `dispatching`, `launched`, `uncertain` (its host has not
    /// proven it gone; it keeps its charge) or `settled`, or `failed` for the
    /// rank the group failed at once it is no longer uncertain.
    pub state: &'static str,
    /// The processes recorded for it while it is unsettled; 0 once settled.
    pub processes: u32,
    /// Its charge on its own host, `None` once released.
    pub reservation: Option<MemberReservationStatus>,
    /// Its residency as resolved on its own host.
    pub residency: Option<String>,
    /// The closed code (spec §16) that names what happened to it:
    /// the group's failure code at the failed rank, else
    /// `group_member_uncertain` while uncertain.
    pub last_error: Option<String>,
}

/// ADR 0028 §5: what one member's owner holds on its own host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberReservationStatus {
    /// `cold`, `ready`, `parking`, `parked` or `wake`.
    pub phase: &'static str,
    /// The bytes it holds across its host's domains, as a decimal string.
    pub bytes: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteSnapshot {
    pub deployment_id: String,
    pub route: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperationSnapshot {
    pub id: String,
    /// Null for host-scoped operations; never invent a deployment association.
    pub deployment_id: Option<String>,
    pub action: String,
    pub state: String,
    pub has_error: bool,
    /// SPEC §6.4: the error's closed code; a code of any other shape is not
    /// shown. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Existing persisted ISO timestamp, not a fabricated millisecond value.
    pub accepted_at: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunSnapshot {
    pub operation_id: String,
    pub deployment_id: String,
    pub revision: String,
    pub generation: String,
    pub action: String,
    pub state: String,
    pub deadline_ms: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepSnapshot {
    pub id: String,
    pub operation_id: String,
    pub ordinal: String,
    pub deployment_id: String,
    pub binding_id: String,
    pub state: String,
    pub grant_id: Option<String>,
    pub evidence_epoch: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClaimSnapshot {
    pub deployment_id: String,
    pub operation_id: String,
    pub revision: String,
    pub generation: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BindingSnapshot {
    pub id: String,
    pub deployment_id: String,
    pub revision: String,
    pub incarnation: String,
    pub ownership: String,
    pub state: String,
    pub recorded_identities: Vec<RecordedIdentity>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedIdentity {
    pub role: String,
    pub pid: u32,
    pub boot_id: String,
    pub start_ticks: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredIdentity {
    role: String,
    pid: u32,
    boot_id: String,
    start_ticks: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReservationSnapshot {
    pub owner_id: String,
    pub phase: &'static str,
    pub allocations: Vec<AllocationSnapshot>,
    pub devices: Vec<DeviceSnapshot>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AllocationSnapshot {
    pub domain: String,
    pub bytes: String,
    pub host_kv_bytes: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceSnapshot {
    pub device: String,
    pub shared: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacyReservationSnapshot {
    pub owner_id: String,
    pub domain_id: Option<String>,
    pub bytes: String,
    pub phase: String,
    pub exclusive_devices: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GrantSnapshot {
    pub id: String,
    pub deployment_id: String,
    pub operation_id: String,
    pub committed_epoch: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostPolicyRevision {
    pub host_id: String,
    pub revision: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainObservation {
    pub domain_id: String,
    pub kind: String,
    pub observed_bytes: Option<String>,
    pub observed_at: Option<String>,
}

#[derive(Default)]
struct Budget {
    rows: usize,
    bytes: usize,
}
impl Budget {
    fn read<T>(
        &mut self,
        tx: &Transaction<'_>,
        sql: &str,
        map: impl Fn(&Row<'_>) -> Result<T, SnapshotError>,
    ) -> Result<Vec<T>, SnapshotError> {
        let mut statement = tx.prepare(sql)?;
        let columns = statement.column_count();
        let mut rows = statement.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            self.rows += 1;
            if self.rows > MAX_ROWS {
                return Err(SnapshotError::TooLarge);
            }
            // Inspect borrowed SQLite values BEFORE allocating Rust strings.
            for column in 0..columns {
                let bytes = match row.get_ref(column)? {
                    ValueRef::Text(value) | ValueRef::Blob(value) => value.len(),
                    _ => 8,
                };
                if bytes > MAX_FIELD_BYTES {
                    return Err(SnapshotError::TooLarge);
                }
                self.bytes += bytes;
                if self.bytes > MAX_INPUT_BYTES {
                    return Err(SnapshotError::TooLarge);
                }
            }
            result.push(map(row)?);
        }
        Ok(result)
    }
}
fn number(row: &Row<'_>, column: usize) -> Result<String, SnapshotError> {
    let value: i64 = row.get(column)?;
    if value < 0 {
        return Err(SnapshotError::CorruptData);
    }
    Ok(value.to_string())
}
fn optional_number(row: &Row<'_>, column: usize) -> Result<Option<String>, SnapshotError> {
    let value: Option<i64> = row.get(column)?;
    if value.is_some_and(|v| v < 0) {
        return Err(SnapshotError::CorruptData);
    }
    Ok(value.map(|v| v.to_string()))
}
fn boolean(row: &Row<'_>, column: usize) -> Result<bool, SnapshotError> {
    match row.get::<_, i64>(column)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(SnapshotError::CorruptData),
    }
}

/// A text scalar of the current effective revision, or NULL when the stored
/// configuration is not valid JSON or the value is absent or not text. It is
/// cut to 64 bytes, so an oversized value decodes as unrecognized instead of
/// failing the bounded read. SQLite
/// evaluates only the taken `CASE` branch, so malformed JSON never raises.
fn effective_text(path: &str) -> String {
    json_text("e.effective_json", path)
}
fn json_text(column: &str, path: &str) -> String {
    format!("CASE WHEN json_valid({column}) THEN CASE WHEN json_type({column},'{path}')='text' THEN substr(json_extract({column},'{path}'),1,64) END END")
}
/// A boolean scalar as 1/0, or 2 when present but not a boolean, else NULL.
fn effective_bool(path: &str) -> String {
    json_bool("e.effective_json", path)
}
fn json_bool(column: &str, path: &str) -> String {
    format!("CASE WHEN json_valid({column}) THEN CASE WHEN json_type({column},'{path}') IS NULL THEN NULL WHEN json_type({column},'{path}')='true' THEN 1 WHEN json_type({column},'{path}')='false' THEN 0 ELSE 2 END END")
}

/// The reported observed state (SPEC §§6.1, 6.4; Phase B follow-up). The stored
/// `observed_state` changes only on evidence, so on its own it reads `stopped`
/// while a start is queued or running and `ready` while dispatch is closed for a
/// readiness re-proof. Status derives what is actually happening, in order:
/// - `uncertain`: a launch or cleanup outcome is unresolved (G3);
/// - `parking` / `waking`: a park or restore of the instance is accepted and
///   not yet settled (W5; its stored state changes only on evidence);
/// - `queued` / `starting`: an activation is accepted and not yet sent, or sent
///   and not yet Ready;
/// - `stopping`: a stop is accepted and its cleanup not yet verified;
/// - `reconciling`: Ready by evidence, but dispatch is closed while readiness is
///   re-proven (host session loss or restart, engine exit, or leases a crashed
///   session left behind) for a coordinator-managed deployment;
/// - `failed`: stopped, and the latest operation was the verified cleanup that
///   followed an engine exit (W13, principal `system:engine_exit`); the next
///   start or on-demand activation replaces it, and an operator's Stop (SPEC
///   §6.3, `admin_stopped`) acknowledges it as `stopped`;
/// - otherwise the stored state.
///
/// ADR 0013 §6: the same derivation for one instance `i`, over its own runs,
/// steps, bindings and reservation. ADR 0013 §7: compaction moves an instance
/// into an index earlier incarnations used, so the closed-history rules (the
/// two `failed` cases) read only runs of the instance's current generation
/// (generations are drawn once per deployment, so each names one
/// incarnation). The open-run rules need no filter: an instance with a run in
/// flight is never moved.
const INSTANCE_OBSERVED_STATE: &str = "CASE \
 WHEN EXISTS(SELECT 1 FROM lifecycle_steps u JOIN runtime_bindings ub ON ub.id=u.binding_id WHERE u.deployment_id=i.deployment_id AND ub.instance_index=i.instance_index AND u.state='uncertain') THEN 'uncertain' \
 WHEN EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND o.kind='park' AND r.state IN ('queued','running')) THEN 'parking' \
 WHEN EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND o.kind='restore' AND r.state IN ('queued','running')) THEN 'waking' \
 WHEN i.observed_state!='ready' AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action='activate' AND r.state IN ('queued','running')) THEN \
   CASE WHEN EXISTS(SELECT 1 FROM lifecycle_runs r JOIN lifecycle_steps t ON t.operation_id=r.operation_id WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action='activate' AND r.state IN ('queued','running') AND t.state='armed') THEN 'starting' ELSE 'queued' END \
 WHEN i.observed_state!='stopped' AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action='stop' AND r.state IN ('queued','running')) THEN 'stopping' \
 WHEN i.observed_state='ready' AND i.dispatch_enabled=0 AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index) THEN 'reconciling' \
 WHEN i.observed_state='stopped' AND (EXISTS(SELECT 1 FROM runtime_bindings b WHERE b.deployment_id=i.deployment_id AND b.instance_index=i.instance_index AND b.state!='released') OR EXISTS(SELECT 1 FROM resource_owners o WHERE o.deployment_id=i.deployment_id AND o.instance_index=i.instance_index)) THEN 'uncertain' \
 WHEN i.observed_state='stopped' AND i.pending_start_until_ms IS NOT NULL THEN 'queued' \
 WHEN i.observed_state='stopped' AND NOT EXISTS(SELECT 1 FROM deployments sd WHERE sd.id=i.deployment_id AND sd.admin_stopped=1) AND (SELECT c.principal_id FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id JOIN command_receipts c ON c.operation_id=o.id WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.generation=i.generation ORDER BY o.accepted_at DESC,o.id DESC LIMIT 1)='system:engine_exit' THEN 'failed' \
 WHEN i.observed_state='stopped' AND i.desired_state='ready' AND i.admission_enabled=0 AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.generation=i.generation AND r.action='activate') THEN 'failed' \
 ELSE i.observed_state END";

const OBSERVED_STATE: &str = "CASE \
 WHEN EXISTS(SELECT 1 FROM lifecycle_steps u WHERE u.deployment_id=d.id AND u.state='uncertain') THEN 'uncertain' \
 WHEN d.observed_state!='ready' AND EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id WHERE r.deployment_id=d.id AND o.kind='restore' AND r.state IN ('queued','running')) THEN 'waking' \
 WHEN d.observed_state='ready' AND d.dispatch_enabled=0 AND EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id WHERE r.deployment_id=d.id AND o.kind='park' AND r.state IN ('queued','running')) THEN 'parking' \
 WHEN d.observed_state!='ready' AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=d.id AND r.action='activate' AND r.state IN ('queued','running')) THEN \
   CASE WHEN EXISTS(SELECT 1 FROM lifecycle_runs r JOIN lifecycle_steps t ON t.operation_id=r.operation_id WHERE r.deployment_id=d.id AND r.action='activate' AND r.state IN ('queued','running') AND t.state='armed') THEN 'starting' ELSE 'queued' END \
 WHEN d.observed_state!='stopped' AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=d.id AND r.action='stop' AND r.state IN ('queued','running')) THEN 'stopping' \
 WHEN d.observed_state='ready' AND d.dispatch_enabled=0 AND EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=d.id) THEN 'reconciling' \
 WHEN d.observed_state='stopped' AND d.admin_stopped=0 AND (SELECT c.principal_id FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id JOIN command_receipts c ON c.operation_id=o.id WHERE r.deployment_id=d.id ORDER BY o.accepted_at DESC,o.id DESC LIMIT 1)='system:engine_exit' THEN 'failed' \
 ELSE d.observed_state END";

impl Store {
    /// Bounded coherent read. Overflow is an error, never a partial snapshot.
    /// Numeric counters/bytes/revisions are decimal strings for future JSON clients.
    pub fn snapshot(&self) -> Result<Snapshot, SnapshotError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let mut budget = Budget::default();
        let mut meta = budget.read(&tx, "SELECT incarnation,COALESCE((SELECT seq FROM sqlite_sequence WHERE name='management_events'),0),(SELECT epoch FROM resource_ledger_meta WHERE singleton=1),(SELECT epoch FROM coordinator_session WHERE singleton=1) FROM event_meta WHERE singleton=1", |r| {
            let incarnation: String = r.get(0)?;
            let sequence: i64 = r.get(1)?;
            if incarnation.parse::<ulid::Ulid>().is_err() || sequence < 0 { return Err(SnapshotError::CorruptData); }
            Ok((EventCursor { incarnation, sequence }, number(r,2)?, number(r,3)?))
        })?;
        let (cursor, ledger_epoch, session_epoch) = meta.pop().ok_or(SnapshotError::CorruptData)?;
        // SPEC §6.3 (W6): a deleted deployment is a tombstone kept for its
        // history; it is not listed. Its operations stay listed below.
        // SPEC §§6.1, 6.4 (G3): a deployment whose launch or cleanup outcome is
        // unresolved still holds its reservation and may still run an engine. It
        // is reported uncertain, never the stored `stopped` it had before starting.
        // SPEC §9.1 / T21 / P4: only the scalars the development-control mark
        // needs are extracted, type-checked in SQL, so the raw effective
        // configuration is never read into the snapshot or reflected. Sleep
        // mode is read from `engine_config` (ADR 0014) and, for a revision frozen
        // before it, from the profile's launch settings.
        let deployments_sql = format!("SELECT d.id,d.name,d.kind,d.route_model_id,d.revision,d.current_generation,d.desired_state,{},d.admission_enabled,d.dispatch_enabled,d.suspended,e.fingerprint,{},{},{},COALESCE({},{}),{},(SELECT 'engine configuration not carried forward by the upgrade: '||substr(m.diagnostic,1,1024)||'; stop the deployment and replace its configuration with an engine_config' FROM engine_config_migrations m WHERE m.deployment_id=d.id AND m.revision=d.revision AND m.outcome='refused'),(SELECT n.instances FROM deployment_revision_instances n WHERE n.deployment_id=d.id AND n.revision=d.revision) FROM deployments d LEFT JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=d.revision WHERE d.kind!='deleted' ORDER BY d.id",
            OBSERVED_STATE, effective_text("$.profile.engine"), effective_text("$.profile.security.deep_park"), effective_text("$.profile.security.deep_park_source"), effective_bool("$.engine_config.enable_sleep_mode"), effective_bool("$.profile.launch_settings.enable_sleep_mode"), effective_text("$.residency"));
        let deployments = budget.read(&tx, &deployments_sql, |r| {
            let engine: Option<String> = r.get(12)?;
            let conditions =
                if engine.as_deref() == Some(keystone_config::registration::RETIRED_ENGINE) {
                    vec![keystone_config::registration::RETIRED_ENGINE_CODE]
                } else {
                    Vec::new()
                };
            Ok(DeploymentSnapshot {
                id: r.get(0)?,
                name: r.get(1)?,
                kind: r.get(2)?,
                legacy_route: r.get(3)?,
                revision: number(r, 4)?,
                generation: number(r, 5)?,
                desired_state: r.get(6)?,
                observed_state: r.get(7)?,
                admission_enabled: boolean(r, 8)?,
                dispatch_enabled: boolean(r, 9)?,
                suspended: boolean(r, 10)?,
                effective_fingerprint: r.get(11)?,
                development_controls: from_stored(
                    engine,
                    r.get(13)?,
                    r.get(14)?,
                    r.get(15)?,
                    r.get(16)?,
                ),
                operator_action: r.get(17)?,
                checkpoint_digest: None,
                model_sources: Vec::new(),
                desired_instances: r.get::<_, Option<u32>>(18)?.unwrap_or(0),
                ready_instances: 0,
                conditions,
                instances: Vec::new(),
                hosts: Vec::new(),
                timeouts: None,
                startup: None,
                parked: None,
                switch: None,
                warm: false,
                activation: keystone_config::instances::Activation::OnDemand,
                latest_operation: None,
                context: None,
                parsers: None,
                api: Default::default(),
                revision_summary: None,
                revision_parks: None,
                topology: None,
                notes: Vec::new(),
                actions: Vec::new(),
            })
        })?;
        let mut deployments = deployments;
        let digests = budget.read(&tx, "SELECT c.deployment_id,c.state,c.host_id,c.expected,c.digest,c.weights_bytes,c.provisional,c.diagnostic,c.state_slot_bytes,c.provenance,c.excluded_weight_files_json FROM checkpoint_digests c JOIN deployments d ON d.id=c.deployment_id AND d.revision=c.revision ORDER BY c.deployment_id", |r| {
            use crate::checkpoint_digests::{parse_excluded_weight_files, CheckpointDigest, DigestState};
            let state = match r.get::<_, String>(1)?.as_str() {
                "pending" => DigestState::Pending,
                "recorded" => DigestState::Recorded,
                "mismatch" => DigestState::Mismatch,
                "unusable" => DigestState::Unusable,
                _ => return Err(SnapshotError::CorruptData),
            };
            let weights: Option<i64> = r.get(5)?;
            if weights.is_some_and(|w| w < 0) { return Err(SnapshotError::CorruptData); }
            let state_slot: Option<i64> = r.get(8)?;
            if state_slot.is_some_and(|s| s <= 0) { return Err(SnapshotError::CorruptData); }
            // ADR 0014 §7 (amendment of 2026-10-08): where the digest came from.
            let provenance = match r.get::<_, Option<String>>(9)? {
                None => None,
                Some(text) => Some(
                    keystone_config::effective::DigestProvenance::parse(&text)
                        .filter(|_| !text.is_empty())
                        .ok_or(SnapshotError::CorruptData)?,
                ),
            };
            let excluded_weight_files = r
                .get::<_, Option<String>>(10)?
                .as_deref()
                .and_then(parse_excluded_weight_files)
                .filter(|files| files.file_count > 0);
            Ok((r.get::<_, String>(0)?, CheckpointDigest {
                state, host_id: r.get(2)?, expected: r.get(3)?, digest: r.get(4)?, weights_bytes: weights,
                state_slot_bytes: state_slot, provisional: boolean(r, 6)?, diagnostic: r.get(7)?,
                provenance, excluded_weight_files,
            }))
        })?;
        // ADR 0014 amendment A1: read per deployment in this transaction.
        for entry in &mut deployments {
            entry.timeouts = crate::lifecycle_windows::read(&tx, &entry.id)?;
            entry.startup = crate::ordinary_lifecycle::startup::status(&tx, &entry.id)?;
            entry.parked = crate::ordinary_lifecycle::parked_charge::status(&tx, &entry.id)?;
            entry.topology = crate::ordinary_lifecycle::startup::topology_status(&tx, &entry.id)?;
            (
                entry.context,
                entry.parsers,
                entry.api,
                entry.notes,
                entry.revision_summary,
                entry.revision_parks,
            ) = context_status(&tx, &entry.id)?;
            entry.switch = crate::switch_state::status(&tx, &entry.id)?;
            entry.warm = crate::switch_state::is_warm(&tx, &entry.id)?;
            if crate::switch_state::is_explicit_activation(&tx, &entry.id)? {
                entry.activation = keystone_config::instances::Activation::Explicit;
            }
            entry.latest_operation = latest_operation(
                &tx,
                &format!("SELECT {LATEST_OPERATION} FROM operations o WHERE o.deployment_id=?1 ORDER BY o.accepted_at DESC,o.rowid DESC LIMIT 1"),
                rusqlite::params![entry.id],
            )?;
        }
        // ADR 0008: the current revision's source records.
        let sources = budget.read(&tx, "SELECT s.deployment_id,s.host_id,s.source_key,s.state,s.bytes_done,s.bytes_total,s.reason,s.terminal,s.detail FROM model_sources s JOIN deployments d ON d.id=s.deployment_id AND d.revision=s.revision ORDER BY s.deployment_id,s.host_id,s.source_key", |r| {
            use crate::model_sources::{ModelSourceRecord, SourceState};
            let state = match r.get::<_, String>(3)?.as_str() {
                "pending" => SourceState::Pending,
                "downloading" => SourceState::Downloading,
                "verified" => SourceState::Verified,
                "failed" => SourceState::Failed,
                _ => return Err(SnapshotError::CorruptData),
            };
            let bytes = |index| -> Result<u64, SnapshotError> {
                u64::try_from(r.get::<_, i64>(index)?).map_err(|_| SnapshotError::CorruptData)
            };
            Ok((r.get::<_, String>(0)?, ModelSourceRecord {
                host_id: r.get(1)?, source_key: r.get(2)?, state,
                bytes_done: bytes(4)?, bytes_total: bytes(5)?, reason: r.get(6)?,
                terminal: boolean(r, 7)?,
                detail: r.get(8)?,
            }))
        })?;
        for (deployment, record) in sources {
            if let Some(entry) = deployments.iter_mut().find(|d| d.id == deployment) {
                entry.model_sources.push(record);
            }
        }
        for (deployment, digest) in digests {
            if let Some(entry) = deployments.iter_mut().find(|d| d.id == deployment) {
                entry.checkpoint_digest = Some(digest);
            }
        }
        // ADR 0013 §6: per-instance status. The chosen JSON is the revision as
        // resolved on the instance's host, else the deployment's revision.
        let chosen = "COALESCE(h.effective_json,e.effective_json)";
        // The instance's own revision when it has one (a count-only revision
        // leaves a running instance on its predecessor), else the deployment's.
        // ADR 0028 §5: an instance's reservation owner is its instance-form
        // owner; a group instance's members are listed as reservations each.
        // ADR 0031 §6, SPEC §10: its cancelling requests (still in flight,
        // with a cancellation), and whether its engine reports no idle signal,
        // from the same retained revision the launch ran with; amended
        // 2026-10-21, how many of them the engine never answered.
        let instances_sql = format!("SELECT i.deployment_id,i.instance_index,i.host_id,i.device_json,i.generation,i.state,i.operator_stopped,{},(SELECT o.owner_id FROM resource_owners o WHERE o.deployment_id=i.deployment_id AND o.instance_index=i.instance_index AND o.member_rank IS NULL),{},{},{},COALESCE({},{}),{},i.revision,substr(i.last_error,1,1024),(SELECT COUNT(*) FROM request_leases l JOIN request_lease_cancellations c ON c.lease_id=l.id WHERE l.deployment_id=i.deployment_id AND l.instance_index=i.instance_index AND l.disposition='inflight'),{},(SELECT COUNT(*) FROM request_leases l JOIN request_lease_cancellations c ON c.lease_id=l.id WHERE l.deployment_id=i.deployment_id AND l.instance_index=i.instance_index AND l.disposition='inflight' AND c.engine_answered=0) FROM deployment_instances i JOIN deployments d ON d.id=i.deployment_id LEFT JOIN effective_revisions e ON e.deployment_id=d.id AND e.revision=COALESCE(i.revision,d.revision) LEFT JOIN host_effective_revisions h ON h.deployment_id=d.id AND h.revision=COALESCE(i.revision,d.revision) AND h.host_id=i.host_id AND h.outcome='resolved' ORDER BY i.deployment_id,i.instance_index",
            INSTANCE_OBSERVED_STATE, json_text(chosen, "$.profile.engine"), json_text(chosen, "$.profile.security.deep_park"), json_text(chosen, "$.profile.security.deep_park_source"), json_bool(chosen, "$.engine_config.enable_sleep_mode"), json_bool(chosen, "$.profile.launch_settings.enable_sleep_mode"), json_text(chosen, "$.residency"),
            crate::request_lease_cancellations::lane_without_idle_signal("i.deployment_id", "i.instance_index"));
        let instances = budget.read(&tx, &instances_sql, |r| {
            let devices: Option<String> = r.get(3)?;
            let devices = devices
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .map_err(|_| SnapshotError::CorruptData)?;
            Ok((
                r.get::<_, String>(0)?,
                InstanceSnapshot {
                    index: r.get(1)?,
                    host_id: r.get(2)?,
                    devices,
                    generation: optional_number(r, 4)?,
                    lifecycle: r.get(5)?,
                    operator_stopped: boolean(r, 6)?,
                    observed_state: r.get(7)?,
                    reservation_owner: r.get(8)?,
                    development_controls: from_stored(
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                        r.get(13)?,
                    ),
                    revision: optional_number(r, 14)?,
                    last_error: r.get(15)?,
                    startup: None,
                    latest_operation: None,
                    group: None,
                    requests: {
                        let cancelling: i64 = r.get(16)?;
                        let no_idle_signal = boolean(r, 17)?;
                        let unanswered: i64 = r.get(18)?;
                        // SPEC §10 (amended 2026-10-21), ADR 0031 §6: without
                        // an idle signal every one waits for the stop.
                        let at_stop = if no_idle_signal {
                            cancelling
                        } else {
                            unanswered
                        };
                        if cancelling < 0 || at_stop < 0 || at_stop > cancelling {
                            return Err(SnapshotError::CorruptData);
                        }
                        InstanceRequests {
                            cancelling: cancelling.to_string(),
                            cancelling_settles: if no_idle_signal {
                                CancellingSettles::Stop
                            } else {
                                CancellingSettles::IdleSignal
                            },
                            settle_when_idle: (cancelling - at_stop).to_string(),
                            settle_at_stop: at_stop.to_string(),
                        }
                    },
                    lmcache: None,
                    engine_tracing: None,
                    topology: None,
                    collectives: None,
                    actions: Vec::new(),
                },
            ))
        })?;
        for (deployment, mut instance) in instances {
            if let Some(entry) = deployments.iter_mut().find(|d| d.id == deployment) {
                instance.latest_operation = latest_operation(
                    &tx,
                    // ADR 0013 §7: only the current incarnation's runs; the
                    // index may have been used by an earlier, retired one.
                    &format!("SELECT {LATEST_OPERATION} FROM operations o JOIN lifecycle_runs r ON r.operation_id=o.id WHERE r.deployment_id=?1 AND r.instance_index=?2 AND r.generation=(SELECT i.generation FROM deployment_instances i WHERE i.deployment_id=?1 AND i.instance_index=?2) ORDER BY o.accepted_at DESC,o.rowid DESC LIMIT 1"),
                    rusqlite::params![deployment, instance.index],
                )?;
                // ADR 0028 §15: a group instance is shown from its plan,
                // each member's residency as resolved on its own host for
                // the revision the instance runs.
                let revision = instance
                    .revision
                    .clone()
                    .unwrap_or_else(|| entry.revision.clone());
                instance.group = group_status(&tx, &deployment, instance.index, &revision)?;
                instance.lmcache = instance_lmcache(&tx, &deployment, instance.index)?;
                instance.engine_tracing = crate::engine_tracing::instance_engine_tracing(
                    &tx,
                    &deployment,
                    instance.index,
                )?;
                if instance.group.is_none() {
                    instance.topology =
                        instance_topology(&tx, &deployment, instance.index, &revision)?;
                    instance.collectives = instance
                        .topology
                        .as_ref()
                        .and_then(|t| t.tensor_parallel)
                        .is_some_and(|n| n > 1)
                        .then_some("loopback");
                }
                entry.instances.push(instance);
            }
        }
        let starting = crate::ordinary_lifecycle::startup::instance_reservations(&tx)
            .map_err(|_| SnapshotError::CorruptData)?;
        for (deployment, index, reservation) in starting {
            if let Some(instance) = deployments
                .iter_mut()
                .find(|d| d.id == deployment)
                .and_then(|d| d.instances.iter_mut().find(|i| i.index == index))
            {
                instance.startup = Some(reservation);
            }
        }
        let hosts = budget.read(&tx, "SELECT h.deployment_id,h.host_id,h.outcome,substr(h.diagnostic,1,256),v.binary_version,v.compatibility,NULLIF(v.reason,'') FROM host_effective_revisions h JOIN deployments d ON d.id=h.deployment_id AND d.revision=h.revision LEFT JOIN host_versions v ON v.host_id=h.host_id WHERE d.kind!='deleted' ORDER BY h.deployment_id,h.host_id", |r| {
            Ok((r.get::<_, String>(0)?, HostResolutionSnapshot {
                host_id: r.get(1)?, outcome: r.get(2)?, diagnostic: r.get(3)?,
                binary_version: r.get(4)?, compatibility: r.get(5)?, compatibility_reason: r.get(6)?,
            }))
        })?;
        for (deployment, host) in hosts {
            if let Some(entry) = deployments.iter_mut().find(|d| d.id == deployment) {
                entry.hosts.push(host);
            }
        }
        // ADR 0040 §8 / SPEC §6.4: use the same healthy-runtime ownership
        // predicate as start acceptance. Read every instance in one batch;
        // a Ready label alone does not prove its retained ownership healthy.
        static ACTIONS_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let healthy = crate::ordinary_lifecycle::placement::ALREADY_RUNNING;
            format!(
                "SELECT i.id,i.instance_index,
                 (EXISTS(SELECT 1 FROM runtime_bindings b WHERE b.deployment_id=i.id AND b.instance_index=i.instance_index AND b.state!='released')
                  OR EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.id AND r.instance_index=i.instance_index AND r.state NOT IN ('succeeded','failed')))
                 AND NOT EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id WHERE r.deployment_id=i.id AND r.instance_index=i.instance_index AND o.kind='initialize' AND r.state IN ('queued','running','uncertain')),
                 i.observed_state='ready', ({healthy})
                 FROM instance_runtime i"
            )
        });
        let runtime_actions = budget
            .read(&tx, &ACTIONS_SQL, |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, u32>(1)?),
                    (boolean(r, 2)?, boolean(r, 3)?, boolean(r, 4)?),
                ))
            })?
            .into_iter()
            .fold(
                std::collections::BTreeMap::<
                    String,
                    std::collections::BTreeMap<u32, (bool, bool, bool)>,
                >::new(),
                |mut by_deployment, ((deployment, index), gates)| {
                    by_deployment
                        .entry(deployment)
                        .or_default()
                        .insert(index, gates);
                    by_deployment
                },
            );
        for entry in &mut deployments {
            if entry.desired_instances == 0 {
                entry.desired_instances =
                    u32::try_from(entry.instances.len()).map_err(|_| SnapshotError::CorruptData)?;
            }
            entry.ready_instances = u32::try_from(
                entry
                    .instances
                    .iter()
                    .filter(|i| i.observed_state == "ready")
                    .count(),
            )
            .map_err(|_| SnapshotError::CorruptData)?;
            let stopped = u32::try_from(
                entry
                    .instances
                    .iter()
                    .filter(|i| i.operator_stopped && i.lifecycle == "active")
                    .count(),
            )
            .map_err(|_| SnapshotError::CorruptData)?;
            let wanted = entry.desired_instances.saturating_sub(stopped);
            if entry.ready_instances >= 1 && entry.ready_instances < wanted {
                entry.conditions.push("degraded");
            }
            if let Some(state) = aggregate_state(&entry.instances) {
                entry.observed_state = state.into();
            }
            // ADR 0040 §8: what the derived states let through. Every action
            // refuses a deployment that is not a managed model (ADR 0011).
            if entry.kind == "model" {
                for instance in &mut entry.instances {
                    instance.actions = instance_actions(instance);
                    let ownership = runtime_actions
                        .get(&entry.id)
                        .and_then(|instances| instances.get(&instance.index));
                    if instance.observed_state == "ready" {
                        instance.actions[0] = ActionHint::new(
                            HintedAction::Start,
                            Some(if ownership.is_some_and(|(_, _, healthy)| *healthy) {
                                ActionRefusal::AlreadyRunning
                            } else {
                                ActionRefusal::RuntimeRetained
                            }),
                        );
                    } else if instance.observed_state == "uncertain"
                        && ownership.is_some_and(|(retained, _, _)| *retained)
                    {
                        instance.actions[0] = ActionHint::new(
                            HintedAction::Start,
                            Some(ActionRefusal::RuntimeRetained),
                        );
                    }
                    // SPEC §6.3: suspension closes administrative activation too.
                    if entry.suspended && instance.actions[0].refusal.is_none() {
                        instance.actions[0] =
                            ActionHint::new(HintedAction::Start, Some(ActionRefusal::Conflict));
                    }
                }
                entry.actions = deployment_actions(entry);
                if entry
                    .instances
                    .iter()
                    .any(|i| i.observed_state == "uncertain")
                    && entry
                        .instances
                        .iter()
                        .filter(|i| i.lifecycle == "active")
                        .all(|i| {
                            i.observed_state != "parking"
                                && !runtime_actions
                                    .get(&entry.id)
                                    .and_then(|instances| instances.get(&i.index))
                                    .is_some_and(|(_, ready, _)| *ready)
                        })
                {
                    entry.actions[2] =
                        ActionHint::new(HintedAction::Park, Some(ActionRefusal::Conflict));
                }
            }
        }
        let routes = budget.read(
            &tx,
            "SELECT deployment_id,route FROM deployment_routes ORDER BY deployment_id,route",
            |r| {
                Ok(RouteSnapshot {
                    deployment_id: r.get(0)?,
                    route: r.get(1)?,
                })
            },
        )?;
        let operations = budget.read(
            &tx,
            "SELECT id,deployment_id,kind,state,error_code IS NOT NULL,accepted_at,substr(error_code,1,65)
             FROM operations ORDER BY id",
            |r| {
                Ok(OperationSnapshot {
                    id: r.get(0)?,
                    deployment_id: r.get(1)?,
                    action: r.get(2)?,
                    state: r.get(3)?,
                    has_error: boolean(r, 4)?,
                    accepted_at: r.get(5)?,
                    error_code: r
                        .get::<_, Option<String>>(6)?
                        .filter(|code| keystone_domain::diagnostics::is_closed_code(code)),
                })
            },
        )?;
        let runs = budget.read(
            &tx,
            "SELECT operation_id,deployment_id,revision,generation,action,state,deadline_ms
             FROM lifecycle_runs ORDER BY operation_id",
            |r| {
                Ok(RunSnapshot {
                    operation_id: r.get(0)?,
                    deployment_id: r.get(1)?,
                    revision: number(r, 2)?,
                    generation: number(r, 3)?,
                    action: r.get(4)?,
                    state: r.get(5)?,
                    deadline_ms: number(r, 6)?,
                })
            },
        )?;
        let steps = budget.read(&tx,
            "SELECT s.id,s.operation_id,s.ordinal,s.deployment_id,s.binding_id,s.state,s.grant_id,e.committed_epoch
             FROM lifecycle_steps s LEFT JOIN lifecycle_evidence e ON e.step_id=s.id
             ORDER BY s.operation_id,s.ordinal", |r| {
                Ok(StepSnapshot {
                    id: r.get(0)?, operation_id: r.get(1)?, ordinal: number(r,2)?,
                    deployment_id: r.get(3)?, binding_id: r.get(4)?, state: r.get(5)?,
                    grant_id: r.get(6)?, evidence_epoch: optional_number(r,7)?,
                })
            })?;
        let claims = budget.read(&tx,
            "SELECT deployment_id,operation_id,revision,generation FROM lifecycle_claims ORDER BY deployment_id", |r| {
                Ok(ClaimSnapshot {
                    deployment_id: r.get(0)?, operation_id: r.get(1)?, revision: number(r,2)?, generation: number(r,3)?,
                })
            })?;
        let bindings = budget.read(&tx, "SELECT id,deployment_id,revision,incarnation,ownership,state,identities_json FROM runtime_bindings WHERE state!='released' ORDER BY id", |r| {
            let json: String = r.get(6)?;
            let stored: Vec<StoredIdentity> = serde_json::from_str(&json).map_err(|_| SnapshotError::CorruptData)?;
            if stored.len() > 256 || stored.iter().any(|i| i.pid == 0 || i.role.is_empty() || i.boot_id.is_empty()) { return Err(SnapshotError::CorruptData); }
            Ok(BindingSnapshot { id:r.get(0)?,deployment_id:r.get(1)?,revision:number(r,2)?,incarnation:r.get(3)?,ownership:r.get(4)?,state:r.get(5)?,recorded_identities:stored.into_iter().map(|i| RecordedIdentity {role:i.role,pid:i.pid,boot_id:i.boot_id,start_ticks:i.start_ticks.to_string()}).collect() })
        })?;
        let reservations = budget.read(
            &tx,
            "SELECT owner_id,footprint_json FROM resource_owners ORDER BY owner_id",
            |r| {
                let json: String = r.get(1)?;
                let f = crate::resource_ledger::decode(&json)
                    .map_err(|_| SnapshotError::CorruptData)?;
                Ok(ReservationSnapshot {
                    owner_id: r.get(0)?,
                    phase: phase_name(f.phase),
                    allocations: f
                        .allocations
                        .into_iter()
                        .map(|a| AllocationSnapshot {
                            domain: a.domain,
                            bytes: a.bytes.to_string(),
                            host_kv_bytes: a.host_kv_bytes.to_string(),
                        })
                        .collect(),
                    devices: f
                        .devices
                        .into_iter()
                        .map(|d| DeviceSnapshot {
                            device: d.device,
                            shared: d.sharing == Sharing::Shared,
                        })
                        .collect(),
                })
            },
        )?;
        let legacy_reservations = budget.read(&tx, "SELECT owner_id,domain_id,bytes,phase,exclusive_devices FROM reservations ORDER BY owner_id,domain_id,phase,bytes,exclusive_devices", |r| {
            let json: Option<String> = r.get(4)?;
            let devices = json.map(|j| serde_json::from_str::<Vec<String>>(&j)).transpose().map_err(|_| SnapshotError::CorruptData)?.unwrap_or_default();
            Ok(LegacyReservationSnapshot { owner_id:r.get(0)?,domain_id:r.get(1)?,bytes:number(r,2)?,phase:r.get(3)?,exclusive_devices:devices })
        })?;
        let grants = budget.read(
            &tx,
            "SELECT id,deployment_id,operation_id,committed_epoch FROM resource_grants ORDER BY id",
            |r| {
                Ok(GrantSnapshot {
                    id: r.get(0)?,
                    deployment_id: r.get(1)?,
                    operation_id: r.get(2)?,
                    committed_epoch: number(r, 3)?,
                })
            },
        )?;
        let host_policy_revisions = budget.read(
            &tx,
            "SELECT host_id,revision FROM host_resource_policies ORDER BY host_id",
            |r| {
                Ok(HostPolicyRevision {
                    host_id: r.get(0)?,
                    revision: number(r, 1)?,
                })
            },
        )?;
        let observations = budget.read(
            &tx,
            "SELECT id,kind,observed_bytes,observed_at FROM domains ORDER BY id",
            |r| {
                Ok(DomainObservation {
                    domain_id: r.get(0)?,
                    kind: r.get(1)?,
                    observed_bytes: optional_number(r, 2)?,
                    observed_at: r.get(3)?,
                })
            },
        )?;
        let snapshot = Snapshot {
            api_version: "1",
            scope: "durable_store_foundation",
            cursor,
            ledger_epoch,
            session_epoch,
            deployments,
            routes,
            operations,
            runs,
            steps,
            claims,
            bindings,
            reservations,
            legacy_reservations,
            grants,
            host_policy_revisions,
            observations,
        };
        // Bound wire size without allocating a second copy of the response.
        let mut sink = SizeLimit(0);
        serde_json::to_writer(&mut sink, &snapshot).map_err(|_| SnapshotError::TooLarge)?;
        tx.commit()?;
        Ok(snapshot)
    }
}

/// ADR 0035 §1a, §5: the instance's tensor-parallel size as status shows it:
/// what its revision asked for (`auto`, or a stated N above 1, from the
/// revision as resolved on its host or the deployment's own) and, while it
/// is placed for a launch (anything but stopped or failed), the N and GPU set
/// its placement recorded. `None` on one GPU without `auto`.
fn instance_topology(
    tx: &Transaction<'_>,
    deployment: &str,
    index: u32,
    revision: &str,
) -> Result<Option<InstanceTopology>, SnapshotError> {
    use rusqlite::OptionalExtension;
    let revision: i64 = revision.parse().map_err(|_| SnapshotError::CorruptData)?;
    type Row = (
        Option<String>,
        Option<u32>,
        Option<String>,
        Option<String>,
        String,
    );
    let Some((placed_on, n, devices, frozen, observed)): Option<Row> = tx
        .query_row(
            &format!(
                "SELECT i.host_id,i.tensor_parallel,i.device_json,
                        COALESCE((SELECT h.effective_json FROM host_effective_revisions h
                                   WHERE h.deployment_id=i.deployment_id AND h.revision=?3
                                     AND h.host_id=i.host_id AND h.outcome='resolved'),
                                 (SELECT e.effective_json FROM effective_revisions e
                                   WHERE e.deployment_id=i.deployment_id AND e.revision=?3)),
                        {INSTANCE_OBSERVED_STATE}
                   FROM deployment_instances i WHERE i.deployment_id=?1 AND i.instance_index=?2"
            ),
            rusqlite::params![deployment, index, revision],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let frozen: serde_json::Value = frozen
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let topology = &frozen["topology"];
    let requested = if topology["auto"].is_object() {
        Some(serde_json::Value::from(keystone_config::topology::AUTO))
    } else {
        topology["tensor_parallel"]
            .as_u64()
            .filter(|n| *n > 1)
            .map(serde_json::Value::from)
    };
    let placed = placed_on.is_some() && !matches!(observed.as_str(), "stopped" | "failed");
    let n = n.filter(|_| placed);
    if requested.is_none() && n.is_none_or(|n| n <= 1) {
        return Ok(None);
    }
    // The host-local id of a GPU an enrolled host's ledger key names.
    let local = |id: &str| {
        if id.starts_with("host/") {
            id.rsplit('/').next().unwrap_or(id).to_owned()
        } else {
            id.to_owned()
        }
    };
    let devices = devices
        .filter(|_| n.is_some())
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|claims| {
            claims.as_array().map(|claims| {
                claims
                    .iter()
                    .filter_map(|claim| claim["id"].as_str().map(local))
                    .collect::<Vec<_>>()
            })
        });
    Ok(Some(InstanceTopology {
        requested,
        tensor_parallel: n,
        devices,
    }))
}

/// ADR 0034 §§3a, 4: how a launch's pool was sized and whether it runs
/// uncertified, as `launch_lmcache` recorded it (all null for a launch
/// planned before ADR 0034).
struct PoolRow {
    source: Option<String>,
    bytes_per_token: Option<i64>,
    context_tokens: Option<i64>,
    unknown: Option<String>,
    shrunk_from: Option<i64>,
    warning: Option<String>,
    uncertified: Option<String>,
    model_type: Option<String>,
}

impl PoolRow {
    /// The recorded sizing of a pool of `pool` bytes, `None` for a launch
    /// planned before ADR 0034. A recorded source this build does not know
    /// is corrupt.
    fn sizing(
        &self,
        pool: i64,
    ) -> Result<Option<keystone_config::lmcache::PoolSizing>, SnapshotError> {
        use keystone_config::lmcache::{PoolBasis, PoolSizing, PoolSource};
        let Some(source) = self.source.as_deref() else {
            return Ok(None);
        };
        let figure = |n: Option<i64>| n.and_then(|n| u64::try_from(n).ok()).filter(|n| *n > 0);
        Ok(Some(PoolSizing {
            pool_bytes: u64::try_from(pool).map_err(|_| SnapshotError::CorruptData)?,
            source: PoolSource::parse(source).ok_or(SnapshotError::CorruptData)?,
            basis: figure(self.bytes_per_token)
                .zip(figure(self.context_tokens))
                .map(|(bytes_per_token, context_tokens)| PoolBasis {
                    bytes_per_token,
                    context_tokens,
                }),
            unknown: self.unknown.clone(),
            shrunk_from: figure(self.shrunk_from),
        }))
    }
}

/// ADR 0033 §9: the LMCache of the newest launch of the instance's current
/// incarnation: on or off (the host's report, else the store's plan), why it
/// is off, the server's state and the charge the launch holds for it. ADR
/// 0034 §§3a, 4: on, whether it is certified, and how its pool was sized,
/// with the pool's warning.
fn instance_lmcache(
    tx: &Transaction<'_>,
    deployment: &str,
    index: u32,
) -> Result<Option<InstanceLmcache>, SnapshotError> {
    use keystone_config::lmcache::LmcacheOffReason;
    use rusqlite::OptionalExtension;
    type Row = (
        String,
        Option<String>,
        Option<String>,
        [Option<i64>; 5],
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        bool,
        bool,
        bool,
        PoolRow,
    );
    let row: Option<Row> = tx
        .prepare_cached(
            "SELECT l.planned,l.planned_reason,l.planned_detail,l.pool_bytes,l.overhead_bytes,
                    l.device_bytes,l.held_kv_bytes,l.measured=1,l.state,l.reason,l.detail,
                    l.restart_park=1,b.state,
                    EXISTS(SELECT 1 FROM management_events e WHERE e.kind='lmcache_server_exited'
                       AND e.deployment_id=l.deployment_id
                       AND json_extract(e.payload_json,'$.binding_id')=l.binding_id),
                    i.observed_state='parked',l.held_kv_state IS 'held',l.observed_device_bytes,
                    l.pool_source,l.pool_bytes_per_token,l.pool_context_tokens,l.pool_unknown,
                    l.pool_shrunk_from,l.pool_warning,l.uncertified,l.pool_model_type
               FROM launch_lmcache l
               JOIN deployment_instances i ON i.deployment_id=l.deployment_id
                AND i.instance_index=l.instance_index AND i.generation=l.generation
               LEFT JOIN runtime_bindings b ON b.id=l.binding_id
              WHERE l.deployment_id=?1 AND l.instance_index=?2
              ORDER BY l.rowid DESC LIMIT 1",
        )?
        .query_row(rusqlite::params![deployment, index], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                [r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(16)?],
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
                r.get(12)?,
                r.get(13)?,
                r.get(14)?,
                r.get(15)?,
                PoolRow {
                    source: r.get(17)?,
                    bytes_per_token: r.get(18)?,
                    context_tokens: r.get(19)?,
                    unknown: r.get(20)?,
                    shrunk_from: r.get(21)?,
                    warning: r.get(22)?,
                    uncertified: r.get(23)?,
                    model_type: r.get(24)?,
                },
            ))
        })
        .optional()?;
    let Some((
        planned,
        planned_reason,
        planned_detail,
        [pool, overhead, device, held_kv, observed],
        measured,
        reported,
        reported_reason,
        reported_detail,
        restart_park,
        binding,
        exited,
        parked,
        kv_held,
        pool_row,
    )) = row
    else {
        return Ok(None);
    };
    let on = reported.as_deref().unwrap_or(planned.as_str()) == "on";
    if !on {
        let (reason, detail) = match reported.as_deref() {
            Some("off") => (reported_reason, reported_detail),
            _ => (planned_reason, planned_detail),
        };
        let reason = reason
            .as_deref()
            .and_then(LmcacheOffReason::parse)
            .ok_or(SnapshotError::CorruptData)?;
        // The engine's log tail is the detail of `engine_start_failed`, and
        // a detail of several lines is a diagnostic: status shows the
        // reason's sentence for them.
        let message = match detail.filter(|d| {
            reason != LmcacheOffReason::EngineStartFailed
                && !d.trim().is_empty()
                && d.len() <= 256
                && !d.contains('\n')
        }) {
            Some(detail) => detail,
            None => reason.sentence().to_owned(),
        };
        return Ok(Some(InstanceLmcache {
            state: "off".into(),
            reason: Some(reason.code().into()),
            message: Some(message),
            server: None,
            pool_bytes: None,
            overhead_bytes: None,
            device_bytes: None,
            held_kv_bytes: None,
            charge_bytes: None,
            measured: None,
            certified: None,
            uncertified: None,
            pool_source: None,
            pool_tokens: None,
            pool_basis: None,
            warning: None,
        }));
    }
    let (Some(pool), Some(overhead), Some(device), Some(held_kv)) =
        (pool, overhead, device, held_kv)
    else {
        return Err(SnapshotError::CorruptData);
    };
    let server = match binding.as_deref() {
        None | Some("released") => "stopped",
        Some(_) if exited => "exited",
        Some(_) if reported.is_none() => "starting",
        Some(_) => "running",
    };
    let held = restart_park && (parked || kv_held);
    let mut charge = pool.saturating_add(overhead).saturating_add(device);
    if held {
        charge = charge.saturating_add(held_kv);
    }
    // ADR 0033 amendment A15: never below the largest GPU reading of the
    // server above what its charge held.
    let gpu = device.saturating_add(if held { held_kv } else { 0 });
    charge = charge.saturating_add(observed.unwrap_or(0).saturating_sub(gpu).max(0));
    let sizing = pool_row.sizing(pool)?;
    Ok(Some(InstanceLmcache {
        state: "on".into(),
        reason: None,
        message: None,
        server: Some(server.into()),
        pool_bytes: Some(pool),
        overhead_bytes: Some(overhead),
        device_bytes: Some(device),
        held_kv_bytes: restart_park.then_some(held_kv),
        charge_bytes: (server != "stopped").then_some(charge),
        measured: Some(measured),
        certified: Some(pool_row.uncertified.is_none()),
        uncertified: pool_row.uncertified,
        pool_source: sizing.as_ref().map(|s| s.source.code().to_owned()),
        pool_tokens: sizing.as_ref().and_then(|s| s.tokens_kept()),
        pool_basis: sizing
            .as_ref()
            .map(|s| s.basis_text(pool_row.model_type.as_deref())),
        warning: pool_row.warning,
    }))
}

/// SPEC §6.4: the columns [`latest_operation`] reads, the operation aliased
/// `o`: its latest journal evidence is cut in SQL before it is read.
// The durable writer uses UTC YYYY-MM-DDTHH:MM:SS.SSSZ. Normalize first to
// reject impossible dates/hours, then combine whole seconds and milliseconds
// as integers: Julian-day floating point would lose exact acceptance time.
const LATEST_OPERATION: &str = "o.id,o.kind,o.state,o.error_code,(SELECT substr(j.evidence,1,4096) FROM journal_entries j WHERE j.operation_id=o.id ORDER BY j.rowid DESC LIMIT 1),(SELECT j.state='given_up' FROM journal_entries j WHERE j.operation_id=o.id ORDER BY j.rowid DESC LIMIT 1),CASE WHEN length(o.accepted_at)=24 AND strftime('%Y-%m-%dT%H:%M:%fZ',o.accepted_at,'+0 days')=o.accepted_at THEN unixepoch(substr(o.accepted_at,1,19)||'Z')*1000+CAST(substr(o.accepted_at,21,3) AS INTEGER) END";

/// SPEC §6.4: one latest operation, with its closed error code and, when it did
/// not succeed, its bounded reason and hint.
fn latest_operation(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<LatestOperation>, SnapshotError> {
    use keystone_domain::diagnostics::{
        bound_bytes, classify, is_closed_code, operator_hint, public_text, MAX_REASON_BYTES,
    };
    let mut statement = tx.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    let Some(r) = rows.next()? else {
        return Ok(None);
    };
    for column in 0..5 {
        if let ValueRef::Text(value) | ValueRef::Blob(value) = r.get_ref(column)? {
            if value.len() > MAX_FIELD_BYTES {
                return Err(SnapshotError::TooLarge);
            }
        }
    }
    let state: String = r.get(2)?;
    let error_code = r
        .get::<_, Option<String>>(3)?
        .filter(|code| is_closed_code(code));
    let failed = state != "succeeded";
    // The hint is classified from the whole reason, then the reason is
    // bounded: a cut reason never loses its hint.
    let text = failed
        .then(|| r.get::<_, Option<String>>(4))
        .transpose()?
        .flatten()
        .and_then(|evidence| public_text(&evidence));
    let hint = failed
        .then(|| classify(error_code.as_deref(), text.as_deref().unwrap_or("")))
        .flatten()
        .and_then(operator_hint);
    let reason = text.map(|text| bound_bytes(&text, MAX_REASON_BYTES));
    Ok(Some(LatestOperation {
        id: r.get(0)?,
        kind: r.get(1)?,
        state,
        accepted_at_ms: r.get(6)?,
        error_code,
        reason,
        hint,
        given_up: failed && r.get::<_, Option<bool>>(5)?.unwrap_or(false),
    }))
}

/// ADR 0028 §15: the group status of instance `index` of `deployment_id`, or
/// `None` when it never ran as a group. Read from its newest plan: while a
/// member is unsettled that is the only unsettled plan (one per instance),
/// since a new generation never starts before every member settled.
fn group_status(
    tx: &Transaction<'_>,
    deployment_id: &str,
    index: u32,
    revision: &str,
) -> Result<Option<GroupStatus>, SnapshotError> {
    use crate::groups::MemberState;
    use keystone_domain::group::MemberRole;
    use rusqlite::OptionalExtension;
    let newest: Option<(i64, Option<u32>, Option<String>)> = tx
        .prepare_cached(
            "SELECT generation,failed_rank,failure_code FROM group_plans
              WHERE deployment_id=?1 AND instance_index=?2 ORDER BY generation DESC LIMIT 1",
        )?
        .query_row(rusqlite::params![deployment_id, index], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((generation, failed_rank, failure_code)) = newest else {
        return Ok(None);
    };
    let (plan, rows) = crate::groups::plan_at(tx, deployment_id, index, generation)
        .map_err(|_| SnapshotError::CorruptData)?
        .ok_or(SnapshotError::CorruptData)?;
    let revision: i64 = revision.parse().map_err(|_| SnapshotError::CorruptData)?;
    let residency_sql = format!(
        "SELECT {} FROM host_effective_revisions h
          WHERE h.deployment_id=?1 AND h.revision=?2 AND h.host_id=?3 AND h.outcome='resolved'",
        json_text("h.effective_json", "$.residency")
    );
    let mut members = Vec::with_capacity(rows.len());
    for (member, row) in plan.members().iter().zip(&rows) {
        if member.rank != row.rank || member.member.host_id != row.host_id {
            return Err(SnapshotError::CorruptData);
        }
        let charge: Option<String> = tx
            .prepare_cached("SELECT footprint_json FROM resource_owners WHERE owner_id=?1")?
            .query_row([&row.owner_id], |r| r.get(0))
            .optional()?;
        let reservation = charge
            .map(|json| {
                let footprint = crate::resource_ledger::decode(&json)
                    .map_err(|_| SnapshotError::CorruptData)?;
                let bytes = footprint
                    .allocations
                    .iter()
                    .try_fold(0_i64, |sum, a| sum.checked_add(a.bytes))
                    .ok_or(SnapshotError::CorruptData)?;
                Ok::<_, SnapshotError>(MemberReservationStatus {
                    phase: phase_name(footprint.phase),
                    bytes: bytes.to_string(),
                })
            })
            .transpose()?;
        let residency: Option<String> = tx
            .prepare_cached(&residency_sql)?
            .query_row(
                rusqlite::params![deployment_id, revision, row.host_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let failed = failed_rank == Some(row.rank);
        let uncertain = row.state == MemberState::Uncertain;
        let settled = row.state == MemberState::Settled;
        let processes = if settled {
            0
        } else {
            u32::try_from(row.identities.as_ref().map_or(0, Vec::len))
                .map_err(|_| SnapshotError::CorruptData)?
        };
        members.push(GroupMemberStatus {
            host: row.host_id.clone(),
            node_rank: row.rank,
            role: match member.role {
                MemberRole::Head => "head",
                MemberRole::Worker => "worker",
            },
            // ADR 0028 §11: an uncertain member keeps its charge, whatever
            // else is known of it; the failed rank reads failed otherwise.
            state: if uncertain {
                MemberState::Uncertain.as_str()
            } else if failed {
                "failed"
            } else {
                row.state.as_str()
            },
            processes,
            reservation,
            residency,
            last_error: if failed {
                Some(
                    failure_code
                        .clone()
                        .unwrap_or_else(|| "group_member_failed".into()),
                )
            } else if uncertain {
                Some("group_member_uncertain".into())
            } else {
                None
            },
        });
    }
    if members.len() != plan.members().len() {
        return Err(SnapshotError::CorruptData);
    }
    let topology = plan.topology();
    Ok(Some(GroupStatus {
        engine: plan.engine().as_str(),
        topology: GroupTopologyStatus {
            tensor_parallel: topology.tensor_parallel,
            pipeline_parallel: topology.pipeline_parallel,
        },
        rendezvous: std::net::SocketAddr::new(plan.head().peer_address, plan.rendezvous_port())
            .to_string(),
        peer_transport: "unauthenticated",
        plan_generation: plan.generation().to_string(),
        members,
    }))
}

fn phase_name(phase: ResourcePhase) -> &'static str {
    match phase {
        ResourcePhase::Cold => "cold",
        ResourcePhase::Ready => "ready",
        ResourcePhase::Parking => "parking",
        ResourcePhase::Parked => "parked",
        ResourcePhase::Wake => "wake",
    }
}

/// ADR 0013 §6: a deployment's observed state from its instances. `ready`
/// while any instance is Ready (`degraded` says the rest); `failed` only when
/// every active instance failed; otherwise the most pressing state any active
/// instance is in. `None` leaves the deployment's own derivation (no instance
/// has anything more to say than `stopped` or `parked`).
fn aggregate_state(instances: &[InstanceSnapshot]) -> Option<&'static str> {
    let states: Vec<&str> = instances
        .iter()
        .filter(|i| i.lifecycle == "active" || i.observed_state != "stopped")
        .map(|i| i.observed_state.as_str())
        .collect();
    if states.is_empty() {
        return None;
    }
    if states.contains(&"ready") {
        return Some("ready");
    }
    // W5: a wake or a park in flight is reported like a start or a stop.
    for state in [
        "uncertain",
        "waking",
        "starting",
        "queued",
        "parking",
        "stopping",
        "reconciling",
    ] {
        if states.contains(&state) {
            return Some(state);
        }
    }
    if states.iter().all(|state| *state == "failed") {
        return Some("failed");
    }
    None
}

/// Derived instance states with retained ownership rather than a new cold
/// start. Ready alone is `AlreadyRunning`; the other states remain
/// `RuntimeRetained` (a parked or waking instance is woken instead).
const RUNNING: [&str; 4] = ["ready", "reconciling", "stopping", "parking"];

/// ADR 0040 §8: the deployment's lifecycle actions and the refusals its
/// derived instance states (and its own admission and dispatch gates) decide
/// alone, each as the action's acceptance refuses it. A state that does not
/// decide (`uncertain`, a stop hidden behind `queued`) hints nothing, and
/// a refusal that depends on configuration (a deployment that never parks)
/// or runtime conditions is left to the handler. Suspension blocks a start
/// even though the deployment's observed state can still read as stopped.
pub fn deployment_actions(deployment: &DeploymentSnapshot) -> Vec<ActionHint> {
    use ActionRefusal::*;
    let all = &deployment.instances;
    let active = || all.iter().filter(|i| i.lifecycle == "active");
    let is = |i: &InstanceSnapshot, states: &[&str]| states.contains(&i.observed_state.as_str());
    // Aggregate the checked instance hints, not their observed-state labels:
    // a Ready sibling may still hold an uncertain lease or group member.
    let start_refusal = |i: &InstanceSnapshot| i.actions.first().and_then(|hint| hint.refusal);
    let start = if !deployment.suspended
        && active().next().is_some()
        && active().all(|i| start_refusal(i) == Some(AlreadyRunning))
    {
        Some(AlreadyRunning)
    } else if active().next().is_some()
        && active().all(|i| matches!(start_refusal(i), Some(RuntimeRetained | AlreadyRunning)))
    {
        Some(RuntimeRetained)
    } else {
        deployment.suspended.then_some(Conflict)
    };
    // SPEC §6.3 / T10: Stop also accepts while already stopping, joining
    // verified cleanup without replaying termination.
    let stop = None;
    // SPEC §6.3: a park parks every READY instance (joining a park in
    // flight); refused when no active instance is, or may be, either.
    let park = active()
        .all(|i| {
            is(
                i,
                &[
                    "stopped", "failed", "queued", "starting", "stopping", "parked", "waking",
                ],
            )
        })
        .then_some(Conflict);
    // SPEC §6.3 (W6): a delete follows verified cleanup; anything an
    // instance in another state holds, or an open gate, refuses it.
    let delete = (deployment.admission_enabled
        || deployment.dispatch_enabled
        || all.iter().any(|i| !is(i, &["stopped", "failed"])))
    .then_some(RuntimeRetained);
    vec![
        ActionHint::new(HintedAction::Start, start),
        ActionHint::new(HintedAction::Stop, stop),
        ActionHint::new(HintedAction::Park, park),
        // SPEC §6.5: accepted in any state; it waits while work is in flight.
        ActionHint::new(HintedAction::Preinitialize, None),
        ActionHint::new(HintedAction::Delete, delete),
    ]
}

/// ADR 0040 §8: `start` and `stop` of one instance (owner decision Q7), as
/// [`deployment_actions`]. A retiring instance takes no start
/// (`placement::prepare`); a stop of an instance whose stop is in flight
/// finds its incarnation already replaced.
/// Without the batched ownership check, a Ready label can only hint retained
/// ownership. The snapshot upgrades it to `AlreadyRunning` when proven healthy.
pub fn instance_actions(instance: &InstanceSnapshot) -> Vec<ActionHint> {
    let state = instance.observed_state.as_str();
    let start = if instance.lifecycle != "active" {
        Some(ActionRefusal::Conflict)
    } else {
        RUNNING
            .contains(&state)
            .then_some(ActionRefusal::RuntimeRetained)
    };
    let stop = (state == "stopping").then_some(ActionRefusal::Stale);
    vec![
        ActionHint::new(HintedAction::Start, start),
        ActionHint::new(HintedAction::Stop, stop),
    ]
}

struct SizeLimit(usize);
impl std::io::Write for SizeLimit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_OUTPUT_BYTES - self.0 {
            return Err(std::io::Error::other("snapshot size limit"));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod capacity_tests {
    use crate::Store;

    // SPEC §§10, 17 (owner decision 2026-10-08): the load read lists every
    // deployment or the one named, each with its instances as status derives
    // them; an ID that names none reads empty; a revision that does not decode
    // has no derived limit rather than a guess.
    #[test]
    fn the_load_read_names_deployments_and_their_instances() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                r#"INSERT INTO deployments(id,name,kind,desired_state,observed_state,admission_enabled,dispatch_enabled,suspended,current_generation,schema_version,revision) VALUES('d','chat','model','ready','ready',1,1,0,5,1,1);
                INSERT INTO effective_revisions VALUES('d',1,'{}','f');
                INSERT INTO deployment_revision_instances(deployment_id,revision,instances,placement_json) VALUES('d',1,2,'{"hosts":null,"selector":{},"strategy":"spread","max_per_host":null}');
                INSERT INTO deployment_instances(deployment_id,instance_index) VALUES('d',1);
                UPDATE deployment_instances SET revision=1,generation=4,desired_state='ready',observed_state='ready',admission_enabled=1,dispatch_enabled=1 WHERE deployment_id='d' AND instance_index=0;
                INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('e','other','model','stopped',0,0,1,1);"#,
            )
            .unwrap();
        let all = store.capacity(None).unwrap();
        assert_eq!(
            all.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["d", "e"]
        );
        let one = store.capacity(Some("d")).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "chat");
        assert_eq!(one[0].max_running, None);
        let instances: Vec<_> = one[0]
            .instances
            .iter()
            .map(|i| (i.index, i.generation, i.observed_state.as_str()))
            .collect();
        assert_eq!(instances, [(0, Some(4), "ready"), (1, None, "stopped")]);
        assert!(store.capacity(Some("missing")).unwrap().is_empty());
        // T19 / SPEC §§10, 17: a declared bound remains independently
        // readable when the rest of a revision is not decodable.
        for (raw, expected) in [
            (
                r#"{"engine_config":{"common":{"max_concurrent_requests":48}}}"#,
                Some(48),
            ),
            ("not json", None),
        ] {
            store
                .conn
                .execute(
                    "UPDATE effective_revisions SET effective_json=?1 WHERE deployment_id='d'",
                    [raw],
                )
                .unwrap();
            let capacity = store.capacity(Some("d")).unwrap();
            assert_eq!(capacity[0].request_limit, expected);
            assert_eq!(capacity[0].max_running, None);
            assert_eq!(store.deployment_request_limit("d").unwrap(), expected);
        }
    }
}

#[cfg(test)]
mod action_tests {
    use super::{
        deployment_actions, instance_actions, ActionHint, ActionRefusal, DeploymentSnapshot,
        HintedAction,
    };
    use crate::Store;
    use ActionRefusal::*;

    /// A stopped two-instance model as the snapshot reads it, its instances
    /// then given `states` (`observed_state`, `lifecycle`).
    fn deployment(states: [(&str, &str); 2]) -> DeploymentSnapshot {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                r#"INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision) VALUES('d','chat','model','stopped',0,0,1,1,1);
                INSERT INTO effective_revisions VALUES('d',1,'{}','f');
                INSERT INTO deployment_revision_instances(deployment_id,revision,instances,placement_json) VALUES('d',1,2,'{"hosts":null,"selector":{},"strategy":"spread","max_per_host":null}');
                INSERT INTO deployment_instances(deployment_id,instance_index) VALUES('d',1);"#,
            )
            .unwrap();
        let mut d = store.snapshot().unwrap().deployments.remove(0);
        assert_eq!(d.instances.len(), 2);
        for (instance, (state, lifecycle)) in d.instances.iter_mut().zip(states) {
            instance.observed_state = state.into();
            instance.lifecycle = lifecycle.into();
            instance.actions = instance_actions(instance);
        }
        d
    }

    fn refusals(hints: &[ActionHint]) -> Vec<Option<ActionRefusal>> {
        hints.iter().map(|hint| hint.refusal).collect()
    }

    // ADR 0040 §8: the snapshot of a managed model carries the hints of its
    // stopped state, typed, in the order the actions are listed.
    #[test]
    fn a_stopped_model_snapshot_lists_its_action_hints() {
        let d = deployment([("stopped", "active"), ("stopped", "active")]);
        let actions: Vec<HintedAction> = d.actions.iter().map(|hint| hint.action).collect();
        assert_eq!(
            actions,
            [
                HintedAction::Start,
                HintedAction::Stop,
                HintedAction::Park,
                HintedAction::Preinitialize,
                HintedAction::Delete
            ]
        );
        assert_eq!(
            refusals(&d.actions),
            [None, None, Some(Conflict), None, None]
        );
        assert!(d.actions.iter().all(|hint| hint.reason.is_none()));
        assert_eq!(refusals(&d.instances[1].actions), [None, None]);
    }

    // ADR 0040 §8, for the states the Fake cannot hold in-process: a parked
    // instance is woken by a start and stopped by a stop, and a start is
    // refused only when every active instance already runs.
    #[test]
    fn hints_follow_every_instance_state() {
        let cases = [
            // (states, start, stop, park, delete)
            (
                [("parked", "active"), ("parked", "active")],
                [None, None, Some(Conflict), None, Some(RuntimeRetained)],
            ),
            (
                [("ready", "active"), ("stopped", "active")],
                [None, None, None, None, Some(RuntimeRetained)],
            ),
            (
                [("ready", "active"), ("parking", "active")],
                [
                    Some(RuntimeRetained),
                    None,
                    None,
                    None,
                    Some(RuntimeRetained),
                ],
            ),
            (
                [("reconciling", "active"), ("waking", "active")],
                [None, None, None, None, Some(RuntimeRetained)],
            ),
            (
                [("stopping", "active"), ("failed", "active")],
                [None, None, Some(Conflict), None, Some(RuntimeRetained)],
            ),
            (
                [("uncertain", "active"), ("stopped", "active")],
                [None, None, None, None, Some(RuntimeRetained)],
            ),
            // A retiring instance is no start's target.
            (
                [("stopped", "active"), ("ready", "retiring")],
                [None, None, Some(Conflict), None, Some(RuntimeRetained)],
            ),
        ];
        for (states, expected) in cases {
            let hints = deployment_actions(&deployment(states));
            let expected = [expected[0], expected[1], expected[2], None, expected[4]];
            assert_eq!(refusals(&hints), expected, "{states:?}");
        }
    }

    // ADR 0040 §8: a delete waits while the deployment admits or dispatches,
    // whatever its instances read.
    #[test]
    fn an_open_gate_refuses_a_delete() {
        let mut d = deployment([("stopped", "active"), ("stopped", "active")]);
        d.admission_enabled = true;
        assert_eq!(deployment_actions(&d)[4].refusal, Some(RuntimeRetained));
    }

    // Owner decision Q7: one instance's start and stop.
    #[test]
    fn instance_hints_follow_its_state_and_lifecycle() {
        let d = deployment([("parked", "active"), ("ready", "retiring")]);
        assert_eq!(refusals(&instance_actions(&d.instances[0])), [None, None]);
        assert_eq!(
            refusals(&instance_actions(&d.instances[1])),
            [Some(Conflict), None]
        );
        let d = deployment([("stopping", "active"), ("reconciling", "active")]);
        assert_eq!(
            refusals(&instance_actions(&d.instances[0])),
            [Some(RuntimeRetained), Some(Stale)]
        );
        assert_eq!(
            refusals(&instance_actions(&d.instances[1])),
            [Some(RuntimeRetained), None]
        );
        let mut d = deployment([("ready", "active"), ("ready", "active")]);
        assert_eq!(
            instance_actions(&d.instances[0])[0].refusal,
            Some(RuntimeRetained)
        );
        for instance in &mut d.instances {
            instance.actions[0].refusal = Some(AlreadyRunning);
        }
        assert_eq!(deployment_actions(&d)[0].refusal, Some(AlreadyRunning));
        d.instances[1].actions[0].refusal = Some(RuntimeRetained);
        assert_eq!(deployment_actions(&d)[0].refusal, Some(RuntimeRetained));
    }
}
