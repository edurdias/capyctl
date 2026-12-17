//! ADR 0013 §4, §9 (unit I2): placing an instance and accepting its start.
//!
//! Placement runs in the same transaction that accepts the start: the host is
//! chosen from the allowed hosts the revision resolved on that are eligible
//! now, against the durable ledger as each host's admission sees it plus every
//! start accepted but not yet armed there, so two placements in one command do
//! not both count the same headroom. The chosen host, its devices and the
//! instance's generation are written with the start. ADR 0007's full check —
//! fresh observations and the ledger epoch — still runs when the start arms,
//! against exactly the host chosen here; nothing is ever placed over budget.
//!
//! Owner decision Q5: an explicit start targets every instance; an on-demand
//! start brings up one instance (the lowest-index one the operator did not
//! stop that fits) and starts the rest only where they fit, never queueing
//! them. Nothing here evicts anything: with no automatic switching yet (W10),
//! an instance that fits nowhere is left for its deadline with a capacity
//! diagnostic.
use super::*;
use crate::instances::{draw_generation, instance_owner_id};
use crate::resource_ledger::{read_snapshot, scoped_to_domain_hosts};
use keystone_config::instances::{Placement, PlacementStrategy};
use keystone_domain::resources::MemoryLimit;
use keystone_scheduler::device_choice::DeviceOption;
use keystone_scheduler::placement::{fits_group, place, HostCandidate, HostKvRemedy, Strategy};
use std::collections::BTreeSet;

/// Which hosts are eligible now (W12: a live reconciled session, approved
/// configuration and a matching profile build). `None` means the caller has no
/// eligibility source (the embedded host, which is its own), and every
/// resolving host is a candidate.
pub type Eligible<'a> = Option<&'a BTreeSet<String>>;

