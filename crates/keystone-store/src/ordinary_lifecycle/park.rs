//! SPEC §§6.1, 6.3, 6.5, 7.3, 9.1, 10, 13 (plan W5): park, restore and
//! preinitialize of one instance's retained launch, durably.
//!
//! A park or a restore is its own operation (`park` or `restore`) with one
//! lifecycle run, one claim and one persisted step on the instance's retained
//! binding. The instance keeps its placement, binding, generation and resource
//! owner throughout: a parked instance wakes on the host it parked on, under
//! the same fence, because it is the same engine (ADR 0013 §4, sticky parked
//! placement). Every transition is budgeted before resources increase
//! (SPEC §6.5, §7.3):
//!
//! | step    | arm (grant)                          | completion (evidence)          |
//! |---------|--------------------------------------|--------------------------------|
//! | park    | Ready → Parking peak (ready ∪ parking) | → Parked (`memory_released`)   |
//! | restore | Parked → Wake peak (parked ∪ wake)     | → Ready (four restore facts, model usable) |
//!
//! A park is accepted only from Ready; acceptance closes the instance's
//! dispatch (SPEC §10 drain), and the step arms only once no request lease of
//! the instance remains. A restore is accepted only from Parked; the instance's
//! dispatch opens again only on completed restore evidence that includes a
//! usable model (SPEC §6.1). A refusal before any effect (`Unsupported`, a typed
//! host refusal) settles the step at once and returns the footprint to where it
//! was; an effect whose outcome is unknown leaves the step `uncertain` with the
//! peak reservation, the claim and the closed gate retained until an operator
//! Stop proves the group gone (AGENTS.md: uncertainty retains accounting). An
//! uncertain step is never re-armed, so a collective is never repeated blindly
//! (SPEC §13.2, T20).
//!
//! The parked set is bounded (SPEC §6.5): a park that would exceed the host's
//! `max_parked` or parked residual budget, and a restore or cold start that
//! does not fit, first reclaims least-recently-parked instances on the same
//! host with ordinary stops (verified cleanup, on-demand eligibility kept).
//! Ready work is never evicted here; that is automatic switching (W10).
use super::cleanup::{instance_scope, StopCommand};
use super::reconcile::SCHEDULER_PRINCIPAL;
use super::*;
use crate::events::ResidencyTransition;
use keystone_config::effective::Residency;
use keystone_domain::completion::{EffectObservation, Milestone, ProcessIdentity};
use keystone_domain::resources::LedgerSnapshot;
use sha2::{Digest, Sha256};

// ADR 0028 §12: a group instance's park and wake, member by member.
#[path = "group_park.rs"]
mod group;
pub use group::{ArmedMember, GroupResidencyStop, MemberResidency, MemberResidue};
// ADR 0035 §9: a vLLM park or wake on several GPUs of one host, GPU by GPU.
#[path = "park_devices.rs"]
mod devices;
pub use devices::{DeviceEvidence, GpuBudget, GpuReadings};

/// ADR 0028 §12: each member host's parked budget when the instance's group
/// at `generation` parks (every member host's resolution parks), keyed by
/// host; `None` when it does not park (it stops instead).
pub(super) fn group_parked_footprints(
    tx: &Transaction<'_>,
    deployment: &str,
    revision: i64,
    instance: u32,
    generation: i64,
) -> Result<Option<std::collections::BTreeMap<String, PhaseFootprint>>, LifecycleError> {
    let members = group::members(tx, deployment, revision, instance, generation)?;
    Ok(group::group_parks(&members).then(|| {
        members
            .iter()
            .map(|m| (m.host.clone(), m.parked()))
            .collect()
    }))
}

/// SPEC §7.3: what a parked launch resolved as `e` is charged while it wakes:
/// the peak of its parked budget into its wake phase.
pub(super) fn wake_peak(e: &EffectiveDeployment) -> PhaseFootprint {
    peak(
        &phase(&e.resources.parked, ResourcePhase::Parked),
        &phase(&e.resources.wake, ResourcePhase::Wake),
        ResourcePhase::Wake,
    )
}

/// Which residency change a step performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidencyKind {
    Park,
    Restore,
}

impl ResidencyKind {
    /// The `operations.kind` of this change.
    pub fn operation_kind(self) -> &'static str {
        match self {
            Self::Park => "park",
            Self::Restore => "restore",
        }
    }
    /// The lifecycle run action: a restore is an activation of the instance.
    fn run_action(self) -> &'static str {
        match self {
            Self::Park => "park",
            Self::Restore => "activate",
        }
    }
    fn verb(self) -> &'static str {
        match self {
            Self::Park => "park",
            Self::Restore => "wake",
        }
    }
    /// SPEC §§6.1, 9.1: exactly the facts completed evidence must carry.
    pub fn facts(self) -> &'static [Milestone] {
        match self {
            Self::Park => &[Milestone::MemoryReleased],
            Self::Restore => &[
                Milestone::AllocationsRestored,
                Milestone::WeightsUsable,
                Milestone::CacheValid,
                Milestone::ModelUsable,
            ],
        }
    }
    fn transition(self, stage: Stage) -> ResidencyTransition {
        use ResidencyTransition as T;
        match (self, stage) {
            (Self::Park, Stage::Accepted) => T::ParkAccepted,
            (Self::Park, Stage::Armed) => T::ParkArmed,
            (Self::Park, Stage::Completed) => T::Parked,
            (Self::Park, Stage::Refused) => T::ParkRefused,
            (Self::Park, Stage::Uncertain) => T::ParkUncertain,
            (Self::Restore, Stage::Accepted) => T::RestoreAccepted,
            (Self::Restore, Stage::Armed) => T::RestoreArmed,
            (Self::Restore, Stage::Completed) => T::Restored,
            (Self::Restore, Stage::Refused) => T::RestoreRefused,
            (Self::Restore, Stage::Uncertain) => T::RestoreUncertain,
            (_, Stage::Cancelled) => T::Cancelled,
        }
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Accepted,
    Armed,
    Completed,
    Refused,
    Uncertain,
    Cancelled,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResidencyPlan {
    version: u8,
    kind: ResidencyKind,
    operation_id: String,
    step_id: String,
    deployment_id: String,
    revision: i64,
    generation: i64,
    instance_index: u32,
    session_id: String,
    binding_id: String,
    incarnation: String,
    /// The completed Initialize step whose launch this parks or restores.
    source_step_id: String,
    principal: String,
    accepted_at_ms: i64,
    deadline_ms: i64,
    execution: Option<ResidencyExecution>,
    /// When the park was accepted, the gate was open, or a switch of this
    /// session handed over the closure it recorded on the open gate
    /// (`handed_gate`). A park cancelled or refused without effect then
    /// reopens it once no other closure remains. A gate a restart closed
    /// records no closure; it stays closed for readiness supervision to reopen
    /// after `require_settled` (SPEC §10).
    /// Absent in plans stored before this field: they never reopen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reopens_dispatch: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResidencyExecution {
    issued_at_ms: i64,
    grant_id: String,
    expected_epoch: u64,
}

impl ResidencyPlan {
    fn fence(&self) -> DeploymentFence {
        DeploymentFence {
            deployment_id: self.deployment_id.clone(),
            revision: self.revision,
            generation: self.generation,
        }
    }
    fn owner(&self) -> String {
        crate::instances::instance_owner_id(&self.deployment_id, self.instance_index)
    }
    fn token(&self) -> TransitionToken {
        TransitionToken {
            deployment_id: self.deployment_id.clone(),
            revision: self.revision,
            generation: self.generation,
            operation_id: self.operation_id.clone(),
            step_id: self.step_id.clone(),
        }
    }
}

/// What a caller observes of an accepted park or restore. Observation only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidencyReceipt {
    pub operation_id: String,
    pub step_id: String,
    pub deployment_id: String,
    pub instance: u32,
    pub kind: ResidencyKind,
    pub revision: i64,
    pub generation: i64,
    pub accepted_at_ms: i64,
    pub deadline_ms: i64,
    pub joined: bool,
}

impl ResidencyReceipt {
    fn of(p: &ResidencyPlan, joined: bool) -> Self {
        Self {
            operation_id: p.operation_id.clone(),
            step_id: p.step_id.clone(),
            deployment_id: p.deployment_id.clone(),
            instance: p.instance_index,
            kind: p.kind,
            revision: p.revision,
            generation: p.generation,
            accepted_at_ms: p.accepted_at_ms,
            deadline_ms: p.deadline_ms,
            joined,
        }
    }
}

/// Which parked instances a wake addresses (owner decision Q5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeScope {
    /// On-demand activation: one parked instance the operator did not stop.
    OnDemand,
    /// `start deployment`: every parked instance.
    All,
    /// `start instance <n>`.
    Instance(u32),
}

/// One planned park or restore of this session, for the worker to arm.
/// Frozen input only; the arm alone grants permission to send.
#[derive(Clone, Debug)]
pub struct ResidencyWork {
    pub step_id: String,
    pub operation_id: String,
    pub deployment_id: String,
    pub instance: u32,
    pub kind: ResidencyKind,
    pub binding_id: String,
    pub incarnation: String,
    /// The host the instance is placed on, whose observations admit the arm.
    pub host: String,
    pub deadline_ms: i64,
    pub limits: Vec<MemoryLimit>,
    pub observation_ttl_ms: i64,
    pub max_parked: usize,
    /// ADR 0028 §12: the instance runs as a multi-node group; the worker
    /// arms it against every member host and runs it through the head.
    pub group: bool,
}

/// The outcome of arming a planned park or restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResidencyArm {
    /// Send this command exactly once.
    New(Box<StepExecutionContext>),
    /// SPEC §10: requests admitted before the park still hold leases; the step
    /// stays planned until they close or its deadline passes.
    Draining,
    /// SPEC §6.5: least-recently-parked instances on the host are being
    /// stopped first; these stop operations were accepted and the step stays
    /// planned.
    Reclaiming(Vec<String>),
    /// It does not fit now and nothing may be reclaimed; the step waits for
    /// capacity or its deadline.
    Blocked(String),
    /// Refused before any effect; the operation failed with this code.
    Refused(&'static str),
}

/// SPEC §6.5: the controller-owned idle policy. `None` disables a timer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdlePolicy {
    /// After this long Ready with nothing in flight, park (or stop under
    /// restart-only).
    pub ready_idle_ms: Option<i64>,
    /// After this long parked, stop to reclaim the residual state.
    pub parked_idle_ms: Option<i64>,
}

/// One idle transition the policy accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleAction {
    Parked {
        deployment_id: String,
        instance: u32,
        operation_id: String,
    },
    Stopped {
        deployment_id: String,
        instance: u32,
        operation_id: String,
        reason: &'static str,
    },
}

/// One step a preinitialize operation took (SPEC §6.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreinitializeProgress {
    Started {
        operation_id: String,
        deployment_id: String,
        instance: u32,
    },
    Parking {
        operation_id: String,
        deployment_id: String,
        instance: u32,
    },
    Finished {
        operation_id: String,
        deployment_id: String,
        outcome: &'static str,
    },
}

/// What a caller observes of an accepted preinitialize.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreinitializeReceipt {
    pub operation_id: String,
    pub deployment_id: String,
    pub revision: i64,
    pub accepted_at_ms: i64,
    pub deadline_ms: i64,
    pub joined: bool,
}

// --- footprints --------------------------------------------------------------

/// The transition peak of `base` into `next`: every domain at its maximum and
/// every device claimed by either, exclusive if either is. The reservation
/// never shrinks while an effect is in flight (SPEC §7.3).
fn peak(base: &PhaseFootprint, next: &PhaseFootprint, at: ResourcePhase) -> PhaseFootprint {
    let mut out = base.clone();
    out.phase = at;
    for allocation in &next.allocations {
        match out
            .allocations
            .iter_mut()
            .find(|a| a.domain == allocation.domain)
        {
            Some(held) => {
                held.bytes = held.bytes.max(allocation.bytes);
                held.host_kv_bytes = held.host_kv_bytes.max(allocation.host_kv_bytes);
            }
            None => out.allocations.push(allocation.clone()),
        }
    }
    for device in &next.devices {
        match out.devices.iter_mut().find(|d| d.device == device.device) {
            Some(held) if device.sharing == Sharing::Exclusive => held.sharing = Sharing::Exclusive,
            Some(_) => {}
            None => out.devices.push(device.clone()),
        }
    }
    out
}

/// The four footprints a Ready launch's owner may hold (SPEC §7.3).
pub(super) struct Footprints {
    pub(super) ready: PhaseFootprint,
    parking: PhaseFootprint,
    pub(super) parked: PhaseFootprint,
    pub(super) wake: PhaseFootprint,
}

