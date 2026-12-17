//! Owner decision 2026-09-23: the startup memory budget.
//!
//! A launch's memory peaks while it initializes (weights read through
//! transient buffers, kernel compilation, graph capture) and settles at its
//! steady request once Ready. The measured peak leaves out the samples taken
//! while a kernel build ran (ADR 0014 amendment A12). Admission reserves the
//! startup peak as the cold phase from arm until Ready (ADR 0007 already distinguishes cold from
//! ready), and the Ready completion replaces it with the steady footprint.
//!
//! The peak is, in order of preference:
//!
//! 1. declared as `engine_config.memory.startup` (or as the cold phase of a
//!    declared `resources:` block), which is the operator's and never replaced;
//! 2. measured by a first run on the host, recorded with a versioned evidence
//!    identity and its deployment/revision provenance when it reached Ready. On one pool
//!    (unified memory) it is the largest drop in the host's published memory
//!    availability while an uncontended Initialize ran. On a discrete GPU
//!    (ADR 0019 §3) the card and host RAM are measured apart, from what the
//!    launch's own processes held: the GPU memory the driver attributes to
//!    them on the card, their resident pages in host RAM. Each domain's
//!    estimate is replaced once that domain is measured;
//! 3. the placeholder `max(request + graphs, weights × 2.25 + margin)` the
//!    revision was resolved with (ADR 0014 amendment A8 adds the graphs;
//!    amendments A21 and A22 size vLLM's eager loader as
//!    `min(weights × 3.6, weights + 32 GiB)` instead of `weights × 2.25`)
//!    (`keystone_config::effective::default_startup_bytes`).
//!
//! A start freezes the measured peak it will reserve into its plan when it is
//! accepted, so every later check of that start (arm, cleanup, release) sees
//! the same footprint even if a new measurement is recorded meanwhile.
//!
//! Placement judges an instance's startup peak against every other launch's
//! steady footprint: launches still in their startup phase will drop to it.
//! The per-host activation gate (`Store::startup_gate`, called from the
//! coordinator's scheduler, ADR 0015) then holds a start whose peak does not
//! fit beside the current reservations and the peaks of starts already in
//! flight on that host, until one of them reaches Ready. A start that would
//! not fit even then is not held: its arm refuses it as before. Where an
//! SGLang launch is involved, starts on one host are serialized through their
//! startup phase whatever the peaks (`sglang_startup_contended`).
use super::*;
use keystone_config::effective::{
    startup_budget, startup_measure, StartupMeasure, StartupOverLimit, StartupProvenance,
};
use keystone_scheduler::placement::{fits, HostRefusal};
use std::collections::{BTreeMap, BTreeSet};

/// The registered executable and build label, retained for status and parked
/// accounting. This is not an observed installation-content digest.
pub(crate) fn installation(e: &EffectiveDeployment) -> String {
    format!("{}@{}", e.profile.executable, e.profile.build_fingerprint)
}

const EVIDENCE_VERSION: u32 = 1;

/// SPEC §§8.1, 17; ADR 0014 draft A24: identify only facts this path has.
/// No deployment name, revision, routes, setting provenance or estimated cold
/// budget participates. A label is not checkpoint content. The drafter has no
/// separately measured digest yet (ADR 0008), so a launch with one cannot reuse
/// evidence. Observed installation content and driver versions are not carried
/// by this path; registered build and opaque host fingerprints are not substitutes.
fn evidence_key(e: &EffectiveDeployment, model_digest: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    keystone_config::effective::declared_checkpoint_digest(model_digest)?;
    if e.model.draft.is_some()
        || e.drafter_location().is_some()
        || e.host.name.is_empty()
        || e.host.hardware_fingerprint.is_empty()
        || e.host.environment_fingerprint.is_empty()
        || e.profile.executable.is_empty()
        || e.profile.build_fingerprint.is_empty()
    {
        return None;
    }
    let mut settings = serde_json::to_value(&e.engine_config).ok()?;
    let object = settings.as_object_mut()?;
    object.remove("provenance");
    object.remove("device_request_floor_pct");
    let memory = object.get_mut("memory")?.as_object_mut()?;
    for estimate in [
        "startup_bytes",
        "startup_graphs_bytes",
        "startup_eager_cap_bytes",
    ] {
        memory.remove(estimate);
    }
    let devices: BTreeMap<_, _> = e
        .selected_devices
        .iter()
        .map(|claim| {
            let device = e.host.devices.get(&claim.id)?;
            Some((
                &claim.id,
                (
                    &device.domain,
                    &device.physical_gpu_uuid,
                    &device.product_name,
                ),
            ))
        })
        .collect::<Option<_>>()?;
    let mut allocations = BTreeMap::new();
    for allocation in &e.resources.ready.allocations {
        let domain = e.host.domains.get(&allocation.domain)?;
        let entry = allocations.entry(&allocation.domain).or_insert((
            0_i64,
            0_i64,
            domain.memory,
            &domain.device,
        ));
        entry.0 = entry.0.saturating_add(allocation.bytes);
        entry.1 = entry.1.saturating_add(allocation.host_kv_bytes);
    }
    let mut material = serde_json::json!({
        "version": EVIDENCE_VERSION,
        "model_digest": model_digest,
        "host": e.host.name,
        "hardware": e.host.hardware_fingerprint,
        "environment": e.host.environment_fingerprint,
        "device_inventory": e.host.device_inventory_digest,
        "devices": devices,
        "device_ranks": e.selected_devices,
        "tensor_parallel": e.local_tensor_parallel(),
        "engine": e.profile.engine,
        "executable": e.profile.executable,
        "registered_build": e.profile.build_fingerprint,
        "args": e.profile.args,
        "engine_env": e.engine_env.values(),
        "cuda_home": e.profile.cuda_home,
        "custom": e.profile.custom,
        "line": e.profile.line,
        "native": e.profile.native,
        "lmcache": e.profile.lmcache,
        "lmcache_mode": e.lmcache,
        "lmcache_pool_bytes": e.lmcache_pool_bytes,
        "host_lmcache": e.host.lmcache,
        "retention": e.retention,
        "host_retention": e.host.retention,
        "api": e.api,
        "residency": e.residency,
        "settings": settings,
        "ready": allocations,
    });
    // Preserve the versioned encoding even if another dependency enables
    // serde_json's insertion-order feature, including nested manifest values.
    material.sort_all_objects();
    Some(format!(
        "sha256:{:x}",
        Sha256::digest(material.to_string().as_bytes())
    ))
}