/// What preparing one instance for a start found.
pub(crate) enum Prepared {
    /// The instance has a start in flight: join it.
    Joined(DeploymentFence),
    /// The instance holds a runtime that is not a start (Ready, stopping).
    Running,
    /// The instance was placed and fenced for a fresh start, with the change
    /// of tensor-parallel size its `topology: auto` journals once the start
    /// is accepted (ADR 0035 §1a).
    Placed(DeploymentFence, Option<TopologyChange>),
    /// No allowed host can take it now; the closed diagnostic, each host's
    /// reason naming the limit it hit, the diagnostic as `last_error`
    /// records it (the code, naming the host-KV limit when that alone
    /// refused every host), and (#241) whether every refusing host refused
    /// with the need above a managed limit, so no eviction can place it.
    Unplaceable(&'static str, String, String, bool),
}

/// [`Prepared::Unplaceable`] for a refusal first judged `code`, as `refused`
/// (judged again with parked capacity reclaimable) explains it.
fn unplaced(
    code: &'static str,
    refused: &keystone_scheduler::placement::Unplaceable,
    hosts: &[HostCandidate],
    owner: &str,
) -> Prepared {
    let reason = if refused.code() == code {
        refused.reason(hosts, owner)
    } else {
        code.to_owned()
    };
    Prepared::Unplaceable(
        code,
        refused.detail(hosts, owner),
        reason,
        refused.beyond_limits(hosts),
    )
}

pub(super) fn strategy(placement: &Placement) -> Strategy {
    match placement.strategy {
        PlacementStrategy::Spread => Strategy::Spread,
        PlacementStrategy::Pack => Strategy::Pack,
    }
}

/// Every start accepted but not yet armed, as a charge on the host its
/// instance was placed on, keyed by the instance's owner id. Owner decision
/// 2026-09-23: it is charged its steady (Ready) footprint. Its startup peak is
/// serialized behind other starts on that host by the activation gate, so
/// placement only has to know the host can hold everything once Ready.
pub(super) fn pending_charges(
    tx: &Transaction<'_>,
) -> Result<Vec<(String, String, PhaseFootprint)>, LifecycleError> {
    let rows: Vec<(String, String)> = tx
        .prepare(
            "SELECT s.id,s.step_json FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind='initialize' AND s.state='planned' AND s.grant_id IS NULL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut charges = Vec::new();
    for (_, raw) in rows {
        let plan: Plan = decode(&raw)?;
        let Some(e) = schedulable_snapshot(&plan.effective_json)? else {
            continue; // No grant, and this engine cannot launch.
        };
        charges.push((
            e.host.name.clone(),
            plan.owner(),
            // ADR 0033 §6: with the LMCache charge the start was granted.
            super::startup::steady(tx, &plan, &e)?,
        ));
    }
    Ok(charges)
}

/// ADR 0013 §4 step 1: every allowed host the revision resolved on, with what
/// its admission would see.
pub(super) fn candidates(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    eligible: Eligible<'_>,
    reclaim_parked: bool,
) -> Result<Vec<HostCandidate>, LifecycleError> {
    // ADR 0018 §4: each host's row also names the runtime profile the
    // revision resolved with there, so a retiring profile is excluded below.
    let hosts: Vec<(String, String, Option<String>)> = tx
        .prepare(
            "SELECT h.host_id, h.effective_json,
                    COALESCE(json_extract(h.source_json,'$.runtime_profile'),
                             (SELECT json_extract(s.config_json,'$.runtime_profile') FROM managed_configuration_sources s
                               WHERE s.deployment_id=h.deployment_id AND s.revision=h.revision))
               FROM host_effective_revisions h
              WHERE h.deployment_id=?1 AND h.revision=?2 AND h.outcome='resolved' ORDER BY h.host_id",
        )?
        .query_map(params![deployment_id, revision], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let ledger = read_snapshot(tx).map_err(resource)?;
    let pending = pending_charges(tx)?;
    let mut candidates = Vec::new();
    for (host, raw, profile) in hosts {
        let Some(e) = schedulable_snapshot(&raw)? else {
            continue;
        };
        let Some(policy) = read_selected_policy(tx, &e.host.name).map_err(resource)? else {
            continue;
        };
        let limits = memory_limits(&policy);
        let mut scoped =
            scoped_to_domain_hosts(tx, &ledger, limits.iter().map(|l| l.domain.as_str()))
                .map_err(resource)?;
        // Owner decision 2026-09-23: a launch still starting is judged at the
        // footprint it drops to at Ready; the gate orders the startup peaks.
        super::startup::steady_view(tx, &mut scoped)?;
        for (on, owner, footprint) in &pending {
            if *on == e.host.name && !scoped.owners.contains_key(owner) {
                scoped.owners.insert(owner.clone(), footprint.clone());
            }
        }
        // SPEC §6.5 (W5): parked capacity is reclaimable. When nothing fits
        // as the ledger stands, a host full only of parked instances still
        // fits; the start reclaims the least recently parked ones before it
        // arms (`park::reclaim_for_start`), each leaving the ledger only on
        // its own verified cleanup.
        if reclaim_parked {
            for owner in super::park::reclaimable_parked_owners(tx)? {
                scoped.owners.remove(&owner);
            }
        }
        let instances_here: u32 = tx.query_row(
            "SELECT COUNT(*) FROM deployment_instances i WHERE i.deployment_id=?1 AND i.instance_index!=?2 AND i.host_id=?3
               AND (EXISTS(SELECT 1 FROM runtime_bindings b WHERE b.deployment_id=i.deployment_id AND b.instance_index=i.instance_index AND b.state!='released')
                    OR EXISTS(SELECT 1 FROM lifecycle_runs r WHERE r.deployment_id=i.deployment_id AND r.instance_index=i.instance_index AND r.state NOT IN ('succeeded','failed')))",
            params![deployment_id, instance, host],
            |r| r.get(0),
        )?;
        // An enrolled host whose agent holds one journal claim at a time (an
        // agent that does not advertise per-launch claims) cannot take a
        // second launch while it runs any retained one. A host advertising
        // per-launch claims (SPEC §§3.1, 7.3) co-hosts other deployments,
        // judged by the fit below and again by the host itself. One that
        // advertises only per-launch claims (journal v4) still cannot run two
        // instances of one deployment, because its journal fences each
        // deployment's commands by the highest generation it has seen, so the
        // older instance's commands would be refused as stale. A host that
        // fences per instance (journal v5, ADR 0013 §4, owner decision P1)
        // co-hosts instances of one deployment too, judged by fit alone.
        // The embedded host can run several launches of any kind.
        //
        // ADR 0028 §5, §11: a group's binding names only its head's ingress,
        // so every member host is read from the group's members: a member not
        // yet settled on its own host's evidence (reserved, dispatching,
        // launched or uncertain) holds that host as a retained launch does.
        // Uncertainty keeps accounting: an uncertain member still occupies it.
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM enrolled_hosts WHERE host_id=?1)
                AND (EXISTS(SELECT 1 FROM remote_binding_ingress r JOIN runtime_bindings b ON b.id=r.binding_id
                            WHERE r.host_id=?1 AND b.state!='released'
                              AND NOT (b.deployment_id=?2 AND b.instance_index=?3)
                              AND (?4=0 OR (?4=1 AND b.deployment_id=?2)))
                     OR EXISTS(SELECT 1 FROM deployment_instances i JOIN runtime_bindings b
                               ON b.deployment_id=i.deployment_id AND b.instance_index=i.instance_index
                            WHERE i.host_id=?1 AND b.state!='released'
                              AND NOT (i.deployment_id=?2 AND i.instance_index=?3)
                              AND (?4=0 OR (?4=1 AND i.deployment_id=?2)))
                     OR EXISTS(SELECT 1 FROM group_members m
                            WHERE m.host_id=?1 AND m.state!='settled'
                              AND NOT (m.deployment_id=?2 AND m.instance_index=?3)
                              AND (?4=0 OR (?4=1 AND m.deployment_id=?2))))",
            params![
                host,
                deployment_id,
                instance,
                // 0: one claim at a time; 1: per launch; 2: per instance.
                tx.query_row(
                    "SELECT COALESCE(MAX(CASE mode WHEN 'per_instance' THEN 2 WHEN 'per_launch' THEN 1 ELSE 0 END),0)
                       FROM host_launch_claims WHERE host_id=?1",
                    [&host],
                    |r| r.get::<_, i64>(0),
                )?
            ],
            |r| r.get(0),
        )?;
        let (device_options, preferred_device) =
            device_options(tx, deployment_id, revision, instance, &host)?;
        let mut candidate = candidate(
            tx,
            deployment_id,
            revision,
            instance,
            &e,
            &policy,
            limits,
            scoped,
            device_options,
            preferred_device,
        )?;
        candidate.occupied = occupied;
        // ADR 0018 §4: exclude a retiring or absent profile, without stopping
        // anything already placed.
        candidate.eligible &= eligible.is_none_or(|set| set.contains(&host))
            && match &profile {
                Some(profile) => crate::profile_retirement::profile_placeable(tx, &host, profile)?,
                None => true,
            };
        candidate.instances_here = instances_here;
        candidates.push(candidate);
    }
    Ok(candidates)
}

fn memory_limits(policy: &ResourcePolicySnapshot) -> Vec<MemoryLimit> {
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

/// ADR 0040 §9: a preview and a stored start build the same candidate,
/// including the startup charge, LMCache pool, capability gates and chosen N.
#[allow(clippy::too_many_arguments)]
fn candidate(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    e: &EffectiveDeployment,
    policy: &ResourcePolicySnapshot,
    limits: Vec<MemoryLimit>,
    scoped: keystone_domain::resources::LedgerSnapshot,
    device_options: Vec<DeviceOption>,
    preferred_device: Option<String>,
) -> Result<HostCandidate, LifecycleError> {
    let host = &e.host.name;
    // Owner decision 2026-09-23: the instance's own startup peak, or the
    // whole managed limit for a solo first start.
    let (footprint, whole_host, lmcache_bytes) =
        super::startup::startup_footprint(tx, deployment_id, revision, instance, host, e)?;
    // ADR 0035 §1a: only the chosen N's sets are placement options.
    let pick = match e.topology.as_ref().and_then(|t| t.auto.as_ref()) {
        Some(table) => auto_pick(
            tx,
            deployment_id,
            revision,
            e,
            table,
            &limits,
            device_options,
            preferred_device,
        )?,
        None => AutoPick {
            tensor_parallel: e.local_tensor_parallel(),
            options: device_options,
            preferred: preferred_device,
            refusal: None,
        },
    };
    // ADR 0030 §1, ADR 0036 §1, ADR 0041 §1, ADR 0031 §9: the current
    // host must serve the deployment's API and engine. The embedded host
    // is this build and serves them.
    let declared = |capability: &str| {
        tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM enrolled_hosts WHERE host_id=?1)
                 OR EXISTS(SELECT 1 FROM host_versions v, json_each(v.capabilities_json) c
                            WHERE v.host_id=?1 AND c.value=?2)",
            params![host, capability],
            |r| r.get::<_, bool>(0),
        )
    };
    let serves_api = api_capability(e.api).map_or(Ok(true), declared)?
        && (e.profile.engine != keystone_config::engine_policy::Engine::Custom
            || declared(keystone_config::custom::CAPABILITY)?);
    // ADR 0039 §§4, 15: native TensorFold needs its own host capability,
    // and retention: zero refuses its compaction and disk-writing options.
    let native_gate = if e.profile.engine == keystone_config::engine_policy::Engine::Tensorfold
        && e.profile.line.is_native()
    {
        use keystone_config::tensorfold_native::{placement_refusal, HOST_CAPABILITY};
        let (_, host_retention) = host_lmcache_settings(tx, host, e)?;
        let has_native = declared(HOST_CAPABILITY)?;
        let args: Vec<String> = e
            .profile
            .args
            .iter()
            .chain(e.engine_config.extra_args())
            .cloned()
            .collect();
        placement_refusal(&args, host_retention, |name| {
            name == HOST_CAPABILITY && has_native
        })
    } else {
        None
    };
    // ADR 0033 §§9, 10, 13: judge LMCache and retention against the host's
    // current publication and declaration, just as a start does.
    let gate = {
        use keystone_config::lmcache::{placement_refusal, CAPABILITY, RETENTION_CAPABILITY};
        let (host_lmcache, host_retention) = host_lmcache_settings(tx, host, e)?;
        let has_lmcache = declared(CAPABILITY)?;
        let has_retention = declared(RETENTION_CAPABILITY)?;
        placement_refusal(
            e.lmcache,
            e.retention,
            host_lmcache,
            host_retention,
            |name| match name {
                CAPABILITY => has_lmcache,
                RETENTION_CAPABILITY => has_retention,
                _ => false,
            },
        )
    }
    .map(|code| (code, None))
    .or(native_gate)
    .or(pick.refusal)
    // ADR 0035 §11: several GPUs need the local-TP capability.
    .or((pick.tensor_parallel > 1
        && !declared(keystone_config::topology::LOCAL_TP_CAPABILITY)?)
    .then_some((keystone_config::topology::LOCAL_TP_CAPABILITY_MISSING, None)));
    // ADR 0033 §6, ADR 0025 amendment of 2026-10-23: name the same host-KV
    // setting and LMCache pool remedy a start's refusal names.
    let host_kv_remedy = {
        let kv = |f: &PhaseFootprint| -> i64 {
            f.allocations
                .iter()
                .map(|a| a.host_kv_bytes)
                .fold(0, i64::saturating_add)
        };
        let declared = kv(&super::phase(&e.resources.cold, ResourcePhase::Cold));
        HostKvRemedy {
            standalone: !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM enrolled_hosts WHERE host_id=?1)",
                [host],
                |r| r.get::<_, bool>(0),
            )?,
            lmcache_pool: kv(&footprint) > declared,
            declared: declared > 0,
        }
    };
    Ok(HostCandidate {
        gate: gate.as_ref().map(|(code, _)| *code),
        gate_detail: gate.and_then(|(_, detail)| detail),
        host_kv_remedy,
        lmcache_bytes,
        device_options: pick.options,
        preferred_device: pick.preferred,
        occupied: false,
        whole_host,
        eligible: serves_api,
        host_id: host.clone(),
        instances_here: 0,
        footprint,
        limits,
        ledger: scoped,
        max_parked: policy.controls.max_parked as usize,
    })
}