/// ADR 0014 amendment A13: the footprints of the launch `p` started, its
/// parked phase charged the residue measured for its revision. ADR 0033 §§6,
/// 7 (lifecycle design §4.1): every phase carries the launch's LMCache charge
/// while its server runs; a restart-park's parked phase is the server's
/// charge alone (with the stopped engine's KV it keeps mapped), and its wake
/// is a cold start beside that server. ADR 0033 amendment A13 (found live on
/// vLLM, 2026-10-23): the server keeps that KV after the wake's engine
/// registers, until that engine first stores KV, so once a restart-park
/// completed, the wake and the Ready charge carry it too, until a GPU reading
/// of the server shows it released (`lmcache::release_held_kv`). ADR 0033
/// amendment A15: and no phase charges the server less GPU memory than the
/// largest reading of it above its charge (`lmcache::observed_device`).
pub(super) fn charged_footprints(
    tx: &rusqlite::Connection,
    p: &Plan,
    e: &EffectiveDeployment,
) -> Result<Footprints, LifecycleError> {
    use super::lmcache::{charge_of, lay, park_mode, with_observed, Charged, ParkMode};
    let Some((charge, restart_park)) = charge_of(tx, &p.binding_id, Charged::Reported)? else {
        let measured = super::parked_charge::measured(tx, &p.deployment_id, p.revision, e)?;
        return Ok(footprints_with(e, &measured));
    };
    let observed = super::lmcache::observed_device(tx, &p.binding_id)?;
    let floor = |footprint, held| with_observed(e, footprint, &charge, held, observed);
    let ready = lay(
        e,
        &phase(&e.resources.ready, ResourcePhase::Ready),
        &charge,
        false,
        false,
    )?;
    let parking = floor(
        lay(
            e,
            &phase(&e.resources.parking, ResourcePhase::Parking),
            &charge,
            false,
            false,
        )?,
        false,
    )?;
    if restart_park && park_mode(tx, e, &p.binding_id)? == ParkMode::EngineStop {
        let parked = floor(
            lay(
                e,
                &phase(&e.resources.parked, ResourcePhase::Parked),
                &charge,
                true,
                true,
            )?,
            true,
        )?;
        let mut cold = super::startup::cold(tx, p, e)?;
        cold.phase = ResourcePhase::Wake;
        if !super::lmcache::kv_held(tx, &p.binding_id)? {
            let ready = floor(ready, false)?;
            let cold = floor(cold, false)?;
            return Ok(Footprints {
                parking: peak(&ready, &parking, ResourcePhase::Parking),
                wake: peak(&parked, &cold, ResourcePhase::Wake),
                ready,
                parked,
            });
        }
        // The wake's engine starts, and settles Ready, beside the KV the
        // server still holds: neither its startup peak nor its Ready charge
        // replaces that KV.
        let ready = floor(super::lmcache::with_held_kv(e, ready, &charge)?, true)?;
        let cold = floor(super::lmcache::with_held_kv(e, cold, &charge)?, true)?;
        return Ok(Footprints {
            parking: peak(&ready, &parking, ResourcePhase::Parking),
            wake: peak(
                &peak(&parked, &cold, ResourcePhase::Wake),
                &ready,
                ResourcePhase::Wake,
            ),
            ready,
            parked,
        });
    }
    let ready = floor(ready, false)?;
    let measured = super::parked_charge::measured(tx, &p.deployment_id, p.revision, e)?;
    let parked = floor(
        lay(
            e,
            &super::parked_charge::apply(
                &phase(&e.resources.parked, ResourcePhase::Parked),
                &phase(&e.resources.ready, ResourcePhase::Ready),
                &measured,
            ),
            &charge,
            false,
            true,
        )?,
        false,
    )?;
    let wake = floor(
        lay(
            e,
            &phase(&e.resources.wake, ResourcePhase::Wake),
            &charge,
            false,
            false,
        )?,
        false,
    )?;
    Ok(Footprints {
        parking: peak(&ready, &parking, ResourcePhase::Parking),
        wake: peak(&parked, &wake, ResourcePhase::Wake),
        ready,
        parked,
    })
}

fn footprints_with(
    e: &EffectiveDeployment,
    measured: &super::parked_charge::Measured,
) -> Footprints {
    let ready = phase(&e.resources.ready, ResourcePhase::Ready);
    let parked = super::parked_charge::apply(
        &phase(&e.resources.parked, ResourcePhase::Parked),
        &ready,
        measured,
    );
    Footprints {
        parking: peak(
            &ready,
            &phase(&e.resources.parking, ResourcePhase::Parking),
            ResourcePhase::Parking,
        ),
        wake: peak(
            &parked,
            &phase(&e.resources.wake, ResourcePhase::Wake),
            ResourcePhase::Wake,
        ),
        ready,
        parked,
    }
}

