use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResourceError {
    #[error("invalid resource contract")]
    Invalid,
    #[error("unknown physical domain")]
    UnknownDomain,
    #[error("stale resource observation")]
    StaleObservation,
    #[error("device assignment conflict")]
    DeviceConflict,
    #[error("insufficient resources")]
    Insufficient,
    /// SPEC §7.2 (found live 2026-10-09: a 109.25 GiB cold charge under a
    /// 110 GiB managed limit was refused with no figures at all): the
    /// charge fits the managed limit, but the memory the host has available
    /// now, less the charge, would not leave the free reserve. Carries the
    /// figures the operator needs.
    #[error("{0}")]
    InsufficientAvailable(Box<AvailableShortfall>),
    #[error("resource category limit exceeded")]
    CategoryLimit,
    #[error("stale ledger epoch")]
    StaleEpoch,
}

/// SPEC §7.2: why the free-memory check refused a charge on one domain, in
/// bytes: what the host has available now, what the admission must find
/// there (the candidate's own charge and the charges of other starts not
/// yet resident), the free memory that must remain (the free reserve, less
/// what a device domain's reserve already absorbs, ADR 0019 §2) and how much
/// is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableShortfall {
    /// The ledger key of the domain (a host-scoped key on an enrolled host).
    pub domain: String,
    /// Whether the domain is a GPU's memory (ADR 0019).
    pub device: bool,
    pub available_bytes: i64,
    /// The candidate's own charge beyond what its processes already hold.
    pub charge_bytes: i64,
    /// Other owners' charges on the domain that are not resident yet.
    pub pending_bytes: i64,
    pub free_reserve_bytes: i64,
    pub short_bytes: i64,
    /// ADR 0035 §8 / SPEC §7.2: explanatory only, never resident credit.
    pub outside_processes: Option<OutsideProcesses>,
}

impl std::fmt::Display for AvailableShortfall {
    /// In the closed code status classifies (`insufficient_memory` or
    /// `insufficient_device_memory`) and capacity_blocked's wording: e.g.
    /// `insufficient_memory: needs 109.2 GiB of system memory, 118.2 GiB
    /// available and a 11.0 GiB free reserve to keep, 2.0 GiB short`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = if self.device {
            "insufficient_device_memory"
        } else {
            "insufficient_memory"
        };
        write!(
            f,
            "{code}: needs {} of {} memory",
            gib(self.charge_bytes),
            local_domain(&self.domain)
        )?;
        if self.pending_bytes > 0 {
            write!(
                f,
                " beside {} charged to starts not yet resident",
                gib(self.pending_bytes)
            )?;
        }
        write!(
            f,
            ", {} available and a {} free reserve to keep, {} short",
            gib(self.available_bytes),
            gib(self.free_reserve_bytes),
            gib(self.short_bytes)
        )?;
        if let Some(reason) = outside_processes_reason(self.outside_processes.as_ref()) {
            write!(f, "; {reason}")?;
        }
        Ok(())
    }
}

/// Which sub-limit of a domain a [`CategoryShortfall`] names (SPEC §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Parked,
    HostKv,
}

/// SPEC §7.2, §14 (#457): why a domain's parked or host-KV limit refused a
/// phase, in bytes: the candidate's own figure there, what other owners
/// already hold under the same limit, and the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryShortfall {
    /// The ledger key of the domain (a host-scoped key on an enrolled host).
    pub domain: String,
    /// Whether the domain is a GPU's memory (ADR 0019).
    pub device: bool,
    pub category: Category,
    pub need_bytes: i64,
    pub held_bytes: i64,
    pub limit_bytes: i64,
}