/// ADR 0035 §§1a, 11, 13: the placement refusals of a deployment on several
/// GPUs of one host, reported with their own code like ADR 0033's gates,
/// never as a generic capacity block.
pub(super) const PLACEMENT_REFUSALS: [&str; 4] = [
    keystone_config::topology::LOCAL_TP_CAPABILITY_MISSING,
    keystone_scheduler::placement::INSUFFICIENT_GPUS,
    keystone_scheduler::placement::INSUFFICIENT_DEVICE_MEMORY,
    "checkpoint_digest_pending",
];

/// What one host offers an instance once its tensor-parallel size is known.
struct AutoPick {
    /// The size it runs at on this host: the revision's own, or (ADR 0035
    /// §1a) the one `topology: auto` chose here.
    tensor_parallel: u32,
    /// The GPU sets of that size the host resolved the revision on.
    options: Vec<DeviceOption>,
    /// The instance's last set, when it is one of them.
    preferred: Option<String>,
    /// The closed refusal of this host and what it names, when `auto` can
    /// choose no size here.
    refusal: Option<(&'static str, Option<String>)>,
}

/// ADR 0035 §1a: choose N for a `topology: auto` revision on one host (`e`,
/// the host's own row, carries the candidate table): the smallest candidate
/// whose per-GPU charge, with the startup peak measured at that N when one
/// is recorded, every GPU of some set of N identical GPUs holds within its
/// managed limit now (`limits`, the host's current policy), never its free
/// memory: a busy card is evicted for at that N, it never pushes N up. Then
/// only that N's sets are placement options, and the last set only when it
/// is one of them. Weights not yet measured choose no N: the host is refused
/// `checkpoint_digest_pending`, the condition an unmeasured checkpoint waits
/// on (ADR 0014 §7). No size fitting refuses the host
/// `insufficient_device_memory` or `insufficient_gpus`, naming what would
/// fit ([`keystone_config::effective::auto_refusal`]).
#[allow(clippy::too_many_arguments)]
fn auto_pick(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    e: &keystone_config::effective::EffectiveDeployment,
    table: &keystone_config::effective::AutoTable,
    limits: &[MemoryLimit],
    mut options: Vec<DeviceOption>,
    preferred: Option<String>,
) -> Result<AutoPick, LifecycleError> {
    use keystone_config::effective::{auto_gpus, auto_refusal, choose_tensor_parallel, AutoChoice};
    let mut gpus = auto_gpus(&e.host);
    if gpus.is_empty() {
        // A unified host has one GPU domain: `auto` is N = 1 there.
        return Ok(AutoPick {
            tensor_parallel: 1,
            options,
            preferred,
            refusal: None,
        });
    }
    for gpu in &mut gpus {
        if let Some(limit) = e
            .host
            .devices
            .get(&gpu.id)
            .and_then(|device| limits.iter().find(|l| l.domain == device.domain))
        {
            gpu.managed_limit = limit.managed_bytes;
        }
    }
    let mut peaks = std::collections::BTreeMap::new();
    for candidate in &table.candidates {
        let n = candidate.tensor_parallel;
        if let Some(peak) = super::startup::measured_device_peak(tx, deployment_id, revision, e, n)?
        {
            peaks.insert(n, peak);
        }
    }
    let measured = |n: u32| peaks.get(&n).copied();
    match choose_tensor_parallel(table, &gpus, &measured) {
        AutoChoice::Chosen {
            tensor_parallel, ..
        } => {
            if !options.is_empty() {
                options.retain(|o| o.domains.len() == tensor_parallel as usize);
            }
            let preferred = preferred.filter(|p| options.iter().any(|o| &o.device == p));
            Ok(AutoPick {
                tensor_parallel,
                options,
                preferred,
                refusal: None,
            })
        }
        AutoChoice::Unmeasured => Ok(AutoPick {
            tensor_parallel: 1,
            options,
            preferred,
            refusal: Some((
                "checkpoint_digest_pending",
                Some("topology: auto chooses its tensor-parallel size once the checkpoint's weights are measured".into()),
            )),
        }),
        AutoChoice::NoFit => {
            let (code, text) = auto_refusal(table, &gpus, &measured);
            Ok(AutoPick {
                tensor_parallel: 1,
                options,
                preferred,
                refusal: Some((code, Some(text))),
            })
        }
    }
}

/// ADR 0033 §§9, 10: `host`'s `lmcache` and `retention` now: as its current
/// approved publication states them, or for standalone's embedded host (it
/// publishes no approved document) as the role last started with them. The
/// settings a revision was resolved under (`e.host`) are read only for a
/// host with neither, which no running role is.
pub(super) fn host_lmcache_settings(
    tx: &rusqlite::Connection,
    host: &str,
    e: &keystone_config::effective::EffectiveDeployment,
) -> Result<
    (
        keystone_config::lmcache::HostLmcache,
        keystone_config::lmcache::Retention,
    ),
    LifecycleError,
> {
    let published: Option<String> = tx
        .query_row(
            "SELECT config_json FROM approved_host_publications WHERE host_id=?1",
            [host],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(document) = published {
        return Ok(keystone_config::lmcache::host_settings(
            &serde_json::from_str(&document).map_err(|_| LifecycleError::CorruptStoredData)?,
        ));
    }
    let embedded: Option<(String, String)> = tx
        .query_row(
            "SELECT lmcache,retention FROM embedded_host_settings WHERE host_id=?1",
            [host],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match embedded {
        Some((lmcache, retention)) => Ok((
            serde_json::from_value(serde_json::Value::String(lmcache))
                .map_err(|_| LifecycleError::CorruptStoredData)?,
            serde_json::from_value(serde_json::Value::String(retention))
                .map_err(|_| LifecycleError::CorruptStoredData)?,
        )),
        None => Ok((e.host.lmcache, e.host.retention)),
    }
}

/// ADR 0019 (discrete GPU design §7): the GPUs of `host` the instance may
/// run on, each with the startup footprint it resolved to there, and the GPU
/// it last ran on when that was on this host (ADR 0013 §4 step 5). Empty when
/// the host offered no GPU choice for the revision (a unified host, a pinned
/// device, explicit resources). ADR 0035 §2: on several GPUs each option is a
/// set, keyed by its GPUs in rank order, and the preference is the last set.
fn device_options(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    host: &str,
) -> Result<(Vec<DeviceOption>, Option<String>), LifecycleError> {
    let rows: Vec<(String, String)> = tx
        .prepare(
            "SELECT device,effective_json FROM host_device_effective_revisions
              WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 ORDER BY device",
        )?
        .query_map(params![deployment_id, revision, host], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut options = Vec::with_capacity(rows.len());
    for (device, raw) in rows {
        let on_device =
            decode_effective_snapshot(&raw).map_err(|_| LifecycleError::CorruptStoredData)?;
        options.push(device_option(
            tx,
            deployment_id,
            revision,
            instance,
            device,
            &on_device,
        )?);
    }
    if options.is_empty() {
        return Ok((options, None));
    }
    let preferred: Option<String> = tx
        .query_row(
            "SELECT COALESCE(device_set,device) FROM deployment_instances WHERE deployment_id=?1 AND instance_index=?2 AND host_id=?3",
            params![deployment_id, instance, host],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok((options, preferred))
}

/// ADR 0019 §7, ADR 0033 §6: every device option carries its actual startup
/// and LMCache charge, in both a preview and a stored placement.
fn device_option(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    device: String,
    e: &EffectiveDeployment,
) -> Result<DeviceOption, LifecycleError> {
    let domains = keystone_config::instances::set_ids(&device)
        .into_iter()
        .map(|id| e.host.devices.get(id).map(|p| p.domain.clone()))
        .collect::<Option<Vec<_>>>()
        .ok_or(LifecycleError::CorruptStoredData)?;
    let (footprint, _, _) =
        super::startup::startup_footprint(tx, deployment_id, revision, instance, &e.host.name, e)?;
    Ok(DeviceOption {
        device,
        domains,
        footprint,
    })
}

fn selected_footprint<'a>(
    candidate: &'a HostCandidate,
    device: Option<&str>,
) -> Result<&'a PhaseFootprint, LifecycleError> {
    match device {
        Some(device) => candidate
            .device_options
            .iter()
            .find(|option| option.device == device)
            .map(|option| &option.footprint)
            .ok_or(LifecycleError::CorruptStoredData),
        None => Ok(&candidate.footprint),
    }
}

/// Shared ownership predicate over `instance_runtime i`. Ready/live ownership
/// is expected, unlike retained ownership whose outcome is uncertain. An
/// active group plan is healthy only while every member is launched in this
/// instance's current generation. Snapshot hints reuse this in their batched
/// read; it grants no lifecycle authority.
pub(crate) const ALREADY_RUNNING: &str =
    "i.lifecycle='active' AND i.desired_state='ready' AND i.observed_state='ready'
     AND i.admission_enabled=1 AND i.dispatch_enabled=1 AND i.suspended=0
     AND EXISTS(SELECT 1 FROM runtime_bindings b
       WHERE b.deployment_id=i.id AND b.instance_index=i.instance_index
         AND b.revision=i.revision AND b.state='live')
     AND NOT EXISTS(SELECT 1 FROM runtime_bindings held
       WHERE held.deployment_id=i.id AND held.instance_index=i.instance_index
         AND held.state NOT IN ('live','released'))
     AND NOT EXISTS(SELECT 1 FROM lifecycle_runs r
       WHERE r.deployment_id=i.id AND r.instance_index=i.instance_index
         AND r.state NOT IN ('succeeded','failed'))
     AND NOT EXISTS(SELECT 1 FROM request_leases l
       WHERE l.deployment_id=i.id AND l.instance_index=i.instance_index AND l.disposition='uncertain')
     AND NOT EXISTS(SELECT 1 FROM group_plans g
       WHERE g.deployment_id=i.id AND g.instance_index=i.instance_index AND g.state!='settled'
         AND (g.generation!=i.current_generation OR EXISTS(
           SELECT 1 FROM group_members m WHERE m.deployment_id=g.deployment_id
             AND m.instance_index=g.instance_index AND m.generation=g.generation AND m.state!='launched')))";

fn already_running(
    tx: &Transaction<'_>,
    deployment: &str,
    instance: u32,
) -> Result<bool, LifecycleError> {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "SELECT EXISTS(SELECT 1 FROM instance_runtime i
               WHERE i.id=?1 AND i.instance_index=?2 AND {ALREADY_RUNNING})"
        )
    });
    Ok(tx.query_row(&SQL, params![deployment, instance], |r| r.get(0))?)
}