fn recorded_evidence_key(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
) -> rusqlite::Result<Option<String>> {
    let digest: Option<String> = tx
        .query_row(
            "SELECT digest FROM checkpoint_digests
         WHERE deployment_id=?1 AND revision=?2 AND state='recorded'",
            params![deployment_id, revision],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(digest.and_then(|digest| evidence_key(e, &digest)))
}

fn total(footprint: &keystone_config::effective::PhaseFootprint) -> i64 {
    footprint.allocations.iter().fold(0_i64, |sum, allocation| {
        sum.saturating_add(allocation.bytes)
    })
}

/// SPEC §§8.1, 17: maxima are shared across revisions and deployments only
/// within this versioned identity, host, TP size and memory domain. Legacy or
/// incomplete identities never match. This sizes reservations, not readiness.
fn measured_peaks(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
) -> Result<BTreeMap<String, i64>, LifecycleError> {
    let Some(key) = recorded_evidence_key(tx, deployment_id, revision, e)? else {
        return Ok(BTreeMap::new());
    };
    Ok(tx
        .prepare(
            "SELECT domain,MAX(peak_bytes) FROM startup_measurements
              WHERE evidence_version=?1 AND evidence_key=?2 AND host_id=?3
                AND tensor_parallel=?4 AND peak_bytes>0 GROUP BY domain",
        )?
        .query_map(
            params![
                EVIDENCE_VERSION,
                key,
                e.host.name,
                e.local_tensor_parallel()
            ],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?
        .collect::<Result<_, _>>()?)
}

/// Whether `domain` is one of the host's discrete GPUs.
fn is_device(e: &EffectiveDeployment, domain: &str) -> bool {
    e.host
        .domains
        .get(domain)
        .is_some_and(|d| d.memory == keystone_config::effective::DomainMemory::Device)
}

/// ADR 0035 §§1a, 3: each candidate uses its own resolved layout, including
/// candidates of `topology: auto` stored beside the host's canonical revision.
pub(super) fn measured_device_peak(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
    n: u32,
) -> Result<Option<i64>, LifecycleError> {
    let mut rows = BTreeMap::new();
    if n == e.local_tensor_parallel() {
        rows = measured_peaks(tx, deployment_id, revision, e)?;
    } else {
        let snapshots: Vec<String> = tx
            .prepare(
                "SELECT effective_json FROM host_device_effective_revisions
             WHERE deployment_id=?1 AND revision=?2 AND host_id=?3",
            )?
            .query_map(params![deployment_id, revision, e.host.name], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for raw in snapshots {
            let Ok(candidate) = decode_effective_snapshot(&raw) else {
                continue;
            };
            if candidate.local_tensor_parallel() == n {
                for (domain, peak) in measured_peaks(tx, deployment_id, revision, &candidate)? {
                    let current = rows.entry(domain).or_insert(0);
                    *current = (*current).max(peak);
                }
            }
        }
    }
    Ok(rows
        .into_iter()
        .filter(|(domain, _)| is_device(e, domain))
        .map(|(_, peak)| peak)
        .max())
}

/// The pool a single-allocation placeholder is measured on (unified memory).
fn pool(e: &EffectiveDeployment) -> Option<String> {
    match startup_measure(e) {
        Some(StartupMeasure::Pool { domain }) => Some(domain),
        _ => None,
    }
}

/// The bytes the Ready phase charges on `domain`.
fn ready_on(e: &EffectiveDeployment, domain: &str) -> i64 {
    e.resources
        .ready
        .allocations
        .iter()
        .filter(|a| a.domain == domain)
        .fold(0_i64, |sum, a| sum.saturating_add(a.bytes))
}

/// The measured startup bytes a new start of this revision freezes into its
/// plan when the revision's own budget is only a placeholder: on one pool the
/// measured peak, never below the steady footprint (`.0`); on a discrete GPU
/// each measured domain's peak, never below that domain's steady charge
/// (`.1`, ADR 0019 §3). `(None, empty)` keeps the revision's cold phase.
pub(super) fn frozen_startup(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
) -> Result<(Option<i64>, BTreeMap<String, i64>), LifecycleError> {
    let Some(measure) = startup_measure(e) else {
        return Ok((None, BTreeMap::new()));
    };
    let measured = measured_peaks(tx, deployment_id, revision, e)?;
    Ok(match measure {
        StartupMeasure::Pool { domain } => (
            measured
                .get(&domain)
                .map(|peak| (*peak).max(total(&e.resources.ready))),
            BTreeMap::new(),
        ),
        StartupMeasure::Domains { device, host } => {
            // ADR 0035 §3 / ADR 0014 draft A24: within this identity's GPU
            // set, apply the largest per-GPU peak to every GPU; on one GPU
            // retain that GPU's domain-specific peak.
            let n = e.local_tensor_parallel();
            // T54 / A25: a declared fixed-share peak is the card's
            // immutable charge, not the independent host-memory budget.
            let declared_card = e.engine_config.memory().share.is_some()
                && startup_budget(e).provenance == StartupProvenance::Declared;
            let (device_peak, devices) = if declared_card {
                (None, Vec::new())
            } else if n > 1 {
                (
                    measured
                        .iter()
                        .filter(|(domain, _)| is_device(e, domain))
                        .map(|(_, peak)| *peak)
                        .max(),
                    keystone_config::effective::startup_device_domains(e),
                )
            } else {
                (measured.get(&device).copied(), vec![device])
            };
            let mut domains = BTreeMap::new();
            if let Some(peak) = device_peak {
                for domain in devices {
                    let bytes = peak.max(ready_on(e, &domain));
                    domains.insert(domain, bytes);
                }
            }
            if let Some(peak) = measured.get(&host) {
                domains.insert(host.clone(), (*peak).max(ready_on(e, &host)));
            }
            (None, domains)
        }
    })
}

// ADR 0019 amendment 2026-11-30 / T54: a pending digest already has a
// bounded stat-walk size. Both memory shapes use it before the first load.
fn known_weights(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT COALESCE(
            (SELECT weights_bytes FROM checkpoint_digests
              WHERE deployment_id=?1 AND revision=?2 AND state='recorded'),
            (SELECT z.weights_bytes FROM checkpoint_sizes z JOIN checkpoint_digests c
               ON c.deployment_id=z.deployment_id AND c.revision=z.revision
              WHERE z.deployment_id=?1 AND z.revision=?2 AND c.state='pending'))",
        params![deployment_id, revision],
        |r| r.get(0),
    )
    .optional()
    .map(Option::flatten)
}

fn host_placeholder(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
) -> Result<Option<(String, i64)>, LifecycleError> {
    if !matches!(startup_measure(e), Some(StartupMeasure::Domains { .. })) {
        return Ok(None);
    }
    let weights = match e.engine_config.memory().checkpoint_weights_bytes() {
        Some(weights) => Some(weights),
        None => known_weights(tx, deployment_id, revision)?,
    };
    match keystone_config::effective::estimated_startup_host(e, weights)
        .map_err(|error| LifecycleError::Rejected(error.to_string()))?
    {
        Some(estimate) => Ok(Some(estimate)),
        // A declared card request can start before its digest is complete,
        // but must not freeze a flat host charge before even the stat walk.
        None => Err(LifecycleError::CheckpointDigestPending),
    }
}

/// Owner decision 2026-09-23 (solo first start): the placeholder startup peak
/// `max(request + graphs, load + margin)` recomputed with the weights
/// recorded for the revision since it was frozen, when it was frozen without
/// them and the recomputed value is larger. The load follows ADR 0014
/// amendments A21 and A22 exactly as the original resolution picked it:
/// larger while vLLM actually gets `--safetensors-load-strategy eager`,
/// capped as the revision recorded (`startup_eager_cap_bytes`), uncapped for
/// a revision frozen before the cap. Found live 2026-09-23: a revision
/// accepted while its checkpoint digest was pending was frozen with the
/// request as its placeholder, so its startup estimate never exceeded the
/// managed limit and the solo first start never triggered. The weights are
/// sized by a stat walk within seconds of the deploy (`DigestCheckpoint`
/// size-only), long before the full digest. Never lowers a frozen estimate
/// and never touches a declared or measured peak.
fn weighed_placeholder(
    tx: &rusqlite::Connection,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
) -> Result<Option<i64>, LifecycleError> {
    let memory = e.engine_config.memory();
    if pool(e).is_none() || memory.weights_bytes.is_some() {
        return Ok(None);
    }
    let weights = known_weights(tx, deployment_id, revision)?;
    // The derived cold phase carries the engine's CUDA context and graphs
    // beside the startup peak (re-review parity rule), so the recomputed
    // estimate does too.
    let eager = match &e.engine_config {
        keystone_domain::launch::LaunchSettings::Vllm(settings)
            if settings.renders_eager_loader() =>
        {
            Some(match memory.startup_eager_cap_bytes {
                Some(cap) => keystone_config::effective::EagerStartup::Capped(cap),
                None => keystone_config::effective::EagerStartup::Uncapped,
            })
        }
        _ => None,
    };
    let Some(estimate) = weights
        .and_then(|weights| {
            keystone_config::effective::default_startup_bytes(
                memory.request_bytes,
                Some(weights),
                memory.margin_bytes,
                memory.startup_graphs_bytes,
                eager,
            )
        })
        .and_then(|estimate| {
            estimate
                .checked_add(keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES)
        })
    else {
        return Ok(None);
    };
    Ok((estimate > total(&e.resources.cold)).then_some(estimate))
}

/// Owner decision 2026-09-23 (solo first start): the bytes an unmeasured
/// start reserves when its placeholder startup estimate exceeds the host's
/// managed limit while its steady request fits: the whole managed limit, so it
/// runs alone on its host and its peak is measured uncontended. `None` for a
/// declared or measured peak, one that fits, or one whose request cannot fit
/// even once Ready (it stays refused for capacity).
fn whole_host_startup(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
    lmcache: &BTreeMap<String, i64>,
) -> Result<Option<(String, i64)>, LifecycleError> {
    let (domain, unified) = match startup_measure(e) {
        Some(StartupMeasure::Pool { domain }) => (domain, true),
        Some(StartupMeasure::Domains { host, .. }) => (host, false),
        None => return Ok(None),
    };
    if measured_peaks(tx, deployment_id, revision, e)?.contains_key(&domain) {
        return Ok(None);
    }
    let estimate = if unified {
        weighed_placeholder(tx, deployment_id, revision, e)?.unwrap_or(total(&e.resources.cold))
    } else {
        host_placeholder(tx, deployment_id, revision, e)?
            .ok_or(LifecycleError::CorruptStoredData)?
            .1
    };
    let Some(policy) = read_selected_policy(tx, &e.host.name).map_err(resource)? else {
        return Ok(None);
    };
    let Some(control) = policy.controls.domains.get(&domain) else {
        return Ok(None);
    };
    // #456 (ADR 0033 §6): the LMCache charge beside it shares the limit.
    let beside = lmcache.get(&domain).copied().unwrap_or(0).max(0);
    let limit = control.managed_limit;
    let room = limit.saturating_sub(beside);
    Ok(
        (estimate > room && ready_on(e, &domain).saturating_add(beside) <= limit)
            .then_some((domain, room)),
    )
}

/// What a start accepted now freezes into its plan.
pub(super) struct FrozenStartup {
    /// The startup bytes it reserves on one pool: measured, the whole managed
    /// limit for a solo first start, or the weighed placeholder; `None` keeps
    /// the revision's cold phase.
    pub(super) bytes: Option<i64>,
    /// ADR 0019 §3: on a discrete GPU, the measured startup bytes it reserves
    /// on each measured domain; a domain absent keeps its cold charge.
    pub(super) domains: BTreeMap<String, i64>,
    /// A solo first start.
    pub(super) whole_host: bool,
    /// `bytes` is the weighed placeholder, not a measurement.
    pub(super) estimated: bool,
}

/// What a start accepted now freezes into its plan: the startup bytes it
/// reserves (measured, the whole managed limit for a solo first start, or the
/// placeholder recomputed with weights sized since the freeze) and which.
pub(super) fn frozen_plan_startup(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    e: &EffectiveDeployment,
    lmcache: &BTreeMap<String, i64>,
) -> Result<FrozenStartup, LifecycleError> {
    let (bytes, mut domains) = frozen_startup(tx, deployment_id, revision, e)?;
    let mut estimated = false;
    // T54: replace only an unmeasured system placeholder, including an old
    // snapshot's flat charge. A measured card keeps its independent peak.
    if let Some(StartupMeasure::Domains { host, .. }) = startup_measure(e) {
        if let std::collections::btree_map::Entry::Vacant(entry) = domains.entry(host) {
            if let Some((_, estimate)) = host_placeholder(tx, deployment_id, revision, e)? {
                entry.insert(estimate);
                estimated = true;
            }
        }
    }
    let whole = whole_host_startup(tx, deployment_id, revision, e, lmcache)?;
    if let Some((domain, limit)) = whole {
        return Ok(FrozenStartup {
            bytes: if pool(e).is_some() {
                Some(limit)
            } else {
                bytes
            },
            domains: if pool(e).is_some() {
                domains
            } else {
                domains.insert(domain, limit);
                domains
            },
            whole_host: true,
            estimated,
        });
    }
    if bytes.is_some() || !domains.is_empty() {
        return Ok(FrozenStartup {
            bytes,
            domains,
            whole_host: false,
            estimated,
        });
    }
    let estimate = weighed_placeholder(tx, deployment_id, revision, e)?;
    Ok(FrozenStartup {
        bytes: estimate,
        domains,
        whole_host: false,
        estimated: estimate.is_some(),
    })
}

fn with_startup(
    e: &EffectiveDeployment,
    startup: Option<i64>,
    domains: &BTreeMap<String, i64>,
) -> PhaseFootprint {
    let mut footprint = phase(&e.resources.cold, ResourcePhase::Cold);
    if let (Some(bytes), [allocation]) = (startup, footprint.allocations.as_mut_slice()) {
        allocation.bytes = bytes;
    }
    for allocation in &mut footprint.allocations {
        if let Some(bytes) = domains.get(&allocation.domain) {
            allocation.bytes = *bytes;
        }
    }
    footprint
}

/// The cold (startup) footprint a start reserves from arm until Ready.
/// ADR 0033 §6 (lifecycle design §7): with the LMCache charge it was granted,
/// laid over after the startup peak so a measured engine peak never drops it.
pub(super) fn cold(
    conn: &rusqlite::Connection,
    p: &Plan,
    e: &EffectiveDeployment,
) -> Result<PhaseFootprint, LifecycleError> {
    super::lmcache::charged(
        conn,
        &p.binding_id,
        e,
        with_startup(e, p.startup_bytes, &p.startup_domains),
        super::lmcache::Charged::Planned,
    )
}

/// The startup footprint `instance` of this revision would reserve if it
/// were accepted now on `host` (placement judges it before any plan exists),
/// and whether it is a solo first start that needs the whole host. ADR 0033
/// §6: with the LMCache charge a start there would be granted.
pub(super) fn startup_footprint(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    host: &str,
    e: &EffectiveDeployment,
) -> Result<(PhaseFootprint, bool, BTreeMap<String, i64>), LifecycleError> {
    let charge =
        super::lmcache::prospective_charge(tx, deployment_id, revision, instance, host, e)?;
    let lmcache = match &charge {
        Some(charge) => super::lmcache::charge_by_domain(e, charge)?,
        None => BTreeMap::new(),
    };
    let frozen = frozen_plan_startup(tx, deployment_id, revision, e, &lmcache)?;
    let footprint = with_startup(e, frozen.bytes, &frozen.domains);
    Ok((
        match &charge {
            Some(charge) => super::lmcache::lay(e, &footprint, charge, false, false)?,
            None => footprint,
        },
        frozen.whole_host,
        lmcache,
    ))
}

/// The footprint a launch holds once Ready, with the LMCache charge its host
/// did not report off (ADR 0033 §6).
pub(super) fn steady(
    conn: &rusqlite::Connection,
    p: &Plan,
    e: &EffectiveDeployment,
) -> Result<PhaseFootprint, LifecycleError> {
    super::lmcache::charged(
        conn,
        &p.binding_id,
        e,
        phase(&e.resources.ready, ResourcePhase::Ready),
        super::lmcache::Charged::Reported,
    )
}

/// The Ready footprint a start of `instance` of this revision on `host`
/// would hold, with the LMCache charge it would be granted (no plan exists
/// yet).
pub(super) fn prospective_steady(
    tx: &Transaction<'_>,
    deployment_id: &str,
    revision: i64,
    instance: u32,
    host: &str,
    e: &EffectiveDeployment,
) -> Result<PhaseFootprint, LifecycleError> {
    super::lmcache::prospective(
        tx,
        deployment_id,
        revision,
        instance,
        host,
        e,
        phase(&e.resources.ready, ResourcePhase::Ready),
    )
}

/// The steady footprint of every launch that is armed and still starting,
/// by resource owner. An uncertain start is not among them: what it holds is
/// unknown, so it keeps its full startup charge.
fn starting_owners(
    tx: &rusqlite::Connection,
) -> Result<BTreeMap<String, PhaseFootprint>, LifecycleError> {
    let rows: Vec<String> = tx
        .prepare(
            "SELECT s.step_json FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind='initialize' AND s.state='armed'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut owners = BTreeMap::new();
    for raw in rows {
        let plan: Plan = decode(&raw)?;
        let Some(e) = schedulable_snapshot(&plan.effective_json)? else {
            continue; // Keep the full ledger charge; never forecast Ready.
        };
        owners.insert(plan.owner(), steady(tx, &plan, &e)?);
    }
    Ok(owners)
}

/// Charge every launch still in its startup phase its steady footprint: the
/// capacity a host offers once everything on it has reached Ready.
pub(super) fn steady_view(
    tx: &rusqlite::Connection,
    ledger: &mut keystone_domain::resources::LedgerSnapshot,
) -> Result<(), LifecycleError> {
    for (owner, steady) in starting_owners(tx)? {
        if let Some(footprint) = ledger.owners.get_mut(&owner) {
            if footprint.phase == ResourcePhase::Cold {
                *footprint = steady;
            }
        }
    }
    Ok(())
}

/// What the per-host activation gate decided for one planned start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupGate {
    /// Dispatch it: its startup peak fits now, or waiting would not help (the
    /// arm judges it with fresh observations, as before).
    Proceed,
    /// Hold it, planned, until a start in flight on its host reaches Ready:
    /// its peak fits beside the steady footprints but not beside the peaks of
    /// the starts in flight now.
    Wait,
}

/// A start's startup reservation, for status (T14).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StartupReservation {
    pub bytes: i64,
    pub provenance: StartupProvenance,
    /// ADR 0019 §3: on a discrete GPU, the card's and host RAM's parts of
    /// `bytes`, each with its own provenance. Absent on one pool.
    #[serde(flatten)]
    pub split: Option<StartupSplit>,
}

/// ADR 0019 §3 (found live 2026-10-03): on a discrete GPU the part of a
/// startup reservation charged on the card (the startup peak and the engine's
/// CUDA context) and the part charged on host RAM (the engine process), apart,
/// so the card's figure is not read as the sum, each with where it came from:
/// a domain whose peak a first run measured is `measured`, any other keeps
/// the provenance of the estimate it reserves. ADR 0035 §3: on N GPUs the
/// card's part is each GPU's (every GPU is charged one rank), which is what a
/// host lays over each of the launch's GPUs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StartupSplit {
    pub device_bytes: i64,
    pub host_bytes: i64,
    pub device_provenance: StartupProvenance,
    pub host_provenance: StartupProvenance,
}