impl std::fmt::Display for CategoryShortfall {
    /// In `capacity_blocked`'s wording: e.g. `needs 24.5 GiB of system
    /// memory parked, above its whole 15.3 GiB parked limit (raise
    /// host.resource_policy.memory.system.parked_limit to at least 25079MiB)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, field, label) = match self.category {
            Category::Parked => ("memory parked", "parked_limit", "parked"),
            Category::HostKv => ("memory as host KV", "host_kv_limit", "host-KV"),
        };
        write!(
            f,
            "needs {} of {} {what}, ",
            gib(self.need_bytes),
            local_domain(&self.domain)
        )?;
        if self.held_bytes > 0 {
            write!(
                f,
                "{} free of its {} {label} limit",
                gib(self.limit_bytes.saturating_sub(self.held_bytes)),
                gib(self.limit_bytes)
            )?;
        } else {
            write!(f, "above its whole {} {label} limit", gib(self.limit_bytes))?;
        }
        let enrolled = self.domain.starts_with("host/");
        if self.device && !enrolled {
            return write!(
                f,
                " (a card's {label} limit is derived from the card and is not settable)"
            );
        }
        let setting = if enrolled {
            format!(
                "the host's resource_policy.domains.{}.{field}",
                local_domain(&self.domain)
            )
        } else {
            format!("host.resource_policy.memory.system.{field}")
        };
        let needed = self.need_bytes.saturating_add(self.held_bytes.max(0));
        let mib = needed.saturating_add((1 << 20) - 1) / (1 << 20);
        write!(f, " (raise {setting} to at least {mib}MiB)")
    }
}