/// ADR 0013 §4, §5: get instance `instance` ready for a start: join a start in
/// flight, or place it and fence it on the deployment's current revision with
/// its own generation (drawn from the deployment's counter the first time).
pub(crate) fn prepare(
    tx: &Transaction<'_>,
    deployment_id: &str,
    instance: u32,
    eligible: Eligible<'_>,
) -> Result<Prepared, LifecycleError> {
    type Row = (Option<i64>, Option<i64>, Option<String>, String);
    let row: Option<Row> = tx
        .query_row(
            "SELECT revision,generation,host_id,state FROM deployment_instances WHERE deployment_id=?1 AND instance_index=?2",
            params![deployment_id, instance],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (revision, generation, last_host, lifecycle) = row.ok_or(LifecycleError::NotFound)?;
    if lifecycle != "active" {
        return Err(LifecycleError::Conflict);
    }
    let in_flight: Option<(i64, i64)> = tx
        .query_row(
            "SELECT r.revision,r.generation FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id
              WHERE r.deployment_id=?1 AND r.instance_index=?2 AND o.kind='initialize' AND r.state IN ('queued','running','uncertain')",
            params![deployment_id, instance],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((revision, generation)) = in_flight {
        let declared: i64 = tx.query_row(
            "SELECT revision FROM deployments WHERE id=?1",
            [deployment_id],
            |r| r.get(0),
        )?;
        // ADR 0013 §7 (Q8): a replaced Initialize must stop before the new
        // revision starts. Joining a closed old plan reports a stale fence
        // instead of the retained ownership that is actually blocking it.
        // Count-only revisions still share and join their original runtime.
        if crate::instances::runtime_revision(tx, deployment_id, revision)?
            != crate::instances::runtime_revision(tx, deployment_id, declared)?
        {
            return Ok(Prepared::Running);
        }
        return Ok(Prepared::Joined(DeploymentFence {
            deployment_id: deployment_id.into(),
            revision,
            generation,
        }));
    }
    let holds: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE deployment_id=?1 AND instance_index=?2 AND state!='released')
             OR EXISTS(SELECT 1 FROM lifecycle_runs WHERE deployment_id=?1 AND instance_index=?2 AND state NOT IN ('succeeded','failed'))",
        params![deployment_id, instance],
        |r| r.get(0),
    )?;
    if holds {
        return Ok(Prepared::Running);
    }
    let current: i64 = tx.query_row(
        "SELECT revision FROM deployments WHERE id=?1",
        [deployment_id],
        |r| r.get(0),
    )?;
    crate::Store::check_engine_support(tx, deployment_id, current)?;
    // MG14: measurement can refuse every host's provisional revision.
    // Check its recorded reason before placement turns the empty candidate
    // set into a generic capacity block. Retained and joined launches above
    // keep their existing behavior.
    crate::checkpoint_digests::admit_start(tx, deployment_id, current)?;
    // ADR 0028 §5: a group has fixed hosts; placement only validates that
    // its member fits on every one of them.
    if let Some(shape) = super::worker::group_shape(tx, deployment_id, current)? {
        return prepare_group(
            tx,
            deployment_id,
            instance,
            current,
            generation,
            &shape.hosts,
            eligible,
        );
    }
    let spec = tx
        .query_row(
            "SELECT placement_json FROM deployment_revision_instances WHERE deployment_id=?1 AND revision=?2",
            params![deployment_id, current],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|json| serde_json::from_str::<Placement>(&json))
        .transpose()
        .map_err(|_| LifecycleError::CorruptStoredData)?
        .unwrap_or_default();
    let owner = instance_owner_id(deployment_id, instance);
    let hosts = candidates(tx, deployment_id, current, instance, eligible, false)?;
    let chosen = match place(
        &hosts,
        &owner,
        strategy(&spec),
        spec.max_per_host,
        last_host.as_deref(),
    ) {
        Ok(chosen) => chosen,
        // SPEC §6.5 (W5): only when nothing fits without it is parked
        // capacity counted as reclaimable.
        Err(unplaceable) => {
            let hosts = candidates(tx, deployment_id, current, instance, eligible, true)?;
            match place(
                &hosts,
                &owner,
                strategy(&spec),
                spec.max_per_host,
                last_host.as_deref(),
            ) {
                Ok(chosen) => chosen,
                Err(reclaimed) => {
                    return Ok(unplaced(unplaceable.code(), &reclaimed, &hosts, &owner))
                }
            }
        }
    };
    // ADR 0019: on a multi-GPU host, the revision as resolved on the GPU
    // placement chose; the instance records it with its host.
    let (raw, _) = frozen_on_device(
        tx,
        deployment_id,
        current,
        Some(&chosen.host_id),
        chosen.device.as_deref(),
    )?;
    let e = decode_effective_snapshot(&raw).map_err(|_| LifecycleError::CorruptStoredData)?;
    let devices = serde_json::to_string(&e.selected_devices)
        .map_err(|_| LifecycleError::CorruptStoredData)?;
    // A stopped instance keeps the generation its stop moved it to on the
    // same host. One that never ran, or that moves to another host, draws a
    // fresh one from the deployment's counter: a host agent fences each
    // deployment's commands by the highest generation it has seen, so an
    // older generation arriving at a new host would be refused as stale.
    // ADR 0013 §5 (I2 hazard): the same holds on its own host when that host
    // fences per deployment (an enrolled host without per-instance fencing)
    // and another instance of the deployment has drawn a newer generation,
    // which that host may have seen. A host that fences per instance compares
    // only this instance's own, monotonic, generations.
    let _ = revision;
    let per_deployment_fence: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM enrolled_hosts WHERE host_id=?1)
            AND NOT EXISTS(SELECT 1 FROM host_launch_claims WHERE host_id=?1 AND mode='per_instance')",
        [&chosen.host_id],
        |r| r.get(0),
    )?;
    let newest: i64 = tx.query_row(
        "SELECT MAX(current_generation,COALESCE((SELECT MAX(generation) FROM deployment_instances WHERE deployment_id=?1),0)) FROM deployments WHERE id=?1",
        [deployment_id],
        |r| r.get(0),
    )?;
    let generation = match generation {
        Some(generation)
            if last_host
                .as_deref()
                .is_none_or(|last| last == chosen.host_id.as_str())
                && !(per_deployment_fence && generation < newest) =>
        {
            generation
        }
        _ => draw_generation(tx, deployment_id)?,
    };
    // ADR 0035 §2: the chosen set in rank order and its size N, beside the
    // GPU of rank 0 (`device`, the single GPU's key as before). The set's key
    // is what its frozen revision is kept under on the host.
    let n = e.local_tensor_parallel();
    let (device, device_set) = match chosen.device.as_deref() {
        Some(key) if n > 1 => (
            keystone_config::instances::set_ids(key)
                .first()
                .map(|id| (*id).to_owned()),
            Some(key.to_owned()),
        ),
        Some(key) => (Some(key.to_owned()), None),
        None if n > 1 => (
            None,
            Some(keystone_config::instances::set_key(
                &e.selected_devices
                    .iter()
                    .map(|claim| claim.id.clone())
                    .collect::<Vec<_>>(),
            )),
        ),
        None => (None, None),
    };
    // ADR 0035 §1a: a start under `topology: auto` that chose a different N
    // than the instance's previous start journals both sizes.
    let (previous, auto): (Option<u32>, bool) = tx.query_row(
        "SELECT i.tensor_parallel,
                EXISTS(SELECT 1 FROM host_effective_revisions h
                        WHERE h.deployment_id=i.deployment_id AND h.revision=?3 AND h.host_id=?4
                          AND json_type(h.effective_json,'$.topology.auto')='object')
           FROM deployment_instances i WHERE i.deployment_id=?1 AND i.instance_index=?2",
        params![deployment_id, instance, current, chosen.host_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let changed = previous
        .filter(|previous| auto && *previous != n)
        .map(|previous| TopologyChange {
            instance,
            generation,
            host: chosen.host_id.clone(),
            previous,
            chosen: n,
            devices: e.selected_devices.iter().map(|d| d.id.clone()).collect(),
        });
    one(tx.execute(
        "UPDATE deployment_instances SET revision=?3,generation=?4,host_id=?5,device_json=?6,device=?7,
                device_set=?8,tensor_parallel=?9,placed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE deployment_id=?1 AND instance_index=?2",
        params![
            deployment_id,
            instance,
            current,
            generation,
            chosen.host_id,
            devices,
            device,
            device_set,
            n
        ],
    )?)?;
    Ok(Prepared::Placed(
        DeploymentFence {
            deployment_id: deployment_id.into(),
            revision: current,
            generation,
        },
        changed,
    ))
}

/// ADR 0035 §1a: an instance under `topology: auto` whose start chose a
/// tensor-parallel size other than its previous start's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopologyChange {
    instance: u32,
    generation: i64,
    host: String,
    previous: u32,
    chosen: u32,
    devices: Vec<String>,
}