/// `footprint` split between the card and host RAM, when any of its
/// allocations is on a device domain (a discrete GPU). `measured` names the
/// domains whose measured peak it reserves; every other domain is
/// `unmeasured`.
fn split(
    e: &EffectiveDeployment,
    footprint: &PhaseFootprint,
    measured: &BTreeMap<String, i64>,
    unmeasured: StartupProvenance,
    estimated: bool,
) -> Option<StartupSplit> {
    let on_device = |domain: &str| {
        e.host
            .domains
            .get(domain)
            .is_some_and(|d| d.memory == keystone_config::effective::DomainMemory::Device)
    };
    let cold = &footprint.allocations;
    if !cold.iter().any(|a| on_device(&a.domain)) {
        return None;
    }
    let part = |device: bool| {
        let mut allocations = cold.iter().filter(|a| on_device(&a.domain) == device);
        let bytes = if device {
            // ADR 0035 §3: one GPU's part (the largest; they are equal).
            allocations.clone().map(|a| a.bytes).max().unwrap_or(0)
        } else {
            allocations
                .clone()
                .fold(0_i64, |sum, a| sum.saturating_add(a.bytes))
        };
        let provenance = if !device && unmeasured == StartupProvenance::WholeHost {
            StartupProvenance::WholeHost
        } else if !device && estimated {
            StartupProvenance::Default
        } else if allocations.all(|a| measured.contains_key(&a.domain)) && bytes > 0 {
            StartupProvenance::Measured
        } else if unmeasured == StartupProvenance::WholeHost {
            startup_budget(e).provenance
        } else {
            unmeasured
        };
        (bytes, provenance)
    };
    let ((device_bytes, device_provenance), (host_bytes, host_provenance)) =
        (part(true), part(false));
    Some(StartupSplit {
        device_bytes,
        host_bytes,
        device_provenance,
        host_provenance,
    })
}