/// Footprints compared as the ledger stores them (sorted, versioned).
pub(super) fn same(a: &PhaseFootprint, b: &PhaseFootprint) -> bool {
    matches!(
        (resource_ledger::encode(a), resource_ledger::encode(b)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// ADR 0011, SPEC §7.3: whether a completed launch's owner holds one of the
/// footprints its residency transitions leave it with. A Ready launch holds
/// the Ready footprint; a parked one the Parked; one in a park or restore
/// (armed or uncertain) the transition peak.
pub(super) fn retained_footprint(
    tx: &rusqlite::Connection,
    p: &Plan,
    e: &EffectiveDeployment,
    held: Option<&PhaseFootprint>,
) -> Result<bool, LifecycleError> {
    let Some(held) = held else { return Ok(false) };
    let f = charged_footprints(tx, p, e)?;
    Ok(same(&f.ready, held)
        || same(&f.parking, held)
        || same(&f.parked, held)
        || same(&f.wake, held))
}

// --- small helpers -----------------------------------------------------------

pub(super) fn journal(
    tx: &Transaction<'_>,
    operation: &str,
    state: &str,
    evidence: &str,
) -> Result<(), LifecycleError> {
    tx.execute(
        "INSERT INTO journal_entries(id,host_id,operation_id,state,evidence) VALUES(?1,NULL,?2,?3,?4)",
        params![ulid::Ulid::new().to_string(), operation, state, evidence],
    )?;
    Ok(())
}

fn record(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    p: &ResidencyPlan,
    stage: Stage,
    epoch: Option<u64>,
) -> Result<(), LifecycleError> {
    use crate::events::{append_event, EventMetadata, EventOperationId};
    let id = |v: &str| {
        v.parse()
            .map(EventOperationId::generated)
            .map_err(|_| LifecycleError::CorruptStoredData)
    };
    append_event(
        tx,
        &EventMetadata::ResidencyRecorded {
            transition: p.kind.transition(stage),
            operation_id: id(&p.operation_id)?,
            deployment_id: id(&p.deployment_id)?,
            step_id: id(&p.step_id)?,
            session_epoch: s.epoch(),
            committed_epoch: epoch,
        },
    )
    .map(|_| ())
    .map_err(|error| match error {
        crate::events::EventWriteError::Sql(error) => LifecycleError::Sql(error),
        _ => LifecycleError::CorruptStoredData,
    })
}

/// A residency command's receipt scope: the deployment's (or one instance's)
/// action scope, qualified by the change so no other action's receipt under
/// the same key is ever read as one of these.
pub(super) fn residency_scope(deployment: &str, instance: Option<u32>, verb: &str) -> String {
    let base = match instance {
        None => super::cleanup::scope(deployment),
        Some(k) => instance_scope(deployment, k),
    };
    format!("{base}#{verb}")
}

fn request_hash(
    principal: &str,
    scope: &str,
    revision: i64,
    verb: &str,
    deadline: i64,
) -> Result<String, LifecycleError> {
    Ok(format!(
        "{:x}",
        Sha256::digest(encode(&(1, principal, scope, revision, verb, deadline))?.as_bytes())
    ))
}

/// An exact earlier receipt under `(principal, scope, key)`, or `None`.
fn lookup<T: serde::de::DeserializeOwned>(
    tx: &Transaction<'_>,
    principal: &str,
    scope: &str,
    key: &str,
    hash: &str,
) -> Result<Option<T>, LifecycleError> {
    let prior: Option<(String, String)> = tx
        .query_row(
            "SELECT request_hash,response_json FROM command_receipts WHERE principal_id=?1 AND command_scope=?2 AND idempotency_key=?3",
            params![principal, scope, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match prior {
        None => Ok(None),
        Some((old, _)) if old != hash => Err(LifecycleError::IdempotencyConflict),
        Some((_, raw)) => decode(&raw).map(Some),
    }
}

fn store_receipt(
    tx: &Transaction<'_>,
    principal: &str,
    scope: &str,
    key: &str,
    hash: &str,
    operation: &str,
    response: &impl Serialize,
) -> Result<(), LifecycleError> {
    tx.execute(
        "INSERT INTO command_receipts(principal_id,command_scope,idempotency_key,request_hash,operation_id,response_json) VALUES(?1,?2,?3,?4,?5,?6)",
        params![principal, scope, key, hash, operation, encode(response)?],
    )?;
    crate::desktop_grants::record_operation_actor(tx, principal, operation)?;
    Ok(())
}

/// Whether the instance's binding is on an enrolled remote host, whose ingress
/// gate a sent park closes (W4) and only a fresh probe reopens.
fn remote(tx: &Transaction<'_>, binding: &str) -> Result<bool, LifecycleError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM remote_binding_ingress WHERE binding_id=?1)",
        [binding],
        |r| r.get(0),
    )?)
}

/// The completed launch an instance runs, with its associated group.
pub(super) fn launch(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
) -> Result<(Plan, EffectiveDeployment, Vec<ProcessIdentity>), LifecycleError> {
    let id: String = tx
        .query_row(
            "SELECT s.id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
               JOIN runtime_bindings b ON b.id=s.binding_id
              WHERE s.deployment_id=?1 AND b.instance_index=?2 AND o.kind='initialize'
                AND s.state='completed' AND b.state='live'",
            params![deployment, instance],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(LifecycleError::Conflict)?;
    let (p, e, state) = load(tx, &id)?;
    if state != "completed" {
        return Err(LifecycleError::Conflict);
    }
    let association = association(tx, &p)?.ok_or(LifecycleError::CorruptStoredData)?;
    let identities = members(association.held())?;
    Ok((p, e, identities))
}

/// SPEC §6.2, ADR 0010, ADR 0012: whether this revision parks at all. A
/// restart-only deployment never parks (a park is refused, never a stop in
/// disguise), and a host that opted out of deep parking refuses it too.
pub(crate) fn parks(e: &EffectiveDeployment) -> bool {
    e.residency != Residency::RestartOnly && e.profile.security.deep_park.is_enabled()
}

/// A park step that completed: the instance it parked, under which generation
/// and binding.
pub(super) struct CompletedPark {
    pub(super) deployment_id: String,
    pub(super) instance: u32,
    pub(super) generation: i64,
    pub(super) binding_id: String,
}

/// ADR 0014 amendment A13: the park `id` names, once it completed. `None`
/// for a restore, or a park still in flight or that did not complete.
pub(super) fn completed_park(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<CompletedPark>, LifecycleError> {
    let (p, state) = match read(tx, id) {
        Ok(read) => read,
        Err(LifecycleError::Unsupported) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(
        (p.kind == ResidencyKind::Park && state == "completed").then_some(CompletedPark {
            deployment_id: p.deployment_id,
            instance: p.instance_index,
            generation: p.generation,
            binding_id: p.binding_id,
        }),
    )
}

/// The instance's stored observed state and whether it may take new work.
fn instance_state(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
) -> Result<Option<(String, String, bool, bool)>, LifecycleError> {
    Ok(tx
        .query_row(
            "SELECT i.observed_state,i.state,i.operator_stopped=1,
                    (i.desired_state='ready' AND i.admission_enabled=1 AND d.suspended=0)
               FROM deployment_instances i JOIN deployments d ON d.id=i.deployment_id
              WHERE i.deployment_id=?1 AND i.instance_index=?2",
            params![deployment, instance],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
}

/// Any lifecycle run of the instance still open, with its operation kind.
pub(super) fn open_run(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
) -> Result<Option<(String, String)>, LifecycleError> {
    Ok(tx
        .query_row(
            "SELECT r.operation_id,o.kind FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id
              WHERE r.deployment_id=?1 AND r.instance_index=?2 AND r.state IN ('queued','running','uncertain')
              ORDER BY o.accepted_at,o.id LIMIT 1",
            params![deployment, instance],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn step_of(tx: &Transaction<'_>, operation: &str) -> Result<String, LifecycleError> {
    tx.query_row(
        "SELECT id FROM lifecycle_steps WHERE operation_id=?1",
        [operation],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(LifecycleError::CorruptStoredData)
}

// --- loading and validation --------------------------------------------------

/// A residency step with its plan and durable state, validated against its
/// run and operation. History only: authority needs `current_residency` too.
fn read(tx: &Transaction<'_>, id: &str) -> Result<(ResidencyPlan, String), LifecycleError> {
    let row: Option<(String, String, String, String, String)> = tx
        .query_row(
            "SELECT s.step_json,s.state,o.kind,r.state,o.state FROM lifecycle_steps s
               JOIN operations o ON o.id=s.operation_id JOIN lifecycle_runs r ON r.operation_id=s.operation_id
              WHERE s.id=?1 AND o.kind IN ('park','restore')",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let (raw, state, kind, run, operation) = row.ok_or(LifecycleError::Unsupported)?;
    let p: ResidencyPlan = decode(&raw)?;
    if p.version != 1
        || p.step_id != id
        || p.kind.operation_kind() != kind
        || p.accepted_at_ms < 0
        || p.deadline_ms <= p.accepted_at_ms
        || p.revision < 1
        || p.generation < 1
    {
        return Err(LifecycleError::CorruptStoredData);
    }
    for value in [
        &p.operation_id,
        &p.step_id,
        &p.deployment_id,
        &p.binding_id,
        &p.incarnation,
        &p.session_id,
        &p.source_step_id,
    ] {
        if ulid::Ulid::from_string(value).is_err() {
            return Err(LifecycleError::CorruptStoredData);
        }
    }
    let consistent = match state.as_str() {
        "planned" => run == "queued" && operation == "pending" && p.execution.is_none(),
        "armed" => run == "running" && operation == "running" && p.execution.is_some(),
        "uncertain" => run == "uncertain" && operation == "running" && p.execution.is_some(),
        "completed" => run == "succeeded" && operation == "succeeded" && p.execution.is_some(),
        "cancelled" => run == "failed" && operation == "failed",
        _ => false,
    };
    if !consistent {
        return Err(LifecycleError::CorruptStoredData);
    }
    Ok((p, state))
}

/// The plan is this session's current work on the instance it names: the
/// fence still names the instance, the claim is the plan's, and the source
/// launch is the one retained.
fn current_residency(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    p: &ResidencyPlan,
) -> Result<(Plan, EffectiveDeployment, Vec<ProcessIdentity>), LifecycleError> {
    check_session(tx, s)?;
    if p.session_id != s.id() {
        return Err(LifecycleError::Stale);
    }
    if crate::instances::fence_instance(tx, &p.fence())? != p.instance_index {
        return Err(LifecycleError::Stale);
    }
    let claimed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lifecycle_claims WHERE deployment_id=?1 AND instance_index=?2 AND operation_id=?3 AND revision=?4 AND generation=?5)",
        params![p.deployment_id, p.instance_index, p.operation_id, p.revision, p.generation],
        |r| r.get(0),
    )?;
    if !claimed {
        return Err(LifecycleError::Stale);
    }
    let (source, e, identities) = launch(tx, &p.deployment_id, p.instance_index)?;
    if source.step_id != p.source_step_id
        || source.binding_id != p.binding_id
        || source.incarnation != p.incarnation
        || source.fence() != p.fence()
    {
        return Err(LifecycleError::Conflict);
    }
    Ok((source, e, identities))
}

// --- acceptance --------------------------------------------------------------

/// Accept one instance's park or restore, or join the one of that kind already
/// open. Nothing is sent; the worker arms it.
/// `handed_gate`: the caller closed this instance's open gate for a reason it
/// now hands to the park (a switch releasing its drained victim), so the park
/// owns that closure as if it had closed the open gate itself.
#[allow(clippy::too_many_arguments)]
fn accept_instance(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    kind: ResidencyKind,
    deployment: &str,
    instance: u32,
    principal: &str,
    now: i64,
    deadline: i64,
    handed_gate: bool,
) -> Result<ResidencyReceipt, LifecycleError> {
    // T15: a second request for the same change joins the open one.
    if let Some((operation, open_kind)) = open_run(tx, deployment, instance)? {
        if open_kind == kind.operation_kind() {
            let (p, _) = read(tx, &step_of(tx, &operation)?)?;
            return Ok(ResidencyReceipt::of(&p, true));
        }
        return Err(LifecycleError::Conflict);
    }
    let (source, e, _) = launch(tx, deployment, instance)?;
    current(tx, s, &source, true)?;
    let parkable = if group::is_group_at(tx, deployment, instance, source.generation)? {
        // ADR 0028 §12: a group parks only where every member host's own
        // resolution parks.
        group::group_parks(&group::members(
            tx,
            deployment,
            source.revision,
            instance,
            source.generation,
        )?)
    } else {
        // ADR 0033 §7: a restart_only launch whose LMCache server runs parks
        // by stopping its engine and keeping the server.
        super::lmcache::park_mode(tx, &e, &source.binding_id)? != super::lmcache::ParkMode::None
    };
    if kind == ResidencyKind::Park && !parkable {
        // SPEC §6.3: fail clearly if explicit parking is unsupported.
        return Err(LifecycleError::Unsupported);
    }
    // ADR 0033 amendment A15: a server still holding the KV of the engine
    // an earlier restart-park stopped is never parked on again (each park
    // would leave it one more KV); its callers stop the instance instead
    // (`held_kv_stop`).
    if kind == ResidencyKind::Park && held_kv_unreleased(tx, &e, &source.binding_id)? {
        return Err(LifecycleError::Conflict);
    }
    let (observed, lifecycle, _, admitting) =
        instance_state(tx, deployment, instance)?.ok_or(LifecycleError::NotFound)?;
    let expected = match kind {
        ResidencyKind::Park => "ready",
        ResidencyKind::Restore => "parked",
    };
    if observed != expected || lifecycle != "active" || !admitting {
        return Err(LifecycleError::Conflict);
    }
    if deadline <= now
        || now < source.accepted_at_ms
        || deadline
            .checked_sub(now)
            .is_none_or(|window| window > e.request_deadline_ms)
    {
        return Err(LifecycleError::Invalid);
    }
    let claimed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lifecycle_claims WHERE deployment_id=?1 AND instance_index=?2)",
        params![deployment, instance],
        |r| r.get(0),
    )?;
    if claimed {
        return Err(LifecycleError::Conflict);
    }
    let p = ResidencyPlan {
        version: 1,
        kind,
        operation_id: ulid::Ulid::new().to_string(),
        step_id: ulid::Ulid::new().to_string(),
        deployment_id: deployment.into(),
        revision: source.revision,
        generation: source.generation,
        instance_index: instance,
        session_id: s.id().into(),
        binding_id: source.binding_id.clone(),
        incarnation: source.incarnation.clone(),
        source_step_id: source.step_id.clone(),
        principal: principal.into(),
        accepted_at_ms: now,
        deadline_ms: deadline,
        execution: None,
        reopens_dispatch: kind == ResidencyKind::Park
            && (handed_gate || dispatch_open(tx, deployment, instance)?),
    };
    let run_plan = serde_json::json!({
        "version": 1,
        "steps": [{"deployment_id": deployment, "action": if kind == ResidencyKind::Park { "park" } else { "activate" }}],
        "cleanup_target": null,
        "handoffs": [],
    })
    .to_string();
    tx.execute(
        "INSERT INTO operations(id,deployment_id,kind,state) VALUES(?1,?2,?3,'pending')",
        params![p.operation_id, deployment, kind.operation_kind()],
    )?;
    tx.execute(
        "INSERT INTO lifecycle_runs(operation_id,deployment_id,revision,generation,session_id,action,state,deadline_ms,plan_json,instance_index) VALUES(?1,?2,?3,?4,?5,?6,'queued',?7,?8,?9)",
        params![p.operation_id, deployment, p.revision, p.generation, s.id(), kind.run_action(), deadline, run_plan, instance],
    )?;
    tx.execute(
        "INSERT INTO lifecycle_claims(deployment_id,operation_id,revision,generation,instance_index) VALUES(?1,?2,?3,?4,?5)",
        params![deployment, p.operation_id, p.revision, p.generation, instance],
    )?;
    tx.execute(
        "INSERT INTO lifecycle_steps(id,operation_id,ordinal,deployment_id,binding_id,session_id,state,step_json) VALUES(?1,?2,0,?3,?4,?5,'planned',?6)",
        params![p.step_id, p.operation_id, deployment, p.binding_id, s.id(), encode(&p)?],
    )?;
    if kind == ResidencyKind::Park {
        // SPEC §10 steps 1–2: admission to the engine closes before the drain;
        // the instance stays eligible for on-demand activation.
        tx.execute(
            "UPDATE deployment_instances SET dispatch_enabled=0 WHERE deployment_id=?1 AND instance_index=?2",
            params![deployment, instance],
        )?;
    }
    journal(
        tx,
        &p.operation_id,
        &format!("{}_accepted", kind.operation_kind()),
        &format!(
            "deployment {deployment}: instance {instance} {} accepted by {principal}; nothing is sent before it arms",
            kind.verb()
        ),
    )?;
    record(tx, s, &p, Stage::Accepted, None)?;
    Ok(ResidencyReceipt::of(&p, false))
}

/// The current revision's effective configuration, for command-level refusals.
fn declared(tx: &Transaction<'_>, deployment: &str) -> Result<EffectiveDeployment, LifecycleError> {
    let raw: String = tx
        .query_row(
            "SELECT e.effective_json FROM effective_revisions e JOIN deployments d ON d.id=e.deployment_id AND d.revision=e.revision WHERE d.id=?1",
            [deployment],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(LifecycleError::NotFound)?;
    decode_effective_snapshot(&raw).map_err(|_| LifecycleError::CorruptStoredData)
}

/// ADR 0014 amendment A19: `park deployment` on a Ready instance whose
/// parked charge grew past its host's `parked_growth_limit` since its first
/// park stops it instead (an ordinary stop, so it stays eligible for
/// on-demand activation and its next activation starts a fresh engine), as a
/// restart_only group parks by a stop (ADR 0028 §12). The stop releases
/// nothing before its own cleanup evidence. The park command's receipt names
/// the stop too, so an exact retry replays it; the stop's own validation
/// admits exactly that receipt beside its own (found live 2026-10-09: without
/// that, every read of the stop failed as corrupt and it never ran). `None`
/// when the instance parks: it is within the bound, has work open (a park in
/// flight is joined), or runs no completed launch.
#[allow(clippy::too_many_arguments)]
fn growth_stop(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    principal: &str,
    deployment: &str,
    instance: u32,
    key: &str,
    now: i64,
    deadline: i64,
) -> Result<Option<ResidencyReceipt>, LifecycleError> {
    if open_run(tx, deployment, instance)?.is_some() {
        return Ok(None);
    }
    let Ok((source, e, _)) = launch(tx, deployment, instance) else {
        return Ok(None);
    };
    let Some(growth) = super::parked_charge::outgrown(tx, &source, &e)? else {
        return Ok(None);
    };
    let stop = crate::Store::accept_instance_stop_in_transaction(
        tx,
        s,
        principal,
        &source.fence(),
        key,
        now,
        now.saturating_add(e.request_deadline_ms).max(deadline),
        &StopCommand {
            scope: Some(instance_scope(deployment, instance)),
            revision: Some(source.revision),
        },
    )?;
    journal(
        tx,
        &stop.operation_id,
        "park_growth_stop",
        &format!(
            "deployment {deployment}: instance {instance} parked_growth: {}, so this park stops it instead and its next activation starts a fresh engine; an ordinary stop leaves it eligible for on-demand activation",
            growth.reason()
        ),
    )?;
    super::parked_charge::mark_stopped(tx, &source, &stop.operation_id)?;
    Ok(Some(ResidencyReceipt {
        operation_id: stop.operation_id,
        step_id: stop.step_id,
        deployment_id: deployment.into(),
        instance,
        kind: ResidencyKind::Park,
        revision: stop.revision,
        generation: stop.generation,
        accepted_at_ms: stop.accepted_at_ms,
        deadline_ms: stop.deadline_ms,
        joined: false,
    }))
}

/// ADR 0033 amendment A15: whether the launch `binding_id` resolved as `e`
/// restart-parks and its server still holds the KV of the engine an earlier
/// restart-park stopped (no GPU reading of the server has shown it released
/// since: `lmcache::release_held_kv`).
fn held_kv_unreleased(
    tx: &rusqlite::Connection,
    e: &EffectiveDeployment,
    binding_id: &str,
) -> Result<bool, LifecycleError> {
    Ok(
        super::lmcache::park_mode(tx, e, binding_id)? == super::lmcache::ParkMode::EngineStop
            && super::lmcache::kv_held(tx, binding_id)?,
    )
}

/// ADR 0033 amendment A15: journal why a park of a restart-parked server's
/// instance became the stop `operation` of the instance and its server.
fn journal_held_kv_stop(
    tx: &Transaction<'_>,
    operation: &str,
    deployment: &str,
    instance: u32,
) -> Result<(), LifecycleError> {
    journal(
        tx,
        operation,
        "lmcache_server_stopped",
        &format!(
            "held_kv_unreleased: deployment {deployment}: instance {instance}'s LMCache server still \
             holds the KV of the engine an earlier park stopped (no reading of the server has shown \
             it released since the wake), and parking again would leave it one more, so the \
             instance stops with its server instead; its next activation starts a new engine and \
             a new server"
        ),
    )
}

/// ADR 0033 amendment A15 (found live on SGLang 0.5.22 with LMCache 0.5.6,
/// 2026-10-23: with no new KV stored between wakes, the server kept the KV
/// of every engine a restart-park stopped, 53,624 MiB of GPU memory after
/// nine cycles, and the tenth wake was refused for memory): `park
/// deployment` on a Ready instance whose server still holds the KV of the
/// engine an earlier restart-park stopped stops the instance and its server
/// instead (an ordinary stop, which releases nothing before its own cleanup
/// evidence names both exits, and leaves it eligible for on-demand
/// activation as a new start), as [`growth_stop`] does. The server so holds
/// at most one stopped engine's KV. `None` when the instance parks: its KV
/// was released, it has work open (a park in flight is joined), it is not
/// Ready, or it does not restart-park.
#[allow(clippy::too_many_arguments)]
fn held_kv_stop(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    principal: &str,
    deployment: &str,
    instance: u32,
    key: &str,
    now: i64,
    deadline: i64,
) -> Result<Option<ResidencyReceipt>, LifecycleError> {
    if open_run(tx, deployment, instance)?.is_some() {
        return Ok(None);
    }
    let Ok((source, e, _)) = launch(tx, deployment, instance) else {
        return Ok(None);
    };
    let ready = instance_state(tx, deployment, instance)?
        .is_some_and(|(observed, lifecycle, _, _)| observed == "ready" && lifecycle == "active");
    if !ready || !held_kv_unreleased(tx, &e, &source.binding_id)? {
        return Ok(None);
    }
    let stop = crate::Store::accept_instance_stop_in_transaction(
        tx,
        s,
        principal,
        &source.fence(),
        key,
        now,
        now.saturating_add(e.request_deadline_ms).max(deadline),
        &StopCommand {
            scope: Some(instance_scope(deployment, instance)),
            revision: Some(source.revision),
        },
    )?;
    journal_held_kv_stop(tx, &stop.operation_id, deployment, instance)?;
    Ok(Some(ResidencyReceipt {
        operation_id: stop.operation_id,
        step_id: stop.step_id,
        deployment_id: deployment.into(),
        instance,
        kind: ResidencyKind::Park,
        revision: stop.revision,
        generation: stop.generation,
        accepted_at_ms: stop.accepted_at_ms,
        deadline_ms: stop.deadline_ms,
        joined: false,
    }))
}

impl crate::Store {
    /// SPEC §6.3 `park deployment`: drain and park every READY instance at the
    /// declared tier, leaving the deployment eligible for on-demand
    /// activation. Refused (`Unsupported`) for a restart-only deployment or a
    /// host that opted out of deep parking. The first instance's park is
    /// answered under the deployment's scope; each sibling is its own
    /// operation under its instance's scope with the same key, accepted in the
    /// same transaction, so a retry replays them all.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_park_command(
        &self,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        expected_revision: i64,
        key: &str,
        now: i64,
        deadline: i64,
    ) -> Result<ResidencyReceipt, LifecycleError> {
        super::receipt::check_request(principal, deployment, expected_revision, key, deadline)?;
        if now < 0 {
            return Err(LifecycleError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let scope = residency_scope(deployment, None, "park");
        let hash = request_hash(principal, &scope, expected_revision, "park", deadline)?;
        if let Some(receipt) = lookup(&tx, principal, &scope, key, &hash)? {
            return Ok(receipt);
        }
        super::receipt::command_revision(&tx, deployment, expected_revision)?;
        super::check_managed_command_target(&tx, deployment)?;
        let e = declared(&tx, deployment)?;
        // ADR 0033 §7: a restart_only single launch whose LMCache server runs
        // parks by stopping its engine; one without a server refuses.
        let restart_park = !parks(&e) && e.residency == Residency::RestartOnly;
        if !parks(&e) {
            // ADR 0028 §12 (R34): park follows the effective residency, not
            // the engine. A restart_only group parks by a group stop and
            // wakes by a group relaunch; any other restart_only deployment
            // refuses the park.
            if e.residency == Residency::RestartOnly
                && super::worker::group_shape(&tx, deployment, expected_revision)?.is_some()
            {
                // The stop is the group's cleanup, bounded like any stop the
                // store accepts on its own (the request window), not by the
                // park's. Its own command receipt (instance scope, this key)
                // is the only one its operation has: a retry replays it there.
                let receipt = group::stop_restart_only(
                    &tx,
                    s,
                    principal,
                    deployment,
                    key,
                    now,
                    now.saturating_add(e.request_deadline_ms).max(deadline),
                )?;
                tx.commit()?;
                return Ok(receipt);
            }
            if !restart_park {
                return Err(LifecycleError::Unsupported);
            }
        }
        let targets: Vec<u32> = tx
            .prepare(
                "SELECT i.instance_index FROM deployment_instances i WHERE i.deployment_id=?1 AND i.state='active'
                   AND (i.observed_state='ready' OR EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id
                        WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND o.kind='park'
                          AND r.state IN ('queued','running','uncertain')))
                 ORDER BY i.instance_index",
            )?
            .query_map([deployment], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut first: Option<ResidencyReceipt> = None;
        let mut unsupported = false;
        for instance in targets {
            // ADR 0014 amendment A19: an instance whose parked charge grew
            // past its host's bound is stopped instead, under this command.
            // A restart-park keeps no parked residue to outgrow; ADR 0033
            // amendment A15: one whose server still holds an earlier
            // stopped engine's KV is stopped instead, with its server.
            let stopped = if restart_park {
                held_kv_stop(&tx, s, principal, deployment, instance, key, now, deadline)?
            } else {
                growth_stop(&tx, s, principal, deployment, instance, key, now, deadline)?
            };
            let accepted = match stopped {
                Some(receipt) => Ok(receipt),
                None => accept_instance(
                    &tx,
                    s,
                    ResidencyKind::Park,
                    deployment,
                    instance,
                    principal,
                    now,
                    deadline,
                    false,
                ),
            };
            match accepted {
                Ok(receipt) => {
                    if first.is_some() {
                        let scope = residency_scope(deployment, Some(instance), "park");
                        let hash =
                            request_hash(principal, &scope, expected_revision, "park", deadline)?;
                        if lookup::<ResidencyReceipt>(&tx, principal, &scope, key, &hash)?.is_none()
                        {
                            store_receipt(
                                &tx,
                                principal,
                                &scope,
                                key,
                                &hash,
                                &receipt.operation_id,
                                &receipt,
                            )?;
                        }
                    }
                    first.get_or_insert(receipt);
                }
                // An instance whose own launch is busy (a start, a stop) is
                // not READY for this command; its siblings still park.
                Err(LifecycleError::Conflict | LifecycleError::Stale) => {}
                // ADR 0033 §7: a restart_only instance without a running
                // LMCache server does not park; its siblings still may.
                Err(LifecycleError::Unsupported) if restart_park => unsupported = true,
                Err(error) => return Err(error),
            }
        }
        // SPEC §6.3: a deployment with no READY instance has nothing to park;
        // one whose instances cannot park refuses the park clearly.
        let receipt = first.ok_or(if unsupported {
            LifecycleError::Unsupported
        } else {
            LifecycleError::Conflict
        })?;
        store_receipt(
            &tx,
            principal,
            &scope,
            key,
            &hash,
            &receipt.operation_id,
            &receipt,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// SPEC §6.5: park one READY instance (idle policy, preinitialize). Under
    /// the instance's own scope; an exact retry replays the receipt.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_instance_park(
        &self,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        instance: u32,
        key: &str,
        now: i64,
        deadline: i64,
    ) -> Result<ResidencyReceipt, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let receipt = Self::instance_park_in_transaction(
            &tx, s, principal, deployment, instance, key, now, deadline, false,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn instance_park_in_transaction(
        tx: &Transaction<'_>,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        instance: u32,
        key: &str,
        now: i64,
        deadline: i64,
        handed_gate: bool,
    ) -> Result<ResidencyReceipt, LifecycleError> {
        let revision: i64 = tx
            .query_row(
                "SELECT revision FROM deployments WHERE id=?1",
                [deployment],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(LifecycleError::NotFound)?;
        super::receipt::check_request(principal, deployment, revision, key, deadline)?;
        let scope = residency_scope(deployment, Some(instance), "park");
        let hash = request_hash(principal, &scope, revision, "park", deadline)?;
        if let Some(receipt) = lookup(tx, principal, &scope, key, &hash)? {
            return Ok(receipt);
        }
        let receipt = accept_instance(
            tx,
            s,
            ResidencyKind::Park,
            deployment,
            instance,
            principal,
            now,
            deadline,
            handed_gate,
        )?;
        store_receipt(
            tx,
            principal,
            &scope,
            key,
            &hash,
            &receipt.operation_id,
            &receipt,
        )?;
        Ok(receipt)
    }

    /// SPEC §6.4: the exact receipt an earlier wake under `key` recorded, read
    /// only, so a caller can tell a retry from a new command before it changes
    /// anything. `Err(IdempotencyConflict)` when the key answered another
    /// request. Grants nothing and accepts nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn restore_command_receipt(
        &self,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        scope: WakeScope,
        expected_revision: i64,
        key: &str,
        deadline: i64,
    ) -> Result<Option<ResidencyReceipt>, LifecycleError> {
        super::receipt::check_request(principal, deployment, expected_revision, key, deadline)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        check_session(&tx, s)?;
        let receipt_scope = residency_scope(
            deployment,
            match scope {
                WakeScope::Instance(k) => Some(k),
                _ => None,
            },
            "wake",
        );
        let hash = request_hash(
            principal,
            &receipt_scope,
            expected_revision,
            "wake",
            deadline,
        )?;
        lookup(&tx, principal, &receipt_scope, key, &hash)
    }

    /// SPEC §6.3 `start deployment` and on-demand activation of a parked
    /// deployment: restore parked instances in place, on the host each parked
    /// on (ADR 0013 §4). `None` when the scope names no parked instance, so
    /// the caller starts cold instead; nothing is recorded then.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_restore_command(
        &self,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        scope: WakeScope,
        expected_revision: i64,
        key: &str,
        now: i64,
        deadline: i64,
    ) -> Result<Option<ResidencyReceipt>, LifecycleError> {
        super::receipt::check_request(principal, deployment, expected_revision, key, deadline)?;
        if now < 0 {
            return Err(LifecycleError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let receipt_scope = residency_scope(
            deployment,
            match scope {
                WakeScope::Instance(k) => Some(k),
                _ => None,
            },
            "wake",
        );
        let hash = request_hash(
            principal,
            &receipt_scope,
            expected_revision,
            "wake",
            deadline,
        )?;
        if let Some(receipt) = lookup(&tx, principal, &receipt_scope, key, &hash)? {
            return Ok(Some(receipt));
        }
        super::receipt::command_revision(&tx, deployment, expected_revision)?;
        super::check_managed_command_target(&tx, deployment)?;
        // (instance, restoring now, parked, operator stopped)
        let rows: Vec<(u32, bool, bool, bool)> = tx
            .prepare(
                "SELECT i.instance_index,
                        EXISTS(SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id
                                WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND o.kind='restore'
                                  AND r.state IN ('queued','running','uncertain')),
                        i.observed_state='parked', i.operator_stopped=1
                   FROM deployment_instances i WHERE i.deployment_id=?1 AND i.state='active'
                  ORDER BY i.instance_index",
            )?
            .query_map([deployment], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        let targets: Vec<u32> = match scope {
            // Q5, T15: a restore in flight is joined; otherwise the lowest
            // parked instance the operator did not stop is woken.
            WakeScope::OnDemand => rows
                .iter()
                .find(|r| r.1)
                .or_else(|| rows.iter().find(|r| r.2 && !r.3))
                .map(|r| vec![r.0])
                .unwrap_or_default(),
            WakeScope::All => rows.iter().filter(|r| r.1 || r.2).map(|r| r.0).collect(),
            WakeScope::Instance(k) => rows
                .iter()
                .filter(|r| r.0 == k && (r.1 || r.2))
                .map(|r| r.0)
                .collect(),
        };
        if !targets.is_empty() {
            Self::check_engine_support(&tx, deployment, expected_revision)?;
        }
        let mut first: Option<ResidencyReceipt> = None;
        for instance in targets {
            match accept_instance(
                &tx,
                s,
                ResidencyKind::Restore,
                deployment,
                instance,
                principal,
                now,
                deadline,
                false,
            ) {
                Ok(receipt) => {
                    first.get_or_insert(receipt);
                }
                Err(LifecycleError::Conflict | LifecycleError::Stale)
                    if scope == WakeScope::All => {}
                Err(error) => return Err(error),
            }
        }
        let Some(receipt) = first else {
            return Ok(None);
        };
        store_receipt(
            &tx,
            principal,
            &receipt_scope,
            key,
            &hash,
            &receipt.operation_id,
            &receipt,
        )?;
        tx.commit()?;
        Ok(Some(receipt))
    }

    /// This session's planned parks and restores in acceptance order, after
    /// closing every one whose deadline passed before it armed (no effect was
    /// sent, so nothing is retained for it).
    pub fn next_residency_work(
        &self,
        s: &CoordinatorSession,
        now: i64,
    ) -> Result<Vec<ResidencyWork>, LifecycleError> {
        // The worker asks on every pass: stay a plain read unless there is
        // planned residency work at all.
        let any: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind IN ('park','restore') AND s.state='planned' AND s.session_id=?1)",
            [s.id()],
            |r| r.get(0),
        )?;
        if !any {
            return Ok(Vec::new());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let expired: Vec<String> = tx
            .prepare(
                "SELECT s.id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id JOIN lifecycle_runs r ON r.operation_id=s.operation_id
                  WHERE o.kind IN ('park','restore') AND s.state='planned' AND s.session_id=?1 AND r.deadline_ms<=?2",
            )?
            .query_map(params![s.id(), now], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in expired {
            let (p, _) = read(&tx, &id)?;
            cancel(
                &tx,
                s,
                &p,
                "deadline",
                "the deadline passed before it armed; nothing was sent",
            )?;
        }
        let planned: Vec<String> = tx
            .prepare(
                "SELECT s.id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
                  WHERE o.kind IN ('park','restore') AND s.state='planned' AND s.session_id=?1
                  ORDER BY o.accepted_at,o.id LIMIT 16",
            )?
            .query_map([s.id()], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut work = Vec::new();
        for id in planned {
            let (p, _) = read(&tx, &id)?;
            let Ok((_, e, _)) = current_residency(&tx, s, &p) else {
                continue;
            };
            let policy = policy(&tx, &e)?;
            work.push(ResidencyWork {
                step_id: p.step_id.clone(),
                operation_id: p.operation_id.clone(),
                deployment_id: p.deployment_id.clone(),
                instance: p.instance_index,
                kind: p.kind,
                binding_id: p.binding_id.clone(),
                incarnation: p.incarnation.clone(),
                host: e.host.name.clone(),
                deadline_ms: p.deadline_ms,
                limits: limits(&policy),
                observation_ttl_ms: policy.controls.observation_ttl_ms,
                max_parked: policy.controls.max_parked as usize,
                group: group::is_group(&tx, &p)?,
            });
        }
        tx.commit()?;
        Ok(work)
    }

    /// Arm one planned park or restore against fresh host observations.
    /// Only `ResidencyArm::New` permits a send, exactly once.
    pub fn arm_residency(
        &self,
        s: &CoordinatorSession,
        id: &str,
        context: AdmissionContext<'_>,
    ) -> Result<ResidencyArm, LifecycleError> {
        self.arm_residency_with_residents(s, id, context, &[])
    }

    /// As [`Self::arm_residency`], crediting Ready engines on the host with
    /// the memory `residents` (sampled beside the observations) attributes to
    /// their own processes (ADR 0007).
    pub fn arm_residency_with_residents(
        &self,
        s: &CoordinatorSession,
        id: &str,
        context: AdmissionContext<'_>,
        residents: &[keystone_domain::resources::ProcessResident],
    ) -> Result<ResidencyArm, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let outcome = arm(&tx, s, id, context, residents)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Commit a park's or restore's completed evidence: the launch's exact
    /// group, observed fresh within the step, with exactly the step's facts.
    pub fn complete_residency(
        &self,
        s: &CoordinatorSession,
        id: &str,
        observation: &EffectObservation,
        now: i64,
    ) -> Result<(), LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        complete(&tx, s, id, observation, None, now)?;
        tx.commit()?;
        Ok(())
    }

    /// SPEC §13 (W4): the engine or host refused the armed step before any
    /// effect. The operation fails with `code`, the grant's peak is returned
    /// to the footprint the launch held, and the launch keeps its state. A
    /// refused park of an embedded launch reopens its dispatch at once; a
    /// remote host's gate stays closed until a fresh probe reopens it.
    pub fn refuse_residency(
        &self,
        s: &CoordinatorSession,
        id: &str,
        reason: &str,
    ) -> Result<(), LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        refuse(&tx, s, id, reason)?;
        tx.commit()?;
        Ok(())
    }

    /// SPEC §13.2, T20: the armed step's outcome is unknown. Everything is
    /// retained (peak reservation, claim, closed dispatch) and the step is
    /// never re-armed; a stop resolves it on gone evidence. A wake owes that
    /// stop at once (a single launch's from `wake_stops_due`, found live
    /// 2026-10-15; a group's from `group_residency_stops_due`); an uncertain
    /// single launch's park waits for an operator stop.
    pub fn mark_residency_uncertain(
        &self,
        s: &CoordinatorSession,
        id: &str,
        reason: &str,
    ) -> Result<bool, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let (p, state) = read(&tx, id)?;
        if state == "uncertain" {
            return Ok(false);
        }
        if state != "armed" || p.session_id != s.id() {
            return Err(LifecycleError::Conflict);
        }
        one(tx.execute(
            "UPDATE lifecycle_steps SET state='uncertain' WHERE id=?1 AND state='armed'",
            [id],
        )?)?;
        one(tx.execute(
            "UPDATE lifecycle_runs SET state='uncertain' WHERE operation_id=?1 AND state='running'",
            [&p.operation_id],
        )?)?;
        tx.execute(
            "UPDATE deployment_instances SET dispatch_enabled=0 WHERE deployment_id=?1 AND instance_index=?2",
            params![p.deployment_id, p.instance_index],
        )?;
        // ADR 0028 §11, §12 (R42): a group park or wake that did not settle
        // may have left the group half-parked, and its group stop may not be
        // accepted at once. The reason is recorded, so no switch or re-proof
        // reopens the gate before that stop proves every member gone. It is
        // the engine-exit reason: a rank no longer serves as part of the
        // group, as after its exit (the closure set is closed, schema v28).
        if group::is_group(&tx, &p)? {
            crate::switch_state::record_closure(
                &tx,
                &p.deployment_id,
                p.instance_index,
                p.generation,
                crate::switch_state::ClosureReason::EngineExit,
            )?;
        }
        journal(
            &tx,
            &p.operation_id,
            &format!("{}_uncertain", p.kind.operation_kind()),
            &format!(
                "deployment {}: instance {} {} outcome unknown ({}); its reservation, claim and closed gate are retained until a stop proves the group gone",
                p.deployment_id,
                p.instance_index,
                p.kind.verb(),
                redact_reason(reason)
            ),
        )?;
        record(&tx, s, &p, Stage::Uncertain, None)?;
        tx.commit()?;
        Ok(true)
    }

    /// The residency plan's operation state for a step, for observers.
    pub fn residency_step_state(&self, id: &str) -> Result<Option<String>, LifecycleError> {
        Ok(self
            .conn
            .query_row(
                "SELECT s.state FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id WHERE s.id=?1 AND o.kind IN ('park','restore')",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }
}

/// The principal a request-driven switch releases its victims as
/// (`keystone_controller::switching::SWITCH_PRINCIPAL`).
const SWITCH_PRINCIPAL: &str = "switch";

fn redact_reason(reason: &str) -> String {
    keystone_domain::diagnostics::bound_chars(reason, 512)
}

fn limits(policy: &ResourcePolicySnapshot) -> Vec<MemoryLimit> {
    policy
        .controls
        .domains
        .iter()
        .map(|(id, d)| MemoryLimit {
            domain: id.clone(),
            managed_bytes: d.managed_limit,
            free_reserve_bytes: d.free_reserve,
            reserve_absorbs_unmanaged: d.memory == keystone_config::effective::DomainMemory::Device,
            host_kv_bytes: d.host_kv_limit,
            parked_bytes: d.parked_limit,
        })
        .collect()
}

/// Close a step that never armed (deadline, superseded): nothing was sent.
fn cancel(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    p: &ResidencyPlan,
    code: &str,
    why: &str,
) -> Result<(), LifecycleError> {
    one(tx.execute(
        "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='planned'",
        [&p.step_id],
    )?)?;
    one(tx.execute(
        "UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND state='queued'",
        [&p.operation_id],
    )?)?;
    one(tx.execute(
        "UPDATE operations SET state='failed',error_code=?2 WHERE id=?1 AND state='pending'",
        params![
            p.operation_id,
            format!("{}_{code}", p.kind.operation_kind())
        ],
    )?)?;
    tx.execute(
        "DELETE FROM lifecycle_claims WHERE operation_id=?1",
        [&p.operation_id],
    )?;
    if p.kind == ResidencyKind::Park && p.reopens_dispatch {
        // Nothing reached the engine or its host's gate: the launch is still
        // Ready and serves again, through the gate this park closed.
        reopen(tx, p)?;
    }
    journal(
        tx,
        &p.operation_id,
        &format!("{}_cancelled", p.kind.operation_kind()),
        &format!(
            "deployment {}: instance {} {} closed: {why}",
            p.deployment_id,
            p.instance_index,
            p.kind.verb()
        ),
    )?;
    record(tx, s, p, Stage::Cancelled, None)
}

/// Whether the instance's dispatch gate is open now.
fn dispatch_open(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
) -> Result<bool, LifecycleError> {
    Ok(tx.query_row(
        "SELECT dispatch_enabled=1 FROM deployment_instances WHERE deployment_id=?1 AND instance_index=?2",
        params![deployment, instance],
        |r| r.get(0),
    )?)
}

/// Reopen a Ready instance's dispatch after a park that had no effect on it.
///
/// ADR 0015 amendment (closure reasons), SPEC §13.2: the park reopens only the
/// gate it closed (`reopens_dispatch`), never one a restart closed. A
/// host-session, engine-exit or switch closure recorded for
/// the incarnation while the park was in flight keeps it closed until its own
/// evidence clears it.
fn reopen(tx: &Transaction<'_>, p: &ResidencyPlan) -> Result<(), LifecycleError> {
    tx.execute(
        &format!(
            "UPDATE deployment_instances AS i SET dispatch_enabled=1 WHERE i.deployment_id=?1 AND i.instance_index=?2 AND i.generation=?3
                AND i.observed_state='ready' AND i.desired_state='ready' AND i.admission_enabled=1
                AND NOT EXISTS(SELECT 1 FROM deployments d WHERE d.id=?1 AND d.suspended=1)
                AND {}",
            crate::switch_state::no_closure_clause("i")
        ),
        params![p.deployment_id, p.instance_index, p.generation],
    )?;
    Ok(())
}

/// One parked instance that capacity may reclaim.
struct Parked {
    deployment: String,
    instance: u32,
    owner: String,
    /// Already being stopped (a reclamation in progress): it will leave the
    /// ledger on its own gone evidence.
    stopping: bool,
}

/// Parked instances on the host `scoped` covers that may be reclaimed by a
/// stop: those already stopping first, then least recently parked first
/// (SPEC §6.5), by the epoch their park evidence committed. An instance with
/// any other work in flight is not a candidate.
fn parked_lru(
    tx: &Transaction<'_>,
    scoped: &LedgerSnapshot,
) -> Result<Vec<Parked>, LifecycleError> {
    // SPEC §6.5: a warm-residency commitment, or a deployment whose
    // activation is explicit, is never reclaimed by capacity (one already
    // being stopped still leaves on its own evidence).
    let exempt = crate::switch_state::exempt_clause("i");
    // SPEC §6.5, §10: nor is the parked target of a switch in progress; it is
    // waking (see `switch_waking`).
    let waking = crate::switch_state::switch_target_clause("i");
    let rows: Vec<(String, u32, bool)> = tx
        .prepare(&format!(
            "SELECT i.deployment_id,i.instance_index,
                    EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action='stop' AND r.state IN ('queued','running','uncertain')) AS stopping
               FROM deployment_instances i
               JOIN runtime_bindings b ON b.deployment_id=i.deployment_id AND b.instance_index=i.instance_index AND b.state!='released'
              WHERE i.observed_state='parked'
                AND NOT EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action!='stop' AND r.state IN ('queued','running','uncertain'))
                AND (NOT ({exempt} OR {waking}) OR EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.action='stop' AND r.state IN ('queued','running','uncertain')))
              ORDER BY stopping DESC,
                       COALESCE((SELECT MAX(e.committed_epoch) FROM lifecycle_evidence e JOIN lifecycle_steps s ON s.id=e.step_id
                                  JOIN operations o ON o.id=s.operation_id
                                 WHERE s.binding_id=b.id AND o.kind='park' AND s.state='completed'),0),
                       i.deployment_id,i.instance_index",
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(deployment, instance, stopping)| {
            let owner = crate::instances::instance_owner_id(&deployment, instance);
            Parked {
                deployment,
                instance,
                owner,
                stopping,
            }
        })
        .filter(|parked| scoped.owners.contains_key(&parked.owner))
        .collect())
}

/// SPEC §6.5, §10: the owners of the parked instances a switch in progress is
/// waking.
///
/// Found live 2026-09-23 (matrix M31, `max_parked: 1`): switching back to a
/// parked deployment released its victim by parking it, the victim's park
/// found the parked set full of the switch's own target, and reclaimed it, so
/// every switch was a cold restart. The target leaves the parked set when the
/// switch wakes it, so it is counted as waking, never as reclaimable. Its
/// memory stays charged exactly as the ledger holds it: the wake peak is
/// reserved only when the wake itself is admitted, after the victims release.
fn switch_waking(tx: &Transaction<'_>) -> Result<Vec<String>, LifecycleError> {
    let rows: Vec<(String, u32)> = tx
        .prepare(&format!(
            "SELECT i.deployment_id,i.instance_index FROM deployment_instances i
              WHERE i.observed_state='parked' AND {}
              ORDER BY i.deployment_id,i.instance_index",
            crate::switch_state::switch_target_clause("i")
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(deployment, instance)| crate::instances::instance_owner_id(&deployment, instance))
        .collect())
}

/// SPEC §6.5 (W5): the owners of every parked instance capacity may reclaim,
/// for placement to treat their residual reservations as available.
pub(super) fn reclaimable_parked_owners(
    tx: &Transaction<'_>,
) -> Result<Vec<String>, LifecycleError> {
    let everyone = resource_ledger::read_snapshot(tx).map_err(resource)?;
    Ok(parked_lru(tx, &everyone)?
        .into_iter()
        .map(|p| p.owner)
        .collect())
}

/// What fitting a candidate's next footprints on its host needs.
enum Fit {
    /// It fits now.
    Fits,
    /// It fits once these parked instances are stopped.
    Reclaim(Vec<(String, u32)>),
    /// It fits once the parked instances already stopping are gone.
    Waiting,
    /// It does not fit even with every parked instance reclaimed.
    Impossible(String),
}

/// SPEC §6.5, §7.3: whether `targets` (in order) can be admitted for `owner`
/// on the host `scoped` covers, reclaiming least recently parked instances
/// first. Ready work is never a candidate.
fn fit(
    tx: &Transaction<'_>,
    host: &str,
    scoped: &LedgerSnapshot,
    owner: &str,
    targets: &[PhaseFootprint],
    context: AdmissionContext<'_>,
) -> Result<Fit, LifecycleError> {
    let lru = parked_lru(tx, scoped)?;
    let order: Vec<String> = lru.iter().map(|p| p.owner.clone()).collect();
    let mut state = scoped.clone();
    // SPEC §6.5, §10: a switch's parked target is waking: it leaves the
    // parked count, and keeps the memory it holds (never for its own
    // admission, which the wake itself is).
    for waking in switch_waking(tx)? {
        if waking == owner {
            continue;
        }
        if let Some(current) = state.owners.get_mut(&waking) {
            if current.phase == ResourcePhase::Parked {
                current.phase = ResourcePhase::Wake;
            }
        }
    }
    let mut victims: Vec<String> = Vec::new();
    let mut observations = context.observations.to_vec();
    let mut floors = context.resident_floors.to_vec();
    for target in targets {
        let context = AdmissionContext {
            observations: &observations,
            resident_floors: &floors,
            ..context
        };
        // Found live 2026-09-23 (matrix M27): a transition that allocates
        // nothing beyond what the owner already holds (a park's parking and
        // parked phases) cannot need free memory. Its own charge is already in
        // use, so the host's published free memory never covers it again, and
        // every park of a large Ready model was held until its deadline. It is
        // still judged on the parked-set rules (count and category limits).
        if state
            .owners
            .get(owner)
            .is_some_and(|current| !resource_ledger::allocates_more(current, target))
            && matches!(
                keystone_scheduler::residency::admit_phase(&state, owner, target, context),
                Ok(())
                    | Err(keystone_domain::resources::ResourceError::Insufficient
                        | keystone_domain::resources::ResourceError::InsufficientAvailable(_))
            )
        {
            continue;
        }
        match keystone_scheduler::sequence::lru_parked_victims(
            &state, owner, target, &order, context,
        ) {
            Some(more) => {
                for victim in more {
                    keystone_scheduler::sequence::forecast_removal(
                        &mut state,
                        &mut observations,
                        &mut floors,
                        &victim,
                    );
                    victims.push(victim);
                }
            }
            None => {
                return Ok(Fit::Impossible(
                    match keystone_scheduler::residency::admit_phase(&state, owner, target, context)
                    {
                        // SPEC §14 (#457): name the limit, its figures and its setting.
                        Err(keystone_domain::resources::ResourceError::CategoryLimit) => {
                            match keystone_scheduler::residency::category_shortfall(
                                &state,
                                owner,
                                target,
                                context.limits,
                            ) {
                                Some(short) => format!("host {host} {short}"),
                                None => keystone_domain::resources::ResourceError::CategoryLimit
                                    .to_string(),
                            }
                        }
                        Err(error) => error.to_string(),
                        Ok(()) => "no fit".into(),
                    },
                ));
            }
        }
    }
    if victims.is_empty() {
        return Ok(Fit::Fits);
    }
    let chosen: Vec<(String, u32)> = lru
        .iter()
        .filter(|p| victims.contains(&p.owner) && !p.stopping)
        .map(|p| (p.deployment.clone(), p.instance))
        .collect();
    Ok(if chosen.is_empty() {
        Fit::Waiting
    } else {
        Fit::Reclaim(chosen)
    })
}

/// SPEC §6.5: stop the chosen parked victims, ordinarily (on-demand
/// eligibility is kept), each completing only on gone evidence.
fn reclaim(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    victims: &[(String, u32)],
    cause: &str,
    now: i64,
) -> Result<Vec<String>, LifecycleError> {
    let mut stops = Vec::new();
    for (deployment, instance) in victims {
        let (source, e, _) = launch(tx, deployment, *instance)?;
        let revision: i64 = tx.query_row(
            "SELECT revision FROM deployments WHERE id=?1",
            [deployment],
            |r| r.get(0),
        )?;
        let key = format!("reclaim:{cause}:{}:{}", source.generation, source.step_id);
        let command = StopCommand {
            scope: Some(instance_scope(deployment, *instance)),
            revision: Some(revision),
        };
        let receipt = crate::Store::accept_instance_stop_in_transaction(
            tx,
            s,
            SCHEDULER_PRINCIPAL,
            &source.fence(),
            &key,
            now,
            now.saturating_add(e.request_deadline_ms),
            &command,
        )?;
        journal(
            tx,
            &receipt.operation_id,
            "parked_reclaimed",
            &format!(
                "deployment {deployment}: parked instance {instance} is stopped to reclaim its residual state for {cause} (least recently parked first); cleanup completes only on gone evidence"
            ),
        )?;
        stops.push(receipt.operation_id);
    }
    Ok(stops)
}

fn arm(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    id: &str,
    context: AdmissionContext<'_>,
    residents: &[keystone_domain::resources::ProcessResident],
) -> Result<ResidencyArm, LifecycleError> {
    let (mut p, state) = read(tx, id)?;
    if state != "planned" {
        return Err(LifecycleError::Conflict);
    }
    let (source, e, identities) = current_residency(tx, s, &p)?;
    // ADR 0028 §12: a group arms against every member host (`group::arm`).
    if group::is_group(tx, &p)? {
        return Err(LifecycleError::Conflict);
    }
    if context.now_ms < p.accepted_at_ms || context.now_ms >= p.deadline_ms {
        return Err(LifecycleError::Conflict);
    }
    let (observed, _, _, admitting) =
        instance_state(tx, &p.deployment_id, p.instance_index)?.ok_or(LifecycleError::NotFound)?;
    let expected = match p.kind {
        ResidencyKind::Park => "ready",
        ResidencyKind::Restore => "parked",
    };
    if observed != expected || !admitting {
        return Err(LifecycleError::Conflict);
    }
    if p.kind == ResidencyKind::Park {
        // SPEC §10 step 4: in-flight work drains before the park is sent.
        let leased: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM request_leases WHERE deployment_id=?1 AND instance_index=?2)",
            params![p.deployment_id, p.instance_index],
            |r| r.get(0),
        )?;
        if leased {
            return Ok(ResidencyArm::Draining);
        }
    }
    let policy = policy(tx, &e)?;
    let mut supplied = context.limits.to_vec();
    supplied.sort_by(|a, b| a.domain.cmp(&b.domain));
    if supplied != limits(&policy)
        || context.ttl_ms != policy.controls.observation_ttl_ms
        || context.max_parked != policy.controls.max_parked as usize
        || !context.resident_floors.is_empty()
    {
        return Err(LifecycleError::Conflict);
    }
    let owner = p.owner();
    let f = charged_footprints(tx, &source, &e)?;
    let ledger = resource_ledger::read_snapshot(tx).map_err(resource)?;
    // ADR 0007 (found live 2026-09-23, matrix M33): a wake beside a Ready
    // engine was refused because the memory that engine holds, already out of
    // the host's availability, was charged again. Ready engines are credited
    // what the host sampled for their own processes.
    let (held, next, targets) = match p.kind {
        ResidencyKind::Park => (
            &f.ready,
            f.parking.clone(),
            vec![f.parking.clone(), f.parked.clone()],
        ),
        ResidencyKind::Restore => (&f.parked, f.wake.clone(), vec![f.wake.clone()]),
    };
    let kinds = crate::resident_floors::domain_kinds(&policy.controls);
    let mut floors = crate::resident_floors::resident_floors(
        tx,
        &ledger,
        &owner,
        context.observations,
        residents,
        &kinds,
        &crate::resident_floors::domain_devices(&policy),
    )?;
    // Discrete GPU design §5 (found live on a 16 GB card): a park or a wake
    // is charged only what it adds beyond the owner's own charge.
    crate::resident_floors::credit_own_charge(
        &mut floors,
        &owner,
        held,
        context.observations,
        &kinds,
    );
    let context = AdmissionContext {
        resident_floors: &floors,
        ..context
    };
    if !ledger
        .owners
        .get(&owner)
        .is_some_and(|current| same(current, held))
    {
        return Err(LifecycleError::Conflict);
    }
    // SPEC §6.5, §7.3: budget the transition, and a park's parked result
    // (the parked count and residual budget), before anything increases.
    let scoped = resource_ledger::scoped_to_domain_hosts(
        tx,
        &ledger,
        context.limits.iter().map(|l| l.domain.as_str()),
    )
    .map_err(resource)?;
    match fit(tx, &e.host.name, &scoped, &owner, &targets, context)? {
        Fit::Fits => {}
        Fit::Reclaim(chosen) => {
            let cause = format!(
                "{} of deployment {} instance {}",
                p.kind.verb(),
                p.deployment_id,
                p.instance_index
            );
            let stops = reclaim(tx, s, &chosen, &cause, context.now_ms)?;
            return Ok(ResidencyArm::Reclaiming(stops));
        }
        Fit::Waiting => {
            return Ok(ResidencyArm::Blocked(
                "waiting for reclaimed parked instances to stop".into(),
            ))
        }
        // A park that can never fit the parked set is refused; the launch
        // stays Ready and serves again. Anything else waits for capacity or
        // its deadline (it never evicts Ready work).
        Fit::Impossible(why) => {
            // Discrete GPU design §5 (found live on a 16 GB card): a switch
            // victim whose parked footprint the host's memory cannot take now
            // is stopped rather than parked. Waiting only held the switch
            // until its deadline, while the memory it waits for is the one
            // the switch frees. A stale or unknown observation still waits.
            // One rule for every host shape (final review I5).
            let parking =
                keystone_scheduler::residency::admit_phase(&scoped, &owner, &f.parking, context);
            let switch_victim = p.principal == SWITCH_PRINCIPAL
                && matches!(
                    parking,
                    Err(keystone_domain::resources::ResourceError::Insufficient
                        | keystone_domain::resources::ResourceError::InsufficientAvailable(_)
                        | keystone_domain::resources::ResourceError::CategoryLimit)
                );
            let parked_set = p.kind == ResidencyKind::Park && (switch_victim || parking.is_ok());
            return Ok(if parked_set {
                fail(tx, s, &p, "parked_capacity", &why)?;
                ResidencyArm::Refused("parked_capacity")
            } else {
                ResidencyArm::Blocked(why)
            });
        }
    }
    let execution = ResidencyExecution {
        issued_at_ms: context.now_ms,
        grant_id: ulid::Ulid::new().to_string(),
        expected_epoch: ledger.epoch,
    };
    match reserve_increase_in_transaction(
        tx,
        &GrantRequest {
            id: execution.grant_id.clone(),
            owner_id: owner,
            deployment_id: p.deployment_id.clone(),
            operation_id: p.operation_id.clone(),
            revision: p.revision,
            generation: p.generation,
            expected_epoch: ledger.epoch,
            next,
        },
        context,
    ) {
        Ok(_) => {}
        // Stale observation, a racing epoch: nothing was written; retry later.
        Err(error) => return Ok(ResidencyArm::Blocked(error.to_string())),
    }
    // ADR 0033 amendment A13: from here the engine may stop and leave its KV
    // with the server, so no GPU reading of the server is its measurement
    // until one shows that KV released.
    if p.kind == ResidencyKind::Park
        && super::lmcache::park_mode(tx, &e, &p.binding_id)? == super::lmcache::ParkMode::EngineStop
    {
        super::lmcache::kv_may_be_held(tx, &p.binding_id)?;
    }
    one(tx.execute(
        "UPDATE operations SET state='running' WHERE id=?1 AND state='pending'",
        [&p.operation_id],
    )?)?;
    one(tx.execute(
        "UPDATE lifecycle_runs SET state='running' WHERE operation_id=?1 AND session_id=?2 AND state='queued'",
        params![p.operation_id, s.id()],
    )?)?;
    p.execution = Some(execution);
    let grant = p.execution.as_ref().map(|x| x.grant_id.clone());
    one(tx.execute(
        "UPDATE lifecycle_steps SET state='armed',step_json=?2,grant_id=?3 WHERE id=?1 AND session_id=?4 AND state='planned' AND grant_id IS NULL",
        params![id, encode(&p)?, grant, s.id()],
    )?)?;
    record(tx, s, &p, Stage::Armed, None)?;
    Ok(ResidencyArm::New(Box::new(StepExecutionContext {
        token: p.token(),
        binding_id: p.binding_id.clone(),
        incarnation: p.incarnation.clone(),
        issued_at_ms: context.now_ms,
        deadline_ms: p.deadline_ms,
        identities: ExecutionIdentities::Retained(identities),
        completion_target: None,
        grant_id: grant,
        launch_settings: None,
    })))
}

/// Fail a planned step before it armed (a refusal decided at arm).
fn fail(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    p: &ResidencyPlan,
    code: &str,
    why: &str,
) -> Result<(), LifecycleError> {
    cancel(tx, s, p, code, why)
}

/// ADR 0035 §9: `readings` is the host sample a launch judged per GPU
/// (`devices::judged_per_gpu`) settles on, which no other launch takes.
fn complete(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    id: &str,
    o: &EffectObservation,
    readings: Option<&GpuReadings<'_>>,
    now: i64,
) -> Result<(), LifecycleError> {
    let (p, state) = read(tx, id)?;
    // ADR 0028 §12: a group completes on every member's own report
    // (`group::complete`).
    if group::is_group(tx, &p)? {
        return Err(LifecycleError::Conflict);
    }
    if state != "armed" {
        return Err(LifecycleError::Conflict);
    }
    let (source, e, identities) = current_residency(tx, s, &p)?;
    let execution = p
        .execution
        .clone()
        .ok_or(LifecycleError::CorruptStoredData)?;
    let ttl = policy(tx, &e)?.controls.observation_ttl_ms;
    // ADR 0033 §7 (lifecycle design §4.1): a restart-park's evidence names the
    // server's group alone once parked, and a new engine beside the same
    // server once restored; the binding records that set afterwards.
    let restart =
        super::lmcache::park_mode(tx, &e, &p.binding_id)? == super::lmcache::ParkMode::EngineStop;
    let rewritten = if restart {
        Some(
            super::lmcache::restart_park_evidence(
                p.kind == ResidencyKind::Park,
                &identities,
                &o.identities,
                &o.facts,
            )
            .ok_or_else(|| {
                LifecycleError::Rejected(
                    "restart-park evidence does not match the retained launch".into(),
                )
            })?,
        )
    } else {
        None
    };
    // ADR 0027: the engine's own processes, all of them; a helper may be gone.
    if o.token != p.token()
        || o.binding_id != p.binding_id
        || o.incarnation != p.incarnation
        || (!restart && (!names_engine(&identities, &o.identities) || o.facts != p.kind.facts()))
    {
        return Err(LifecycleError::Rejected(
            "residency evidence does not match the retained launch".into(),
        ));
    }
    // ADR 0035 §9: on several GPUs the engine's reply is not the evidence;
    // every GPU's own reading, after the step was armed and within the
    // host's observation TTL, must prove it, and the step is then observed
    // at its oldest GPU reading: those readings name the launch's own
    // processes holding (or no longer holding) their memory, as a wake's
    // canary answer names its engine alive (ADR 0028 note of 2026-10-16).
    let observed_at_ms = match (
        devices::evidence(tx, &source, &e, &identities, p.kind)?,
        readings,
    ) {
        (None, None) => o.observed_at_ms,
        (Some(evidence), Some(readings)) => {
            let not_before = readings
                .since_ms
                .max(execution.issued_at_ms)
                .max(now.saturating_sub(ttl));
            evidence
                .judge(readings.observations, readings.residents, not_before, now)
                .map_err(LifecycleError::Rejected)?
        }
        (Some(_), None) => {
            return Err(LifecycleError::Rejected(
                "a launch on several GPUs settles only on every GPU's own reading".into(),
            ))
        }
        (None, Some(_)) => return Err(LifecycleError::Conflict),
    };
    fresh(
        execution.issued_at_ms,
        p.deadline_ms,
        observed_at_ms,
        now,
        ttl,
    )?;
    let f = charged_footprints(tx, &source, &e)?;
    let (held, next) = match p.kind {
        ResidencyKind::Park => (&f.parking, &f.parked),
        ResidencyKind::Restore => (&f.wake, &f.ready),
    };
    let ledger = resource_ledger::read_snapshot(tx).map_err(resource)?;
    if !ledger
        .owners
        .get(&p.owner())
        .is_some_and(|current| same(current, held))
        || ledger.epoch <= execution.expected_epoch
    {
        return Err(LifecycleError::Conflict);
    }
    if p.kind == ResidencyKind::Park {
        let leased: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM request_leases WHERE deployment_id=?1 AND instance_index=?2)",
            params![p.deployment_id, p.instance_index],
            |r| r.get(0),
        )?;
        if leased {
            return Err(LifecycleError::Conflict);
        }
    }
    let evidence = encode(&completion_value(&CompletionEvidence {
        token: p.token(),
        identities: identities.clone(),
        observed_at_ms,
        control_receipt: Some(o.receipt.clone()),
        milestones: o.facts.clone(),
    })?)?;
    let epoch = resource_ledger::advance_completion_epoch(tx)?;
    one(tx.execute(
        "UPDATE resource_owners SET footprint_json=?2 WHERE owner_id=?1",
        params![p.owner(), resource_ledger::encode(next).map_err(resource)?],
    )?)?;
    if let Some(identities) = &rewritten {
        super::lmcache::reassociate(tx, &source, identities)?;
        // ADR 0033 amendment A13: the server holds the stopped engine's KV,
        // through the wake and after it until a reading shows it released.
        if p.kind == ResidencyKind::Park {
            super::lmcache::kv_held_by_server(tx, &p.binding_id)?;
        }
    }
    match p.kind {
        // SPEC §6.1 PARKED: initialized runtime retained, release verified.
        ResidencyKind::Park => one(tx.execute(
            "UPDATE deployment_instances SET observed_state='parked',dispatch_enabled=0 WHERE deployment_id=?1 AND instance_index=?2 AND generation=?3 AND observed_state='ready'",
            params![p.deployment_id, p.instance_index, p.generation],
        )?)?,
        // SPEC §6.1: only a usable model reopens dispatch. SPEC §13.2, ADR 0015
        // amendment: and only while no closure reason remains for the
        // incarnation (a host-session or engine-exit closure made during the
        // restore holds).
        ResidencyKind::Restore => one(tx.execute(
            &format!(
                "UPDATE deployment_instances AS i SET observed_state='ready',
                        dispatch_enabled=CASE WHEN i.desired_state='ready' AND i.admission_enabled=1 AND NOT EXISTS(SELECT 1 FROM deployments d WHERE d.id=?1 AND d.suspended=1) AND {} THEN 1 ELSE 0 END
                  WHERE i.deployment_id=?1 AND i.instance_index=?2 AND i.generation=?3 AND i.observed_state='parked'",
                crate::switch_state::no_closure_clause("i")
            ),
            params![p.deployment_id, p.instance_index, p.generation],
        )?)?,
    }
    one(tx.execute(
        "UPDATE lifecycle_steps SET state='completed' WHERE id=?1 AND state='armed'",
        [id],
    )?)?;
    one(tx.execute(
        "UPDATE lifecycle_runs SET state='succeeded' WHERE operation_id=?1 AND state='running'",
        [&p.operation_id],
    )?)?;
    one(tx.execute(
        "UPDATE operations SET state='succeeded' WHERE id=?1 AND state='running'",
        [&p.operation_id],
    )?)?;
    tx.execute(
        "INSERT INTO lifecycle_evidence(step_id,evidence_json,committed_epoch) VALUES(?1,?2,?3)",
        params![id, evidence, epoch],
    )?;
    one(tx.execute(
        "DELETE FROM lifecycle_claims WHERE operation_id=?1",
        [&p.operation_id],
    )?)?;
    journal(
        tx,
        &p.operation_id,
        match p.kind {
            ResidencyKind::Park => "parked",
            ResidencyKind::Restore => "restored",
        },
        &format!(
            "deployment {}: instance {} {} on its own host with its recorded group ({}) at {}",
            p.deployment_id,
            p.instance_index,
            match p.kind {
                ResidencyKind::Park => "parked",
                ResidencyKind::Restore => "restored and probed",
            },
            redact_reason(&o.receipt),
            o.observed_at_ms
        ),
    )?;
    record(tx, s, &p, Stage::Completed, Some(epoch))
}

fn refuse(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    id: &str,
    reason: &str,
) -> Result<(), LifecycleError> {
    let (p, state) = read(tx, id)?;
    if state != "armed" {
        return Err(LifecycleError::Conflict);
    }
    let (source, e, _) = current_residency(tx, s, &p)?;
    if group::is_group(tx, &p)? {
        group::refuse_members(tx, &p)?;
    } else {
        let f = charged_footprints(tx, &source, &e)?;
        let (held, back) = match p.kind {
            ResidencyKind::Park => (&f.parking, &f.ready),
            ResidencyKind::Restore => (&f.wake, &f.parked),
        };
        let ledger = resource_ledger::read_snapshot(tx).map_err(resource)?;
        if !ledger
            .owners
            .get(&p.owner())
            .is_some_and(|current| same(current, held))
        {
            return Err(LifecycleError::Conflict);
        }
        one(tx.execute(
            "UPDATE resource_owners SET footprint_json=?2 WHERE owner_id=?1",
            params![p.owner(), resource_ledger::encode(back).map_err(resource)?],
        )?)?;
    }
    let epoch = resource_ledger::advance_completion_epoch(tx)?;
    let code = format!("{}_refused", p.kind.operation_kind());
    one(tx.execute(
        "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='armed'",
        [id],
    )?)?;
    one(tx.execute(
        "UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND state='running'",
        [&p.operation_id],
    )?)?;
    one(tx.execute(
        "UPDATE operations SET state='failed',error_code=?2 WHERE id=?1 AND state='running'",
        params![p.operation_id, code],
    )?)?;
    one(tx.execute(
        "DELETE FROM lifecycle_claims WHERE operation_id=?1",
        [&p.operation_id],
    )?)?;
    let gate = if p.kind == ResidencyKind::Park && !remote(tx, &p.binding_id)? {
        if p.reopens_dispatch {
            reopen(tx, &p)?;
            "dispatch reopened"
        } else {
            "the gate it found closed stays closed until fresh readiness reopens it"
        }
    } else if p.kind == ResidencyKind::Park {
        "the host's gate stays closed until a fresh model probe reopens it"
    } else {
        "the launch stays parked"
    };
    journal(
        tx,
        &p.operation_id,
        &code,
        &format!(
            "deployment {}: instance {} {} refused before any effect ({}); {gate}",
            p.deployment_id,
            p.instance_index,
            p.kind.verb(),
            redact_reason(reason)
        ),
    )?;
    record(tx, s, &p, Stage::Refused, Some(epoch))
}

/// SPEC §6.3, §13.2: a stop takes over an instance's residency work. A park or
/// restore that never armed is closed (nothing was sent); an uncertain one
/// stays uncertain and its claim moves to the stop, whose gone evidence
/// settles it (`settle_after_cleanup`). An armed one is still its effect's,
/// so the stop is refused until it settles.
pub(super) fn yield_to_stop(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    deployment: &str,
    instance: u32,
) -> Result<(), LifecycleError> {
    let open: Vec<(String, String)> = tx
        .prepare(
            "SELECT s.id,s.state FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id JOIN lifecycle_runs r ON r.operation_id=s.operation_id
              WHERE o.kind IN ('park','restore') AND r.deployment_id=?1 AND r.instance_index=?2 AND s.state IN ('planned','armed','uncertain')",
        )?
        .query_map(params![deployment, instance], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, state) in open {
        let (p, _) = read(tx, &id)?;
        match state.as_str() {
            "planned" => {
                one(tx.execute(
                    "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='planned'",
                    [&id],
                )?)?;
                one(tx.execute("UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND state='queued'", [&p.operation_id])?)?;
                one(tx.execute(
                    "UPDATE operations SET state='failed',error_code=?2 WHERE id=?1 AND state='pending'",
                    params![p.operation_id, format!("{}_superseded_by_stop", p.kind.operation_kind())],
                )?)?;
                tx.execute(
                    "DELETE FROM lifecycle_claims WHERE operation_id=?1",
                    [&p.operation_id],
                )?;
                record(tx, s, &p, Stage::Cancelled, None)?;
            }
            "uncertain" => {
                tx.execute(
                    "DELETE FROM lifecycle_claims WHERE operation_id=?1",
                    [&p.operation_id],
                )?;
                journal(
                    tx,
                    &p.operation_id,
                    "residency_handed_to_stop",
                    &format!(
                        "deployment {deployment}: instance {instance} {} is uncertain; a stop takes it over and settles it only on gone evidence",
                        p.kind.verb()
                    ),
                )?;
            }
            _ => return Err(LifecycleError::Conflict),
        }
    }
    Ok(())
}

/// After a stop's verified cleanup of `binding`, an uncertain park or restore
/// it took over is settled: the group it acted on is proven gone.
pub(super) fn settle_after_cleanup(
    tx: &Transaction<'_>,
    binding: &str,
) -> Result<(), LifecycleError> {
    let open: Vec<(String, String)> = tx
        .prepare(
            "SELECT s.id,s.operation_id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind IN ('park','restore') AND s.binding_id=?1 AND s.state='uncertain'",
        )?
        .query_map([binding], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, operation) in open {
        one(tx.execute(
            "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='uncertain'",
            [&id],
        )?)?;
        one(tx.execute(
            "UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND state='uncertain'",
            [&operation],
        )?)?;
        one(tx.execute(
            "UPDATE operations SET state='failed',error_code='resolved_by_owned_cleanup' WHERE id=?1 AND state='running'",
            [&operation],
        )?)?;
    }
    Ok(())
}

/// SPEC §13.2 (W5): a restarted coordinator adopting an instance's launch
/// takes its residency work too. A park or restore that never armed is closed
/// (nothing was sent). One that was armed when the session ended is already
/// `uncertain` (session start); it moves to this session unchanged, with its
/// reservation and claim, and is never re-armed: a stop settles it.
pub(super) fn adopt_residency(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    deployment: &str,
    instance: u32,
) -> Result<(), LifecycleError> {
    let open: Vec<(String, String)> = tx
        .prepare(
            "SELECT s.id,s.state FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id JOIN lifecycle_runs r ON r.operation_id=s.operation_id
              WHERE o.kind IN ('park','restore') AND r.deployment_id=?1 AND r.instance_index=?2
                AND s.state IN ('planned','uncertain') AND s.session_id!=?3",
        )?
        .query_map(params![deployment, instance, s.id()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, state) in open {
        let (mut p, _) = read(tx, &id)?;
        let retired = std::mem::replace(&mut p.session_id, s.id().into());
        // SPEC §10: the restart closed the gate this park found open, without
        // a closure; only readiness supervision reopens it in this session.
        p.reopens_dispatch = false;
        if state == "planned" {
            one(tx.execute(
                "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='planned'",
                [&id],
            )?)?;
            one(tx.execute(
                "UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND state='queued'",
                [&p.operation_id],
            )?)?;
            one(tx.execute(
                "UPDATE operations SET state='failed',error_code=?2 WHERE id=?1 AND state='pending'",
                params![p.operation_id, format!("{}_superseded_by_restart", p.kind.operation_kind())],
            )?)?;
            tx.execute(
                "DELETE FROM lifecycle_claims WHERE operation_id=?1",
                [&p.operation_id],
            )?;
            continue;
        }
        one(tx.execute(
            "UPDATE lifecycle_steps SET session_id=?2,step_json=?3 WHERE id=?1 AND session_id=?4",
            params![id, s.id(), encode(&p)?, retired],
        )?)?;
        one(tx.execute(
            "UPDATE lifecycle_runs SET session_id=?2 WHERE operation_id=?1 AND session_id=?3",
            params![p.operation_id, s.id(), retired],
        )?)?;
        journal(
            tx,
            &p.operation_id,
            "residency_adopted",
            &format!(
                "deployment {deployment}: instance {instance} {} was in flight when the controller stopped; it stays uncertain with its accounting until a stop proves the group gone",
                p.kind.verb()
            ),
        )?;
    }
    Ok(())
}

impl crate::Store {
    /// SPEC §6.5 (W5): before a planned cold start arms, reclaim least
    /// recently parked instances on its host if that is what it takes to
    /// fit. `Some(reason)` when the start must wait (stops were accepted, or
    /// earlier ones are still running); `None` when it fits now or cannot fit
    /// by reclamation at all (the arm then refuses with its own reason).
    pub fn reclaim_for_start(
        &self,
        s: &CoordinatorSession,
        step_id: &str,
        context: AdmissionContext<'_>,
    ) -> Result<Option<String>, LifecycleError> {
        self.reclaim_for_start_with_residents(s, step_id, context, &[])
    }

    /// As [`Self::reclaim_for_start`], crediting Ready engines on the host
    /// with the memory `residents` attributes to their own processes, so a
    /// start that fits beside them reclaims nothing (ADR 0007).
    pub fn reclaim_for_start_with_residents(
        &self,
        s: &CoordinatorSession,
        step_id: &str,
        context: AdmissionContext<'_>,
        residents: &[keystone_domain::resources::ProcessResident],
    ) -> Result<Option<String>, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let (p, e, state) = load(&tx, step_id)?;
        if state != "planned" {
            return Ok(None);
        }
        current(&tx, s, &p, false)?;
        let ledger = resource_ledger::read_snapshot(&tx).map_err(resource)?;
        let scoped = resource_ledger::scoped_to_domain_hosts(
            &tx,
            &ledger,
            context.limits.iter().map(|l| l.domain.as_str()),
        )
        .map_err(resource)?;
        let cold = super::startup::cold(&tx, &p, &e)?;
        // ADR 0019: each domain credited by its kind. A policy that does not
        // read here credits nothing; the start's own arm judges the policy.
        let policy = policy(&tx, &e).ok();
        let kinds = policy
            .as_ref()
            .map(|policy| crate::resident_floors::domain_kinds(&policy.controls))
            .unwrap_or_default();
        let devices = policy
            .as_ref()
            .map(crate::resident_floors::domain_devices)
            .unwrap_or_default();
        let floors = crate::resident_floors::resident_floors(
            &tx,
            &scoped,
            &p.owner(),
            context.observations,
            residents,
            &kinds,
            &devices,
        )?;
        let context = AdmissionContext {
            resident_floors: &floors,
            ..context
        };
        let outcome = match fit(&tx, &e.host.name, &scoped, &p.owner(), &[cold], context)? {
            Fit::Fits | Fit::Impossible(_) => None,
            Fit::Waiting => Some("waiting for reclaimed parked instances to stop".to_string()),
            Fit::Reclaim(chosen) => {
                let cause = format!(
                    "the start of deployment {} instance {}",
                    p.deployment_id, p.instance_index
                );
                let stops = reclaim(&tx, s, &chosen, &cause, context.now_ms)?;
                Some(format!(
                    "reclaiming {} parked instance(s) first",
                    stops.len()
                ))
            }
        };
        tx.commit()?;
        Ok(outcome)
    }
}

// --- idle policy -------------------------------------------------------------

/// When the instance last became Ready or parked, by committed evidence.
fn evidence_since(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
    kinds: &str,
) -> Result<Option<i64>, LifecycleError> {
    Ok(tx.query_row(
        &format!(
            "SELECT MAX(CAST(json_extract(e.evidence_json,'$.observed_at_ms') AS INTEGER)) FROM lifecycle_evidence e
               JOIN lifecycle_steps s ON s.id=e.step_id JOIN operations o ON o.id=s.operation_id
               JOIN runtime_bindings b ON b.id=s.binding_id
              WHERE b.deployment_id=?1 AND b.instance_index=?2 AND b.state='live' AND s.state='completed' AND o.kind IN ({kinds})"
        ),
        params![deployment, instance],
        |r| r.get(0),
    )?)
}

impl crate::Store {
    /// SPEC §6.5: the controller-owned idle policy, one pass. A Ready
    /// instance with nothing in flight whose last activity is older than
    /// `ready_idle_ms` parks at its declared tier (a restart-only one, one
    /// whose park the engine refused, or one whose parked charge grew past
    /// its host's bound, ADR 0014 amendment A19, stops instead); a parked instance older
    /// than `parked_idle_ms` stops to reclaim its residual state. Every stop
    /// is ordinary, so automatic activation stays enabled. `activity` is the
    /// router's last request time for an instance generation; `floor` is the
    /// earliest time idleness may be counted from (the worker's start).
    pub fn apply_idle_policy(
        &self,
        s: &CoordinatorSession,
        now: i64,
        policy: IdlePolicy,
        activity: &dyn Fn(&str, i64) -> Option<i64>,
        floor: i64,
    ) -> Result<Vec<IdleAction>, LifecycleError> {
        let mut done = Vec::new();
        if policy.ready_idle_ms.is_none() && policy.parked_idle_ms.is_none() {
            return Ok(done);
        }
        let candidates: Vec<(String, u32, i64, String)> = {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            check_session(&tx, s)?;
            // SPEC §6.5: a warm-residency commitment, or a deployment whose
            // activation is explicit, is never idled. ADR 0031 §6, SPEC §10
            // (amended 2026-10-21): a cancelling lease settled at stop (no
            // idle signal, or cancelled before the engine answered it) does
            // not hold the instance busy; only the stop's verified exit can
            // settle it, so it must not prevent that stop.
            let rows = tx.prepare(&format!(
                "SELECT i.deployment_id,i.instance_index,i.generation,i.observed_state FROM deployment_instances i
                   JOIN deployments d ON d.id=i.deployment_id
                  WHERE d.kind='model' AND d.suspended=0 AND i.state='active' AND i.generation IS NOT NULL
                    AND ((i.observed_state='ready' AND i.dispatch_enabled=1) OR i.observed_state='parked')
                    AND NOT EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.state IN ('queued','running','uncertain'))
                    AND NOT EXISTS(SELECT 1 FROM lifecycle_claims c WHERE c.deployment_id=i.deployment_id AND c.instance_index=i.instance_index)
                    AND NOT EXISTS(SELECT 1 FROM request_leases l WHERE l.deployment_id=i.deployment_id AND l.instance_index=i.instance_index
                                     AND NOT (l.disposition='inflight' AND {}))
                    AND NOT {}
                  ORDER BY i.deployment_id,i.instance_index",
                crate::request_lease_cancellations::cancelling_settled_at_stop("l"),
                crate::switch_state::exempt_clause("i")
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
            rows
        };
        for (deployment, instance, generation, observed) in candidates {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            check_session(&tx, s)?;
            let outcome = idle_one(
                &tx,
                s,
                &deployment,
                instance,
                generation,
                &observed,
                now,
                policy,
                activity,
                floor,
            );
            match outcome {
                Ok(Some(action)) => {
                    tx.commit()?;
                    done.push(action);
                }
                Ok(None) => {}
                Err(LifecycleError::Sql(error)) => return Err(LifecycleError::Sql(error)),
                Err(LifecycleError::CorruptStoredData) => {
                    return Err(LifecycleError::CorruptStoredData)
                }
                // Refused now (a racing start or stop): a later pass decides.
                Err(_) => {}
            }
        }
        Ok(done)
    }
}

#[allow(clippy::too_many_arguments)]
fn idle_one(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    deployment: &str,
    instance: u32,
    generation: i64,
    observed: &str,
    now: i64,
    policy: IdlePolicy,
    activity: &dyn Fn(&str, i64) -> Option<i64>,
    floor: i64,
) -> Result<Option<IdleAction>, LifecycleError> {
    let (source, e, _) = launch(tx, deployment, instance)?;
    if source.generation != generation {
        return Ok(None);
    }
    let parked = observed == "parked";
    let (limit, kinds) = if parked {
        (policy.parked_idle_ms, "'park'")
    } else {
        (policy.ready_idle_ms, "'initialize','restore'")
    };
    let Some(limit) = limit else {
        return Ok(None);
    };
    let since = evidence_since(tx, deployment, instance, kinds)?
        .unwrap_or(floor)
        .max(floor)
        .max(if parked {
            i64::MIN
        } else {
            activity(deployment, generation).unwrap_or(i64::MIN)
        });
    if now.saturating_sub(since) < limit {
        return Ok(None);
    }
    let deadline = now.saturating_add(e.request_deadline_ms);
    let refused_park: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM operations o JOIN lifecycle_runs r ON r.operation_id=o.id
          WHERE o.deployment_id=?1 AND r.instance_index=?2 AND r.generation=?3 AND o.kind='park'
            AND o.state='failed' AND o.error_code IN ('park_refused','park_parked_capacity'))",
        params![deployment, instance, generation],
        |r| r.get(0),
    )?;
    // ADR 0014 amendment A19: a launch whose parked charge grew past its
    // host's bound since its first park stops instead, so its next
    // activation starts a fresh engine.
    // ADR 0033 §7: a restart-park (engine stopped, server kept) parks too,
    // and stays eligible for on-demand activation (T10); it has no parked
    // residue to outgrow.
    let mode = super::lmcache::park_mode(tx, &e, &source.binding_id)?;
    let parkable = mode != super::lmcache::ParkMode::None;
    let growth = if !parked && mode == super::lmcache::ParkMode::Engine && !refused_park {
        super::parked_charge::outgrown(tx, &source, &e)?
    } else {
        None
    };
    // ADR 0033 amendment A15: a server still holding the KV of the engine an
    // earlier restart-park stopped is not parked on again; the instance stops
    // with its server, and its next activation is a new start.
    let held_kv = !parked
        && mode == super::lmcache::ParkMode::EngineStop
        && super::lmcache::kv_held(tx, &source.binding_id)?;
    // SPEC §10 (amended 2026-10-21): a cancelled request the engine never
    // answered settles only at the verified exit, and a park would wait for
    // it forever (SPEC §9.2: unknown work is not quiescence for a park), so
    // the instance stops instead.
    let unanswered = !parked
        && parkable
        && tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM request_leases l WHERE l.deployment_id=?1 AND l.instance_index=?2
                         AND l.disposition='inflight' AND {})",
                crate::request_lease_cancellations::cancelling_settled_at_stop("l")
            ),
            params![deployment, instance],
            |r| r.get::<_, bool>(0),
        )?;
    if !parked && parkable && !refused_park && growth.is_none() && !unanswered && !held_kv {
        let key = format!("idle-park:{generation}:{since}");
        let receipt = crate::Store::instance_park_in_transaction(
            tx, s, "idle", deployment, instance, &key, now, deadline, false,
        )?;
        journal(
            tx,
            &receipt.operation_id,
            "idle_park",
            &format!("deployment {deployment}: instance {instance} was ready and idle since {since}; it parks and stays eligible for on-demand activation"),
        )?;
        return Ok(Some(IdleAction::Parked {
            deployment_id: deployment.into(),
            instance,
            operation_id: receipt.operation_id,
        }));
    }
    let reason = if parked {
        "parked_idle"
    } else if refused_park {
        "ready_idle_park_refused"
    } else if growth.is_some() {
        "ready_idle_parked_growth"
    } else if unanswered {
        "ready_idle_unanswered_cancellation"
    } else if held_kv {
        "ready_idle_held_kv_unreleased"
    } else {
        "ready_idle_restart_only"
    };
    let revision: i64 = tx.query_row(
        "SELECT revision FROM deployments WHERE id=?1",
        [deployment],
        |r| r.get(0),
    )?;
    let receipt = crate::Store::accept_instance_stop_in_transaction(
        tx,
        s,
        "idle",
        &source.fence(),
        &format!("idle-stop:{reason}:{generation}:{since}"),
        now,
        deadline,
        &StopCommand {
            scope: Some(instance_scope(deployment, instance)),
            revision: Some(revision),
        },
    )?;
    let detail = growth
        .as_ref()
        .map(|growth| format!(": {}, so it stops instead of parking and its next activation starts a fresh engine", growth.reason()))
        .unwrap_or_default();
    journal(
        tx,
        &receipt.operation_id,
        "idle_stop",
        &format!("deployment {deployment}: instance {instance} idle since {since} ({reason}){detail}; an ordinary stop leaves it eligible for on-demand activation"),
    )?;
    if growth.is_some() {
        super::parked_charge::mark_stopped(tx, &source, &receipt.operation_id)?;
    }
    if held_kv {
        journal_held_kv_stop(tx, &receipt.operation_id, deployment, instance)?;
    }
    Ok(Some(IdleAction::Stopped {
        deployment_id: deployment.into(),
        instance,
        operation_id: receipt.operation_id,
        reason,
    }))
}

// --- preinitialize ------------------------------------------------------------

fn preinitialize_scope(deployment: &str) -> String {
    residency_scope(deployment, None, "preinitialize")
}

/// The receipt of an open or finished preinitialize operation.
fn preinitialize_receipt(
    tx: &Transaction<'_>,
    operation: &str,
) -> Result<PreinitializeReceipt, LifecycleError> {
    let raw: String = tx
        .query_row(
            "SELECT response_json FROM command_receipts WHERE operation_id=?1 AND command_scope LIKE '%#preinitialize' ORDER BY rowid LIMIT 1",
            [operation],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(LifecycleError::CorruptStoredData)?;
    decode(&raw)
}

impl crate::Store {
    /// SPEC §6.3, §6.5 `preinitialize deployment`: for each instance in turn,
    /// start, verify (Ready is model readiness) and park at the declared tier,
    /// then continue with the next. Refused (`Unsupported`) for a restart-only
    /// deployment or a host that opted out of deep parking: it must fail
    /// rather than claim a restart-only deployment is prewarmed. The worker
    /// advances it (`advance_preinitialize`); an open one is joined.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_preinitialize_command(
        &self,
        s: &CoordinatorSession,
        principal: &str,
        deployment: &str,
        expected_revision: i64,
        key: &str,
        now: i64,
        deadline: i64,
    ) -> Result<PreinitializeReceipt, LifecycleError> {
        super::receipt::check_request(principal, deployment, expected_revision, key, deadline)?;
        if now < 0 || deadline <= now {
            return Err(LifecycleError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let scope = preinitialize_scope(deployment);
        let hash = request_hash(
            principal,
            &scope,
            expected_revision,
            "preinitialize",
            deadline,
        )?;
        if let Some(receipt) = lookup(&tx, principal, &scope, key, &hash)? {
            return Ok(receipt);
        }
        super::receipt::command_revision(&tx, deployment, expected_revision)?;
        super::check_managed_command_target(&tx, deployment)?;
        if !parks(&declared(&tx, deployment)?) {
            return Err(LifecycleError::Unsupported);
        }
        let open: Option<String> = tx
            .query_row(
                "SELECT id FROM operations WHERE deployment_id=?1 AND kind='preinitialize' AND state='running' ORDER BY accepted_at,id LIMIT 1",
                [deployment],
                |r| r.get(0),
            )
            .optional()?;
        let receipt = match open {
            Some(operation) => PreinitializeReceipt {
                joined: true,
                ..preinitialize_receipt(&tx, &operation)?
            },
            None => {
                let operation = ulid::Ulid::new().to_string();
                tx.execute(
                    "INSERT INTO operations(id,deployment_id,kind,state) VALUES(?1,?2,'preinitialize','running')",
                    params![operation, deployment],
                )?;
                journal(
                    &tx,
                    &operation,
                    "preinitialize_accepted",
                    &format!("deployment {deployment}: each instance is started, verified and parked in turn"),
                )?;
                PreinitializeReceipt {
                    operation_id: operation,
                    deployment_id: deployment.into(),
                    revision: expected_revision,
                    accepted_at_ms: now,
                    deadline_ms: deadline,
                    joined: false,
                }
            }
        };
        store_receipt(
            &tx,
            principal,
            &scope,
            key,
            &hash,
            &receipt.operation_id,
            &receipt,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Advance every open preinitialize one step (SPEC §6.5): nothing while
    /// any instance of its deployment has work in flight; otherwise start the
    /// lowest instance that is stopped, or park the lowest that is Ready; done
    /// when every instance the operator did not stop is parked. A start that
    /// does not fit waits (it never displaces active work); a failed start or
    /// a refused park fails the operation, as does its deadline.
    pub fn advance_preinitialize(
        &self,
        s: &CoordinatorSession,
        now: i64,
        eligible: super::placement::Eligible<'_>,
    ) -> Result<Vec<PreinitializeProgress>, LifecycleError> {
        let open: Vec<(String, String)> = {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            check_session(&tx, s)?;
            let rows = tx.prepare(
                "SELECT id,deployment_id FROM operations WHERE kind='preinitialize' AND state='running' ORDER BY accepted_at,id LIMIT 16",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
            rows
        };
        let mut progress = Vec::new();
        for (operation, deployment) in open {
            if let Some(step) = self.advance_one(s, &operation, &deployment, now, eligible)? {
                progress.push(step);
            }
        }
        Ok(progress)
    }

    fn advance_one(
        &self,
        s: &CoordinatorSession,
        operation: &str,
        deployment: &str,
        now: i64,
        eligible: super::placement::Eligible<'_>,
    ) -> Result<Option<PreinitializeProgress>, LifecycleError> {
        let finish = |outcome: &'static str,
                      error: Option<&str>|
         -> Result<Option<PreinitializeProgress>, LifecycleError> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            check_session(&tx, s)?;
            let state = if error.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            one(tx.execute(
                "UPDATE operations SET state=?2,error_code=?3 WHERE id=?1 AND state='running'",
                params![operation, state, error],
            )?)?;
            journal(
                &tx,
                operation,
                &format!("preinitialize_{outcome}"),
                &format!("deployment {deployment}: preinitialize {outcome}"),
            )?;
            tx.commit()?;
            Ok(Some(PreinitializeProgress::Finished {
                operation_id: operation.into(),
                deployment_id: deployment.into(),
                outcome,
            }))
        };
        // (instance, observed, holds a binding, open run, operator stopped, admitting)
        type Row = (u32, String, bool, bool, bool, bool);
        let (receipt, rows): (PreinitializeReceipt, Vec<Row>) = {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            check_session(&tx, s)?;
            let receipt = preinitialize_receipt(&tx, operation)?;
            let rows = tx
                .prepare(
                    "SELECT i.instance_index,i.observed_state,
                            EXISTS(SELECT 1 FROM runtime_bindings b WHERE b.deployment_id=i.deployment_id AND b.instance_index=i.instance_index AND b.state!='released'),
                            EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.state IN ('queued','running','uncertain'))
                              OR i.pending_start_until_ms IS NOT NULL,
                            i.operator_stopped=1, i.admission_enabled=1
                       FROM deployment_instances i WHERE i.deployment_id=?1 AND i.state='active' ORDER BY i.instance_index",
                )?
                .query_map([deployment], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                .collect::<Result<_, _>>()?;
            (receipt, rows)
        };
        if now >= receipt.deadline_ms {
            return finish("deadline", Some("preinitialize_deadline"));
        }
        // Sequential: one instance's work at a time.
        if rows.iter().any(|r| r.3) {
            return Ok(None);
        }
        let Some(next) = rows.iter().find(|r| !r.4 && r.1 != "parked") else {
            return finish("succeeded", None);
        };
        let (instance, observed, holds, _, _, admitting) = next.clone();
        let start_key = format!("preinitialize:{operation}:{instance}:start");
        let park_key = format!("preinitialize:{operation}:{instance}:park");
        let revision = receipt.revision;
        if observed == "ready" && holds {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            check_session(&tx, s)?;
            let park = crate::Store::instance_park_in_transaction(
                &tx,
                s,
                "preinitialize",
                deployment,
                instance,
                &park_key,
                now,
                receipt.deadline_ms,
                false,
            );
            match park {
                // The same key replays an earlier park: one that failed (a
                // refused park, say) fails the preinitialize, never retried.
                Ok(park) => {
                    let state: String = tx.query_row(
                        "SELECT state FROM operations WHERE id=?1",
                        [&park.operation_id],
                        |r| r.get(0),
                    )?;
                    tx.commit()?;
                    if state == "failed" {
                        return finish("park_failed", Some("preinitialize_park_failed"));
                    }
                    Ok(Some(PreinitializeProgress::Parking {
                        operation_id: operation.into(),
                        deployment_id: deployment.into(),
                        instance,
                    }))
                }
                Err(LifecycleError::Unsupported) => {
                    drop(tx);
                    finish("unsupported", Some("unsupported_parking"))
                }
                Err(LifecycleError::Sql(error)) => Err(LifecycleError::Sql(error)),
                Err(_) => Ok(None),
            }
        } else if observed == "stopped" && !holds {
            let accepted = {
                let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
                check_session(&tx, s)?;
                let scope = instance_scope(deployment, instance);
                tx.query_row(
                    "SELECT operation_id FROM command_receipts WHERE principal_id='preinitialize' AND command_scope=?1 AND idempotency_key=?2",
                    params![scope, start_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            };
            if let Some(start) = accepted {
                // This preinitialize already started the instance; it is
                // stopped again, so that start failed or was stopped.
                let _ = start;
                if !admitting {
                    return finish("start_failed", Some("preinitialize_start_failed"));
                }
                return finish("start_stopped", Some("preinitialize_interrupted"));
            }
            match self.accept_scoped_start_command(
                s,
                "preinitialize",
                deployment,
                super::placement::StartScope::Instance(instance),
                revision,
                &start_key,
                now,
                receipt.deadline_ms,
                eligible,
            ) {
                Ok(start) => Ok(Some(PreinitializeProgress::Started {
                    operation_id: operation.into(),
                    deployment_id: deployment.into(),
                    instance: {
                        let _ = start;
                        instance
                    },
                })),
                // SPEC §6.5: deferred while it would displace active work.
                Err(LifecycleError::CapacityBlocked(_)) => Ok(None),
                Err(LifecycleError::RevisionConflict) => {
                    finish("revision_changed", Some("preinitialize_revision_changed"))
                }
                Err(LifecycleError::Sql(error)) => Err(LifecycleError::Sql(error)),
                Err(LifecycleError::CorruptStoredData) => Err(LifecycleError::CorruptStoredData),
                Err(_) => Ok(None),
            }
        } else {
            // Failed or uncertain launch: the operator resolves it.
            finish("blocked", Some("preinitialize_instance_unavailable"))
        }
    }
}

#[cfg(test)]
#[path = "park_tests.rs"]
mod tests;