impl TopologyChange {
    /// Journal `topology_auto_changed` on the start `operation` that made the
    /// choice, with the management event of the same name, in the start's
    /// own transaction (ADR 0035 §13: an event, no exit code).
    pub(crate) fn record(
        &self,
        tx: &Transaction<'_>,
        deployment_id: &str,
        operation: &str,
    ) -> Result<(), LifecycleError> {
        let local = |id: &str| {
            id.rsplit('/')
                .next()
                .filter(|_| id.starts_with("host/"))
                .unwrap_or(id)
                .to_owned()
        };
        let devices: Vec<String> = self.devices.iter().map(|id| local(id)).collect();
        super::park::journal(
            tx,
            operation,
            "topology_auto_changed",
            &format!(
                "deployment {deployment_id}: instance {} under topology: auto chose tensor_parallel {} on host {} ({}), where its previous start chose {}",
                self.instance,
                self.chosen,
                self.host,
                devices.join(", "),
                self.previous
            ),
        )?;
        crate::events::append_event(
            tx,
            &crate::events::EventMetadata::TopologyAutoChanged {
                deployment_id: deployment_id.into(),
                instance_index: self.instance,
                generation: self.generation,
                host_id: self.host.clone(),
                previous_tensor_parallel: self.previous,
                tensor_parallel: self.chosen,
                devices,
            },
        )
        .map(drop)
        .map_err(|_| LifecycleError::CorruptStoredData)
    }
}