/// A reservation's provenance on a discrete GPU is the card's, the figure
/// status shows first; elsewhere `whole`.
fn overall(whole: StartupProvenance, split: &Option<StartupSplit>) -> StartupProvenance {
    split.as_ref().map_or(whole, |s| s.device_provenance)
}

/// The engine's own startup reservation (T14); the LMCache charge beside it
/// is shown with the instance's LMCache.
fn reservation(p: &Plan, e: &EffectiveDeployment) -> StartupReservation {
    let footprint = with_startup(e, p.startup_bytes, &p.startup_domains);
    let provenance = if p.whole_host {
        StartupProvenance::WholeHost
    } else if p.estimated {
        StartupProvenance::Default
    } else if p.startup_bytes.is_some() {
        StartupProvenance::Measured
    } else {
        startup_budget(e).provenance
    };
    let split = split(e, &footprint, &p.startup_domains, provenance, p.estimated);
    StartupReservation {
        bytes: total_domain(&footprint),
        provenance: overall(provenance, &split),
        split,
    }
}

fn total_domain(footprint: &PhaseFootprint) -> i64 {
    footprint.allocations.iter().fold(0_i64, |sum, allocation| {
        sum.saturating_add(allocation.bytes)
    })
}

/// One recorded startup peak, for status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StartupMeasurement {
    pub host_id: String,
    pub installation: String,
    /// The memory domain it was measured on: the pool on unified memory, the
    /// card or host RAM on a discrete GPU (ADR 0019 §3).
    pub domain: String,
    pub peak_bytes: i64,
    pub measured_at_ms: i64,
    /// ADR 0035 §3: the tensor-parallel size it was measured at (the
    /// per-GPU peak of a launch on that many GPUs). Absent at 1. Additive.
    #[serde(skip_serializing_if = "one")]
    pub tensor_parallel: u32,
    /// SPEC §17: zero is legacy evidence, never silently promoted.
    pub evidence_version: u32,
    /// Absent for legacy rows and measurements with incomplete identity.
    pub evidence_identity: Option<String>,
}