/// Operator-facing binary quantities: GiB, MiB, KiB, or integral bytes.
pub fn gib(bytes: i64) -> String {
    let bytes = bytes.max(0);
    for (unit, scale) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        // Promote values whose one-decimal display would round to 1024.
        if bytes >= scale || (scale > (1 << 10) && bytes >= scale - scale / 20480) {
            let bytes = bytes.max(scale);
            if scale < (1 << 30) && bytes % scale == 0 {
                return format!("{} {unit}", bytes / scale);
            }
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

/// ADR 0035 §8 / SPEC §7.2: name at most three largest outside GPU holders.
/// Plain wording shared by warnings, admission refusals and free-memory checks;
/// callers must attach it only when observed available memory is limiting.
pub fn outside_processes_reason(outside: Option<&OutsideProcesses>) -> Option<String> {
    let outside = outside?;
    let mut largest: [Option<&OutsideProcess>; 3] = [None; 3];
    for process in &outside.processes {
        let mut candidate = Some(process);
        for slot in &mut largest {
            if candidate.is_some_and(|p| slot.is_none_or(|s| p.bytes > s.bytes)) {
                std::mem::swap(slot, &mut candidate);
            }
        }
    }
    largest[0]?;
    let mut reason = String::from("outside GPU processes: ");
    for (index, process) in largest.into_iter().flatten().enumerate() {
        if index > 0 {
            reason.push_str(", ");
        }
        write!(
            reason,
            "PID {} {} ({}",
            process.pid,
            process.name.as_deref().unwrap_or("unknown"),
            gib(i64::try_from(process.bytes).unwrap_or(i64::MAX))
        )
        .expect("writing to a string");
        if process.other_keystone {
            write!(
                reason,
                "; another Keystone, state dir {}",
                process.keystone_state_dir.as_deref().unwrap_or("unknown")
            )
            .expect("writing to a string");
        }
        reason.push(')');
    }
    Some(reason)
}

/// A domain's own name: an enrolled host's ledger key
/// (`host/<n>:<host>/domain/<id>`) shown as its local id.
pub fn local_domain(key: &str) -> &str {
    match key
        .strip_prefix("host/")
        .and_then(|k| k.rsplit_once("/domain/"))
    {
        Some((_, local)) => local,
        None => key,
    }
}

/// SPEC §7.2 (found live 2026-10-09): a deployment is admitted against the
/// memory a host has available now, not its total, and must leave the free
/// reserve. When the domain's managed limit plus that reserve exceeds what is
/// available now (plus what deployments already charged there hold), a
/// deployment sized near the limit is refused until memory is freed, though
/// the limits fit the total. The warning that says so with its figures, or
/// `None`. A warning only: nothing is refused for it.
pub fn headroom_warning(
    limit: &MemoryLimit,
    observation: &MemoryObservation,
    charged_bytes: i64,
) -> Option<String> {
    // ADR 0019 §2: a device domain keeps only the part of its reserve that
    // unaccounted memory does not already take; nothing is credited as held.
    let reserve = limit.required_free(observation.capacity_bytes, observation.available_bytes, 0);
    let needed = limit.managed_bytes.saturating_add(reserve);
    let covered = observation
        .available_bytes
        .saturating_add(charged_bytes.max(0));
    if needed <= covered {
        return None;
    }
    let held = if charged_bytes > 0 {
        format!(
            " (plus {} charged to deployments there)",
            gib(charged_bytes)
        )
    } else {
        String::new()
    };
    let mut warning = format!(
        "{} memory has {} available{held}, less than its {} managed limit plus its {} remaining \
         reserve ({}): a deployment near the limit cannot be admitted until {} more is free",
        local_domain(&limit.domain),
        gib(observation.available_bytes),
        gib(limit.managed_bytes),
        gib(reserve),
        gib(needed),
        gib(needed - covered)
    );
    let enrolled = limit.domain.starts_with("host/");
    let suggested_mib = observation.available_bytes.saturating_sub(reserve).max(0) / (1 << 20);
    if !enrolled && limit.reserve_absorbs_unmanaged {
        warning.push_str("; a card's limit is derived from the card and is not settable");
    } else if charged_bytes == 0 && suggested_mib > 0 {
        let setting = if enrolled {
            format!(
                "the host's resource_policy.domains.{}.managed_limit",
                local_domain(&limit.domain)
            )
        } else {
            "host.resource_policy.memory.system.managed_limit".into()
        };
        write!(
            warning,
            "; lower {setting} to at most {suggested_mib}MiB at this snapshot"
        )
        .expect("writing to a string");
    }
    if let Some(reason) = outside_processes_reason(observation.outside_processes.as_ref()) {
        write!(warning, "; {reason}").expect("writing to a string");
    }
    Some(warning)
}

/// ADR 0035 §8 / SPEC §7.2: diagnostic GPU holders outside this Keystone's
/// process tree. These bytes never grant admission credit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideProcess {
    pub pid: u32,
    pub name: Option<String>,
    pub bytes: u64,
    pub keystone_state_dir: Option<String>,
    pub other_keystone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideProcessRemainder {
    pub count: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideProcesses {
    /// ADR 0046: complete, non-overlapping attribution for this physical
    /// domain's ordinary sample, including the remainder. Diagnostic-only
    /// or legacy observations are unqualified; empty is zero only when true.
    #[serde(default)]
    pub complete: bool,
    pub processes: Vec<OutsideProcess>,
    pub remainder: Option<OutsideProcessRemainder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryObservation {
    pub domain: String,
    pub capacity_bytes: i64,
    pub available_bytes: i64,
    pub sampled_at_ms: i64,
    /// Diagnostic holders; only a complete, domain-associated observation
    /// qualifies as outside-use attribution. `None` never establishes zero.
    pub outside_processes: Option<OutsideProcesses>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Qualified lower-bound attribution of resident bytes to one owner and domain.
///
/// The attribution must come from the same coherent availability sample and current
/// runtime identity as the corresponding [`MemoryObservation`]. It is neither a
/// reservation nor credit inferred from a global availability delta. Use zero credit
/// when qualified attribution is unavailable. Numeric validation of these fields
/// cannot establish the attribution itself.
pub struct ResidentFloor {
    pub owner: String,
    pub domain: String,
    pub bytes: i64,
    pub sampled_at_ms: i64,
}

/// ADR 0007: the memory one process holds, as its host sampled it together
/// with the availability it reports (GPU memory the driver attributes to the
/// process plus its anonymous resident pages). Bound to the process identity
/// (pid, boot id and start ticks), never to a deployment: the lifecycle
/// authority attributes it to an owner only by matching that identity against
/// the runtime it recorded, and credits it only as a lower bound
/// ([`ResidentFloor`]). A reading source cannot grant credit by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessResident {
    pub pid: u32,
    pub boot_id: String,
    pub start_ticks: u64,
    /// `device_bytes + host_bytes`: the credit on a unified domain, where
    /// both come from one pool, and the only figure an older peer reports.
    pub bytes: i64,
    /// ADR 0019: GPU memory the driver attributes to the process, credited
    /// against a `device` domain. Zero when the reporter did not split it.
    /// ADR 0035 §8: the sum of `per_device` whenever that is reported.
    pub device_bytes: i64,
    /// ADR 0019: anonymous resident pages, credited against a `distinct`
    /// system domain. Zero when the reporter did not split it.
    pub host_bytes: i64,
    /// ADR 0035 §8: the process's GPU memory per GPU, one entry per GPU it
    /// holds memory on, by host-local device id (`gpuN`). Each GPU's bytes
    /// are credited to that GPU's domain only. Empty from a reporter that
    /// does not read per GPU (an older host): `device_bytes` is then the
    /// only figure, credited only to an owner with one device allocation.
    pub per_device: Vec<DeviceBytes>,
}

/// ADR 0035 §8: the GPU memory one process holds on one GPU.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeviceBytes {
    /// The host-local device id (`gpuN`), as the host's inventory names it.
    pub device: String,
    pub bytes: u64,
}

impl ProcessResident {
    /// ADR 0035 §8: the GPU memory this process holds on `device`, when the
    /// reporter read per GPU; `None` when it did not (`per_device` empty).
    pub fn bytes_on(&self, device: &str) -> Option<u64> {
        if self.per_device.is_empty() {
            return None;
        }
        Some(
            self.per_device
                .iter()
                .filter(|entry| entry.device == device)
                .fold(0_u64, |sum, entry| sum.saturating_add(entry.bytes)),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLimit {
    pub domain: String,
    pub managed_bytes: i64,
    pub free_reserve_bytes: i64,
    /// ADR 0019 §2 (found live on a 16 GB laptop GPU, 2026-10-03): on a
    /// `device` domain the free reserve absorbs memory the card holds outside
    /// Keystone's accounting (the driver's own reservation, a display server).
    /// Only the part of the reserve that this memory does not already take must
    /// stay free; see [`MemoryLimit::required_free`]. Always `false` on host
    /// memory, where the whole reserve stays free for the operating system.
    pub reserve_absorbs_unmanaged: bool,
    pub host_kv_bytes: Option<i64>,
    pub parked_bytes: Option<i64>,
}

impl MemoryLimit {
    /// The free memory that must remain after admission on this domain,
    /// given its observation and the memory Keystone's own processes were
    /// sampled holding there (`held`, a verified lower bound).
    ///
    /// ADR 0019 §2: the ledger keeps every charge within `managed_bytes`
    /// (capacity minus the reserve), so the reserve is already outside every
    /// charge. On a device domain the memory nobody accounts for (capacity
    /// minus available minus `held`) sits in that reserve; requiring the whole
    /// reserve free on top of it counted it twice, and a deployment sized to
    /// the managed limit could never start (a 16 GB card loses about 0.35 GiB
    /// to the driver's own reservation before any process runs). Unattributed
    /// engine memory counts as unaccounted, which only lowers the requirement
    /// to the physical fit, never below it.
    pub fn required_free(&self, capacity: i64, available: i64, held: i64) -> i64 {
        if !self.reserve_absorbs_unmanaged {
            return self.free_reserve_bytes;
        }
        absorbing_reserve(self.free_reserve_bytes, capacity, available, held)
    }
}

/// ADR 0019 §2: the part of a device domain's `reserve` that must stay free
/// when the card has `available` of `capacity` bytes free and Keystone's own
/// processes hold `held` bytes of the rest: the reserve less what nobody
/// accounts for, never negative.
pub fn absorbing_reserve(reserve: i64, capacity: i64, available: i64, held: i64) -> i64 {
    let unaccounted = capacity
        .saturating_sub(available)
        .saturating_sub(held)
        .max(0);
    reserve.saturating_sub(unaccounted).max(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sharing {
    Shared,
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceClaim {
    pub device: String,
    pub sharing: Sharing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    pub domain: String,
    pub bytes: i64,
    pub host_kv_bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourcePhase {
    Cold,
    Ready,
    Parking,
    Parked,
    Wake,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseFootprint {
    pub phase: ResourcePhase,
    pub allocations: Vec<Allocation>,
    pub devices: Vec<DeviceClaim>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipeFootprints {
    pub cold: PhaseFootprint,
    pub ready: PhaseFootprint,
    pub parking: PhaseFootprint,
    pub parked: PhaseFootprint,
    pub wake: PhaseFootprint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub epoch: u64,
    pub owners: BTreeMap<String, PhaseFootprint>,
}

pub fn validate_footprint(f: &PhaseFootprint) -> Result<(), ResourceError> {
    let mut domains = BTreeSet::new();
    let mut devices = BTreeSet::new();
    if f.allocations.is_empty() {
        return Err(ResourceError::Invalid);
    }
    for a in &f.allocations {
        if a.domain.is_empty()
            || !domains.insert(&a.domain)
            || a.bytes < 0
            || a.host_kv_bytes < 0
            || a.host_kv_bytes > a.bytes
        {
            return Err(ResourceError::Invalid);
        }
    }
    for d in &f.devices {
        if d.device.is_empty() || !devices.insert(&d.device) {
            return Err(ResourceError::Invalid);
        }
    }
    if f.phase == ResourcePhase::Parked && !f.devices.is_empty() {
        return Err(ResourceError::Invalid);
    }
    Ok(())
}

pub fn claims_conflict(a: &[DeviceClaim], b: &[DeviceClaim]) -> bool {
    a.iter().any(|x| {
        b.iter().any(|y| {
            x.device == y.device
                && (x.sharing == Sharing::Exclusive || y.sharing == Sharing::Exclusive)
        })
    })
}

pub fn validate_recipe(r: &RecipeFootprints) -> Result<(), ResourceError> {
    for (f, expected) in [
        (&r.cold, ResourcePhase::Cold),
        (&r.ready, ResourcePhase::Ready),
        (&r.parking, ResourcePhase::Parking),
        (&r.parked, ResourcePhase::Parked),
        (&r.wake, ResourcePhase::Wake),
    ] {
        validate_footprint(f)?;
        if f.phase != expected {
            return Err(ResourceError::Invalid);
        }
    }
    let domain_set = |f: &PhaseFootprint| {
        f.allocations
            .iter()
            .map(|a| a.domain.clone())
            .collect::<BTreeSet<_>>()
    };
    let domains = domain_set(&r.ready);
    for f in [&r.cold, &r.parking, &r.parked, &r.wake] {
        if domain_set(f) != domains {
            return Err(ResourceError::Invalid);
        }
    }
    for (peak, base) in peaks_and_bases(r) {
        for b in &base.allocations {
            let p = peak
                .allocations
                .iter()
                .find(|p| p.domain == b.domain)
                .ok_or(ResourceError::Invalid)?;
            if p.bytes < b.bytes || p.host_kv_bytes < b.host_kv_bytes {
                return Err(ResourceError::Invalid);
            }
        }
    }
    Ok(())
}

/// Each transient phase and the steady phase it begins or ends in.
fn peaks_and_bases(r: &RecipeFootprints) -> [(&PhaseFootprint, &PhaseFootprint); 5] {
    [
        (&r.cold, &r.ready),
        (&r.parking, &r.ready),
        (&r.parking, &r.parked),
        (&r.wake, &r.parked),
        (&r.wake, &r.ready),
    ]
}

/// SPEC §7.3: a start's or a wake's completion replaces the held peak with the
/// Ready footprint without admission, so a base phase may claim no device its
/// peak did not already hold at least as strongly. Otherwise a second
/// exclusive owner enters the ledger unchecked.
///
/// Checked when a revision is written, not by [`validate_recipe`]: a revision
/// accepted before this rule must still decode, stop and be replaced.
pub fn validate_device_coverage(r: &RecipeFootprints) -> Result<(), ResourceError> {
    for (peak, base) in peaks_and_bases(r) {
        if !base.devices.iter().all(|b| {
            peak.devices.iter().any(|p| {
                p.device == b.device && (p.sharing == b.sharing || p.sharing == Sharing::Exclusive)
            })
        }) {
            return Err(ResourceError::Invalid);
        }
    }
    Ok(())
}

#[test]
fn operator_quantities_preserve_small_nonzero_values() {
    for (bytes, expected) in [
        (-1, "0 B"),
        (0, "0 B"),
        (1, "1 B"),
        (1023, "1023 B"),
        (1024, "1 KiB"),
        ((1 << 20) - 1, "1 MiB"),
        (1 << 20, "1 MiB"),
        (43 << 20, "43 MiB"),
        ((1 << 30) - 1, "1.0 GiB"),
        (1 << 30, "1.0 GiB"),
    ] {
        assert_eq!(gib(bytes), expected);
    }
}

#[test]
fn headroom_names_remaining_reserve_and_current_integral_mib_limit() {
    let limit = MemoryLimit {
        domain: "host/1:h/domain/gpu0".into(),
        managed_bytes: 7936 << 20,
        free_reserve_bytes: 256 << 20,
        reserve_absorbs_unmanaged: true,
        host_kv_bytes: None,
        parked_bytes: None,
    };
    let mut observation = MemoryObservation {
        outside_processes: None,
        domain: "gpu0".into(),
        capacity_bytes: 8192 << 20,
        available_bytes: 7893 << 20,
        sampled_at_ms: 1,
    };
    let warning = headroom_warning(&limit, &observation, 0).unwrap();
    assert!(warning.contains("0 B remaining reserve"), "{warning}");
    assert!(warning.contains("43 MiB more"), "{warning}");
    assert!(
        warning.contains("managed_limit to at most 7893MiB at this snapshot"),
        "{warning}"
    );
    observation.available_bytes += (1 << 20) - 1;
    let warning = headroom_warning(&limit, &observation, 2 << 20).unwrap();
    assert!(!warning.contains("to at most"), "{warning}");
    let limit = MemoryLimit {
        reserve_absorbs_unmanaged: false,
        ..limit
    };
    let warning = headroom_warning(&limit, &observation, 0).unwrap();
    assert!(warning.contains("256 MiB remaining reserve"), "{warning}");
    assert!(
        warning.contains("managed_limit to at most 7637MiB at this snapshot"),
        "{warning}"
    );
    observation.available_bytes = 0;
    let warning = headroom_warning(&limit, &observation, 0).unwrap();
    assert!(!warning.contains("to at most"), "{warning}");
    let standalone = MemoryLimit {
        domain: "gpu0".into(),
        reserve_absorbs_unmanaged: true,
        ..limit
    };
    let warning = headroom_warning(&standalone, &observation, 0).unwrap();
    assert!(warning.contains("not settable"), "{warning}");
    assert!(!warning.contains("to at most"), "{warning}");
}

#[test]
fn phase_names_include_transient_parking() {
    assert_ne!(ResourcePhase::Parking, ResourcePhase::Parked);
    assert_ne!(ResourcePhase::Cold, ResourcePhase::Wake);
}

// SPEC §7.2: the free-memory refusal names its figures in capacity_blocked's
// wording, under the closed code status classifies.
#[test]
fn the_free_memory_refusal_names_its_figures() {
    let refusal = ResourceError::InsufficientAvailable(Box::new(AvailableShortfall {
        outside_processes: None,
        domain: "system".into(),
        device: false,
        available_bytes: 118 << 30,
        charge_bytes: 109 << 30,
        pending_bytes: 0,
        free_reserve_bytes: 11 << 30,
        short_bytes: 2 << 30,
    }));
    assert_eq!(
        refusal.to_string(),
        "insufficient_memory: needs 109.0 GiB of system memory, 118.0 GiB available and a \
         11.0 GiB free reserve to keep, 2.0 GiB short"
    );
    let ResourceError::InsufficientAvailable(mut shortfall) = refusal else {
        unreachable!()
    };
    shortfall.domain = "host/4:h-01/domain/gpu0".into();
    shortfall.device = true;
    shortfall.pending_bytes = 3 << 30;
    assert_eq!(
        shortfall.to_string(),
        "insufficient_device_memory: needs 109.0 GiB of gpu0 memory beside 3.0 GiB charged to \
         starts not yet resident, 118.0 GiB available and a 11.0 GiB free reserve to keep, \
         2.0 GiB short"
    );
}

// SPEC §7.2: the start-time warning appears only when the managed limit plus
// the free reserve exceeds the memory available now (with what deployments
// already charged there hold); the total alone never decides it.
#[test]
fn the_headroom_warning_appears_only_when_available_memory_falls_short() {
    const GIB: i64 = 1 << 30;
    let limit = MemoryLimit {
        domain: "system".into(),
        managed_bytes: 110 * GIB,
        free_reserve_bytes: 11 * GIB,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    };
    let observed = |available: i64| MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 122 * GIB,
        available_bytes: available,
        sampled_at_ms: 1,
    };
    let warning = headroom_warning(&limit, &observed(118 * GIB), 0).expect("short");
    for figure in [
        "118.0 GiB",
        "110.0 GiB",
        "11.0 GiB",
        "121.0 GiB",
        "3.0 GiB more",
    ] {
        assert!(warning.contains(figure), "{figure}: {warning}");
    }
    assert!(warning.starts_with("system memory"), "{warning}");
    // Enough available, or the shortfall held by deployments already charged.
    assert_eq!(headroom_warning(&limit, &observed(121 * GIB), 0), None);
    assert_eq!(
        headroom_warning(&limit, &observed(118 * GIB), 3 * GIB),
        None
    );
    let held = headroom_warning(&limit, &observed(100 * GIB), 20 * GIB / 2).unwrap();
    assert!(held.contains("plus 10.0 GiB charged"), "{held}");
    assert!(held.contains("11.0 GiB more"), "{held}");
    // ADR 0019 §2: a device domain at idle, the driver's own memory inside
    // its reserve, can hold a deployment at its limit: no warning.
    let device = MemoryLimit {
        domain: "gpu0".into(),
        managed_bytes: 14 * GIB,
        free_reserve_bytes: 2 * GIB,
        reserve_absorbs_unmanaged: true,
        ..limit
    };
    let card = MemoryObservation {
        outside_processes: None,
        domain: "gpu0".into(),
        capacity_bytes: 16 * GIB,
        available_bytes: 15 * GIB,
        sampled_at_ms: 1,
    };
    assert_eq!(headroom_warning(&device, &card, 0), None);
}

// T26, T29: ADR 0035 §8 / SPEC §7.2 names only the largest outside holders,
// never their arguments, and identifies another Keystone even without its path.
#[test]
fn outside_holder_wording_is_bounded_and_preserves_unknowns() {
    let holder =
        |pid, bytes, name: Option<&str>, other_keystone, state: Option<&str>| OutsideProcess {
            pid,
            bytes,
            name: name.map(str::to_owned),
            other_keystone,
            keystone_state_dir: state.map(str::to_owned),
        };
    let outside = OutsideProcesses {
        complete: false,
        processes: vec![
            holder(1, 1 << 30, Some("small"), false, None),
            holder(3, 3 << 30, Some("python"), true, Some("/srv/other")),
            holder(4, 4 << 30, None, true, None),
            holder(2, 2 << 30, Some("worker"), false, None),
        ],
        remainder: Some(OutsideProcessRemainder { count: 7, bytes: 7 }),
    };
    assert_eq!(
        outside_processes_reason(Some(&outside)).unwrap(),
        "outside GPU processes: PID 4 unknown (4.0 GiB; another Keystone, state dir unknown), \
         PID 3 python (3.0 GiB; another Keystone, state dir /srv/other), PID 2 worker (2.0 GiB)"
    );
    assert_eq!(outside_processes_reason(None), None);
    assert_eq!(
        outside_processes_reason(Some(&OutsideProcesses {
            complete: false,
            processes: vec![],
            remainder: None,
        })),
        None
    );
}

// T26, T29: outside holders explain a headroom warning only while free memory
// is short; unavailable/empty attribution keeps the existing wording unchanged.
#[test]
fn headroom_warning_appends_outside_holders_only_when_free_is_short() {
    let limit = MemoryLimit {
        domain: "gpu0".into(),
        managed_bytes: 14 << 30,
        free_reserve_bytes: 2 << 30,
        reserve_absorbs_unmanaged: true,
        host_kv_bytes: None,
        parked_bytes: None,
    };
    let mut observation = MemoryObservation {
        domain: "gpu0".into(),
        capacity_bytes: 16 << 30,
        available_bytes: 8 << 30,
        sampled_at_ms: 1,
        outside_processes: None,
    };
    let original = headroom_warning(&limit, &observation, 0).unwrap();
    observation.outside_processes = Some(OutsideProcesses {
        complete: false,
        processes: vec![],
        remainder: None,
    });
    assert_eq!(headroom_warning(&limit, &observation, 0).unwrap(), original);
    observation
        .outside_processes
        .as_mut()
        .unwrap()
        .processes
        .push(OutsideProcess {
            pid: 42,
            name: Some("python".into()),
            bytes: 8 << 30,
            keystone_state_dir: None,
            other_keystone: false,
        });
    let reason = outside_processes_reason(observation.outside_processes.as_ref()).unwrap();
    assert_eq!(
        headroom_warning(&limit, &observation, 0).unwrap(),
        format!("{original}; {reason}")
    );
    observation.available_bytes = 16 << 30;
    assert_eq!(headroom_warning(&limit, &observation, 0), None);
}

// T26, T29: wire/snapshot adapters can serialize unavailable process metadata
// as null instead of inventing an empty process name or Keystone state directory.
#[test]
fn outside_process_metadata_serializes_unknown_fields_as_null() {
    let outside = OutsideProcesses {
        complete: false,
        processes: vec![OutsideProcess {
            pid: 7,
            name: None,
            bytes: 1,
            keystone_state_dir: None,
            other_keystone: true,
        }],
        remainder: Some(OutsideProcessRemainder { count: 2, bytes: 3 }),
    };
    assert_eq!(
        serde_json::to_value(outside).unwrap(),
        serde_json::json!({
            "complete": false,
            "processes": [{
                "pid": 7, "name": null, "bytes": 1,
                "keystone_state_dir": null, "other_keystone": true
            }],
            "remainder": {"count": 2, "bytes": 3}
        })
    );
}

// T59 / ADR 0046: old diagnostic payloads never become qualified attribution.
#[test]
fn legacy_outside_processes_are_not_complete() {
    let outside: OutsideProcesses =
        serde_json::from_str(r#"{"processes":[],"remainder":null}"#).unwrap();
    assert!(!outside.complete);
}