/// ADR 0028 §5: place group instance `instance` on its named `hosts` (rank
/// order): each host is judged for its own member's reservation (the cold
/// footprint the group's activation charges it), as that host's admission
/// sees it, and the start is accepted only when every host takes its member.
/// Nothing chooses a host and no host is recorded on the instance: the
/// group's activation reserves every member on its own host.
fn prepare_group(
    tx: &Transaction<'_>,
    deployment_id: &str,
    instance: u32,
    revision: i64,
    generation: Option<i64>,
    hosts: &[String],
    eligible: Eligible<'_>,
) -> Result<Prepared, LifecycleError> {
    let owners: std::collections::BTreeMap<String, String> = hosts
        .iter()
        .enumerate()
        .map(|(rank, host)| {
            (
                host.clone(),
                crate::groups::member_owner_id(deployment_id, instance, rank as u32),
            )
        })
        .collect();
    let members = |reclaim_parked: bool| -> Result<Vec<HostCandidate>, LifecycleError> {
        let mut hosts = candidates(
            tx,
            deployment_id,
            revision,
            instance,
            eligible,
            reclaim_parked,
        )?;
        hosts.retain(|c| owners.contains_key(&c.host_id));
        for c in &mut hosts {
            let (raw, _) = frozen_on_host(tx, deployment_id, revision, Some(&c.host_id))?;
            let e =
                decode_effective_snapshot(&raw).map_err(|_| LifecycleError::CorruptStoredData)?;
            c.footprint = super::phase(&e.resources.cold, ResourcePhase::Cold);
            c.whole_host = false;
            c.device_options.clear();
        }
        Ok(hosts)
    };
    if let Err(unplaceable) = fits_group(&members(false)?, &owners) {
        // SPEC §6.5 (W5): only when nothing fits without it is parked
        // capacity counted as reclaimable.
        let reclaimed = members(true)?;
        if let Err(still) = fits_group(&reclaimed, &owners) {
            let head = hosts
                .first()
                .and_then(|h| owners.get(h))
                .cloned()
                .unwrap_or_default();
            return Ok(unplaced(unplaceable.code(), &still, &reclaimed, &head));
        }
    }
    let generation = match generation {
        Some(generation) => generation,
        None => draw_generation(tx, deployment_id)?,
    };
    one(tx.execute(
        "UPDATE deployment_instances SET revision=?3,generation=?4,
                placed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE deployment_id=?1 AND instance_index=?2",
        params![deployment_id, instance, revision, generation],
    )?)?;
    Ok(Prepared::Placed(
        DeploymentFence {
            deployment_id: deployment_id.into(),
            revision,
            generation,
        },
        None,
    ))
}

/// Record a capacity diagnostic (`reason`, a closed code with its detail
/// where it has one), and keep the start pending until `until`.
pub(crate) fn defer(
    tx: &Transaction<'_>,
    deployment_id: &str,
    instance: u32,
    reason: &str,
    until: Option<i64>,
) -> Result<(), LifecycleError> {
    tx.execute(
        "UPDATE deployment_instances SET last_error=?3,
                pending_start_until_ms=CASE WHEN ?4 IS NULL THEN pending_start_until_ms ELSE ?4 END
          WHERE deployment_id=?1 AND instance_index=?2",
        params![
            deployment_id,
            instance,
            format!("placement: {reason}"),
            until
        ],
    )?;
    Ok(())
}

/// Which instances a start command targets (owner decision Q5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartScope {
    /// `start deployment`: every active instance; one that fits nowhere now
    /// stays pending until the command's deadline.
    All,
    /// On-demand activation: one instance the operator did not stop, then the
    /// rest only where they fit now.
    OnDemand,
    /// `start instance <n>`.
    Instance(u32),
}