fn one(n: &u32) -> bool {
    *n == 1
}

/// A deployment's startup budget as status shows it: what a start of its
/// current revision accepted now reserves, and every peak measured for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StartupStatus {
    pub bytes: i64,
    pub provenance: StartupProvenance,
    /// ADR 0019 §3: on a discrete GPU, the card's and host RAM's parts of
    /// `bytes`, each with its own provenance. Absent on one pool.
    #[serde(flatten)]
    pub split: Option<StartupSplit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub measured: Vec<StartupMeasurement>,
    /// #219: the card whose part of `bytes` is above the managed limit its
    /// host's policy states now: such a start is never admitted, and with
    /// nothing measured the figure never drops. Absent when every card holds
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_limit: Option<StartupOverLimit>,
}

/// #219 (ADR 0019 §3): the first card of `footprint` charged above the
/// managed limit the host's current policy states for it. `None` when every
/// card holds its charge, and when the policy cannot be read (status is a
/// read; admission judges the start on its own).
fn over_limit(
    tx: &Transaction<'_>,
    e: &EffectiveDeployment,
    footprint: &PhaseFootprint,
) -> Option<StartupOverLimit> {
    let policy = read_selected_policy(tx, &e.host.name).ok()??;
    footprint
        .allocations
        .iter()
        .filter(|a| is_device(e, &a.domain))
        .find_map(|a| {
            let limit = policy.controls.domains.get(&a.domain)?.managed_limit;
            (a.bytes > limit).then(|| StartupOverLimit {
                host: e.host.name.clone(),
                domain: a.domain.clone(),
                bytes: a.bytes,
                limit_bytes: limit,
            })
        })
}

/// The current revision's startup budget and its measurements. `None` for an
/// unknown deployment or one whose revision does not decode.
pub(crate) fn status(
    tx: &Transaction<'_>,
    deployment_id: &str,
) -> rusqlite::Result<Option<StartupStatus>> {
    let row: Option<(String, i64)> = tx
        .query_row(
            "SELECT e.effective_json,d.revision FROM deployments d JOIN effective_revisions e
              ON e.deployment_id=d.id AND e.revision=d.revision WHERE d.id=?1",
            [deployment_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((raw, revision)) = row else {
        return Ok(None);
    };
    let Ok(e) = decode_effective_snapshot(&raw) else {
        return Ok(None);
    };
    // Owner decision 2026-10-07 (found live: an SGLang deployment showed its
    // 55.2 GiB placeholder after a 29.7 GiB peak was measured): the figure is
    // the one admission reserves (`frozen_plan_startup`): a measured peak on
    // the revision's host and installation (per domain on a discrete GPU),
    // else the whole managed limit for a solo first start (owner decision
    // 2026-09-23; ADR 0015 amendment 2026-09-23), else the placeholder
    // recomputed with weights sized since the freeze. Found live 2026-10-16:
    // a parking vLLM deployment of 71 GiB of weights showed its 265.2 GiB
    // eager-loader placeholder while every start of it reserved the 108 GiB
    // managed limit.
    let lmcache =
        super::lmcache::prospective_charge(tx, deployment_id, revision, 0, &e.host.name, &e)
            .ok()
            .flatten()
            .and_then(|charge| super::lmcache::charge_by_domain(&e, &charge).ok())
            .unwrap_or_default();
    let frozen = frozen_plan_startup(tx, deployment_id, revision, &e, &lmcache).ok();
    let estimated = frozen.as_ref().is_some_and(|f| f.estimated);
    let (footprint, measured_domains, provenance) = match frozen {
        Some(f) => (
            with_startup(&e, f.bytes, &f.domains),
            f.domains,
            if f.whole_host {
                StartupProvenance::WholeHost
            } else if f.estimated {
                StartupProvenance::Default
            } else if f.bytes.is_some() {
                StartupProvenance::Measured
            } else {
                startup_budget(&e).provenance
            },
        ),
        None => (
            with_startup(&e, None, &BTreeMap::new()),
            BTreeMap::new(),
            startup_budget(&e).provenance,
        ),
    };
    let measured = tx
        .prepare(
            "SELECT host_id,installation,domain,peak_bytes,measured_at_ms,tensor_parallel,evidence_version,NULLIF(evidence_key,'') FROM startup_measurements
              WHERE deployment_id=?1 AND revision=?2 ORDER BY host_id,installation,tensor_parallel,domain,evidence_version,evidence_key",
        )?
        .query_map(params![deployment_id, revision], |r| {
            Ok(StartupMeasurement {
                host_id: r.get(0)?,
                installation: r.get(1)?,
                domain: r.get(2)?,
                peak_bytes: r.get(3)?,
                measured_at_ms: r.get(4)?,
                tensor_parallel: r.get(5)?,
                evidence_version: r.get(6)?,
                evidence_identity: r.get(7)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let split = split(&e, &footprint, &measured_domains, provenance, estimated);
    Ok(Some(StartupStatus {
        bytes: total_domain(&footprint),
        provenance: overall(provenance, &split),
        split,
        measured,
        over_limit: over_limit(tx, &e, &footprint),
    }))
}

/// ADR 0035 §1, §1a: the current revision's topology as status and `deploy`
/// show it ([`keystone_config::effective::topology_view`]), as resolved on its
/// first host, the size `topology: auto` would choose there now taking the
/// startup peak measured at each size into account. `None` on one GPU
/// without `auto`, and for an unknown deployment or one whose revision does
/// not decode.
pub(crate) fn topology_status(
    tx: &Transaction<'_>,
    deployment_id: &str,
) -> rusqlite::Result<Option<serde_json::Value>> {
    let row: Option<(String, i64)> = tx
        .query_row(
            "SELECT e.effective_json,d.revision FROM deployments d JOIN effective_revisions e
              ON e.deployment_id=d.id AND e.revision=d.revision WHERE d.id=?1",
            [deployment_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((raw, revision)) = row else {
        return Ok(None);
    };
    let Ok(e) = decode_effective_snapshot(&raw) else {
        return Ok(None);
    };
    Ok(keystone_config::effective::topology_view(&e, &|n| {
        measured_device_peak(tx, deployment_id, revision, &e, n)
            .ok()
            .flatten()
    }))
}

/// Every start in flight (planned, armed or uncertain) with the startup
/// reservation it holds or will hold, by deployment and instance. A step whose
/// plan does not decode is skipped.
pub(crate) fn instance_reservations(
    conn: &rusqlite::Connection,
) -> Result<Vec<(String, u32, StartupReservation)>, LifecycleError> {
    let rows: Vec<String> = conn
        .prepare(
            "SELECT s.step_json FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind='initialize' AND s.state IN ('planned','armed','uncertain')
              ORDER BY s.id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    // Status is a read: a step it cannot interpret shows no reservation here
    // (its instance's derived state already reports what is known).
    let mut out = Vec::new();
    for raw in rows {
        let Ok(plan) = decode::<Plan>(&raw) else {
            continue;
        };
        let Ok(e) = decode_effective_snapshot(&plan.effective_json) else {
            continue;
        };
        out.push((
            plan.deployment_id.clone(),
            plan.instance_index,
            reservation(&plan, &e),
        ));
    }
    Ok(out)
}

fn is_sglang(e: &EffectiveDeployment) -> bool {
    e.profile.engine == keystone_config::engine_policy::Engine::Sglang
}

/// Found live 2026-09-23 (matrix M08, host-a): SGLang sizes its static
/// pool from the device-wide free memory it profiles while it loads, so a
/// second launch allocating on the same unified host during that window makes
/// SGLang refuse to start ("Loaded weights leave no GPU memory for the KV
/// cache") even though both reservations fit. So a start on a host where an
/// SGLang launch is involved (the start itself, or another start still
/// loading there) waits until every other start in flight on that host has
/// reached Ready, whatever the peaks. Only starts already dispatched
/// (`in_flight`) or armed are waited for, so two held starts never wait on
/// each other.
fn sglang_startup_contended(
    tx: &Transaction<'_>,
    step_id: &str,
    e: &EffectiveDeployment,
    in_flight: &BTreeSet<String>,
) -> Result<bool, LifecycleError> {
    let armed: Vec<String> = tx
        .prepare(
            "SELECT s.id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
              WHERE o.kind='initialize' AND s.state='armed'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut others = false;
    let mut other_sglang = false;
    for other in in_flight.iter().chain(armed.iter()) {
        if other == step_id {
            continue;
        }
        let Ok((_, eq, state)) = load(tx, other) else {
            continue;
        };
        if eq.host.name == e.host.name && (state == "planned" || state == "armed") {
            others = true;
            other_sglang |= is_sglang(&eq);
        }
    }
    Ok(others && (is_sglang(e) || other_sglang))
}

impl crate::Store {
    /// Owner decision 2026-09-23, ADR 0015 (per-host activation gate): whether
    /// the planned start `step_id` may be dispatched now. `in_flight` names
    /// the Initialize steps the coordinator is driving; one that has not armed
    /// yet is charged its startup peak here as if it had. Store reads only;
    /// the arm still judges the start against fresh observations.
    pub fn startup_gate(
        &self,
        s: &CoordinatorSession,
        step_id: &str,
        in_flight: &BTreeSet<String>,
    ) -> Result<StartupGate, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        check_session(&tx, s)?;
        let (p, e, state) = load(&tx, step_id)?;
        if state != "planned" {
            return Ok(StartupGate::Proceed);
        }
        let Ok(policy) = policy(&tx, &e) else {
            return Ok(StartupGate::Proceed);
        };
        let limits: Vec<MemoryLimit> = policy
            .controls
            .domains
            .iter()
            .map(|(id, d)| MemoryLimit {
                domain: id.clone(),
                managed_bytes: d.managed_limit,
                free_reserve_bytes: d.free_reserve,
                reserve_absorbs_unmanaged: d.memory
                    == keystone_config::effective::DomainMemory::Device,
                host_kv_bytes: d.host_kv_limit,
                parked_bytes: d.parked_limit,
            })
            .collect();
        if sglang_startup_contended(&tx, step_id, &e, in_flight)? {
            return Ok(StartupGate::Wait);
        }
        let ledger = resource_ledger::read_snapshot(&tx).map_err(resource)?;
        let mut now = resource_ledger::scoped_to_domain_hosts(
            &tx,
            &ledger,
            limits.iter().map(|l| l.domain.as_str()),
        )
        .map_err(resource)?;
        let mut unarmed = BTreeMap::new();
        for other in in_flight {
            if other == step_id {
                continue;
            }
            let Ok((q, eq, other_state)) = load(&tx, other) else {
                continue;
            };
            if other_state == "planned"
                && eq.host.name == e.host.name
                && !now.owners.contains_key(&q.owner())
            {
                now.owners.insert(q.owner(), cold(&tx, &q, &eq)?);
                unarmed.insert(q.owner(), steady(&tx, &q, &eq)?);
            }
        }
        let candidate = cold(&tx, &p, &e)?;
        let max_parked = policy.controls.max_parked as usize;
        match fits(&now, &p.owner(), &candidate, &limits, max_parked) {
            Ok(_) => Ok(StartupGate::Proceed),
            Err(HostRefusal::Insufficient) => {
                let mut settled = now;
                steady_view(&tx, &mut settled)?;
                for (owner, steady) in unarmed {
                    settled.owners.insert(owner, steady);
                }
                Ok(
                    if fits(&settled, &p.owner(), &candidate, &limits, max_parked).is_ok() {
                        StartupGate::Wait
                    } else {
                        StartupGate::Proceed
                    },
                )
            }
            Err(_) => Ok(StartupGate::Proceed),
        }
    }

    /// Owner decision 2026-09-23: record the startup peaks an uncontended
    /// Initialize measured, once it has reached Ready, by memory domain: the
    /// pool on unified memory, the card and host RAM apart on a discrete GPU
    /// (ADR 0019 §3). Maxima merge only within one versioned identity, host,
    /// TP size and domain; deployment/revision remain provenance. Legacy and
    /// incomplete identities stay visible but cannot size another launch.
    /// SPEC §6.1: cached evidence never completes a step or authorizes READY.
    /// Returns whether a measurement was written; incomplete steps record none.
    pub fn record_startup_peak(
        &self,
        s: &CoordinatorSession,
        step_id: &str,
        peaks: &BTreeMap<String, i64>,
        now_ms: i64,
    ) -> Result<bool, LifecycleError> {
        if peaks.is_empty() || peaks.values().any(|peak| *peak <= 0) || now_ms < 0 {
            return Err(LifecycleError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        let (p, e, state) = load(&tx, step_id)?;
        if !peaks.keys().all(|domain| {
            e.resources
                .cold
                .allocations
                .iter()
                .any(|a| &a.domain == domain)
        }) {
            return Err(LifecycleError::Invalid);
        }
        if state != "completed" {
            return Ok(false);
        }
        let key = recorded_evidence_key(&tx, &p.deployment_id, p.revision, &e)?;
        for (domain, peak_bytes) in peaks {
            tx.execute(
                "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms,evidence_version,evidence_key)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT DO UPDATE SET
                   step_id=CASE WHEN excluded.peak_bytes>peak_bytes THEN excluded.step_id ELSE step_id END,
                   measured_at_ms=CASE WHEN excluded.peak_bytes>peak_bytes THEN excluded.measured_at_ms ELSE measured_at_ms END,
                   peak_bytes=MAX(peak_bytes,excluded.peak_bytes)",
                params![
                    p.deployment_id,
                    p.revision,
                    e.host.name,
                    installation(&e),
                    e.local_tensor_parallel(),
                    domain,
                    peak_bytes,
                    p.step_id,
                    now_ms,
                    EVIDENCE_VERSION,
                    key.as_deref().unwrap_or("")
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// The host an instance is placed on, if it is placed.
    pub fn instance_host(
        &self,
        deployment_id: &str,
        instance: u32,
    ) -> Result<Option<String>, LifecycleError> {
        Ok(self
            .conn
            .query_row(
                "SELECT host_id FROM deployment_instances WHERE deployment_id=?1 AND instance_index=?2",
                params![deployment_id, instance],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }
}

impl worker::InitializeWork {
    /// Owner decision 2026-09-23: the startup reservation this start holds
    /// from arm until Ready, and where it came from.
    pub fn startup_reservation(&self) -> StartupReservation {
        reservation(self.plan(), self.effective())
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use serde_json::json;

    fn effective() -> EffectiveDeployment {
        super::super::multi_gpu_tests::revision(json!({"residency": "deep"}))
    }

    fn digest(byte: char) -> String {
        format!("sha256:{}", byte.to_string().repeat(64))
    }

    // T14 T39 T40: every material input available to the store is isolated.
    #[test]
    fn identity_changes_with_material_dimensions() {
        let e = effective();
        let base = evidence_key(&e, &digest('a')).unwrap();
        let mut variants = Vec::new();
        let mut changed = e.clone();
        changed.host.name.push('x');
        variants.push(changed);
        let mut changed = e.clone();
        changed.host.hardware_fingerprint.push('x');
        variants.push(changed);
        let mut changed = e.clone();
        changed.host.environment_fingerprint.push('x');
        variants.push(changed);
        let mut changed = e.clone();
        changed.host.device_inventory_digest = Some(digest('b'));
        variants.push(changed);
        let mut changed = e.clone();
        changed
            .host
            .devices
            .get_mut("gpu0")
            .unwrap()
            .physical_gpu_uuid = Some("device-identity".into());
        variants.push(changed);
        let mut changed = e.clone();
        changed.host.devices.get_mut("gpu0").unwrap().product_name =
            Some("different-product".into());
        variants.push(changed);
        let mut changed = e.clone();
        changed.profile.build_fingerprint.push('x');
        variants.push(changed);
        let mut changed = e.clone();
        changed.profile.executable.push('x');
        variants.push(changed);
        let mut changed = e.clone();
        changed.profile.args.push("--different-setting".into());
        variants.push(changed);
        let mut changed = e.clone();
        changed.engine_env.vars.insert(
            "SETTING".into(),
            (
                "different".into(),
                keystone_config::engine_env::EnvSource::Profile,
            ),
        );
        variants.push(changed);
        for field in ["context_length", "kv_cache_dtype", "dtype"] {
            let mut changed = e.clone();
            let keystone_domain::launch::LaunchSettings::Vllm(settings) =
                &mut changed.engine_config
            else {
                unreachable!()
            };
            let common = &mut settings.common;
            match field {
                "context_length" => common.context_length = Some(1234),
                "kv_cache_dtype" => common.kv_cache_dtype = Some("fp8".into()),
                _ => common.dtype = Some("float32".into()),
            }
            variants.push(changed);
        }
        for field in ["kv", "state", "slot"] {
            let mut changed = e.clone();
            let memory = changed.engine_config.memory_mut();
            match field {
                "kv" => memory.kv_cache_bytes += 1,
                "state" => memory.state_bytes = Some(1234),
                _ => memory.state_slot_bytes = Some(1234),
            }
            variants.push(changed);
        }
        let mut changed = e.clone();
        changed.resources.ready.allocations[0].bytes += 1;
        variants.push(changed);
        for changed in variants {
            assert_ne!(evidence_key(&changed, &digest('a')).unwrap(), base);
        }
        assert_ne!(evidence_key(&e, &digest('b')).unwrap(), base);
        let (_, two) = super::super::multi_gpu_tests::revisions();
        assert_ne!(evidence_key(&two, &digest('a')).unwrap(), base);
        let mut reordered = two.clone();
        reordered.selected_devices.reverse();
        assert_ne!(
            evidence_key(&two, &digest('a')),
            evidence_key(&reordered, &digest('a'))
        );
    }

    // T14 T39 T54: names, routes, provenance and placeholder budgets are not
    // engine settings. Canonical resolved byte units and object order match.
    #[test]
    fn equivalent_resolved_settings_share_identity() {
        let e = effective();
        let units = super::super::multi_gpu_tests::revision(json!({
            "residency": "deep",
            "engine_config": {"memory": {"kv_cache": "4096MiB", "request": "12288MiB"}}
        }));
        assert_eq!(
            evidence_key(&e, &digest('a')),
            evidence_key(&units, &digest('a'))
        );
        let mut equivalent = e.clone();
        equivalent.name.push('x');
        equivalent.routes.clear();
        equivalent.recipe_fingerprint.clear();
        equivalent.engine_config.provenance_mut().clear();
        equivalent.engine_config.memory_mut().startup_bytes = Some(1);
        equivalent.engine_config.provenance_mut().insert(
            "memory.startup_host".into(),
            keystone_domain::launch::SettingSource::Derived,
        );
        for allocation in &mut equivalent.resources.cold.allocations {
            if allocation.domain == "system" {
                allocation.bytes = 60 << 30;
            }
        }
        equivalent.resources.cold.allocations.reverse();
        equivalent.resources.ready.allocations.reverse();
        assert_eq!(
            evidence_key(&e, &digest('a')),
            evidence_key(&equivalent, &digest('a'))
        );
    }

    // T14 T40: no digest label or unknown identity is reusable. A drafter
    // currently has no separately collected content digest (ADR 0008).
    #[test]
    fn missing_identity_never_matches() {
        let e = effective();
        for invalid in ["", "unknown", "sha256:model", "sha256:"] {
            assert!(evidence_key(&e, invalid).is_none());
        }
        for field in ["host", "hardware", "environment", "executable", "build"] {
            let mut missing = e.clone();
            match field {
                "host" => missing.host.name.clear(),
                "hardware" => missing.host.hardware_fingerprint.clear(),
                "environment" => missing.host.environment_fingerprint.clear(),
                "executable" => missing.profile.executable.clear(),
                _ => missing.profile.build_fingerprint.clear(),
            }
            assert!(evidence_key(&missing, &digest('a')).is_none());
        }
        let mut arguments = e.clone();
        arguments
            .profile
            .security
            .approved_paths
            .push(arguments.host.model_store.to_string_lossy().into_owned());
        let keystone_domain::launch::LaunchSettings::Vllm(settings) = &mut arguments.engine_config
        else {
            unreachable!()
        };
        settings.extra_args.extend([
            "--speculative-config".into(),
            json!({"model": arguments.host.model_store.join("drafter"),
                   "method": "draft_model", "num_speculative_tokens": 4})
            .to_string(),
        ]);
        assert!(arguments.drafter_location().is_some());
        assert!(evidence_key(&arguments, &digest('a')).is_none());
        let mut e = e;
        e.model.draft = Some(keystone_config::effective::DraftModel {
            source: e.model.source.clone(),
            resolved_path: e.model.resolved_path.clone(),
        });
        assert!(evidence_key(&e, &digest('a')).is_none());
    }

    fn record_digest(conn: &rusqlite::Connection, id: &str, revision: i64, value: &str) {
        conn.execute(
            "INSERT INTO checkpoint_digests(deployment_id,revision,state,host_id,digest,weights_bytes,provisional,updated_at_ms)
             VALUES(?1,?2,'recorded','test',?3,1,0,1)
             ON CONFLICT(deployment_id,revision) DO UPDATE SET state='recorded',digest=excluded.digest,weights_bytes=excluded.weights_bytes",
            params![id, revision, value],
        ).unwrap();
    }

    // T14 T39 T40: cross-deployment/revision reuse aggregates maxima only
    // inside one exact identity, host, domain and TP size. Null identity
    // never falls back to a historical revision-scoped peak.
    #[test]
    fn reusable_peaks_keep_identity_boundaries() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrations::apply(&conn).unwrap();
        let (one, two) = super::super::multi_gpu_tests::revisions();
        for (id, revision) in [("original", 1), ("equivalent", 2)] {
            conn.execute(
                "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version,revision)
                 VALUES(?1,?1,'model','stopped',0,0,1,1,?2)",
                params![id, revision],
            ).unwrap();
            conn.execute(
                "INSERT INTO effective_revisions(deployment_id,revision,effective_json,fingerprint)
                 VALUES(?1,?2,?3,'fixture')",
                params![id, revision, serde_json::to_string(&one).unwrap()],
            )
            .unwrap();
        }
        record_digest(&conn, "original", 1, &digest('a'));
        record_digest(&conn, "equivalent", 2, &digest('a'));
        let first = evidence_key(&one, &digest('a')).unwrap();
        let second = evidence_key(&two, &digest('a')).unwrap();
        for (id, revision, key, n, domain, peak) in [
            ("original", 1, first.as_str(), 1, "gpu0", 20),
            ("equivalent", 2, first.as_str(), 1, "gpu0", 30),
            ("original", 1, second.as_str(), 2, "gpu0", 40),
            ("original", 1, "", 1, "gpu0", 999),
            ("original", 1, first.as_str(), 1, "system", 15),
        ] {
            conn.execute(
                "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms,evidence_version,evidence_key)
                 VALUES(?1,?2,?3,'registered',?4,?5,?6,'step',1,1,?7)",
                params![id, revision, one.host.name, n, domain, peak, key],
            ).unwrap();
        }
        // Unknown identities retain separate observations, not a maximum
        // falsely shared between different launches with missing identity.
        conn.execute(
            "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms,evidence_version,evidence_key)
             VALUES('original',1,?1,'registered',1,'gpu0',9999,'different-step',1,1,'')",
            [&one.host.name],
        ).unwrap();
        let unknown: i64 = conn.query_row(
            "SELECT COUNT(*) FROM startup_measurements WHERE evidence_version=1 AND evidence_key=''",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(unknown, 2);
        let expected = BTreeMap::from([("gpu0".into(), 30), ("system".into(), 15)]);
        assert_eq!(
            measured_peaks(&conn, "original", 1, &one).unwrap(),
            expected
        );
        assert_eq!(
            measured_peaks(&conn, "equivalent", 2, &one).unwrap(),
            expected
        );
        assert_eq!(
            measured_device_peak(&conn, "original", 1, &two, 2).unwrap(),
            Some(40)
        );
        assert!(measured_peaks(&conn, "missing", 1, &one)
            .unwrap()
            .is_empty());
        let mut changed = one.clone();
        changed.profile.build_fingerprint.push('x');
        assert!(measured_peaks(&conn, "original", 1, &changed)
            .unwrap()
            .is_empty());
        record_digest(&conn, "original", 1, &digest('b'));
        assert!(measured_peaks(&conn, "original", 1, &one)
            .unwrap()
            .is_empty());
    }

    // T14 T33 T40: upgrade preserves every historical value and does not
    // infer identity from today's effective snapshot.
    #[test]
    fn migration_preserves_legacy_rows_without_reclassification() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrations::apply_through(&conn, 63).unwrap();
        conn.execute_batch(
            "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms)
             VALUES('old',1,'test','registered',2,'memory',123,'old-step',456);",
        ).unwrap();
        crate::migrations::apply(&conn).unwrap();
        let row: (String, i64, String, String, u32, String, i64, String, i64, u32, String) =
            conn.query_row(
                "SELECT deployment_id,revision,host_id,installation,tensor_parallel,domain,peak_bytes,step_id,measured_at_ms,evidence_version,evidence_key FROM startup_measurements",
                [],
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?,r.get(9)?,r.get(10)?)),
            ).unwrap();
        assert_eq!(
            row,
            (
                "old".into(),
                1,
                "test".into(),
                "registered".into(),
                2,
                "memory".into(),
                123,
                "old-step".into(),
                456,
                0,
                "".into()
            )
        );
    }

    // T14 T16 T40 / SPEC §6.1: the real recording API cannot turn cached
    // evidence into readiness. It writes only after live completion; then
    // smaller peaks cannot replace a maximum and another identity cannot
    // overwrite it. Legacy evidence remains in status.
    #[test]
    fn recording_requires_live_completion_and_max_merges_per_identity() {
        let (store, session, fence, context) = super::super::tests::armed_ordinary();
        let tx = store.conn.unchecked_transaction().unwrap();
        let (_, e, _) = load(&tx, &context.token.step_id).unwrap();
        tx.commit().unwrap();
        record_digest(
            &store.conn,
            &fence.deployment_id,
            fence.revision,
            &digest('a'),
        );
        store.conn.execute(
            "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,domain,peak_bytes,step_id,measured_at_ms)
             VALUES(?1,?2,?3,?4,'unified',999,'historical',1)",
            params![fence.deployment_id, fence.revision, e.host.name, installation(&e)],
        ).unwrap();
        assert!(
            measured_peaks(&store.conn, &fence.deployment_id, fence.revision, &e)
                .unwrap()
                .is_empty()
        );
        store.conn.execute(
            "INSERT INTO startup_measurements(deployment_id,revision,host_id,installation,domain,peak_bytes,step_id,measured_at_ms,evidence_version,evidence_key)
             VALUES(?1,?2,?3,?4,'unified',50,'cached',1,1,?5)",
            params![fence.deployment_id, fence.revision, e.host.name, installation(&e), evidence_key(&e, &digest('a')).unwrap()],
        ).unwrap();
        assert_eq!(
            measured_peaks(&store.conn, &fence.deployment_id, fence.revision, &e)
                .unwrap()
                .get("unified"),
            Some(&50),
        );
        assert!(!store
            .record_startup_peak(
                &session,
                &context.token.step_id,
                &BTreeMap::from([("unified".into(), 100)]),
                101
            )
            .unwrap());
        let state: String = store
            .conn
            .query_row(
                "SELECT observed_state FROM instance_runtime WHERE id=?1",
                [crate::instances::instance_owner_id(&fence.deployment_id, 0)],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(state, "ready");
        let identities = vec![super::super::tests::identity("api", 10)];
        store
            .record_owned_launch(
                &session,
                &context.token.step_id,
                &OwnedLaunchReceipt {
                    binding_id: context.binding_id.clone(),
                    incarnation: context.incarnation.clone(),
                    identities: identities.clone(),
                    observed_at_ms: 101,
                    receipt: "live completion".into(),
                },
                101,
            )
            .unwrap();
        store
            .complete_step(
                &session,
                &context.token.step_id,
                &CompletionEvidence {
                    token: context.token.clone(),
                    identities,
                    observed_at_ms: 101,
                    control_receipt: Some("live completion".into()),
                    milestones: super::super::park::ResidencyKind::Restore.facts().to_vec(),
                },
                101,
                2000,
            )
            .unwrap();
        for peak in [100, 80, 120] {
            assert!(store
                .record_startup_peak(
                    &session,
                    &context.token.step_id,
                    &BTreeMap::from([("unified".into(), peak)]),
                    102
                )
                .unwrap());
        }
        assert_eq!(
            measured_peaks(&store.conn, &fence.deployment_id, fence.revision, &e)
                .unwrap()
                .get("unified"),
            Some(&120)
        );
        record_digest(
            &store.conn,
            &fence.deployment_id,
            fence.revision,
            &digest('b'),
        );
        assert!(
            measured_peaks(&store.conn, &fence.deployment_id, fence.revision, &e)
                .unwrap()
                .is_empty()
        );
        store
            .record_startup_peak(
                &session,
                &context.token.step_id,
                &BTreeMap::from([("unified".into(), 90)]),
                103,
            )
            .unwrap();
        let peaks: Vec<i64> = store
            .conn
            .prepare("SELECT peak_bytes FROM startup_measurements ORDER BY peak_bytes")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(peaks, vec![90, 120, 999]);
        let tx = store.conn.unchecked_transaction().unwrap();
        let view = status(&tx, &fence.deployment_id).unwrap().unwrap();
        assert_eq!(view.measured.len(), 3);
        assert_eq!(
            view.measured
                .iter()
                .filter(|m| m.evidence_version == 0 && m.evidence_identity.is_none())
                .count(),
            1
        );
    }
}