/// The active instance indices of a deployment, lowest first.
fn active(
    tx: &Transaction<'_>,
    deployment_id: &str,
    stoppable: bool,
) -> Result<Vec<u32>, LifecycleError> {
    Ok(tx
        .prepare(
            "SELECT instance_index FROM deployment_instances WHERE deployment_id=?1 AND state='active'
               AND (?2=0 OR operator_stopped=0) ORDER BY instance_index",
        )?
        .query_map(params![deployment_id, stoppable], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

impl crate::Store {
    /// ADR 0013 §4 step 1: the allowed hosts that resolved the deployment's
    /// current revision, the ones placement considers. Owner decision
    /// 2026-09-25: a start refused because none of them is eligible names them.
    pub fn resolved_hosts(&self, deployment_id: &str) -> Result<Vec<String>, LifecycleError> {
        Ok(self
            .conn
            .prepare(
                "SELECT h.host_id FROM host_effective_revisions h JOIN deployments d ON d.id=h.deployment_id
                  WHERE h.deployment_id=?1 AND h.revision=d.revision AND h.outcome='resolved' ORDER BY h.host_id",
            )?
            .query_map([deployment_id], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Accept the start of the instances `scope` names in one transaction and
    /// return the start a caller observes: the first instance's, joined or new.
    /// Starts of the other instances are their own operations, accepted in the
    /// same transaction. `Err(CapacityBlocked)` when nothing could be started
    /// because no allowed host fits.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accept_scoped_start_in_transaction(
        tx: &Transaction<'_>,
        s: &CoordinatorSession,
        deployment_id: &str,
        scope: StartScope,
        now: i64,
        deadline: i64,
        eligible: Eligible<'_>,
    ) -> Result<Start, LifecycleError> {
        let targets = match scope {
            StartScope::All => active(tx, deployment_id, false)?,
            StartScope::OnDemand => active(tx, deployment_id, true)?,
            StartScope::Instance(k) => vec![k],
        };
        if targets.is_empty() {
            return Err(LifecycleError::Disabled);
        }
        let mut first: Option<Start> = None;
        let mut all_running = true;
        let mut refusal: Option<LifecycleError> = None;
        let mut blocked = false;
        // SPEC §14: why the first instance that fit nowhere was refused.
        let mut detail: Option<String> = None;
        // Owner decision 2026-09-23: whether every instance that fit nowhere
        // was refused only because its solo first start needs an empty host.
        let mut needs_empty_host = true;
        // Owner decision 2026-09-25: whether every instance that fit nowhere
        // was refused only because no allowed host is eligible now. That is
        // reported as `HostIneligible`, never masked as a capacity block.
        let mut only_ineligible = true;
        // ADR 0033 §§9, 10, 13: the gate code every instance that fit nowhere
        // was refused with, when they all were; reported as that code, never
        // masked as a capacity block or a generic ineligible host.
        let mut gated: Option<Option<&'static str>> = None;
        // SPEC §14 (#241): whether every instance that fit nowhere was
        // refused with its need above a managed limit on every host.
        let mut beyond_limits = true;
        for instance in targets {
            // Q5: on demand, one instance is brought up; the rest only fill in
            // where they fit, so a failure to fit is not queued for them.
            let filling = scope == StartScope::OnDemand && first.is_some();
            // Each instance's placement and start commit together or not at
            // all: a refused start undoes what placing it wrote (its host,
            // devices and any freshly drawn generation), while the other
            // instances' starts in this command stand.
            tx.execute_batch("SAVEPOINT scoped_start_instance")?;
            let prepared = match prepare(tx, deployment_id, instance, eligible) {
                Ok(prepared) => prepared,
                Err(error) => {
                    undo_instance(tx)?;
                    return Err(error);
                }
            };
            let mut undo = false;
            match prepared {
                Prepared::Joined(fence) => {
                    all_running = false;
                    match Self::accept_start_in_transaction(
                        tx, s, &fence, now, deadline, true, None,
                    ) {
                        Ok(start) => {
                            first.get_or_insert(start);
                        }
                        Err(error) => {
                            undo = true;
                            refusal.get_or_insert(error);
                        }
                    }
                }
                Prepared::Running => {
                    if scope != StartScope::OnDemand
                        && !already_running(tx, deployment_id, instance)?
                    {
                        all_running = false;
                        refusal.get_or_insert(LifecycleError::RuntimeRetained);
                    }
                }
                Prepared::Placed(fence, changed) => {
                    all_running = false;
                    match Self::accept_start_in_transaction(
                        tx, s, &fence, now, deadline, true, None,
                    )
                    .and_then(|start| {
                        if let Some(changed) = &changed {
                            changed.record(tx, deployment_id, &start.operation_id)?;
                        }
                        Ok(start)
                    }) {
                        Ok(start) => {
                            first.get_or_insert(start);
                        }
                        Err(error) if filling => {
                            undo = true;
                            let _ = error;
                        }
                        Err(error) => {
                            undo = true;
                            refusal.get_or_insert(error);
                        }
                    }
                }
                Prepared::Unplaceable(code, why, reason, beyond) => {
                    all_running = false;
                    blocked = true;
                    detail.get_or_insert(why);
                    needs_empty_host &= code == "startup_requires_empty_host";
                    only_ineligible &= code == "host_ineligible";
                    beyond_limits &= beyond;
                    let gate = (keystone_config::lmcache::PLACEMENT_REFUSALS.contains(&code)
                        || keystone_config::tensorfold_native::PLACEMENT_REFUSALS.contains(&code)
                        || PLACEMENT_REFUSALS.contains(&code))
                    .then_some(code);
                    gated = match gated {
                        None => Some(gate),
                        Some(seen) => Some(seen.filter(|_| seen == gate)),
                    };
                    let until = (scope != StartScope::OnDemand).then_some(deadline);
                    if !filling {
                        defer(tx, deployment_id, instance, &reason, until)?;
                    }
                }
            }
            if undo {
                undo_instance(tx)?;
            } else {
                tx.execute_batch("RELEASE scoped_start_instance")?;
            }
            if scope == StartScope::OnDemand && first.is_none() && refusal.is_some() {
                // An instance whose start is refused for its own reason does
                // not stop another from being chosen.
                refusal = None;
            }
        }
        let gate = gated.flatten();
        match first {
            Some(start) => Ok(start),
            None if all_running && scope != StartScope::OnDemand => {
                Err(LifecycleError::AlreadyRunning)
            }
            None if blocked && refusal.is_none() && needs_empty_host => {
                Err(LifecycleError::StartupRequiresEmptyHost)
            }
            None if blocked && refusal.is_none() && only_ineligible => {
                Err(LifecycleError::HostIneligible)
            }
            None if blocked && refusal.is_none() && gate.is_some() => {
                Err(LifecycleError::PlacementRefused(format!(
                    "{}: no allowed host can run the deployment as declared ({})",
                    gate.unwrap_or_default(),
                    detail.unwrap_or_default()
                )))
            }
            None if blocked && refusal.is_none() && beyond_limits => Err(
                LifecycleError::CapacityBeyondLimit(detail.unwrap_or_default()),
            ),
            None if blocked && refusal.is_none() => Err(LifecycleError::CapacityBlocked(detail)),
            None => Err(refusal.unwrap_or(LifecycleError::CapacityBlocked(detail))),
        }
    }
}

/// Undo and end the savepoint one instance's placement and start ran under.
fn undo_instance(tx: &Transaction<'_>) -> Result<(), LifecycleError> {
    tx.execute_batch("ROLLBACK TO scoped_start_instance; RELEASE scoped_start_instance")?;
    Ok(())
}

/// A reconciliation start's deadline: the pending deadline, bounded by the
/// revision's own request deadline as resolved on the chosen host.
pub(crate) fn bounded_deadline(
    tx: &Transaction<'_>,
    fence: &DeploymentFence,
    now: i64,
    deadline: i64,
) -> Result<i64, LifecycleError> {
    let (_, e) = effective(tx, fence)?;
    Ok(deadline.min(now.saturating_add(e.request_deadline_ms)))
}

/// The host capability a revision's API needs to be placed (ADR 0030 §1,
/// ADR 0036 §1); chat needs none.
fn api_capability(api: keystone_config::effective::DeploymentApi) -> Option<&'static str> {
    use keystone_config::effective::DeploymentApi;
    match api {
        DeploymentApi::Chat => None,
        DeploymentApi::Decisions => Some(keystone_config::decisions::HOST_CAPABILITY),
        DeploymentApi::Embeddings => Some(keystone_config::embeddings::HOST_CAPABILITY),
        // ADR 0041 §1: custom engine capability alone is insufficient.
        DeploymentApi::Extractions => Some(keystone_config::extractions::HOST_CAPABILITY),
        // ADR 0053 §1: custom engine capability alone is insufficient.
        DeploymentApi::Videos => Some(keystone_config::videos::HOST_CAPABILITY),
    }
}

#[cfg(test)]
mod api_capability_tests {
    use super::api_capability;
    use keystone_config::effective::DeploymentApi;

    // T47 (ADR 0036 §1): an embeddings revision is placed only on a host
    // that declared `embeddings`, not one that declared only `decisions`.
    #[test]
    fn each_api_needs_its_own_host_capability() {
        assert_eq!(api_capability(DeploymentApi::Chat), None);
        assert_eq!(api_capability(DeploymentApi::Decisions), Some("decisions"));
        assert_eq!(
            api_capability(DeploymentApi::Embeddings),
            Some("embeddings")
        );
        // T50: extraction needs its own declaration, not just custom engines.
        assert_eq!(
            api_capability(DeploymentApi::Extractions),
            Some("extractions")
        );
    }
}

/// ADR 0040 §9: a deployment check's answer for one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedFit {
    /// It fits beside everything the host holds now.
    Fits,
    /// It fits the host's managed memory, but not beside what the host
    /// holds now; the models to switch out are not named.
    NeedsRoom(Option<String>),
    /// It cannot fit the host even empty: the limit, worded as a start's
    /// placement refusal names it.
    DoesNotFit(String),
    /// The host has no current resource policy (it has not reported its
    /// memory).
    NoObservations,
}

/// ADR 0040 §9: whether a resolution `e` of an unstored deployment (with its
/// per-GPU resolutions `devices`, discrete GPU design §7) fits its host, by
/// the same ledger, limits and fit rule a start's placement judges
/// ([`candidates`]): against what the host holds now, then against the host
/// empty. Reads only; nothing is reserved or recorded.
pub(crate) fn check_fit(
    tx: &Transaction<'_>,
    e: &EffectiveDeployment,
    devices: &[(String, serde_json::Value, EffectiveDeployment)],
    observations: &[keystone_domain::resources::MemoryObservation],
    residents: &[keystone_domain::resources::ProcessResident],
    now_ms: i64,
) -> Result<CheckedFit, LifecycleError> {
    use keystone_scheduler::residency::{admit_phase, validate_admission_context};
    use keystone_scheduler::sequence::forecast_removal;

    let host = &e.host.name;
    let Some(policy) = read_selected_policy(tx, host).map_err(resource)? else {
        return Ok(CheckedFit::NoObservations);
    };
    let limits = memory_limits(&policy);
    let ledger = read_snapshot(tx).map_err(resource)?;
    let mut scoped = scoped_to_domain_hosts(tx, &ledger, limits.iter().map(|l| l.domain.as_str()))
        .map_err(resource)?;
    super::startup::steady_view(tx, &mut scoped)?;
    for (on, owner, footprint) in pending_charges(tx)? {
        if on == *host && !scoped.owners.contains_key(&owner) {
            scoped.owners.insert(owner, footprint);
        }
    }
    // No stored deployment can have an empty id. Reuse the startup/LMCache
    // construction without borrowing measurements or fallbacks from one.
    const UNSTORED: &str = "";
    const OWNER: &str = "deployment-check";
    let options = devices
        .iter()
        .map(|(device, _, on_device)| device_option(tx, UNSTORED, 0, 0, device.clone(), on_device))
        .collect::<Result<_, _>>()?;
    let mut candidate = candidate(
        tx, UNSTORED, 0, 0, e, &policy, limits, scoped, options, None,
    )?;
    let mut floors = super::observed_floors(
        tx,
        &candidate.ledger,
        OWNER,
        &policy,
        observations,
        residents,
    )?;
    let context = AdmissionContext::new(
        observations,
        &candidate.limits,
        now_ms,
        policy.controls.observation_ttl_ms,
        candidate.max_parked,
    )
    .with_resident_floors(&floors);
    // SPEC §7.2: a policy alone cannot stand in for a current physical
    // observation. Missing, stale or malformed evidence is unknown.
    if validate_admission_context(&candidate.ledger, context).is_err() {
        return Ok(CheckedFit::NoObservations);
    }
    let choose = |candidate: &HostCandidate| {
        place(
            std::slice::from_ref(candidate),
            OWNER,
            Strategy::Spread,
            None,
            None,
        )
    };
    let mut free_memory_reason = None;
    if let Ok(placed) = choose(&candidate) {
        let next = selected_footprint(&candidate, placed.device.as_deref())?;
        match admit_phase(&candidate.ledger, OWNER, next, context) {
            Ok(()) => return Ok(CheckedFit::Fits),
            Err(keystone_domain::resources::ResourceError::InsufficientAvailable(shortfall))
                if shortfall
                    .outside_processes
                    .as_ref()
                    .is_some_and(|outside| !outside.processes.is_empty()) =>
            {
                // ADR 0035 §8 / SPEC §7.2: preserve the actual observed-free
                // refusal for downstream fit output, not a managed-limit guess.
                free_memory_reason = Some(shortfall.to_string());
            }
            Err(_) => {}
        }
    }
    // ADR 0007: forecasting an empty host restores only resident bytes the
    // same process sample attributes to its owners, never their reservations.
    // Actual cleanup must still be verified before any real start can arm.
    let mut empty_observations = observations.to_vec();
    while let Some(owner) = candidate.ledger.owners.keys().next().cloned() {
        forecast_removal(
            &mut candidate.ledger,
            &mut empty_observations,
            &mut floors,
            &owner,
        );
    }
    let placed = match choose(&candidate) {
        Ok(placed) => placed,
        Err(refused) => {
            return Ok(CheckedFit::DoesNotFit(format!(
                "{}: {}",
                refused.code(),
                refused.detail(std::slice::from_ref(&candidate), OWNER)
            )));
        }
    };
    let next = selected_footprint(&candidate, placed.device.as_deref())?;
    let context = AdmissionContext::new(
        &empty_observations,
        &candidate.limits,
        now_ms,
        policy.controls.observation_ttl_ms,
        candidate.max_parked,
    )
    .with_resident_floors(&floors);
    Ok(match admit_phase(&candidate.ledger, OWNER, next, context) {
        Ok(()) => CheckedFit::NeedsRoom(free_memory_reason),
        Err(error) => CheckedFit::DoesNotFit(error.to_string()),
    })
}

#[cfg(test)]
mod check_tests {
    use super::*;
    use keystone_domain::resources::MemoryObservation;
    use serde_json::json;

    fn fixture() -> (
        crate::Store,
        CoordinatorSession,
        serde_json::Value,
        serde_json::Value,
    ) {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/f2-deployment.json"
        ))
        .unwrap();
        let store = crate::Store::open_in_memory().unwrap();
        let session = store.begin_coordinator_session().unwrap();
        (
            store,
            session,
            fixture["deployment"].clone(),
            fixture["host"].clone(),
        )
    }

    // T29: ADR 0040 §9 uses start's physical free-memory admission, not just
    // its managed limit, and preserves the exact refusal figures.
    #[test]
    fn low_observed_free_memory_does_not_fit_with_the_start_limit() {
        let (store, session, config, host) = fixture();
        let effective = keystone_config::effective::resolve_effective(&config, &host).unwrap();
        let observations = [MemoryObservation {
            outside_processes: Some(keystone_domain::resources::OutsideProcesses {
                complete: false,
                processes: vec![keystone_domain::resources::OutsideProcess {
                    pid: 42,
                    name: Some("python".into()),
                    bytes: 8 << 30,
                    keystone_state_dir: Some("/srv/other".into()),
                    other_keystone: true,
                }],
                remainder: None,
            }),
            domain: "unified".into(),
            capacity_bytes: 64 << 30,
            available_bytes: 20 << 30,
            sampled_at_ms: 100,
        }];
        store
            .import_resource_policy(&session, &effective.host, &observations, 100)
            .unwrap();
        let checked = {
            let tx =
                Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred).unwrap();
            check_fit(&tx, &effective, &[], &observations, &[], 100).unwrap()
        };
        let receipt = store
            .create_stopped_managed_configuration(
                &session,
                "owner",
                "physical-fit",
                &json!({"config": config}).to_string(),
                &host,
                100,
            )
            .unwrap();
        let start = store
            .accept_start(
                &session,
                &DeploymentFence {
                    deployment_id: receipt.deployment_id,
                    revision: receipt.revision,
                    generation: receipt.generation,
                },
                100,
                100_100,
            )
            .unwrap();
        let policy = store
            .resource_policy(&effective.host.name)
            .unwrap()
            .unwrap();
        let limits = memory_limits(&policy);
        let error = store
            .arm_step(
                &session,
                &start.step_id,
                AdmissionContext::new(
                    &observations,
                    &limits,
                    100,
                    policy.controls.observation_ttl_ms,
                    policy.controls.max_parked as usize,
                ),
            )
            .unwrap_err();
        let LifecycleError::Rejected(reason) = error else {
            panic!("expected physical capacity refusal, got {error:?}");
        };
        assert!(reason.contains("insufficient_memory"), "{reason}");
        assert!(
            reason.contains("PID 42 python (8.0 GiB; another Keystone, state dir /srv/other)"),
            "{reason}"
        );
        assert_eq!(checked, CheckedFit::DoesNotFit(reason));
    }

    // T29: without fresh evidence a persisted policy is not an observation.
    #[test]
    fn missing_or_stale_physical_evidence_is_unknown() {
        let (store, session, config, host) = fixture();
        let effective = keystone_config::effective::resolve_effective(&config, &host).unwrap();
        let observations = [MemoryObservation {
            outside_processes: None,
            domain: "unified".into(),
            capacity_bytes: 64 << 30,
            available_bytes: 60 << 30,
            sampled_at_ms: 100,
        }];
        store
            .import_resource_policy(&session, &effective.host, &observations, 100)
            .unwrap();
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred).unwrap();
        assert_eq!(
            check_fit(&tx, &effective, &[], &[], &[], 100).unwrap(),
            CheckedFit::NoObservations
        );
        assert_eq!(
            check_fit(&tx, &effective, &[], &observations, &[], 10_000).unwrap(),
            CheckedFit::NoObservations
        );
    }
}
