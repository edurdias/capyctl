//! SPEC §13: transport sessions never release ownership or grant execution authority.
use crate::enrollment::EnrollmentAuthority;
use keystone_config::registration::valid_memory_source as memory_source_valid;
#[cfg(test)]
use keystone_config::registration::MAX_MEMORY_SOURCE;
use keystone_protocol::{
    capabilities,
    pb::{self, agent_control_server::AgentControl, agent_to_server, server_to_agent},
    version,
};
use prost::Message;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
/// ADR 0017: the release version hosts are judged against (this build's).
pub const SERVER_VERSION: &str = version::BINARY_VERSION;
const CAPACITY: usize = 16;
/// SPEC §4.3, §13: queue slots commands and heartbeats never take, so the
/// session's own replies (SessionReady, a drain acknowledgement) always fit.
const REPLY_RESERVE: usize = 4;
/// How long the session waits for room for one of its own replies.
const REPLY_BOUND: Duration = Duration::from_secs(5);
/// SPEC §13: a command already delivered on a live session is redelivered on
/// that session after this, doubling up to `REDELIVER_MAX`; a new session gets
/// it at once. A lost or ignored result is still asked for again.
const REDELIVER_FIRST: Duration = Duration::from_secs(2);
const REDELIVER_MAX: Duration = Duration::from_secs(8);
/// Queue a command or heartbeat only while the reply reserve stays free.
fn send_command(
    outgoing: &mpsc::Sender<Result<pb::ServerToAgent, Status>>,
    message: pb::ServerToAgent,
) -> bool {
    outgoing.capacity() > REPLY_RESERVE && outgoing.try_send(Ok(message)).is_ok()
}
/// Send one of the session's own replies, waiting a bounded time for room.
async fn send_reply(
    outgoing: &mpsc::Sender<Result<pb::ServerToAgent, Status>>,
    message: pb::ServerToAgent,
) -> Result<(), Box<Status>> {
    match tokio::time::timeout(REPLY_BOUND, outgoing.send(Ok(message))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Box::new(Status::resource_exhausted(
            "host response queue unavailable",
        ))),
    }
}
#[derive(Clone, serde::Serialize)]
pub struct HostSessionView {
    pub host_id: String,
    pub session_id: String,
    pub online: bool,
    pub reconciled: bool,
    pub eligible: bool,
    /// Owner decision 4 (2026-09-22): a drain of this host has a Stop that has
    /// not settled; the host is not eligible for placement while it stands.
    pub drain_pending: bool,
    /// Owner decision 2026-09-23: the host's session is up but its heartbeats
    /// have been silent past the suspend bound; dispatch to it is suspended.
    pub unresponsive: bool,
    /// ADR 0017: the release version the host declared (empty from a host
    /// that predates the version skew policy).
    pub binary_version: String,
    /// ADR 0017: `supported`, `upgrade_recommended` or `upgrade_required`
    /// (drain-only). A refused (newer) host has no session.
    pub compatibility: &'static str,
    /// ADR 0017: why, when not supported on the server's own line.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub compatibility_reason: String,
    /// ADR 0017: the post-baseline protocol features the host declared.
    pub capabilities: Vec<String>,
    /// ADR 0017: the server-to-host features this server uses that the host
    /// did not declare. Operations needing one are refused for this host
    /// (`host_capability_missing:<name>`); a placement requirement among them
    /// keeps the host out of placement.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities_missing: Vec<String>,
    pub domains: Vec<DomainView>,
    pub profiles: Vec<ProfileView>,
    /// ADR 0028 §12 (R12): the saver maps of the SGLang group members this
    /// host runs, as its latest report gave them. Park and wake evidence
    /// only; never shown in status.
    #[serde(skip)]
    pub member_savers: Vec<MemberSaverView>,
    /// ADR 0028 §3, §15: the peer address the host offers its group peers
    /// and its check findings (`host_tuning_warning:<item>`, refusals under
    /// `require_rdma`, `peer_address_not_local`), as its latest report gave
    /// them. Absent for a host that declares no peer address. Status shows
    /// the findings beside the host's group members.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupInventoryView>,
    /// SPEC §7.2 (found live 2026-10-09): the host's domains whose managed
    /// limit plus free reserve exceeds the memory available when the host
    /// published its policy, with the figures. A deployment near the limit
    /// is refused there until memory is freed. A warning only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub memory_warnings: Vec<String>,
    /// ADR 0037 §13: the host role's tracing status as its latest report
    /// gave it. Absent from a host that reports none (an older host).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracing: Option<HostTracingView>,
}
/// ADR 0037 §13: a host role's tracing: off, or on with its endpoint, the
/// spans it dropped and its last export error since it started.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HostTracingView {
    pub on: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub spans_dropped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_export_error: Option<String>,
}
/// ADR 0037 §13: the longest endpoint and export error status shows; a
/// longer one is cut, never refused.
pub const MAX_TRACING_ENDPOINT: usize = 2048;
pub const MAX_TRACING_ERROR: usize = capabilities::MAX_REASON;
impl HostTracingView {
    /// The tracing status one report carries; `None` when it carries none.
    pub fn of(inventory: &pb::ReportInventory) -> Option<Self> {
        let tracing = inventory.tracing.as_ref()?;
        Some(Self {
            on: tracing.on,
            endpoint: bounded_text(&tracing.endpoint, MAX_TRACING_ENDPOINT),
            spans_dropped: tracing.spans_dropped,
            last_export_error: bounded_text(&tracing.last_export_error, MAX_TRACING_ERROR),
        })
    }
}
/// A host's text as status shows it: control characters dropped, cut to
/// `max` bytes on a character boundary; `None` when nothing is left.
fn bounded_text(text: &str, max: usize) -> Option<String> {
    let mut kept = String::new();
    for c in text.chars().filter(|c| !c.is_control()) {
        if kept.len() + c.len_utf8() > max {
            break;
        }
        kept.push(c);
    }
    (!kept.is_empty()).then_some(kept)
}
/// ADR 0028 §3: a host's group facts as its inventory reports them.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct GroupInventoryView {
    pub peer_address: std::net::IpAddr,
    pub findings: Vec<String>,
}
/// ADR 0028 §3: the most findings one report may carry (three tuning items
/// and the address check, with room to spare).
pub const MAX_GROUP_FINDINGS: usize = 16;
impl GroupInventoryView {
    /// The group facts one report carries. A report outside its bounds (an
    /// address that does not parse, too many findings, one that is not a
    /// closed code) carries none: nothing partial is shown.
    pub(crate) fn of(inventory: &pb::ReportInventory) -> Option<Self> {
        let group = inventory.group.as_ref()?;
        if group.findings.len() > MAX_GROUP_FINDINGS
            || !group
                .findings
                .iter()
                .all(|f| keystone_domain::diagnostics::is_closed_code(f))
        {
            return None;
        }
        Some(Self {
            peer_address: group.peer_address.parse().ok()?,
            findings: group.findings.clone(),
        })
    }
}
/// ADR 0028 §12 (R12): one SGLang group member's saver map, read by its own
/// host from its own observation directory and reported on its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberSaverView {
    /// The member's Launch command id.
    pub owned_handle: String,
    pub mapped_bytes: i64,
    /// When the host began the read, on the controller clock.
    pub observed_at_ms: i64,
}
/// ADR 0028 §12: the most member saver maps one report may carry.
pub const MAX_MEMBER_SAVERS: usize = 64;
impl MemberSaverView {
    /// The saver maps one report carries. A report outside its bounds (too
    /// many, a malformed handle, a negative size, a time beyond the tolerated
    /// host clock lead) carries none: no partial evidence is kept.
    pub(crate) fn of(inventory: &pb::ReportInventory) -> Vec<Self> {
        if inventory.member_savers.len() > MAX_MEMBER_SAVERS {
            return Vec::new();
        }
        let now = keystone_protocol::now_unix_ms();
        let one = |saver: &pb::MemberSaver| {
            if !bounded_name(&saver.owned_handle) || saver.mapped_bytes < 0 {
                return None;
            }
            Some(Self {
                owned_handle: saver.owned_handle.clone(),
                mapped_bytes: saver.mapped_bytes,
                observed_at_ms: controller_time(saver.observed_at_unix_ms, now)?,
            })
        };
        inventory
            .member_savers
            .iter()
            .map(one)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }
}
#[derive(Clone, serde::Serialize)]
pub struct DomainView {
    pub domain_id: String,
    pub kind: String,
    pub observed_bytes: i64,
    pub observed_at_unix: i64,
    pub capacity_bytes: i64,
    pub available_bytes: i64,
    pub observed_at_unix_ms: i64,
    /// ADR 0019: the host-local device a `device` domain reads.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub device_id: String,
    /// SPEC §7.2: what bounded a host-memory domain's reading (`meminfo`, or
    /// `cgroup_v2:<cgroup>` when a container or unit limit did). Status only.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub memory_source: String,
    /// ADR 0035 §8 / SPEC §7.2: outside GPU holders are diagnostic only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outside_processes: Vec<keystone_domain::resources::OutsideProcess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_processes_remainder: Option<keystone_domain::resources::OutsideProcessRemainder>,
    /// ADR 0007: per-process resident memory sampled beside this domain's
    /// availability (`process_residency`). Evidence for admission only; never
    /// shown in status.
    #[serde(skip)]
    pub residents: Vec<keystone_domain::resources::ProcessResident>,
}
impl DomainView {
    /// The views of every reported domain.
    fn all(domains: &[pb::DomainObservation]) -> Vec<Self> {
        // ADR 0035 §8: the GPUs this report observes, by host device id.
        let devices: std::collections::BTreeSet<&str> = domains
            .iter()
            .filter(|d| d.kind == "device" && !d.device_id.is_empty())
            .map(|d| d.device_id.as_str())
            .collect();
        domains.iter().map(|d| Self::of(d, &devices)).collect()
    }

    /// The view of one reported domain, beside the GPUs the report observes.
    /// Residents outside their bounds are dropped as a whole: no credit is
    /// safe, a partial one is not.
    fn of(d: &pb::DomainObservation, devices: &std::collections::BTreeSet<&str>) -> Self {
        let valid = d.residents.len() <= crate::agent_sessions::MAX_RESIDENTS
            && d.residents.iter().all(|r| {
                // ADR 0019: the split figures, when reported, add up to the
                // sum; the host pages alone are bounded by this (host) domain,
                // and the sum only when it is not split (an older host, whose
                // sum is one pool's).
                let split = r.device_bytes != 0 || r.host_bytes != 0;
                r.pid != 0
                    && r.start_ticks != 0
                    && r.boot_id.len() == 36
                    && r.resident_bytes >= 0
                    && r.device_bytes >= 0
                    && r.host_bytes >= 0
                    && if split {
                        r.device_bytes.checked_add(r.host_bytes) == Some(r.resident_bytes)
                            && r.host_bytes <= d.capacity_bytes
                    } else {
                        r.resident_bytes <= d.capacity_bytes
                    }
                    && per_device_valid(r, devices)
            });
        let (outside_processes, outside_processes_remainder) = outside_processes_of(d)
            .map(|outside| (outside.processes, outside.remainder))
            .unwrap_or_default();
        Self {
            domain_id: d.domain_id.clone(),
            kind: d.kind.clone(),
            observed_bytes: d.observed_bytes,
            observed_at_unix: d.observed_at_unix,
            capacity_bytes: d.capacity_bytes,
            available_bytes: d.available_bytes,
            observed_at_unix_ms: d.observed_at_unix_ms.min(keystone_protocol::now_unix_ms()),
            device_id: d.device_id.clone(),
            // Optional diagnostics never deny publication or reach status unchecked.
            memory_source: if memory_source_valid(&d.memory_source) {
                d.memory_source.clone()
            } else {
                String::new()
            },
            outside_processes,
            outside_processes_remainder,
            residents: if valid {
                d.residents
                    .iter()
                    .map(|r| keystone_domain::resources::ProcessResident {
                        pid: r.pid,
                        boot_id: r.boot_id.clone(),
                        start_ticks: r.start_ticks,
                        bytes: r.resident_bytes,
                        // ADR 0019 (`device_memory_domains`): each domain is
                        // credited from its own figure. An older host sends
                        // neither (both 0), so only a unified domain, which
                        // is credited the sum, receives its credit, exactly
                        // as before; its device or system domain gets none.
                        device_bytes: r.device_bytes,
                        host_bytes: r.host_bytes,
                        // ADR 0035 §8: each GPU's bytes, credited to that
                        // GPU's domain only. Empty from an older host.
                        per_device: r
                            .per_device
                            .iter()
                            .map(|d| keystone_domain::resources::DeviceBytes {
                                device: d.device_id.clone(),
                                bytes: d.bytes,
                            })
                            .collect(),
                    })
                    .collect()
            } else {
                Vec::new()
            },
        }
    }
}

/// ADR 0035 §8: a resident's per-GPU readings, when reported, name distinct
/// host devices (`gpuN`; each a GPU the report observes, when it observes
/// any as a `device` domain) and add up to its `device_bytes`.
fn per_device_valid(
    resident: &pb::ProcessResidency,
    devices: &std::collections::BTreeSet<&str>,
) -> bool {
    if resident.per_device.is_empty() {
        return true;
    }
    let ids: std::collections::BTreeSet<&str> = resident
        .per_device
        .iter()
        .map(|d| d.device_id.as_str())
        .collect();
    let sum = resident.per_device.iter().try_fold(0_i64, |sum, d| {
        sum.checked_add(i64::try_from(d.bytes).ok()?)
    });
    resident.per_device.len() <= 64
        && ids.len() == resident.per_device.len()
        && ids.iter().all(|id| {
            keystone_agent::gpu_memory::device_index(id).is_some()
                && (devices.is_empty() || devices.contains(id))
        })
        && sum == Some(resident.device_bytes)
}
/// ADR 0007: the most processes one domain report may attribute memory to.
pub const MAX_RESIDENTS: usize = 256;

/// ADR 0035 §8 / SPEC §7.2: bound diagnostic evidence independently of
/// ownership credit. Missing data from an older host remains valid.
const MAX_OUTSIDE_PROCESSES: usize = 16;
fn outside_processes_valid(d: &pb::DomainObservation) -> bool {
    if d.outside_processes.is_empty() && d.outside_processes_remainder.is_none() {
        return true;
    }
    let Ok(capacity) = u64::try_from(d.capacity_bytes) else {
        return false;
    };
    let safe = |s: &str| keystone_config::custom::validate_build_fingerprint(s, 512, false).is_ok();
    d.kind == "device"
        && !d.outside_processes.is_empty()
        && d.outside_processes.len() <= MAX_OUTSIDE_PROCESSES
        && d.outside_processes.iter().all(|p| {
            p.pid > 0
                && p.bytes > 0
                && p.bytes <= capacity
                && p.name
                    .as_deref()
                    .is_none_or(|name| name.chars().count() <= 64 && safe(name))
                && p.keystone_state_dir
                    .as_deref()
                    .is_none_or(|dir| p.other_keystone && dir.len() <= 512 && safe(dir))
        })
        && d.outside_processes_remainder
            .as_ref()
            .is_none_or(|r| r.count > 0 && r.bytes > 0 && r.bytes <= capacity)
}

pub(crate) fn outside_processes_of(
    d: &pb::DomainObservation,
) -> Option<keystone_domain::resources::OutsideProcesses> {
    if !outside_processes_valid(d)
        || (d.outside_processes.is_empty() && d.outside_processes_remainder.is_none())
    {
        return None;
    }
    Some(keystone_domain::resources::OutsideProcesses {
        // The existing wire report carries diagnostics, not completeness.
        complete: false,
        processes: d
            .outside_processes
            .iter()
            .map(|p| keystone_domain::resources::OutsideProcess {
                pid: p.pid,
                name: p.name.clone(),
                bytes: p.bytes,
                keystone_state_dir: p.keystone_state_dir.clone(),
                other_keystone: p.other_keystone,
            })
            .collect(),
        remainder: d.outside_processes_remainder.as_ref().map(|r| {
            keystone_domain::resources::OutsideProcessRemainder {
                count: r.count,
                bytes: r.bytes,
            }
        }),
    })
}
#[derive(Clone, serde::Serialize)]
pub struct ProfileView {
    pub name: String,
    pub build_fingerprint: String,
    pub eligibility: String,
    /// ADR 0008 (owner decision 2026-09-23): the installation's fingerprint
    /// registered at agent start, whether a launch found it drifted since, and
    /// the capabilities its launch-time probe found missing.
    pub installation: InstallationView,
}
#[derive(Clone, serde::Serialize)]
pub struct InstallationView {
    pub version: String,
    pub digest: String,
    /// "" (older host) | measured | unmeasured | drifted
    pub state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub observed_digest: String,
    pub capabilities_missing: Vec<String>,
    /// ADR 0033 §1: the profile's LMCache drifted from its registration;
    /// absent otherwise and from an older host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lmcache: Option<LmcacheDriftView>,
}
/// ADR 0033 §1: LMCache in a profile's environment changed since `engine add`.
#[derive(Clone, serde::Serialize)]
pub struct LmcacheDriftView {
    /// Always `drifted`.
    pub state: &'static str,
    /// The digest the last launch-time check measured instead.
    pub observed_digest: String,
}
impl ProfileView {
    fn of(p: &pb::RuntimeProfileStatus) -> Self {
        Self {
            name: p.name.clone(),
            build_fingerprint: p.build_fingerprint.clone(),
            eligibility: p.eligibility.clone(),
            installation: InstallationView {
                version: p.installation_version.clone(),
                digest: p.installation_digest.clone(),
                state: p.installation_state.clone(),
                observed_digest: p.installation_observed_digest.clone(),
                capabilities_missing: p.capabilities_missing.clone(),
                lmcache: (!p.lmcache_observed_digest.is_empty()).then(|| LmcacheDriftView {
                    state: "drifted",
                    observed_digest: p.lmcache_observed_digest.clone(),
                }),
            },
        }
    }
}
/// ADR 0008: the installation fields a host publishes are closed and bounded.
fn installation_fields_valid(p: &pb::RuntimeProfileStatus) -> bool {
    let digest = |value: &str| {
        value.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    };
    (p.installation_version.is_empty()
        || keystone_config::custom::validate_build_fingerprint(&p.installation_version, 128, false)
            .is_ok())
        && (p.installation_digest.is_empty() || digest(&p.installation_digest))
        && matches!(
            p.installation_state.as_str(),
            "" | "measured" | "unmeasured" | "drifted"
        )
        && (p.installation_observed_digest.is_empty()
            || p.installation_observed_digest == "unmeasured"
            || digest(&p.installation_observed_digest))
        && (p.lmcache_observed_digest.is_empty() || digest(&p.lmcache_observed_digest))
        && p.capabilities_missing.len() <= 8
        && p.capabilities_missing
            .iter()
            .all(|c| matches!(c.as_str(), "core" | "deep_park" | "metrics" | "observation"))
}
/// ADR 0008: the drifts `new` reports that `old` did not (a new drift, a
/// drift to a different observed digest, or a drift of a profile `old` does
/// not publish with the same registered digest): (installation, registered,
/// observed). Profiles are matched by name.
fn newly_drifted(
    new: &[pb::RuntimeProfileStatus],
    old: &[pb::RuntimeProfileStatus],
) -> Vec<(String, String, String)> {
    new.iter()
        .filter(|new| {
            new.installation_state == "drifted"
                && !new.installation_digest.is_empty()
                && old
                    .iter()
                    .find(|previous| previous.name == new.name)
                    .is_none_or(|previous| {
                        previous.installation_state != "drifted"
                            || previous.installation_digest != new.installation_digest
                            || previous.installation_observed_digest
                                != new.installation_observed_digest
                    })
        })
        .map(|new| {
            (
                new.name.clone(),
                new.installation_digest.clone(),
                new.installation_observed_digest.clone(),
            )
        })
        .collect()
}
/// ADR 0033 §1: the LMCache drifts `new` reports that `old` did not (a new
/// drift, or a drift to a different observed digest), each as the
/// installation `<profile>:lmcache` with the registered digest the approved
/// `document` gives the profile (`runtime_profiles.<name>.lmcache.digest`).
/// A profile the document registers no LMCache for is left out.
fn newly_lmcache_drifted(
    new: &[pb::RuntimeProfileStatus],
    old: &[pb::RuntimeProfileStatus],
    document: &serde_json::Value,
) -> Vec<(String, String, String)> {
    new.iter()
        .filter(|new| {
            !new.lmcache_observed_digest.is_empty()
                && old
                    .iter()
                    .find(|previous| previous.name == new.name)
                    .is_none_or(|previous| {
                        previous.lmcache_observed_digest != new.lmcache_observed_digest
                    })
        })
        .filter_map(|new| {
            let registered =
                document["runtime_profiles"][new.name.as_str()]["lmcache"]["digest"].as_str()?;
            Some((
                format!("{}:lmcache", new.name),
                registered.to_owned(),
                new.lmcache_observed_digest.clone(),
            ))
        })
        .collect()
}
/// ADR 0031 §8: the profiles a publication reports drifted from the
/// installation digest their document pins (`custom.installation_digest`)
/// that `old` (the profiles published before; none for a session's first
/// publication) did not: registration measured the approved installation
/// differently, or not at all. Journaled once at publication; a status
/// refresh only journals what changes after it. Built-in engines pin
/// nothing, so none appears here.
fn pinned_drifts(
    inventory: &pb::ReportInventory,
    old: &[pb::RuntimeProfileStatus],
) -> Vec<(String, String, String)> {
    let drifts = newly_drifted(&inventory.profiles, old);
    if drifts.is_empty() {
        return drifts;
    }
    let document = serde_json::from_str::<serde_json::Value>(&inventory.approved_host_config_json)
        .unwrap_or_default();
    drifts
        .into_iter()
        .filter(|(name, registered, _)| {
            document["runtime_profiles"][name.as_str()]["custom"]["installation_digest"].as_str()
                == Some(registered.as_str())
        })
        .collect()
}
/// SPEC §7.2: the source is optional display text, never numeric authority.
/// Clear it before either a store hook or the retained session inventory sees it.
fn clear_invalid_memory_sources(inventory: &mut pb::ReportInventory) {
    for domain in &mut inventory.domains {
        if !memory_source_valid(&domain.memory_source) {
            domain.memory_source.clear();
        }
    }
}

/// SPEC §§4.2, 13: the bounds every published inventory meets (startup and
/// ADR 0018 live re-publication alike).
fn inventory_shape_valid(inventory: &pb::ReportInventory, host: &str) -> bool {
    inventory.domains.len() <= keystone_config::registration::MAX_PUBLISHED_ITEMS
        && inventory.profiles.len() <= keystone_config::registration::MAX_PUBLISHED_ITEMS
        && inventory.envelope.as_ref().is_some_and(|e| {
            e.host_id == host && keystone_protocol::compatible_peer(&e.protocol_version)
        })
        && inventory.domains.iter().all(|d| {
            bounded_name(&d.domain_id)
                && matches!(
                    d.kind.as_str(),
                    "system" | "device" | "device_memory" | "filesystem" | "remote_storage"
                )
                && d.observed_bytes >= -1
                // ADR 0019: only a `device` domain names its device.
                && if d.kind == "device" {
                    bounded_name(&d.device_id)
                } else {
                    d.device_id.is_empty()
                }
        })
        && inventory.profiles.iter().all(|p| {
            bounded_name(&p.name)
                // Fingerprints are display text, not identifiers. Tolerate visible
                // Unicode from older registrations; new manifests use ASCII.
                && keystone_config::custom::validate_build_fingerprint(
                    &p.build_fingerprint, 256, false,
                ).is_ok()
                && matches!(
                    p.eligibility.as_str(),
                    "unknown" | "qualified" | "unsupported" | "disabled"
                )
                && installation_fields_valid(p)
        })
}
/// ADR 0017 / 0019: whether every `device` domain `inventory` reports comes
/// from a host that declared `device_memory_domains`. An older host never
/// reports one; this refuses a peer that claims the kind without the feature.
fn device_kinds_declared(
    inventory: &pb::ReportInventory,
    declared: &std::collections::BTreeSet<String>,
) -> bool {
    declared.contains(capabilities::DEVICE_MEMORY_DOMAINS)
        || inventory.domains.iter().all(|d| d.kind != "device")
}
/// ADR 0008: what a host registered for its installations stays fixed for the
/// session; drift and probe results may change as its launches find them.
fn same_registration(new: &[pb::RuntimeProfileStatus], old: &[pb::RuntimeProfileStatus]) -> bool {
    new.len() == old.len()
        && new.iter().zip(old).all(|(a, b)| {
            a.name == b.name
                && a.build_fingerprint == b.build_fingerprint
                && a.eligibility == b.eligibility
                && a.reason == b.reason
                && a.installation_version == b.installation_version
                && a.installation_digest == b.installation_digest
        })
}
/// SPEC §7: freshness is judged on the controller clock. An enrolled host's
/// clock may lead the controller's by at most this bound (the same bound host
/// publication applies); a lead within it is not a future observation.
pub const HOST_CLOCK_LEAD_MS: i64 = 500;
/// A host timestamp on the controller clock: refused beyond the tolerated lead,
/// otherwise never later than `now`, so no ledger or evidence check downstream
/// ever sees a future time from an ordinary cross-host clock difference.
pub fn controller_time(observed: i64, now: i64) -> Option<i64> {
    (observed >= 0 && observed <= now.saturating_add(HOST_CLOCK_LEAD_MS)).then(|| observed.min(now))
}
/// SPEC §13.1: results carry evidence and errors, not only success. A launch
/// the host reports as `launched`, not usable, with every recorded process
/// verified gone, is an engine that exited before readiness: a terminal result
/// the host will only replay. Waiting for another would hold the Initialize
/// until its deadline. The claim stays retained; the caller treats the launch
/// as unproven and settles it on verified absence (SPEC §13.2). A process that
/// is still alive (loading) or unknown keeps the launch in progress.
pub(crate) fn launch_ended_before_readiness(result: &pb::MemberExecutionResult) -> bool {
    result.state == "launched"
        && !result.model_usable
        && !result.processes.is_empty()
        && result
            .processes
            .iter()
            .all(|process| process.presence == "gone")
}
fn bounded_name(value: &str) -> bool {
    keystone_config::registration::valid_published_name(value)
}
struct Session {
    view: HostSessionView,
    peer: Vec<u8>,
    outgoing: Option<mpsc::Sender<Result<pb::ServerToAgent, Status>>>,
    cancel: tokio::sync::watch::Sender<bool>,
    inventory: Option<pb::ReportInventory>,
    history: Vec<pb::JournalSummary>,
    /// SPEC §4.2: the accepted inventory carries an approved preparation with a
    /// resolvable profile. Eligibility also needs the session to reconcile.
    prepared: bool,
    /// ADR 0044 §5: connected for removal reconciliation, not placement.
    publication_fenced: bool,
    /// SPEC §4.3: the host announced a graceful shutdown on this session. Its
    /// engines' readiness no longer stands for dispatch.
    draining: bool,
    /// Owner decision 2026-09-23: the host declared heartbeats in its Connect.
    /// A peer without them is never sent one and never suspended for silence.
    heartbeats: bool,
    /// ADR 0008: the host declared that it executes MaterializeSource. A peer
    /// without it is never sent one (it would end the session).
    model_sources: bool,
    /// Silent past the suspend bound. The session's readiness no longer stands
    /// for dispatch until a fresh probe re-proves it (same as a reconnect).
    unresponsive: bool,
    /// ADR 0017: the version skew verdict. A drain-only host is sent only
    /// commands that stop, close, probe or inspect what the server owns.
    drain_only: bool,
    /// ADR 0017: the post-baseline features the host declared. Nothing it
    /// did not declare is ever sent to it.
    capabilities: std::collections::BTreeSet<String>,
    /// ADR 0036 §10: last limit this session acknowledged applying.
    inference_body_limit: u64,
    /// ADR 0017: new work may be placed here: not drain-only, and every
    /// placement requirement declared.
    placeable: bool,
    /// ADR 0019 (discrete GPU design §8): the approved policy declares a
    /// device memory domain, but the host did not declare
    /// `device_memory_domains`. Every launch there names that domain, so the
    /// host takes no placement (`host_capability_missing:device_memory_domains`).
    device_domains_missing: bool,
}
/// Owner decision 2026-09-23: application heartbeats on the control session.
/// The server sends one every `interval` to a host that declared heartbeats and
/// tracks when it last heard anything from that host's session. After
/// `suspend_after` of silence it suspends dispatch to the host (accounting kept,
/// nothing released); after `lost_after` it ends the session, which takes the
/// existing lost-session path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeartbeatPolicy {
    pub interval: Duration,
    pub suspend_after: Duration,
    pub lost_after: Duration,
}
impl Default for HeartbeatPolicy {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            suspend_after: Duration::from_secs(5),
            lost_after: Duration::from_secs(30),
        }
    }
}
/// Retain host-scoped ownership in the same controller Store before a result
/// becomes lifecycle evidence. Implementations must never infer local PID state.
pub trait RemoteEvidenceObserver: Send + Sync {
    fn retain(
        &self,
        command: &keystone_protocol::execution::MemberCommand,
        result: &pb::MemberExecutionResult,
    ) -> Result<(), Box<Status>>;
}
struct PendingProvision {
    identity: pb::CommandIdentity,
    acknowledged: tokio::sync::watch::Sender<Option<ProvisionOutcome>>,
}
/// What an authenticated host answered to a private ingress provision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvisionOutcome {
    /// The key is in the host's protected storage.
    Provisioned,
    /// SPEC §13: the host's own policy refused the launch before any effect,
    /// with one closed category (for example `checkpoint_mismatch`). Nothing was
    /// stored or started; the launch must not be sent.
    Refused(String),
}
struct ProvisionGuard {
    pending: Arc<Mutex<BTreeMap<String, PendingProvision>>>,
    id: String,
}
impl Drop for ProvisionGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}
/// ADR 0040 §10: a HostAdminRequest awaiting its reply on one session.
struct PendingAdmin {
    host: String,
    session_id: String,
    reply: tokio::sync::oneshot::Sender<pb::HostAdminReply>,
}
/// Forgets only the reply wait; a dispatched operation keeps running on the host.
pub(crate) struct AdminGuard {
    pending: Arc<Mutex<BTreeMap<String, PendingAdmin>>>,
    id: String,
}
impl Drop for AdminGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}
/// The most host administration requests outstanding across all hosts.
const MAX_PENDING_ADMIN: usize = 128;
struct PendingCommand {
    command: keystone_protocol::execution::MemberCommand,
    /// The terminal result and the authenticated host session it arrived on.
    result: tokio::sync::watch::Sender<Option<(String, pb::MemberExecutionResult)>>,
    observer: Option<Arc<dyn RemoteEvidenceObserver>>,
    loading_owned: Option<(String, i64)>,
}
struct PendingGuard {
    pending: Arc<Mutex<BTreeMap<String, PendingCommand>>>,
    id: String,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}
#[derive(Clone)]
pub struct AgentSessions {
    authority: Arc<EnrollmentAuthority>,
    sessions: Arc<Mutex<BTreeMap<String, Session>>>,
    /// SPEC §4.3 / T33: shutdown permanently closes session admission.
    closed: Arc<AtomicBool>,
    pending: Arc<Mutex<BTreeMap<String, PendingCommand>>>,
    provisions: Arc<Mutex<BTreeMap<String, PendingProvision>>>,
    /// Bumped whenever any host session connects, reconciles or ends.
    changes: Arc<tokio::sync::watch::Sender<u64>>,
    /// SPEC §10, ADR 0013 §10 (D9): latest engine load per instance, in memory only.
    load: Arc<crate::load_table::LoadTable>,
    /// SPEC §17 (M80): host-reported latency distributions, in memory only.
    latency: Arc<crate::latency_table::LatencyTable>,
    /// SPEC §4.3: suspends dispatch to a draining host's engines before the host
    /// is acknowledged. Installed at wiring; blocking store work.
    drain_hook: Arc<Mutex<Option<DrainHook>>>,
    /// ADR 0018 §4: retires runtime profiles. Installed at wiring; without
    /// one, every retirement is refused.
    retirements: Arc<Mutex<Option<Arc<dyn crate::profile_retirement::ProfileRetirements>>>>,
    /// Owner decision 2026-09-23: suspends dispatch to a host whose heartbeats
    /// went silent, and forgets the readiness its session proved.
    unresponsive_hook: Arc<Mutex<Option<DrainHook>>>,
    /// SPEC §13.2 (W13): closes and settles an instance whose engine the host
    /// reported exited. Installed at wiring; blocking store work.
    exit_hook: Arc<Mutex<Option<ExitHook>>>,
    heartbeat: HeartbeatPolicy,
    /// Every session's serve task, tracked so the server's shutdown joins
    /// them ([`AgentSessions::shutdown`]) instead of leaving them detached
    /// with a hook (an exit settlement, a drain suspension) still running
    /// against the coordinator's owned state.
    tasks: Arc<crate::supervised::Children>,
    /// ADR 0032 §3: request aborts in flight per host ([`AbortSlot`]).
    aborts: Arc<Mutex<BTreeMap<String, usize>>>,
    /// ADR 0040 §10: host administration requests awaiting their reply.
    admin: Arc<Mutex<BTreeMap<String, PendingAdmin>>>,
    /// ADR 0036 §10: current router bound, sent on the authenticated session.
    body_limits: Arc<tokio::sync::watch::Sender<pb::InferenceBodyLimits>>,
}
/// Suspends dispatch to every engine on the named host.
pub type DrainHook = Arc<dyn Fn(&str) + Send + Sync>;
/// Handles one validated `MemberExit` from the named host's current session.
pub type ExitHook = Arc<dyn Fn(&str, &keystone_protocol::reports::MemberExit) + Send + Sync>;
/// ADR 0032 §3: the most request aborts in flight to one host at once. A
/// host runs at most 8 commands at once and ends its session past that, and
/// cancelled requests come in bursts (a deadline cut, many hang-ups), so the
/// aborts take a small share. One past it is not sent, and its request keeps
/// today's settlement rule.
pub const MAX_ABORTS_PER_HOST: usize = 2;
/// One of a host's [`MAX_ABORTS_PER_HOST`] abort slots, released on drop.
pub struct AbortSlot {
    aborts: Arc<Mutex<BTreeMap<String, usize>>>,
    host: String,
}
impl Drop for AbortSlot {
    fn drop(&mut self) {
        if let Ok(mut aborts) = self.aborts.lock() {
            if let Some(count) = aborts.get_mut(&self.host) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    aborts.remove(&self.host);
                }
            }
        }
    }
}
impl AgentSessions {
    pub fn new(authority: Arc<EnrollmentAuthority>) -> Arc<Self> {
        Self::with_heartbeats(authority, HeartbeatPolicy::default())
    }
    /// As `new`, with the server's configured heartbeat bounds.
    pub fn with_heartbeats(
        authority: Arc<EnrollmentAuthority>,
        heartbeat: HeartbeatPolicy,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority,
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            provisions: Arc::new(Mutex::new(BTreeMap::new())),
            changes: Arc::new(tokio::sync::watch::channel(0).0),
            load: Arc::new(crate::load_table::LoadTable::new()),
            latency: Arc::new(crate::latency_table::LatencyTable::new()),
            drain_hook: Arc::new(Mutex::new(None)),
            retirements: Arc::new(Mutex::new(None)),
            unresponsive_hook: Arc::new(Mutex::new(None)),
            exit_hook: Arc::new(Mutex::new(None)),
            heartbeat,
            tasks: Default::default(),
            aborts: Default::default(),
            admin: Default::default(),
            body_limits: Arc::new(
                tokio::sync::watch::channel(pb::InferenceBodyLimits {
                    max_buffered_bytes_total: keystone_config::inference_limits::DEFAULT_BODY_BYTES,
                    revision: 1,
                })
                .0,
            ),
        })
    }

    /// ADR 0036 §10 / ADR 0041 §3: refresh connected hosts without restarting
    /// their launches. Only an acknowledged increase becomes dispatch credit.
    pub fn set_inference_body_limit(&self, limit: u64) {
        let limit = limit.clamp(1, keystone_config::inference_limits::MAX_BODY_BYTES);
        self.body_limits.send_if_modified(|current| {
            if current.max_buffered_bytes_total == limit {
                return false;
            }
            current.max_buffered_bytes_total = limit;
            current.revision += 1;
            true
        });
    }

    /// A legacy, offline or not-yet-acknowledged host promises only 8 MiB.
    /// A lowered router bound applies immediately, even before its host ack.
    pub fn inference_body_limit(&self, host: &str) -> u64 {
        let confirmed = self
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| {
                sessions
                    .get(host)
                    .filter(|s| s.view.online)
                    .map(|s| s.inference_body_limit)
            })
            .unwrap_or(keystone_config::inference_limits::LEGACY_BODY_BYTES);
        confirmed.min(self.body_limits.borrow().max_buffered_bytes_total)
    }

    /// ADR 0040 §10, ADR 0017: send one host administration operation to
    /// `host`'s live session, or refuse it without sending anything. The
    /// receiver yields the host's reply; it is closed (never answered) when
    /// the session ends first. Dropping the guard forgets only the reply wait,
    /// never an operation already dispatched to the host.
    pub(crate) fn send_host_admin(
        &self,
        host: &str,
        op: pb::host_admin_request::Op,
        deadline_unix_ms: i64,
    ) -> Result<
        (
            AdminGuard,
            tokio::sync::oneshot::Receiver<pb::HostAdminReply>,
        ),
        crate::host_admin_remote::Refusal,
    > {
        use crate::host_admin_remote::Refusal;
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| Refusal::ObservationStale)?;
        let Some(session) = sessions
            .get(host)
            .filter(|s| s.view.online && s.view.reconciled)
        else {
            return Err(Refusal::ObservationStale);
        };
        // ADR 0017: a drain-only host takes nothing that changes it.
        if session.drain_only {
            return Err(Refusal::HostUpgradeRequired);
        }
        // ADR 0017: capability and dispatch use this same session under one
        // lock, so reconnect cannot substitute a host that never declared it.
        // ADR 0017 / ADR 0044 §4: never send a new operation to an older
        // host, even when it supports the older administration envelope.
        if matches!(&op, pb::host_admin_request::Op::EngineInstall(_))
            && !session
                .capabilities
                .contains(capabilities::ENGINE_INSTALL_V1)
        {
            return Err(Refusal::CapabilityMissing(capabilities::missing(
                capabilities::ENGINE_INSTALL_V1,
            )));
        }
        if !session.capabilities.contains(capabilities::HOST_ADMIN) {
            return Err(Refusal::CapabilityMissing(capabilities::missing(
                capabilities::HOST_ADMIN,
            )));
        }
        let outgoing = session.outgoing.as_ref().ok_or(Refusal::ObservationStale)?;
        let id = ulid::Ulid::new().to_string();
        let message = pb::ServerToAgent {
            msg: Some(server_to_agent::Msg::HostAdminRequest(
                pb::HostAdminRequest {
                    request_id: id.clone(),
                    deadline_unix_ms,
                    op: Some(op),
                },
            )),
        };
        // ADR 0040 §§10–11 / KTD11–12: bound the entire encoded frame, not
        // just the manifest. A refusal must not tear down the control stream
        // or discard any model-store references to make a prune fit.
        if message.encoded_len() > keystone_protocol::SERVER_MESSAGE_BYTES {
            return Err(Refusal::RequestTooLarge);
        }
        let mut pending = self.admin.lock().map_err(|_| Refusal::ObservationStale)?;
        if pending.len() >= MAX_PENDING_ADMIN {
            return Err(Refusal::Busy);
        }
        if !send_command(outgoing, message) {
            return Err(Refusal::Busy);
        }
        let (reply, received) = tokio::sync::oneshot::channel();
        pending.insert(
            id.clone(),
            PendingAdmin {
                host: host.to_owned(),
                session_id: session.view.session_id.clone(),
                reply,
            },
        );
        Ok((
            AdminGuard {
                pending: self.admin.clone(),
                id,
            },
            received,
        ))
    }
    /// ADR 0040 §10: a reply settles its request only from the session the
    /// request went out on. A reply nobody waits for any more is dropped.
    fn receive_host_admin(&self, host: &str, session_id: &str, reply: pb::HostAdminReply) {
        let Ok(mut pending) = self.admin.lock() else {
            return;
        };
        let matches = pending
            .get(&reply.request_id)
            .is_some_and(|p| p.host == host && p.session_id == session_id);
        if matches {
            if let Some(p) = pending.remove(&reply.request_id) {
                let _ = p.reply.send(reply);
            }
        }
    }

    /// End every host session and join its serve task, aborting any still
    /// running after `bound`. Each session is cancelled first and ends
    /// through its ordinary teardown (marked offline; SPEC §13: every claim
    /// is retained), after any hook it is running has finished. For the
    /// server role's shutdown, once its listeners have stopped. Installed
    /// callbacks are released only after those tasks end, breaking their
    /// ownership cycles through readiness and lifecycle command handles.
    pub async fn shutdown(&self, bound: Duration) {
        self.closed.store(true, Ordering::Release);
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                let _ = session.cancel.send(true);
            }
        }
        self.tasks.join_within(bound).await;
        // SPEC §4.3 / T04 T33: callbacks can own services which themselves
        // retain these sessions and the primary store. No session can call
        // them now; let SQLite close naturally before custody is released.
        if let Ok(mut installed) = self.drain_hook.lock() {
            installed.take();
        }
        if let Ok(mut installed) = self.unresponsive_hook.lock() {
            installed.take();
        }
        if let Ok(mut installed) = self.exit_hook.lock() {
            installed.take();
        }
        if let Ok(mut installed) = self.retirements.lock() {
            installed.take();
        }
    }
    /// Owner decision 2026-09-23: what suspends dispatch to a host whose
    /// heartbeats went silent past the suspend bound. Without one the readiness
    /// supervisor still closes dispatch, since the session stops counting as
    /// current while the host is unresponsive.
    pub fn on_host_unresponsive(&self, hook: DrainHook) {
        if let Ok(mut installed) = self.unresponsive_hook.lock() {
            *installed = Some(hook);
        }
    }
    /// SPEC §13.2 (W13): what closes and settles an instance whose engine its
    /// host reported exited. Without one, an exit report is accepted and
    /// dropped; the readiness supervisor still finds the engine unusable at its
    /// next probe.
    pub fn on_member_exit(&self, hook: ExitHook) {
        if let Ok(mut installed) = self.exit_hook.lock() {
            *installed = Some(hook);
        }
    }
    /// Whether the host's session is up but silent past the suspend bound.
    pub fn unresponsive(&self, host: &str) -> bool {
        self.sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(host).map(|s| s.view.online && s.unresponsive))
            .unwrap_or(false)
    }
    /// SPEC §4.3: what suspends a draining host's dispatch before its drain is
    /// acknowledged. Without one, the host is acknowledged once its session
    /// stops counting as current, which the readiness supervisor acts on.
    pub fn on_host_draining(&self, hook: DrainHook) {
        if let Ok(mut installed) = self.drain_hook.lock() {
            *installed = Some(hook);
        }
    }
    /// ADR 0018 §4: the service that retires runtime profiles. Without one,
    /// every retirement is refused (`refused`), and nothing is removed.
    pub fn with_profile_retirements(
        &self,
        service: Arc<dyn crate::profile_retirement::ProfileRetirements>,
    ) {
        if let Ok(mut installed) = self.retirements.lock() {
            *installed = Some(service);
        }
    }
    /// ADR 0013 §10: the router's read of host-reported engine load. Samples
    /// are routing hints only, never readiness or release evidence.
    pub fn load_table(&self) -> Arc<crate::load_table::LoadTable> {
        self.load.clone()
    }
    /// SPEC §17 (M80): host ingress and engine latency distributions, as the
    /// hosts reported them with their load. Observability only.
    pub fn latency_table(&self) -> Arc<crate::latency_table::LatencyTable> {
        self.latency.clone()
    }
    /// SPEC §13.2: a readiness supervisor must learn of a host session loss at
    /// once, not at its next poll, so dispatch closes before more work is sent.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn changed(&self) {
        self.changes
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
    /// `changed()` for a task that outlives this borrow (ADR 0018 §4 relay).
    fn clone_change_notifier(&self) -> impl Fn() + Send + 'static {
        let changes = self.changes.clone();
        move || changes.send_modify(|generation| *generation = generation.wrapping_add(1))
    }
    /// The host's current authenticated session, only once it has reconciled,
    /// and not while the host is draining (SPEC §4.3): a draining host's session
    /// no longer proves readiness for dispatch. Nor while its heartbeats are
    /// silent past the suspend bound (owner decision 2026-09-23).
    pub fn current_session(&self, host: &str) -> Option<String> {
        self.sessions
            .lock()
            .ok()?
            .get(host)
            .filter(|s| s.view.online && s.view.reconciled && !s.draining && !s.unresponsive)
            .map(|s| s.view.session_id.clone())
    }
    /// ADR 0028 §11: whether `host`'s live, reconciled `session` replayed a
    /// journal that still claims the launch `owned_handle` (its command id).
    /// An agent back with an empty journal claims nothing.
    pub fn claims_launch(&self, host: &str, session: &str, owned_handle: &str) -> bool {
        self.sessions.lock().ok().is_some_and(|sessions| {
            sessions
                .get(host)
                .filter(|s| s.view.online && s.view.reconciled && s.view.session_id == session)
                .is_some_and(|s| {
                    s.history.iter().any(|record| {
                        record.command_id == owned_handle
                            && record.claim_retained
                            && record.state != "tombstone"
                    })
                })
        })
    }
    /// ADR 0028 §12 (R12): the saver map `host` last reported on its live,
    /// reconciled session for the SGLang group member launch `owned_handle`:
    /// the bytes it maps and when (controller clock). `None` is no report.
    pub fn member_saver(&self, host: &str, owned_handle: &str) -> Option<(i64, i64)> {
        self.sessions
            .lock()
            .ok()?
            .get(host)
            .filter(|s| s.view.online && s.view.reconciled)?
            .view
            .member_savers
            .iter()
            .find(|saver| saver.owned_handle == owned_handle)
            .map(|saver| (saver.mapped_bytes, saver.observed_at_ms))
    }
    /// ADR 0008: whether `host`'s current session executes MaterializeSource.
    pub fn supports_model_sources(&self, host: &str) -> bool {
        self.sessions
            .lock()
            .ok()
            .and_then(|s| s.get(host).map(|s| s.model_sources))
            .unwrap_or(false)
    }
    /// ADR 0017: whether `host` declared the post-baseline feature `name`, on
    /// its live session or, with none, on the latest session the store
    /// recorded. A host never seen declaring it is assumed not to have it.
    pub fn supports(&self, host: &str, name: &str) -> bool {
        let live = self.sessions.lock().ok().and_then(|s| {
            s.get(host)
                .filter(|s| s.view.online)
                .map(|s| s.capabilities.contains(name))
        });
        match live {
            Some(declared) => declared,
            None => self
                .authority
                .host_version(host)
                .is_some_and(|recorded| recorded.capabilities.iter().any(|c| c == name)),
        }
    }
    /// SPEC §6.3 / T10: only a fresh report on the current authenticated
    /// session authorizes interrupting this unsettled launch. A role restart
    /// loses the hint, not the host's journal or either side's accounting.
    pub fn loading_owned(&self, host: &str, handle: &str) -> bool {
        let Some(session) = self.current_session(host) else {
            return false;
        };
        if !self.supports(host, capabilities::STOP_DURING_INITIALIZE) {
            return false;
        }
        self.pending.lock().ok().is_some_and(|pending| {
            pending.get(handle).is_some_and(|pending| {
                pending.command.identity.member.host_id == host
                    && pending
                        .loading_owned
                        .as_ref()
                        .is_some_and(|(reported, at)| {
                            *reported == session
                                && keystone_protocol::now_unix_ms().saturating_sub(*at) <= 2_000
                        })
            })
        })
    }
    /// ADR 0032 §2, §3: whether `host` declared `request_abort` ([`Self::supports`]):
    /// its ingress sets Keystone's request ID as `rid` on a capable launch and
    /// it runs the AbortRequest action. A remote lane is capable only on such
    /// a host; on any other the server never sends an abort.
    pub fn supports_request_abort(&self, host: &str) -> bool {
        self.supports(host, capabilities::REQUEST_ABORT)
    }
    /// ADR 0037 §6 (ADR 0017): whether `host`'s current session declared
    /// `trace_context`, so its ingress may be sent trace headers and its
    /// lifecycle commands a step's context.
    pub fn supports_trace_context(&self, host: &str) -> bool {
        self.supports(host, capabilities::TRACE_CONTEXT)
    }
    /// ADR 0032 §3: a slot for one request abort to `host`, or `None` when
    /// [`MAX_ABORTS_PER_HOST`] are already in flight there.
    pub fn abort_slot(&self, host: &str) -> Option<AbortSlot> {
        let mut aborts = self.aborts.lock().ok()?;
        let count = aborts.entry(host.to_owned()).or_default();
        if *count >= MAX_ABORTS_PER_HOST {
            return None;
        }
        *count += 1;
        Some(AbortSlot {
            aborts: self.aborts.clone(),
            host: host.to_owned(),
        })
    }
    /// ADR 0017: why an operation needing `needs` (and, when `effect`, one a
    /// drain-only host may not take) is refused for `host`'s live session, as
    /// a typed reason; `Ok` when it may proceed or no session is live (the
    /// command path then waits for one and checks again before sending).
    pub fn preflight(&self, host: &str, needs: &[&str], effect: bool) -> Result<(), String> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| capabilities::HOST_UPGRADE_REQUIRED.to_owned())?;
        let Some(session) = sessions.get(host).filter(|s| s.view.online) else {
            return Ok(());
        };
        if effect && session.drain_only {
            return Err(capabilities::HOST_UPGRADE_REQUIRED.into());
        }
        match needs
            .iter()
            .find(|need| !session.capabilities.contains(**need))
        {
            Some(need) => Err(capabilities::missing(need)),
            None => Ok(()),
        }
    }
    pub fn snapshot(&self) -> Vec<HostSessionView> {
        // Read before the session lock: the store lock is never taken inside it.
        let pending = self.authority.hosts_with_pending_drain();
        self.sessions
            .lock()
            .map(|s| {
                s.values()
                    .map(|s| with_drain(s.view.clone(), pending.as_ref()))
                    .collect()
            })
            .unwrap_or_default()
    }
    /// The host's session view as status reports it: not eligible while a
    /// drain of it is pending (owner decision 4).
    pub fn inspect(&self, host: &str) -> Option<HostSessionView> {
        let pending = self.authority.hosts_with_pending_drain();
        self.view(host)
            .map(|view| with_drain(view, pending.as_ref()))
    }
    /// The raw session view, without any store read.
    fn view(&self, host: &str) -> Option<HostSessionView> {
        self.sessions.lock().ok()?.get(host).map(|s| s.view.clone())
    }
    /// U5 supplies validated commands from the existing coordinator; transport cannot mint grants.
    pub fn dispatch(&self, host: &str, command: pb::ExecuteMember) -> Result<(), Box<Status>> {
        self.dispatch_to(host, command).map(|_| ())
    }
    /// As `dispatch`, naming the session the command was queued on.
    fn dispatch_to(
        &self,
        host: &str,
        mut command: pb::ExecuteMember,
    ) -> Result<String, Box<Status>> {
        let typed = keystone_protocol::execution::MemberCommand::try_from(pb::ServerToAgent {
            msg: Some(server_to_agent::Msg::ExecuteMember(command.clone())),
        })
        .map_err(|_| Status::invalid_argument("invalid command"))?;
        typed
            .verify_digest()
            .map_err(|_| Status::invalid_argument("invalid command"))?;
        let (session_id, peer) = {
            let sessions = self.sessions.lock().map_err(|_| denied())?;
            let session = sessions.get(host).ok_or_else(denied)?;
            (session.view.session_id.clone(), session.peer.clone())
        };
        // Never retain the session mutex while entering the coordinator/store.
        self.authority
            .authorize_certificate(&peer, host, now())
            .map_err(|_| denied())?;
        let sessions = self.sessions.lock().map_err(|_| denied())?;
        let session = sessions.get(host).ok_or_else(denied)?;
        if session.view.session_id != session_id
            || !session.view.online
            || !session.view.reconciled
            || command.identity.as_ref().is_none_or(|id| {
                id.host_id != host
                    || id.controller_id != self.authority.controller_id()
                    || id.deadline_unix_ms <= keystone_protocol::now_unix_ms()
            })
        {
            return Err(denied().into());
        }
        // ADR 0017: never send a drain-only host new work, nor any host a
        // field or action it did not declare (it would refuse the command by
        // digest). The refusal is typed and nothing was sent.
        if let Some(reason) =
            capabilities::refusal(session.drain_only, &session.capabilities, &command)
        {
            return Err(Box::new(Status::failed_precondition(reason)));
        }
        // ADR 0037 §6, ADR 0017: the step's trace context goes only to a
        // host that declared `trace_context`; it is never part of the command,
        // so leaving it out changes nothing the host verifies.
        if !session.capabilities.contains(capabilities::TRACE_CONTEXT) {
            command.trace_parent.clear();
        }
        let queued = send_command(
            session.outgoing.as_ref().ok_or_else(denied)?,
            pb::ServerToAgent {
                msg: Some(server_to_agent::Msg::ExecuteMember(command)),
            },
        );
        if !queued {
            return Err(Box::new(Status::resource_exhausted(
                "host command queue unavailable",
            )));
        }
        Ok(session_id)
    }
    /// The host's live, reconciled session, if any.
    fn live_session(&self, host: &str) -> Option<String> {
        self.sessions
            .lock()
            .ok()?
            .get(host)
            .filter(|s| s.view.online && s.view.reconciled)
            .map(|s| s.view.session_id.clone())
    }
    /// At-least-once delivery of the same immutable command. A reconnect never
    /// changes its ID/digest or creates a new effect ticket on the host.
    /// SPEC §13: timeout/disconnect provides no absence or completion evidence.
    pub async fn execute(
        &self,
        command: keystone_protocol::execution::MemberCommand,
    ) -> Result<pb::MemberExecutionResult, Box<Status>> {
        self.execute_observed(command, None).await
    }
    pub async fn execute_observed(
        &self,
        command: keystone_protocol::execution::MemberCommand,
        observer: Option<Arc<dyn RemoteEvidenceObserver>>,
    ) -> Result<pb::MemberExecutionResult, Box<Status>> {
        self.execute_on_session(command, observer)
            .await
            .map(|(_, result)| result)
    }
    /// As `execute_observed`, also naming the authenticated host session the
    /// terminal result arrived on. Readiness evidence belongs to that session.
    pub async fn execute_on_session(
        &self,
        command: keystone_protocol::execution::MemberCommand,
        observer: Option<Arc<dyn RemoteEvidenceObserver>>,
    ) -> Result<(String, pb::MemberExecutionResult), Box<Status>> {
        command
            .verify_digest()
            .map_err(|_| Status::invalid_argument("invalid command"))?;
        let host = command.identity.member.host_id.clone();
        let id = command.identity.command_id.clone();
        let deadline = command.identity.deadline_ms;
        let mut wire = command.to_wire();
        // ADR 0037 §6: the context of the activation step this command
        // belongs to rides the envelope, outside the journaled command; every
        // redelivery of it in this process carries the same.
        if let Some(step) = crate::activation_trace::current_step() {
            wire.trace_parent = step.traceparent();
        }
        let (send, mut receive) = tokio::sync::watch::channel(None);
        {
            let mut pending = self.pending.lock().map_err(|_| denied())?;
            if pending.len() >= 128 || pending.contains_key(&id) {
                return Err(
                    Status::resource_exhausted("command observer capacity unavailable").into(),
                );
            }
            pending.insert(
                id.clone(),
                PendingCommand {
                    command,
                    result: send,
                    observer,
                    loading_owned: None,
                },
            );
        }
        let _guard = PendingGuard {
            pending: self.pending.clone(),
            id,
        };
        let mut sessions = self.changes.subscribe();
        let mut retry = tokio::time::interval(Duration::from_millis(500));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // SPEC §13: the session the command was last queued on, and when it is
        // next redelivered there. A session change redelivers at once.
        let mut delivered: Option<(String, tokio::time::Instant)> = None;
        let mut backoff = REDELIVER_FIRST;
        loop {
            let remaining = deadline - keystone_protocol::now_unix_ms();
            if remaining <= 0 {
                return Err(Status::deadline_exceeded("host effect remains unresolved").into());
            }
            tokio::select! {
                _ = retry.tick() => {},
                _ = sessions.changed() => {},
                changed = receive.changed() => {
                    changed.map_err(|_| Status::unavailable("host effect remains unresolved"))?;
                    if let Some(result) = receive.borrow().clone() { return Ok(result); }
                    continue;
                },
                _ = tokio::time::sleep(Duration::from_millis(remaining as u64)) => {
                    return Err(Status::deadline_exceeded("host effect remains unresolved").into());
                }
            }
            let Some(current) = self.live_session(&host) else {
                continue;
            };
            let due = match &delivered {
                Some((session, next)) if *session == current => {
                    tokio::time::Instant::now() >= *next
                }
                _ => true,
            };
            if !due {
                continue;
            }
            // Queue failure or an offline host does not imply the effect failed.
            match self.dispatch_to(&host, wire.clone()) {
                Ok(session) => {
                    if delivered
                        .as_ref()
                        .is_some_and(|(previous, _)| *previous == session)
                    {
                        backoff = (backoff * 2).min(REDELIVER_MAX);
                    } else {
                        backoff = REDELIVER_FIRST;
                    }
                    delivered = Some((session, tokio::time::Instant::now() + backoff));
                }
                // ADR 0017: refused before it was ever sent, so no effect can
                // exist: the typed refusal is the answer. Once any session was
                // sent the command, a later refusal proves nothing about that
                // effect; it stays unresolved until a result or the deadline.
                Err(status) if delivered.is_none() && gate_refusal(&status).is_some() => {
                    return Err(status);
                }
                Err(_) => {}
            }
        }
    }

    /// `received_at` is when the message arrived on the session, on the
    /// controller clock: freshness is judged there, not after lock waits.
    fn receive_result(
        &self,
        host: &str,
        session: &str,
        mut result: pb::MemberExecutionResult,
        received_at: i64,
    ) -> Result<(), Box<Status>> {
        let identity = result.identity.as_ref().ok_or_else(denied)?;
        if identity.host_id != host {
            return Err(denied().into());
        }
        let mut pending = self.pending.lock().map_err(|_| denied())?;
        let Some(expected) = pending.get_mut(&identity.command_id) else {
            // A cancelled observer does not authorize adopting late evidence.
            return Ok(());
        };
        keystone_protocol::execution::validate_result(&expected.command, &result)
            .map_err(|_| denied())?;
        // SPEC §13: a result too old (or too far ahead) to be evidence is not
        // evidence, but it is no protocol violation either. It is ignored and
        // the session stays up; the command's redelivery asks for it again.
        let Some(observed) = controller_time(result.observed_at_unix_ms, received_at)
            .filter(|observed| received_at - observed <= 2_000)
        else {
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "host {host} control session {session}: ignored a result whose observation is not fresh",
                ),
            );
            return Ok(());
        };
        result.observed_at_unix_ms = observed;
        if !self
            .sessions
            .lock()
            .map_err(|_| denied())?
            .get(host)
            .is_some_and(|current| current.view.session_id == session)
        {
            return Ok(());
        }
        if let Some(observer) = &expected.observer {
            observer.retain(&expected.command, &result)?;
        }
        // Accepted/attempted is retained uncertainty, never a completed effect.
        let terminal = match &expected.command.action {
            keystone_protocol::execution::MemberAction::LaunchSingle(_) => {
                result.model_usable
                    || (result.state == "completed" && !result.claim_retained)
                    || launch_ended_before_readiness(&result)
            }
            // ADR 0032 §3: an abort is never journaled, so its answer is
            // final either way: `attempted` (the engine did not answer) is
            // not redelivered to be posted again; the request keeps today's
            // rule.
            keystone_protocol::execution::MemberAction::AbortRequest { .. } => {
                matches!(result.state.as_str(), "completed" | "attempted")
            }
            _ => matches!(
                result.state.as_str(),
                "launched" | "completed" | "tombstone"
            ),
        };
        // The session table is read after the result's store work, never
        // across it: evidence names only a session that is still the host's.
        let current = self
            .sessions
            .lock()
            .map_err(|_| denied())?
            .get(host)
            .is_some_and(|s| s.view.session_id == session);
        if expected.command.action.launch_plan().is_some() {
            expected.loading_owned = None;
        }
        if current
            && expected.command.action.launch_plan().is_some()
            && result.state == "attempted"
            && result.claim_retained
            && !result.model_usable
            && !result.processes.is_empty()
            && result
                .processes
                .iter()
                .any(|process| process.presence == "alive")
        {
            expected.loading_owned = Some((session.to_owned(), observed));
        }
        if terminal && current {
            let _ = expected.result.send(Some((session.to_owned(), result)));
        }
        Ok(())
    }

    /// Private credential provisioning is acknowledged only after protected host
    /// storage commits. The command and result journals never receive the key.
    pub async fn provision_ingress(
        &self,
        command: &keystone_protocol::execution::MemberCommand,
        gate_key: [u8; 32],
    ) -> Result<ProvisionOutcome, Box<Status>> {
        command.verify_digest().map_err(|_| denied())?;
        // ADR 0028 §8: a group's head serves the API and is provisioned like a
        // single launch; a worker (no service port) never is.
        let provisioned = match &command.action {
            keystone_protocol::execution::MemberAction::LaunchSingle(_) => true,
            keystone_protocol::execution::MemberAction::Launch { member, .. } => {
                member.service_port != 0
            }
            _ => false,
        };
        if !provisioned || gate_key == [0; 32] {
            return Err(denied().into());
        }
        let wire = command.to_wire();
        let identity = wire.identity.clone().ok_or_else(denied)?;
        let id = identity.command_id.clone();
        let (acknowledged, mut received) = tokio::sync::watch::channel(None);
        {
            let mut pending = self.provisions.lock().map_err(|_| denied())?;
            if pending.len() >= 128 || pending.contains_key(&id) {
                return Err(Status::resource_exhausted("provision observer unavailable").into());
            }
            pending.insert(
                id.clone(),
                PendingProvision {
                    identity: identity.clone(),
                    acknowledged,
                },
            );
        }
        let _guard = ProvisionGuard {
            pending: self.provisions.clone(),
            id,
        };
        let mut retry = tokio::time::interval(Duration::from_millis(500));
        let mut sent = false;
        loop {
            let remaining = identity.deadline_unix_ms - keystone_protocol::now_unix_ms();
            if remaining <= 0 {
                return Err(
                    Status::deadline_exceeded("private ingress provision unresolved").into(),
                );
            }
            tokio::select! {
                _ = retry.tick() => {
                    let peer = self.sessions.lock().map_err(|_| denied())?.get(&identity.host_id).map(|s| s.peer.clone());
                    if let Some(peer) = peer {
                        self.authority.authorize_certificate(&peer, &identity.host_id, now()).map_err(|_| denied())?;
                        let sessions = self.sessions.lock().map_err(|_| denied())?;
                        if let Some(session) = sessions.get(&identity.host_id).filter(|s| s.view.online && s.view.reconciled && s.peer == peer) {
                            // ADR 0017: a launch a host may not take is refused,
                            // typed, before its key is ever sent.
                            if let Some(reason) = capabilities::refusal(session.drain_only, &session.capabilities, &wire) {
                                if !sent {
                                    return Err(Box::new(Status::failed_precondition(reason)));
                                }
                            } else if let Some(outgoing) = &session.outgoing {
                                sent |= send_command(outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::ProvisionIngress(pb::ProvisionIngress { command: Some(wire.clone()), gate_key: gate_key.to_vec() })) });
                            }
                        }
                    }
                },
                changed = received.changed() => {
                    changed.map_err(|_| Status::unavailable("private ingress provision unresolved"))?;
                    if let Some(outcome) = received.borrow().clone() { return Ok(outcome); }
                },
                _ = tokio::time::sleep(Duration::from_millis(remaining as u64)) => return Err(Status::deadline_exceeded("private ingress provision unresolved").into()),
            }
        }
    }
    fn receive_provision(
        &self,
        host: &str,
        result: pb::IngressProvisioned,
    ) -> Result<(), Box<Status>> {
        let id = result.identity.ok_or_else(denied)?;
        if id.host_id != host {
            return Err(denied().into());
        }
        // SPEC §13, ADR 0033 §9: admission can refuse required LMCache before
        // storing the ingress key, just as it can refuse a local host policy.
        // Both use closed categories; neither is an authentication failure.
        let outcome = match result.refused.as_str() {
            "" => ProvisionOutcome::Provisioned,
            reason
                if keystone_protocol::execution::is_policy_refusal(reason)
                    || keystone_protocol::execution::is_lmcache_refusal(reason) =>
            {
                ProvisionOutcome::Refused(reason.to_owned())
            }
            _ => return Err(denied().into()),
        };
        let pending = self.provisions.lock().map_err(|_| denied())?;
        if let Some(expected) = pending.get(&id.command_id) {
            if expected.identity != id {
                return Err(denied().into());
            }
            let _ = expected.acknowledged.send(Some(outcome));
        }
        Ok(())
    }

    /// Owner decision 2026-09-23: mark this session's host silent or heard
    /// again, and tell supervisors at once.
    fn set_unresponsive(
        &self,
        host: &str,
        id: &str,
        unresponsive: bool,
    ) -> Result<(), Box<Status>> {
        {
            let mut sessions = self.sessions.lock().map_err(|_| denied())?;
            let s = sessions.get_mut(host).ok_or_else(denied)?;
            if s.view.session_id != id {
                return Err(denied().into());
            }
            s.unresponsive = unresponsive;
            s.view.unresponsive = unresponsive;
        }
        self.changed();
        Ok(())
    }

    async fn serve(
        self,
        host: String,
        id: String,
        peer: Vec<u8>,
        mut incoming: Streaming<pb::AgentToServer>,
        outgoing: mpsc::Sender<Result<pb::ServerToAgent, Status>>,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut revoked = self.authority.revocations();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut sequence = 0;
        let reconciliation_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut reconciled = false;
        // Owner decision 2026-09-23: when this session last heard anything from
        // its host, and whether it asked for heartbeats.
        let policy = self.heartbeat;
        let heartbeats = self
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(&host).map(|s| s.heartbeats))
            .unwrap_or(false);
        let mut last_heard = tokio::time::Instant::now();
        let mut silent = false;
        let mut beat = tokio::time::interval(policy.interval);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut body_limits = self.body_limits.subscribe();
        let takes_body_limits = self.supports(&host, capabilities::INFERENCE_BODY_LIMITS);
        let result: Result<(), Status> = async {
            loop {
                self.authority.authorize_certificate(&peer, &host, now()).map_err(|_| refused(&self.authority, &peer))?;
                tokio::select! {
                    _ = cancel.changed() => return Err(denied()),
                    _ = revoked.changed() => {},
                    _ = beat.tick(), if reconciled && heartbeats => {
                        // A full queue means the host is not reading; silence
                        // detection below is what acts on that, not this send.
                        let _ = send_command(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::Heartbeat(pb::Heartbeat { sent_at_unix_ms: keystone_protocol::now_unix_ms() })) });
                    },
                    changed = body_limits.changed(), if reconciled && takes_body_limits => {
                        changed.map_err(|_| Status::unavailable("body limit source ended"))?;
                        let limits = *body_limits.borrow_and_update();
                        send_reply(&outgoing, pb::ServerToAgent {
                            msg: Some(server_to_agent::Msg::InferenceBodyLimits(limits)),
                        }).await.map_err(|status| *status)?;
                    },
                    _ = tick.tick() => {
                        if !reconciled && tokio::time::Instant::now() >= reconciliation_deadline {
                            return Err(Status::deadline_exceeded("host reconciliation deadline"));
                        }
                        if reconciled && heartbeats {
                            let silence = last_heard.elapsed();
                            // Owner decision 2026-09-23: past the lost bound the
                            // session is lost; the existing path below retains
                            // every claim.
                            if silence >= policy.lost_after {
                                return Err(Status::unavailable("host heartbeats silent past the lost bound"));
                            }
                            if silence >= policy.suspend_after && !silent {
                                silent = true;
                                self.set_unresponsive(&host, &id, true).map_err(|status| *status)?;
                                keystone_domain::role_log::notice(
                                    keystone_domain::role_log::Level::Warning,
                                    &format!(
                                        "host {host} control session {id}: no heartbeat for {} ms; dispatch suspended, accounting kept",
                                        silence.as_millis()
                                    ),
                                );
                                let hook = self.unresponsive_hook.lock().ok().and_then(|hook| hook.clone());
                                if let Some(hook) = hook {
                                    let named = host.clone();
                                    tokio::task::spawn_blocking(move || hook(&named))
                                        .await
                                        .map_err(|_| Status::internal("unresponsive host suspension failed"))?;
                                }
                            }
                        }
                    },
                    message = incoming.message() => {
                        let message = message?.ok_or_else(|| Status::unavailable("host disconnected"))?;
                        // SPEC §13: a result's freshness is judged at receipt.
                        let received_at = keystone_protocol::now_unix_ms();
                        self.authority.authorize_certificate(&peer, &host, now()).map_err(|_| refused(&self.authority, &peer))?;
                        last_heard = tokio::time::Instant::now();
                        if silent {
                            // Readiness is re-proven by a fresh probe on this
                            // session before dispatch reopens (same as reconnect).
                            silent = false;
                            self.set_unresponsive(&host, &id, false).map_err(|status| *status)?;
                            keystone_domain::role_log::notice(
                                keystone_domain::role_log::Level::Notice,
                                &format!(
                                    "host {host} control session {id}: heartbeats resumed; readiness must be re-proven before dispatch reopens",
                                ),
                            );
                        }
                        let mut draining = false;
                        let mut exited = None;
                        // SPEC §13: store work for a message runs after the session
                        // table is released, never under it; its effect on the
                        // session is applied only if the session is still this one.
                        let mut after = After::Nothing;
                        let ready = {
                            let mut sessions = self.sessions.lock().map_err(|_| denied())?;
                            let s = sessions.get_mut(&host).ok_or_else(denied)?;
                            if s.view.session_id != id { return Err(denied()); }
                            match message.msg {
                                Some(agent_to_server::Msg::ReportInventory(mut inventory)) if !s.view.reconciled && s.inventory.is_none() => {
                                    clear_invalid_memory_sources(&mut inventory);
                                    if !inventory_shape_valid(&inventory, &host) { return Err(denied()); }
                                    // ADR 0017 / 0019: a device domain is reported only by a
                                    // host that declared `device_memory_domains`.
                                    if !device_kinds_declared(&inventory, &s.capabilities) {
                                        return Err(Status::failed_precondition(capabilities::missing(capabilities::DEVICE_MEMORY_DOMAINS)));
                                    }
                                    after = After::Publish(Box::new(inventory));
                                    false
                                }
                                Some(agent_to_server::Msg::ReportInventory(mut inventory)) if s.view.reconciled => {
                                    clear_invalid_memory_sources(&mut inventory);
                                    let old = s.inventory.as_ref().ok_or_else(denied)?;
                                    if inventory.approved_host_config_json != old.approved_host_config_json
                                        || inventory.policy_fingerprint != old.policy_fingerprint
                                        || inventory.host_boot_id != old.host_boot_id
                                        || !same_registration(&inventory.profiles, &old.profiles)
                                        || !inventory.profiles.iter().all(installation_fields_valid)
                                        || inventory.domains.len() != old.domains.len()
                                        || inventory.envelope.as_ref().is_none_or(|e| e.host_id != host || !keystone_protocol::compatible_peer(&e.protocol_version))
                                    { return Err(denied()); }
                                    for domain in &inventory.domains {
                                        if !old.domains.iter().any(|d| d.domain_id == domain.domain_id && d.kind == domain.kind && d.device_id == domain.device_id)
                                            || domain.observed_at_unix_ms > keystone_protocol::now_unix_ms() + HOST_CLOCK_LEAD_MS
                                        { return Err(denied()); }
                                        // SPEC §7.2 / ADR 0019: a GPU the host could not read is
                                        // reported unknown (`-1`); its domain then has no
                                        // observation, which closes admission there
                                        // (`device_unobserved`). Anything else must be measured.
                                        let unknown = domain.kind == "device"
                                            && domain.capacity_bytes == -1 && domain.available_bytes == -1;
                                        if !unknown && (domain.capacity_bytes <= 0 || domain.available_bytes < 0
                                            || domain.available_bytes > domain.capacity_bytes)
                                        { return Err(denied()); }
                                    }
                                    // SPEC §7: a tolerated host clock lead is recorded on the
                                    // controller clock, so pre-send freshness never sees a future sample.
                                    // ADR 0008 (owner decision 2026-09-23): a drift the host newly
                                    // reports is journaled once; status follows what it reports.
                                    // ADR 0033 §1: LMCache's drift too, as `<profile>:lmcache`.
                                    let mut drifts = newly_drifted(&inventory.profiles, &old.profiles);
                                    drifts.extend(newly_lmcache_drifted(
                                        &inventory.profiles,
                                        &old.profiles,
                                        &serde_json::from_str(&inventory.approved_host_config_json).unwrap_or_default(),
                                    ));
                                    after = After::Refresh(Box::new(inventory), drifts);
                                    false
                                }
                                // ADR 0018 §3: a live re-publication, only from a host that
                                // declared `live_profile_update` (ADR 0017). Answered below;
                                // the session carries on whatever the verdict.
                                Some(agent_to_server::Msg::PublishProfiles(request))
                                    if s.view.reconciled && s.capabilities.contains(capabilities::LIVE_PROFILE_UPDATE) =>
                                {
                                    let mut inventory = request.inventory.ok_or_else(denied)?;
                                    clear_invalid_memory_sources(&mut inventory);
                                    let previous = s.inventory.clone().ok_or_else(denied)?;
                                    if request.request_id.is_empty()
                                        || request.request_id.len() > capabilities::MAX_REQUEST_ID
                                        || !inventory_shape_valid(&inventory, &host)
                                        || inventory.host_boot_id != previous.host_boot_id
                                        // Only runtime profiles change live: the domains later
                                        // refreshes are checked against stay the published ones.
                                        || inventory.domains.len() != previous.domains.len()
                                        || !inventory.domains.iter().all(|d| previous.domains.iter().any(|o| o.domain_id == d.domain_id && o.kind == d.kind))
                                    {
                                        return Err(denied());
                                    }
                                    after = After::Republish(request.request_id, Box::new(inventory), Box::new(previous));
                                    false
                                }
                                // ADR 0018 §4: first phase of removing a published profile,
                                // only from a host that declared `live_profile_update`.
                                Some(agent_to_server::Msg::RetireProfile(request))
                                    if s.view.reconciled && s.capabilities.contains(capabilities::LIVE_PROFILE_UPDATE) =>
                                {
                                    if request.request_id.is_empty() || request.request_id.len() > capabilities::MAX_REQUEST_ID {
                                        return Err(denied());
                                    }
                                    after = After::Retire(request);
                                    false
                                }
                                Some(agent_to_server::Msg::ReconcileHistory(page)) if !s.view.reconciled && s.inventory.is_some() => {
                                    if page.records.len() > 256 || s.history.len() + page.records.len() > 4096 { return Err(Status::resource_exhausted("journal reconciliation limit")); }
                                    for record in &page.records {
                                        if record.sequence <= sequence || record.command_id.is_empty() || record.command_id.len() > 128 || !matches!(record.state.as_str(), "accepted"|"attempted"|"launched"|"completed"|"tombstone") { return Err(denied()); }
                                        sequence = record.sequence;
                                    }
                                    s.history.extend(page.records);
                                    if page.complete {
                                        s.view.reconciled = true;
                                        // SPEC §4.2 (U5-G4): connected, reconciled and
                                        // prepared with a resolvable profile. Revocation
                                        // ends this session, which clears it below.
                                        // ADR 0017: nor a drain-only host, nor
                                        // one missing a placement requirement.
                                        s.view.eligible = s.prepared && s.placeable && !s.device_domains_missing;
                                    }
                                    page.complete
                                }
                                // ADR 0040 §10: only a host that declared `host_admin`
                                // answers host administration requests.
                                Some(agent_to_server::Msg::HostAdminReply(reply)) if s.view.reconciled && s.capabilities.contains(capabilities::HOST_ADMIN) => {
                                    if reply.request_id.is_empty() || reply.request_id.len() > capabilities::MAX_REQUEST_ID { return Err(denied()); }
                                    after = After::Admin(Box::new(reply));
                                    false
                                }
                                Some(agent_to_server::Msg::MemberResult(result)) if s.view.reconciled => {
                                    after = After::Result(Box::new(result));
                                    false
                                }
                                Some(agent_to_server::Msg::IngressProvisioned(result)) if s.view.reconciled => {
                                    after = After::Provision(Box::new(result));
                                    false
                                }
                                // SPEC §10, ADR 0013 §10 (D9): engine load from a reconciled
                                // session. A malformed report or one naming another host ends
                                // the session; unusable samples inside it are only skipped.
                                Some(agent_to_server::Msg::ReportLoad(report)) if s.view.reconciled => {
                                    let report = keystone_protocol::reports::LoadReport::try_from(report)
                                        .map_err(|_| Status::invalid_argument("invalid host load report"))?;
                                    // SPEC §17 (M80): latency deltas ride on the same report.
                                    self.latency.accept(&host, &report, keystone_protocol::now_unix_ms());
                                    // ADR 0033 §§6, 12: the host's measurement of each
                                    // LMCache server group, recorded for later launches
                                    // of its revision there (evidence only).
                                    if report.host_id == host {
                                        self.authority.record_lmcache_samples(&host, &report.lmcache);
                                    }
                                    self.load.accept(&host, report, keystone_protocol::now_unix_ms()).map_err(|_| denied())?;
                                    false
                                }
                                // SPEC §4.3: the host is shutting down gracefully. Its
                                // session stops standing for readiness at once; dispatch
                                // is suspended below, then the host is acknowledged.
                                Some(agent_to_server::Msg::HostDraining(notice)) if s.view.reconciled => {
                                    if notice.host_id != host { return Err(denied()); }
                                    s.draining = true;
                                    draining = true;
                                    false
                                }
                                // Owner decision 2026-09-23: liveness only; hearing it
                                // (like any message) refreshed `last_heard` above.
                                Some(agent_to_server::Msg::Heartbeat(_)) if s.view.reconciled && s.heartbeats => false,
                                Some(agent_to_server::Msg::InferenceBodyLimitsApplied(applied))
                                    if s.view.reconciled && s.capabilities.contains(capabilities::INFERENCE_BODY_LIMITS) =>
                                {
                                    let current = self.body_limits.borrow();
                                    if applied == *current {
                                        s.inference_body_limit = applied.max_buffered_bytes_total;
                                    }
                                    false
                                }
                                // SPEC §13.2 (W13): an owned engine process exited on this
                                // host. A malformed report, or one naming another host, ends
                                // the session; generation, handle and group are validated
                                // against the store below, where a stale one changes nothing.
                                Some(agent_to_server::Msg::MemberExit(report)) if s.view.reconciled => {
                                    let report = keystone_protocol::reports::MemberExit::try_from(report)
                                        .map_err(|_| Status::invalid_argument("invalid host exit report"))?;
                                    if report.host_id != host { return Err(denied()); }
                                    // SPEC §7: on the controller clock; a future observation
                                    // beyond the tolerated lead is not evidence. The host
                                    // reports it again, so skipping it loses nothing.
                                    if let Some(observed) = controller_time(report.observed_at_ms, keystone_protocol::now_unix_ms()) {
                                        exited = Some(keystone_protocol::reports::MemberExit { observed_at_ms: observed, ..report });
                                    }
                                    false
                                }
                                // Legacy untyped evidence never grants completion authority.
                                _ => return Err(denied()),
                            }
                        };
                        match after {
                            After::Nothing => {}
                            After::Publish(inventory) => {
                                // ADR 0044 §5: a pending removal must not prevent
                                // the control connection that can resolve it.
                                let (memory_warnings, publication_fenced) = match self.authority.publish_inventory(&host, &inventory) {
                                    Ok(warnings) => (warnings, false),
                                    Err(refusal) if refusal.reason.as_deref() == Some("installation_fenced") => (Vec::new(), true),
                                    Err(refusal) => return Err(Status::failed_precondition(match refusal.reason {
                                        Some(reason) => format!("host inventory publication refused: {reason}"),
                                        None => "host inventory publication refused".to_owned(),
                                    })),
                                };
                                // ADR 0031 §8: a pinned installation registration found
                                // changed is journaled once, here; refreshes journal only
                                // what changes after. Evidence only, as for a refresh.
                                for (name, registered, observed) in pinned_drifts(&inventory, &[]) {
                                    let _ = self.authority.record_installation_drift(&host, &name, &registered, &observed);
                                }
                                let mut sessions = self.sessions.lock().map_err(|_| denied())?;
                                let s = sessions.get_mut(&host).ok_or_else(denied)?;
                                if s.view.session_id != id || s.view.reconciled || s.inventory.is_some() { return Err(denied()); }
                                s.view.domains = DomainView::all(&inventory.domains);
                                s.view.member_savers = MemberSaverView::of(&inventory);
                                s.view.group = GroupInventoryView::of(&inventory);
                                // ADR 0037 §13: the host's latest tracing status.
                                s.view.tracing = HostTracingView::of(&inventory);
                                s.view.profiles = inventory.profiles.iter().map(ProfileView::of).collect();
                                s.view.memory_warnings = memory_warnings;
                                s.publication_fenced = publication_fenced;
                                s.prepared = !publication_fenced && crate::host_publication::eligible(&inventory);
                                s.device_domains_missing = !s.capabilities.contains(capabilities::DEVICE_MEMORY_DOMAINS)
                                    && crate::host_publication::declares_device_domains(&inventory);
                                s.inventory = Some(*inventory);
                            }
                            After::Refresh(inventory, drifts) => {
                                for (name, registered, observed) in drifts {
                                    // Evidence only: a journal that cannot record it never ends the session.
                                    let _ = self.authority.record_installation_drift(&host, &name, &registered, &observed);
                                }
                                // Retry only a publication withheld for removal;
                                // ordinary inventory refresh grants no new authority.
                                let fenced = self.sessions.lock().map_err(|_| denied())?
                                    .get(&host).is_some_and(|s| s.view.session_id == id && s.publication_fenced);
                                let republished = fenced && self.authority.publish_inventory(&host, &inventory).is_ok();
                                let mut sessions = self.sessions.lock().map_err(|_| denied())?;
                                let s = sessions.get_mut(&host).ok_or_else(denied)?;
                                if s.view.session_id != id { return Err(denied()); }
                                s.view.domains = DomainView::all(&inventory.domains);
                                s.view.member_savers = MemberSaverView::of(&inventory);
                                s.view.group = GroupInventoryView::of(&inventory);
                                s.view.tracing = HostTracingView::of(&inventory);
                                s.view.profiles = inventory.profiles.iter().map(ProfileView::of).collect();
                                if republished {
                                    s.publication_fenced = false;
                                    s.prepared = crate::host_publication::eligible(&inventory);
                                    s.view.eligible = s.prepared && s.placeable && !s.device_domains_missing;
                                }
                                s.inventory = Some(*inventory);
                            }
                            After::Republish(request_id, inventory, previous) => {
                                // Store work outside the session table (SPEC §13).
                                let verdict = self.authority.republish_inventory(&host, &inventory, &previous);
                                if verdict.is_ok() {
                                    // ADR 0031 §8: as at publication, a pinned installation the
                                    // re-measurement newly found changed is journaled once.
                                    for (name, registered, observed) in pinned_drifts(&inventory, &previous.profiles) {
                                        let _ = self.authority.record_installation_drift(&host, &name, &registered, &observed);
                                    }
                                    let mut sessions = self.sessions.lock().map_err(|_| denied())?;
                                    let s = sessions.get_mut(&host).ok_or_else(denied)?;
                                    if s.view.session_id != id { return Err(denied()); }
                                    s.view.profiles = inventory.profiles.iter().map(ProfileView::of).collect();
                                    s.prepared = crate::host_publication::eligible(&inventory);
                                    s.view.eligible = s.prepared && s.placeable && !s.device_domains_missing;
                                    s.inventory = Some(*inventory);
                                }
                                let (accepted, reason) = match verdict {
                                    Ok(()) => (true, String::new()),
                                    // ADR 0018: the reason is bounded on a character
                                    // boundary, a cut one ending in an ellipsis.
                                    Err(reason) => (false, keystone_domain::diagnostics::bound_chars(&reason, capabilities::MAX_REASON)),
                                };
                                if accepted {
                                    // Placement reads the new snapshot from here on.
                                    self.changed();
                                }
                                send_reply(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::ProfilesPublished(pb::ProfilesPublished { request_id, accepted, reason })) }).await.map_err(|status| *status)?;
                            }
                            After::Retire(request) => {
                                use crate::profile_retirement::{RetirementStep, RETIREMENT_POLL};
                                let service = self.retirements.lock().ok().and_then(|s| s.clone());
                                // ADR 0018 §4 (review decision I1): the request's key. A
                                // retirement already standing for (host, profile) keeps the
                                // key it was first written under until it is cleared, so any
                                // retry (a new request id after a reconnect, a rerun `engine
                                // remove`) resumes it; the service maps this key onto it.
                                let key = format!("{host}:{}", request.request_id);
                                let step = match service.clone() {
                                    None => RetirementStep::Refused("this server cannot retire runtime profiles".into()),
                                    Some(_) if !keystone_config::registration::valid_profile_name(&request.profile) => {
                                        RetirementStep::Refused("not a valid profile name".into())
                                    }
                                    Some(service) => {
                                        let (named, profile, key, drain) =
                                            (host.clone(), request.profile.clone(), key.clone(), request.drain);
                                        // Store work is blocking; off this session's task.
                                        tokio::task::spawn_blocking(move || service.begin(&named, &profile, &key, drain))
                                            .await
                                            .map_err(|_| Status::internal("profile retirement failed"))?
                                    }
                                };
                                if !matches!(step, RetirementStep::Refused(_)) {
                                    // Placement reads the retirement from here on.
                                    self.changed();
                                }
                                send_reply(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::ProfileRetirement(step.to_wire(&request.request_id))) }).await.map_err(|status| *status)?;
                                if let (RetirementStep::Draining(_), Some(service)) = (&step, service) {
                                    // Spec design rule 4: the terminal answer waits for stop
                                    // evidence, off this session's loop. A session that ends
                                    // stops the relay only; the retirement itself stands until
                                    // it settles or expires, and any retried remove resumes it.
                                    let (outgoing, named, profile, request_id) =
                                        (outgoing.clone(), host.clone(), request.profile.clone(), request.request_id.clone());
                                    let changed = self.clone_change_notifier();
                                    tokio::spawn(async move {
                                        loop {
                                            tokio::time::sleep(RETIREMENT_POLL).await;
                                            let (service, named, profile, key) = (service.clone(), named.clone(), profile.clone(), key.clone());
                                            let Ok(polled) = tokio::task::spawn_blocking(move || service.poll(&named, &profile, &key)).await else { return };
                                            if let Some(terminal) = polled {
                                                changed();
                                                let _ = send_reply(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::ProfileRetirement(terminal.to_wire(&request_id))) }).await;
                                                return;
                                            }
                                            if outgoing.is_closed() {
                                                return;
                                            }
                                        }
                                    });
                                }
                            }
                            After::Result(result) => {
                                self.receive_result(&host, &id, *result, received_at).map_err(|status| *status)?;
                            }
                            After::Provision(result) => {
                                self.receive_provision(&host, *result).map_err(|status| *status)?;
                            }
                            After::Admin(reply) => {
                                self.receive_host_admin(&host, &id, *reply);
                            }
                        }
                        if let Some(exit) = exited {
                            // SPEC §13.2 (W13): the exited instance's dispatch closes
                            // before this session reads another message. Store work
                            // is blocking.
                            let hook = self.exit_hook.lock().ok().and_then(|hook| hook.clone());
                            if let Some(hook) = hook {
                                let named = host.clone();
                                tokio::task::spawn_blocking(move || hook(&named, &exit))
                                    .await
                                    .map_err(|_| Status::internal("engine exit handling failed"))?;
                            }
                            self.changed();
                        }
                        if draining {
                            self.changed();
                            let hook = self.drain_hook.lock().ok().and_then(|hook| hook.clone());
                            if let Some(hook) = hook {
                                let named = host.clone();
                                // Store writes are blocking work; the ack waits for them.
                                tokio::task::spawn_blocking(move || hook(&named))
                                    .await
                                    .map_err(|_| Status::internal("drain suspension failed"))?;
                            }
                            send_reply(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::HostDrainAcknowledged(pb::HostDrainAcknowledged { host_id: host.clone() })) }).await.map_err(|status| *status)?;
                        }
                        if ready {
                            reconciled = true;
                            self.changed();
                            // Owner decision 2026-09-23: only a host that declared
                            // heartbeats is asked for them; an older peer keeps
                            // working, detected only on session loss.
                            let (heartbeat_interval_ms, heartbeat_lost_after_ms) = if heartbeats {
                                (millis(policy.interval), millis(policy.lost_after))
                            } else {
                                keystone_domain::role_log::notice(
                                    keystone_domain::role_log::Level::Warning,
                                    &format!(
                                        "host {host} control session {id}: the host sends no heartbeats; a frozen host is detected only when its session is lost",
                                    ),
                                );
                                (0, 0)
                            };
                            send_reply(&outgoing, pb::ServerToAgent { msg: Some(server_to_agent::Msg::SessionReady(pb::SessionReady { controller_id: self.authority.controller_id(), session_id: id.clone(), heartbeat_interval_ms, heartbeat_lost_after_ms, capabilities: capabilities::server_capabilities() })) }).await.map_err(|status| *status)?;
                            if takes_body_limits {
                                let limits = *body_limits.borrow_and_update();
                                send_reply(&outgoing, pb::ServerToAgent {
                                    msg: Some(server_to_agent::Msg::InferenceBodyLimits(limits)),
                                }).await.map_err(|status| *status)?;
                            }
                        }
                    }
                }
            }
        }.await;
        if let Ok(mut sessions) = self.sessions.lock() {
            if let Some(s) = sessions.get_mut(&host).filter(|s| s.view.session_id == id) {
                s.view.online = false;
                s.view.reconciled = false;
                s.view.eligible = false;
                s.view.unresponsive = false;
                s.unresponsive = false;
                s.outgoing.take();
                // SPEC §13.2: a lost session leaves no current load for its host.
                self.load.forget_host(&host);
            }
        }
        // ADR 0040 §10: requests outstanding on the lost session end
        // unanswered; their callers learn `outcome_unknown`.
        if let Ok(mut pending) = self.admin.lock() {
            pending.retain(|_, p| p.session_id != id);
        }
        // SPEC §13.2: whoever supervises this host's engines learns of the loss now.
        self.changed();
        if let Err(status) = result {
            // SPEC §13: the end of a session retains every claim. The reason is
            // a fixed status phrase for the operator, never command payloads.
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "host {host} control session {id} ended: {}",
                    status.message()
                ),
            );
            let _ = outgoing.try_send(Err(status));
        }
    }
}
/// Store or observer work one host message needs once the session table is
/// released (SPEC §13).
enum After {
    Nothing,
    Publish(Box<pb::ReportInventory>),
    Refresh(Box<pb::ReportInventory>, Vec<(String, String, String)>),
    /// ADR 0018 §3: request id, the re-published inventory, the one it replaces.
    Republish(String, Box<pb::ReportInventory>, Box<pb::ReportInventory>),
    /// ADR 0018 §4: a request to retire a published runtime profile.
    Retire(pb::RetireProfile),
    Result(Box<pb::MemberExecutionResult>),
    Provision(Box<pb::IngressProvisioned>),
    /// ADR 0040 §10: a host administration reply.
    Admin(Box<pb::HostAdminReply>),
}
fn now() -> i64 {
    keystone_protocol::now_unix_ms() / 1000
}
fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
/// Owner decision 4: a host with a pending drain (or whose drain state cannot
/// be read) is reported not eligible.
fn with_drain(
    mut view: HostSessionView,
    pending: Option<&std::collections::BTreeSet<String>>,
) -> HostSessionView {
    view.drain_pending = pending.is_none_or(|pending| pending.contains(&view.host_id));
    view.eligible &= !view.drain_pending && !view.unresponsive;
    view
}
fn denied() -> Status {
    Status::permission_denied("host session authorization failed")
}
/// SPEC §4.1, ADR 0016: the refusal of a host whose certificate no longer
/// authorizes it. Only a certificate this controller revoked, presented over
/// mutual TLS (so the peer holds its key), gets the typed revocation answer
/// that stops the host reconnecting; every other failure stays generic.
fn refused(authority: &EnrollmentAuthority, peer: &[u8]) -> Status {
    if authority.certificate_revoked(peer) {
        keystone_protocol::host_revoked_refusal()
    } else {
        denied()
    }
}
/// ADR 0017: the typed reason when `status` is a refusal made before a
/// command was sent (`host_upgrade_required`, `host_capability_missing:<name>`).
pub fn gate_refusal(status: &Status) -> Option<&str> {
    (status.code() == tonic::Code::FailedPrecondition
        && capabilities::is_gate_refusal(status.message()))
    .then(|| status.message())
}
#[tonic::async_trait]
impl AgentControl for AgentSessions {
    type SessionStream = ReceiverStream<Result<pb::ServerToAgent, Status>>;
    async fn session(
        &self,
        request: Request<Streaming<pb::AgentToServer>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Status::unavailable("server is shutting down"));
        }
        let peer = request
            .peer_certs()
            .and_then(|p| p.first().map(|p| p.as_ref().to_vec()))
            .ok_or_else(denied)?;
        let authorized = self
            .authority
            .authorize_peer(&request, "")
            .map_err(|_| refused(&self.authority, &peer))?;
        let mut incoming = request.into_inner();
        let connect = tokio::time::timeout(Duration::from_secs(10), incoming.message())
            .await
            .map_err(|_| denied())??
            .ok_or_else(denied)?;
        let Some(agent_to_server::Msg::Connect(connect)) = connect.msg else {
            return Err(denied());
        };
        if connect.host_id != authorized.host_id
            || !keystone_protocol::compatible_peer(&connect.protocol_version)
            || !connect.journal_resume_token.is_empty()
        {
            return Err(denied());
        }
        // ADR 0017: the declared capabilities are bounded; the version is
        // judged by the skew policy. A malformed declaration is refused.
        let declared = capabilities::declared(&connect).ok_or_else(denied)?;
        let skew = version::assess(&connect.binary_version, version::BINARY_VERSION);
        // Only a version that parsed is echoed anywhere; the reason never
        // quotes an unreadable one.
        let reported = if version::Version::parse(&connect.binary_version).is_ok() {
            connect.binary_version.clone()
        } else {
            String::new()
        };
        let record = keystone_store::host_versions::HostVersion {
            binary_version: reported.clone(),
            compatibility: skew.state.as_str().into(),
            reason: skew.reason.clone(),
            capabilities: declared.iter().cloned().collect(),
            recorded_at_ms: keystone_protocol::now_unix_ms(),
        };
        // Status evidence only: a store that cannot record it never refuses
        // or admits a session.
        if self
            .authority
            .record_host_version(&connect.host_id, &record)
            .is_err()
        {
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "host {} control session: its version could not be recorded",
                    connect.host_id
                ),
            );
        }
        if skew.state == version::Compatibility::Refused {
            // ADR 0017: a newer host is refused with the policy's sentence;
            // the host logs it and keeps reconnecting with its backoff.
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "host {} control session refused: {}",
                    connect.host_id, skew.reason
                ),
            );
            return Err(Status::failed_precondition(format!(
                "{}: {}",
                version::NEWER_HOST_REFUSAL,
                skew.reason
            )));
        }
        if !skew.reason.is_empty() {
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!("host {} control session: {}", connect.host_id, skew.reason),
            );
        }
        let drain_only = skew.state.drain_only();
        let missing: Vec<String> = capabilities::CATALOGUE
            .iter()
            .filter(|(name, direction)| {
                *direction == capabilities::Direction::ServerToHost && !declared.contains(*name)
            })
            .map(|(name, _)| (*name).to_owned())
            .collect();
        let placeable = !drain_only
            && capabilities::PLACEMENT_REQUIRED
                .iter()
                .all(|need| declared.contains(*need));
        let host = connect.host_id;
        let id = ulid::Ulid::new().to_string();
        let (outgoing, receiver) = mpsc::channel(CAPACITY);
        let (cancel, cancellation) = tokio::sync::watch::channel(false);
        let mut replaced = false;
        {
            let mut sessions = self.sessions.lock().map_err(|_| denied())?;
            if self.closed.load(Ordering::Acquire) {
                return Err(Status::unavailable("server is shutting down"));
            }
            if let Some(old) = sessions.insert(
                host.clone(),
                Session {
                    view: HostSessionView {
                        host_id: host.clone(),
                        session_id: id.clone(),
                        online: true,
                        reconciled: false,
                        eligible: false,
                        drain_pending: false,
                        unresponsive: false,
                        binary_version: reported,
                        compatibility: skew.state.as_str(),
                        compatibility_reason: skew.reason,
                        capabilities: declared.iter().cloned().collect(),
                        capabilities_missing: missing,
                        domains: vec![],
                        profiles: vec![],
                        member_savers: vec![],
                        group: None,
                        memory_warnings: vec![],
                        tracing: None,
                    },
                    peer: peer.clone(),
                    outgoing: Some(outgoing.clone()),
                    cancel,
                    inventory: None,
                    history: vec![],
                    prepared: false,
                    publication_fenced: false,
                    draining: false,
                    heartbeats: declared.contains(capabilities::HEARTBEATS),
                    model_sources: declared.contains(capabilities::MODEL_SOURCES),
                    unresponsive: false,
                    inference_body_limit: keystone_config::inference_limits::LEGACY_BODY_BYTES,
                    drain_only,
                    capabilities: declared,
                    placeable,
                    device_domains_missing: false,
                },
            ) {
                let _ = old.cancel.send(true);
                replaced = true;
            }
            // SPEC §§10, 13.2: the replaced session's load samples go with it; the
            // new session has proven nothing yet. (Its own teardown no longer
            // names the host's current session, so it would not drop them.)
            if replaced {
                self.load.forget_host(&host);
            }
            // T33: registration and task tracking share the session lock, so
            // shutdown cannot take the task list between these two steps.
            self.tasks.track(tokio::spawn(self.clone().serve(
                host,
                id,
                peer,
                incoming,
                outgoing,
                cancellation,
            )));
        }
        self.changed();
        Ok(Response::new(ReceiverStream::new(receiver)))
    }
}

impl crate::coordinator::ServiceObservation for AgentSessions {
    /// ADR 0013 §4 step 1 (W12): a host is a placement candidate only while its
    /// session is live and reconciled, it is not draining, and its approved
    /// configuration carries a profile whose build it reported. A revoked host
    /// has no session.
    ///
    /// Owner decision 4 (2026-09-22): nor while a drain of it has a Stop that
    /// has not settled (`Store::host_drain_pending`). A store that cannot be
    /// read fails closed: no host is a candidate.
    fn eligible_hosts(&self) -> Option<std::collections::BTreeSet<String>> {
        // Read before the session lock: the store lock is never taken inside it.
        let Some(pending) = self.authority.hosts_with_pending_drain() else {
            return Some(Default::default());
        };
        Some(
            self.sessions
                .lock()
                .map(|sessions| {
                    sessions
                        .iter()
                        .filter(|(host, s)| {
                            s.view.online
                                && s.view.reconciled
                                && s.view.eligible
                                && !s.draining
                                && !s.unresponsive
                                && s.placeable
                                && !s.device_domains_missing
                                && !pending.contains(*host)
                        })
                        .map(|(host, _)| host.clone())
                        .collect()
                })
                .unwrap_or_default(),
        )
    }
    /// Owner decision 2026-09-25: why each host with a session is not a
    /// placement candidate, so a refused start names the cause instead of
    /// reporting capacity. The checks mirror `eligible_hosts`, most specific
    /// first; the version skew reason carries both versions (ADR 0017).
    fn ineligible_hosts(&self) -> std::collections::BTreeMap<String, String> {
        let pending = self.authority.hosts_with_pending_drain();
        let server = keystone_protocol::version::BINARY_VERSION;
        self.sessions
            .lock()
            .map(|sessions| {
                sessions
                    .iter()
                    .filter_map(|(host, s)| {
                        let version = if s.view.binary_version.is_empty() {
                            "unreported".to_owned()
                        } else {
                            s.view.binary_version.clone()
                        };
                        let reason = if s.drain_only {
                            format!(
                                "is drain-only ({}): host version {version}, server version {server}; {}",
                                s.view.compatibility,
                                if s.view.compatibility_reason.is_empty() {
                                    "upgrade the host"
                                } else {
                                    s.view.compatibility_reason.as_str()
                                }
                            )
                        } else if !s.view.online {
                            "is offline".to_owned()
                        } else if s.draining {
                            "is draining (it announced a graceful shutdown)".to_owned()
                        } else if pending.is_none() {
                            "is not a candidate while the drain state cannot be read".to_owned()
                        } else if pending.as_ref().is_some_and(|p| p.contains(host)) {
                            "is being drained (a drain's stop has not settled)".to_owned()
                        } else if s.unresponsive {
                            "is unresponsive (its heartbeats are silent)".to_owned()
                        } else if !s.view.reconciled {
                            "is still reconciling its control session".to_owned()
                        } else if !s.placeable {
                            format!(
                                "lacks a placement capability (host version {version}, server version {server}): {}",
                                s.view.capabilities_missing.join(", ")
                            )
                        } else if s.device_domains_missing {
                            format!(
                                "declares a device memory domain but lacks its capability (host version {version}, server version {server}): {}",
                                capabilities::missing(capabilities::DEVICE_MEMORY_DOMAINS)
                            )
                        } else if !s.view.eligible {
                            "is not prepared: no approved configuration carries a runtime profile whose build it reported".to_owned()
                        } else {
                            return None;
                        };
                        Some((host.clone(), format!("host {host} {reason}")))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// Owner decision 4: hosts with a live, reconciled session, to which a
    /// cleanup Terminate can be delivered now.
    fn online_hosts(&self) -> Option<std::collections::BTreeSet<String>> {
        Some(
            self.sessions
                .lock()
                .map(|sessions| {
                    sessions
                        .iter()
                        .filter(|(_, s)| s.view.online && s.view.reconciled)
                        .map(|(host, _)| host.clone())
                        .collect()
                })
                .unwrap_or_default(),
        )
    }
    fn observe(&self, host_id: String) -> crate::coordinator::ObservationFuture {
        let observed = self.observe_with_residents(host_id);
        Box::pin(async move { observed.await.map(|(observed, _)| observed) })
    }
    /// ADR 0007: the processes the host sampled in the same report as its
    /// availability (one report, so the two are coherent).
    fn observe_with_residents(
        &self,
        host_id: String,
    ) -> crate::coordinator::ResidentObservationFuture {
        let current = self.view(&host_id);
        Box::pin(async move {
            let host = current
                .filter(|h| h.online && h.reconciled)
                .ok_or_else(|| {
                    crate::coordinator::CoordinatorError::Service(
                        "remote memory observation unavailable".into(),
                    )
                })?;
            let residents = host
                .domains
                .iter()
                .flat_map(|d| d.residents.iter().cloned())
                .collect();
            // SPEC §7.2 / ADR 0019: an unknown reading (`-1`) is no
            // observation. A device domain without one is `device_unobserved`
            // at admission, exactly as on a standalone host; nothing reserved
            // is released for it.
            let observed = host
                .domains
                .into_iter()
                .filter(|d| d.capacity_bytes > 0 && d.available_bytes >= 0)
                .map(|d| keystone_domain::resources::MemoryObservation {
                    domain: keystone_config::remote_resources::ledger_key(
                        &host_id,
                        "domain",
                        &d.domain_id,
                    ),
                    capacity_bytes: d.capacity_bytes,
                    available_bytes: d.available_bytes,
                    sampled_at_ms: d.observed_at_unix_ms,
                    outside_processes: if d.outside_processes.is_empty()
                        && d.outside_processes_remainder.is_none()
                    {
                        None
                    } else {
                        Some(keystone_domain::resources::OutsideProcesses {
                            complete: false,
                            processes: d.outside_processes,
                            remainder: d.outside_processes_remainder,
                        })
                    },
                })
                .collect();
            Ok((observed, residents))
        })
    }
}

#[cfg(test)]
mod member_saver_tests {
    use super::*;

    fn saver(handle: &str, mapped: i64, at: i64) -> pb::MemberSaver {
        pb::MemberSaver {
            owned_handle: handle.into(),
            mapped_bytes: mapped,
            observed_at_unix_ms: at,
        }
    }

    fn report(savers: Vec<pb::MemberSaver>) -> pb::ReportInventory {
        pb::ReportInventory {
            member_savers: savers,
            ..Default::default()
        }
    }

    // T20 (ADR 0028 §12, R12): a host's member saver maps are kept as
    // reported, on the controller clock; a report outside its bounds keeps
    // none of them, so no partial evidence stands for a member.
    #[test]
    fn member_saver_maps_are_bounded_and_on_the_controller_clock() {
        let now = keystone_protocol::now_unix_ms();
        let kept = MemberSaverView::of(&report(vec![
            saver("launch-1", 0, now - 10),
            saver("launch-2", 4 << 30, now + HOST_CLOCK_LEAD_MS - 100),
        ]));
        assert_eq!(kept.len(), 2);
        assert_eq!(
            (
                kept[0].owned_handle.as_str(),
                kept[0].mapped_bytes,
                kept[0].observed_at_ms
            ),
            ("launch-1", 0, now - 10)
        );
        // A tolerated host clock lead is recorded no later than the controller's now.
        assert!(kept[1].observed_at_ms <= keystone_protocol::now_unix_ms());
        for bad in [
            saver("", 0, now),
            saver("launch/../x y", 0, now),
            saver("launch-1", -1, now),
            saver("launch-1", 0, now + 60_000),
            saver("launch-1", 0, -1),
        ] {
            assert!(
                MemberSaverView::of(&report(vec![saver("launch-0", 0, now), bad.clone()]))
                    .is_empty(),
                "{bad:?}"
            );
        }
        let crowded = (0..=MAX_MEMBER_SAVERS)
            .map(|n| saver(&format!("launch-{n}"), 0, now))
            .collect();
        assert!(MemberSaverView::of(&report(crowded)).is_empty());
    }

    // T14 T21 (ADR 0028 §3, §15): a host's peer address and check findings
    // are kept as reported, for status to show beside its members; a report
    // outside its bounds keeps none, and a host without the block shows none.
    #[test]
    fn group_inventory_is_kept_whole_or_not_at_all() {
        let group = |address: &str, findings: Vec<String>| pb::ReportInventory {
            group: Some(pb::GroupInventory {
                peer_address: address.into(),
                findings,
            }),
            ..Default::default()
        };
        let kept = GroupInventoryView::of(&group(
            "192.0.2.11",
            vec!["host_tuning_warning:compaction".into()],
        ))
        .unwrap();
        assert_eq!(kept.peer_address.to_string(), "192.0.2.11");
        assert_eq!(kept.findings, ["host_tuning_warning:compaction"]);
        assert_eq!(
            serde_json::to_value(&kept).unwrap(),
            serde_json::json!({"peer_address": "192.0.2.11",
                "findings": ["host_tuning_warning:compaction"]})
        );
        assert_eq!(GroupInventoryView::of(&report(vec![])), None);
        for bad in [
            group("not an address", vec![]),
            group("192.0.2.11", vec!["Free text, not a code".into()]),
            group(
                "192.0.2.11",
                (0..=MAX_GROUP_FINDINGS)
                    .map(|n| format!("host_tuning_warning:item{n}"))
                    .collect(),
            ),
        ] {
            assert_eq!(GroupInventoryView::of(&bad), None, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod installation_tests {
    use super::*;

    fn measured() -> pb::RuntimeProfileStatus {
        pb::RuntimeProfileStatus {
            name: "local".into(),
            build_fingerprint: "sglang-0.5.20".into(),
            eligibility: "unknown".into(),
            installation_version: "0.5.20+custom".into(),
            installation_digest: format!("sha256:{}", "a".repeat(64)),
            installation_state: "measured".into(),
            ..Default::default()
        }
    }

    // T21 T22: ADR 0008 (owner decision 2026-09-23). A reconciled host may
    // report drift and probe results, never a different registration; a new
    // drift is reported once for the event journal.
    #[test]
    fn drift_and_capabilities_may_change_but_the_registration_may_not() {
        let old = vec![measured()];
        let mut new = old.clone();
        new[0].installation_state = "drifted".into();
        new[0].installation_observed_digest = format!("sha256:{}", "b".repeat(64));
        new[0].capabilities_missing = vec!["deep_park".into()];
        assert!(installation_fields_valid(&new[0]));
        assert!(same_registration(&new, &old));
        assert_eq!(
            newly_drifted(&new, &old),
            vec![(
                "local".to_owned(),
                old[0].installation_digest.clone(),
                new[0].installation_observed_digest.clone()
            )]
        );
        // The same drift reported again is not new.
        assert!(newly_drifted(&new, &new).is_empty());
        let mut moved = old.clone();
        moved[0].installation_digest = format!("sha256:{}", "c".repeat(64));
        assert!(!same_registration(&moved, &old));
        for bad in [
            ("state", "patched"),
            ("digest", "md5:abc"),
            ("observed", "sha256:short"),
            ("capability", "everything"),
        ] {
            let mut profile = measured();
            match bad.0 {
                "state" => profile.installation_state = bad.1.into(),
                "digest" => profile.installation_digest = bad.1.into(),
                "observed" => profile.installation_observed_digest = bad.1.into(),
                _ => profile.capabilities_missing = vec![bad.1.into()],
            }
            assert!(!installation_fields_valid(&profile), "{bad:?}");
        }
        // An older host publishes none of it.
        assert!(installation_fields_valid(
            &pb::RuntimeProfileStatus::default()
        ));
    }

    // T44 T21 T22 (ADR 0031 §3, §8): a first publication journals a profile
    // registered drifted from its pinned installation digest once; a built-in
    // profile's drift (no pin) is left to the refreshes, as before, and a
    // refresh or re-publication reporting the same drift journals nothing.
    #[test]
    fn a_pinned_drift_is_journaled_once_at_publication() {
        let pinned = format!("sha256:{}", "a".repeat(64));
        let observed = format!("sha256:{}", "b".repeat(64));
        let drifted = |name: &str| pb::RuntimeProfileStatus {
            name: name.into(),
            installation_state: "drifted".into(),
            installation_observed_digest: observed.clone(),
            ..measured()
        };
        let inventory = pb::ReportInventory {
            profiles: vec![drifted("serve"), drifted("local")],
            approved_host_config_json: serde_json::json!({"runtime_profiles": {
                "serve": {"engine": "custom", "custom": {"installation_digest": pinned}},
                "local": {"engine": "sglang"},
            }})
            .to_string(),
            ..Default::default()
        };
        assert_eq!(
            pinned_drifts(&inventory, &[]),
            vec![("serve".to_owned(), pinned.clone(), observed.clone())]
        );
        assert!(pinned_drifts(&inventory, &inventory.profiles).is_empty());
        assert!(newly_drifted(&inventory.profiles, &inventory.profiles).is_empty());
        // Unmeasured at registration reads as a drift to `unmeasured`.
        let mut unmeasured = inventory.clone();
        unmeasured.profiles[0].installation_observed_digest = "unmeasured".into();
        assert!(installation_fields_valid(&unmeasured.profiles[0]));
        assert_eq!(
            pinned_drifts(&unmeasured, &inventory.profiles),
            vec![("serve".to_owned(), pinned, "unmeasured".to_owned())]
        );
    }

    // T45 T21 T22 (ADR 0033 §1, ADR 0008): a reconciled host's status
    // refresh reporting a profile's LMCache drift. The refresh is checked
    // (an observed digest that is not `sha256:` and 64 lowercase hex digits
    // refuses the whole refresh), the `/hosts` profile view shows
    // `installation.lmcache: {state: drifted, observed_digest}` (absent
    // without drift), and the drift is journaled in the real store once as
    // the installation `<profile>:lmcache` with the digest the approved
    // document registered: not again on an unchanged report, again on a new
    // observed digest, never for a profile the document registers no LMCache
    // for. The steps are the ones the session's refresh arm takes, in order.
    #[test]
    fn an_lmcache_drift_is_checked_shown_and_journaled_once_per_digest() {
        use std::os::unix::fs::PermissionsExt;
        let state_dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(state_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = std::sync::Arc::new(std::sync::Mutex::new(
            crate::ownership::OwnedCoordinatorState::open(state_dir.path()).unwrap(),
        ));
        let authority = crate::enrollment::EnrollmentAuthority::new(
            state.clone(),
            keystone_agent::identity::CertificateAuthority::generate(100).unwrap(),
        );
        let registered = format!("sha256:{}", "1".repeat(64));
        let (first, second) = (
            format!("sha256:{}", "b".repeat(64)),
            format!("sha256:{}", "c".repeat(64)),
        );
        let document = serde_json::json!({"runtime_profiles": {
            "vllm": {"engine": "vllm",
                "lmcache": {"version": "0.5.6", "digest": registered}},
            "sglang": {"engine": "sglang"},
        }})
        .to_string();
        let report = |vllm: &str, sglang: &str| pb::ReportInventory {
            approved_host_config_json: document.clone(),
            profiles: vec![
                pb::RuntimeProfileStatus {
                    name: "vllm".into(),
                    lmcache_observed_digest: vllm.into(),
                    ..measured()
                },
                pb::RuntimeProfileStatus {
                    name: "sglang".into(),
                    lmcache_observed_digest: sglang.into(),
                    ..measured()
                },
            ],
            ..Default::default()
        };
        // The refresh arm: refused unless every profile's fields are valid;
        // the new drifts journaled through the authority; the views shown.
        let refresh = |new: &pb::ReportInventory, old: &pb::ReportInventory| {
            if !new.profiles.iter().all(installation_fields_valid) {
                return None;
            }
            let mut drifts = newly_drifted(&new.profiles, &old.profiles);
            drifts.extend(newly_lmcache_drifted(
                &new.profiles,
                &old.profiles,
                &serde_json::from_str(&new.approved_host_config_json).unwrap_or_default(),
            ));
            for (name, registered, observed) in drifts {
                authority
                    .record_installation_drift("01HOSTA", &name, &registered, &observed)
                    .expect("the journal accepts the drift");
            }
            Some(
                new.profiles
                    .iter()
                    .map(|p| serde_json::to_value(ProfileView::of(p)).unwrap())
                    .collect::<Vec<_>>(),
            )
        };
        let journaled = || -> Vec<serde_json::Value> {
            state
                .lock()
                .unwrap()
                .store()
                .events_after(None, 1000)
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == "installation_drift_flagged")
                .map(|event| serde_json::from_str(&event.payload_json).unwrap())
                .collect()
        };

        let clean = report("", "");
        let views = refresh(&clean, &clean).unwrap();
        assert!(views[0]["installation"].get("lmcache").is_none());
        assert!(journaled().is_empty());

        let drifted = report(&first, &first);
        let views = refresh(&drifted, &clean).unwrap();
        assert_eq!(
            views[0]["installation"]["lmcache"],
            serde_json::json!({"state": "drifted", "observed_digest": first})
        );
        assert_eq!(
            views[1]["installation"]["lmcache"]["state"], "drifted",
            "shown even when the document registers no LMCache"
        );
        let events = journaled();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["host_id"], "01HOSTA");
        assert_eq!(events[0]["installation"], "vllm:lmcache");
        assert_eq!(events[0]["registered_digest"], registered.as_str());
        assert_eq!(events[0]["observed_digest"], first.as_str());

        refresh(&drifted, &drifted).unwrap();
        assert_eq!(journaled().len(), 1, "an unchanged report journals nothing");

        let moved = report(&second, &first);
        refresh(&moved, &drifted).unwrap();
        let events = journaled();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1]["installation"], "vllm:lmcache");
        assert_eq!(events[1]["observed_digest"], second.as_str());

        let views = refresh(&clean, &moved).unwrap();
        assert!(views[0]["installation"].get("lmcache").is_none());
        assert_eq!(journaled().len(), 2, "a cleared drift journals nothing");

        for bad in [
            "unmeasured".to_owned(),
            "md5:abc".to_owned(),
            "sha256:short".to_owned(),
            format!("sha256:{}", "B".repeat(64)),
            format!("sha256:{}", "b".repeat(65)),
        ] {
            assert!(refresh(&report(&bad, ""), &clean).is_none(), "{bad}");
        }
        assert_eq!(journaled().len(), 2, "a refused refresh journals nothing");
        // The name the embedded journal used before was never a valid one.
        assert!(authority
            .record_installation_drift("01HOSTA", "vllm (LMCache)", &registered, &first)
            .is_err());
    }
}

#[cfg(test)]
mod per_device_tests {
    use super::*;

    fn report(per_device: &[(&str, u64)], device_bytes: i64) -> Vec<pb::DomainObservation> {
        let gpu = |id: &str| pb::DomainObservation {
            domain_id: id.into(),
            kind: "device".into(),
            device_id: id.into(),
            capacity_bytes: 48 << 30,
            available_bytes: 20 << 30,
            ..Default::default()
        };
        vec![
            gpu("gpu0"),
            gpu("gpu1"),
            pb::DomainObservation {
                domain_id: "system".into(),
                kind: "system".into(),
                capacity_bytes: 128 << 30,
                available_bytes: 64 << 30,
                residents: vec![pb::ProcessResidency {
                    pid: 7,
                    boot_id: "b".repeat(36),
                    start_ticks: 9,
                    resident_bytes: device_bytes + (2 << 30),
                    device_bytes,
                    host_bytes: 2 << 30,
                    per_device: per_device
                        .iter()
                        .map(|(device, bytes)| pb::DeviceResidency {
                            device_id: (*device).into(),
                            bytes: *bytes,
                        })
                        .collect(),
                }],
                ..Default::default()
            },
        ]
    }

    fn residents(
        domains: &[pb::DomainObservation],
    ) -> Vec<keystone_domain::resources::ProcessResident> {
        DomainView::all(domains).remove(2).residents
    }

    // T46 (ADR 0035 §8): a host's per-GPU readings are kept when they name
    // GPUs it observes, each once, and add up to the process's device bytes;
    // otherwise the domain's residents are dropped whole (no partial credit).
    // A reading without them (an older host) is kept as before.
    #[test]
    fn per_gpu_readings_are_kept_only_when_consistent() {
        let kept = residents(&report(&[("gpu0", 20 << 30), ("gpu1", 1 << 30)], 21 << 30));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].bytes_on("gpu1"), Some(1 << 30));
        assert_eq!(kept[0].device_bytes, 21 << 30);
        assert_eq!(residents(&report(&[], 21 << 30)).len(), 1);
        assert!(kept[0].per_device.len() == 2);
        for (per_device, sum) in [
            (vec![("gpu0", 20 << 30), ("gpu1", 1 << 30)], 20 << 30),
            (vec![("gpu0", 20 << 30), ("gpu2", 1 << 30)], 21 << 30),
            (vec![("gpu0", 20 << 30), ("gpu0", 1 << 30)], 21 << 30),
            (vec![("card0", 21 << 30)], 21 << 30),
        ] {
            assert!(
                residents(&report(&per_device, sum)).is_empty(),
                "{per_device:?}"
            );
        }
    }
}

#[cfg(test)]
mod memory_source_tests {
    use super::*;

    fn inventory(source: &str) -> pb::ReportInventory {
        pb::ReportInventory {
            domains: vec![pb::DomainObservation {
                domain_id: "unified".into(),
                kind: "system".into(),
                observed_bytes: 8 << 30,
                capacity_bytes: 16 << 30,
                available_bytes: 8 << 30,
                memory_source: source.into(),
                ..Default::default()
            }],
            envelope: Some(pb::Envelope {
                host_id: "host-a".into(),
                protocol_version: keystone_protocol::PROTOCOL_VERSION.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // T26 T29 T34: sanitized diagnostic output keeps the whole inventory
    // acceptable without weakening the server's display-text rule.
    #[test]
    fn diagnostic_producer_tokens_and_placeholders_pass_inventory_validation() {
        for path in [
            "/user.slice/user@1000.service",
            "/bad\u{202e}path",
            "/bad\npath",
            &"x".repeat(600),
        ] {
            let token = keystone_agent::memory::MemorySource::CgroupV2 {
                cgroup: path.into(),
            }
            .token();
            for name in [None, Some("unprintable name"), Some("café")] {
                let mut report = inventory(&token);
                report.domains.push(pb::DomainObservation {
                    domain_id: "gpu0".into(),
                    kind: "device".into(),
                    device_id: "gpu0".into(),
                    capacity_bytes: 16 << 30,
                    available_bytes: 12 << 30,
                    outside_processes: vec![pb::OutsideProcess {
                        pid: 42,
                        name: name.map(str::to_owned),
                        bytes: 4096,
                        keystone_state_dir: None,
                        other_keystone: true,
                    }],
                    ..Default::default()
                });
                assert!(
                    inventory_shape_valid(&report, "host-a"),
                    "{path:?} {name:?}"
                );
                let view = DomainView::all(&report.domains);
                assert_eq!(
                    (
                        view[1].outside_processes[0].pid,
                        view[1].outside_processes[0].bytes
                    ),
                    (42, 4096)
                );
                report.domains[1].outside_processes[0].name = Some("bad\u{202e}name".into());
                assert!(inventory_shape_valid(&report, "host-a"));
                assert!(DomainView::all(&report.domains)[1]
                    .outside_processes
                    .is_empty());
            }
        }
    }

    // T03 T22 T34 T44: local host-document readers and the authenticated
    // inventory reader share the operator-authored identifier/display rules.
    #[test]
    fn locally_accepted_profile_fields_survive_inventory_validation() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-sglang-golden.json"
        ))
        .unwrap();
        let mut original = fixture["input"]["host"].clone();
        original["state_dir"] = "/home/operator/state".into();
        original["identity_dir"] = "/home/operator/state/identity".into();
        let profile = original["runtime_profiles"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone();
        for name in [
            "valid-profile",
            "legacy.name:/1",
            "invalid name",
            "café",
            "",
        ] {
            for fingerprint in [
                "1.1.0-dev+0f72a8695+loopfix",
                "custom build <one>",
                "café",
                "bad\ntext",
                "bad\u{202e}text",
                "bad\u{200b}text",
                "",
            ] {
                let mut document = original.clone();
                document["runtime_profiles"] = serde_json::json!({});
                document["runtime_profiles"][name] = profile.clone();
                document["runtime_profiles"][name]["build_fingerprint"] = fingerprint.into();
                let mut report = inventory("meminfo");
                report.profiles.push(pb::RuntimeProfileStatus {
                    name: name.into(),
                    build_fingerprint: fingerprint.into(),
                    eligibility: "unknown".into(),
                    ..Default::default()
                });
                let local =
                    keystone_config::remote_roles::HostConfig::parse(&document.to_string()).is_ok();
                assert_eq!(
                    local,
                    inventory_shape_valid(&report, "host-a"),
                    "{name:?} {fingerprint:?}"
                );
            }
        }
    }

    // T21 T22 T34 / ADR 0017: a printable fingerprint is display text, not
    // a profile identifier. Registration must precede installation refusal.
    #[test]
    fn editable_profile_display_fingerprint_does_not_block_registration() {
        let mut report = inventory("meminfo");
        report.profiles.push(pb::RuntimeProfileStatus {
            name: "editable-test".into(),
            build_fingerprint: "sglang 0.5.23".into(),
            eligibility: "unknown".into(),
            installation_state: "unmeasured".into(),
            ..Default::default()
        });
        assert!(inventory_shape_valid(&report, "host-a"));
        for malformed in ["", "sglang\n0.5.23", "sglang\t0.5.23", &"x".repeat(257)] {
            report.profiles[0].build_fingerprint = malformed.into();
            assert!(!inventory_shape_valid(&report, "host-a"), "{malformed:?}");
        }
        report.profiles[0].build_fingerprint = "sglang 0.5.23".into();
        report.profiles[0].name = "invalid profile name".into();
        assert!(!inventory_shape_valid(&report, "host-a"));
    }

    // T26 (SPEC §7.2): valid diagnostic tokens survive; malformed optional
    // evidence is blanked without refusing attach or live re-publication.
    #[test]
    fn the_memory_source_is_kept_for_status_and_bounded() {
        for source in ["", "meminfo", "cgroup_v2:/system.slice/docker-1.scope"] {
            let mut report = inventory(source);
            clear_invalid_memory_sources(&mut report);
            assert_eq!(report.domains[0].memory_source, source);
            assert!(inventory_shape_valid(&report, "host-a"), "{source}");
            let view = serde_json::to_value(&DomainView::all(&report.domains)[0]).unwrap();
            assert_eq!(
                view.get("memory_source").and_then(|s| s.as_str()),
                (!source.is_empty()).then_some(source)
            );
        }
        for source in ["cgroup v2 with spaces", &"x".repeat(MAX_MEMORY_SOURCE + 1)] {
            let mut report = inventory(source);
            assert!(inventory_shape_valid(&report, "host-a"));
            clear_invalid_memory_sources(&mut report);
            assert!(report.domains[0].memory_source.is_empty());
            assert_eq!(report.domains[0].capacity_bytes, 16 << 30);
            assert_eq!(report.domains[0].available_bytes, 8 << 30);
            assert!(DomainView::all(&report.domains)[0].memory_source.is_empty());
        }
    }

    // T26 T07 (SPEC §7.2, install.md "Memory limits"): a host under a systemd
    // user service or a template unit names its cgroup as systemd does, `@`
    // and `\xNN` escapes included, and its inventory is accepted. Found by the
    // CI-shape gate, which runs under `systemd-run --user --scope`.
    #[test]
    fn a_systemd_unit_cgroup_is_a_valid_memory_source() {
        for source in [
            "cgroup_v2:/user.slice/user-1000.slice/user@1000.service/app.slice/run-u42.scope",
            "cgroup_v2:/system.slice/system-keystone.slice/keystone@host-a.service",
            "cgroup_v2:/system.slice/system-systemd\\x2dfsck.slice/systemd-fsck@dev-disk-by\\x2duuid-1234.service",
            "cgroup_v2:/",
            "meminfo:cgroup_v1_unread",
            "meminfo:cgroup_v2_unreadable",
        ] {
            let report = inventory(source);
            assert!(inventory_shape_valid(&report, "host-a"), "{source}");
            let view = serde_json::to_value(&DomainView::all(&report.domains)[0]).unwrap();
            assert_eq!(view["memory_source"], source);
        }
        let longest = format!(
            "cgroup_v2:/user.slice/user@1000.service/{}",
            "a".repeat(MAX_MEMORY_SOURCE - 40)
        );
        assert_eq!(longest.len(), MAX_MEMORY_SOURCE);
        assert!(inventory_shape_valid(&inventory(&longest), "host-a"));
        let report = inventory(&format!("{longest}a"));
        assert!(inventory_shape_valid(&report, "host-a"));
        assert!(DomainView::all(&report.domains)[0].memory_source.is_empty());
    }

    // T26 T07: malformed memory-source text is dropped before status;
    // identifiers retain their independent, narrower alphabet.
    #[test]
    fn an_unsafe_memory_source_is_dropped_before_logs_or_status() {
        for source in [
            "cgroup_v2:/user@1000.service\n",
            "cgroup_v2:/user@1000.service\r",
            "cgroup_v2:/user\t@1000.service",
            "cgroup_v2:/a\0b",
            "cgroup_v2:/a\u{1b}[31mb",
            "cgroup_v2:/a\u{7f}b",
            "cgroup_v2:/user@1000.service (deleted)",
            "cgroup_v2:/a\\b",
            "cgroup_v2:/a\\x2",
            "cgroup_v2:/a\\xzz",
            "cgroup_v2:/a\\",
            "cgroup_v2:/a\"b",
            "cgroup_v2:/a'b",
            "cgroup_v2:/a;b",
            "cgroup_v2:/a%b",
            "cgroup_v2:/caf\u{e9}",
        ] {
            let report = inventory(source);
            assert!(inventory_shape_valid(&report, "host-a"), "{source:?}");
            assert!(DomainView::all(&report.domains)[0].memory_source.is_empty());
        }
        assert!(!bounded_name("user@1000.service"));
    }
}

#[cfg(test)]
mod outside_process_tests {
    use super::*;

    fn domain() -> pb::DomainObservation {
        pb::DomainObservation {
            domain_id: "gpu0".into(),
            kind: "device".into(),
            device_id: "gpu0".into(),
            capacity_bytes: 16 << 30,
            available_bytes: 8 << 30,
            outside_processes: vec![pb::OutsideProcess {
                pid: 42,
                name: None,
                bytes: 4 << 30,
                keystone_state_dir: None,
                other_keystone: false,
            }],
            outside_processes_remainder: Some(pb::OutsideProcessRemainder {
                count: 3,
                bytes: 1 << 30,
            }),
            ..Default::default()
        }
    }

    fn inventory(d: pb::DomainObservation) -> pb::ReportInventory {
        pb::ReportInventory {
            domains: vec![d],
            envelope: Some(pb::Envelope {
                host_id: "host-a".into(),
                protocol_version: keystone_protocol::PROTOCOL_VERSION.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // T16 T26 T34 (ADR 0035 §8 / SPEC §7.2): snapshot fields flatten the
    // diagnostics, retain nullable strings, and disappear for older hosts.
    #[test]
    fn outside_holders_are_flattened_and_absent_when_unreported() {
        let d = domain();
        let view = DomainView::all(std::slice::from_ref(&d)).remove(0);
        let json = serde_json::to_value(view).unwrap();
        assert_eq!(json["outside_processes"][0]["pid"], 42);
        assert_eq!(json["outside_processes"][0]["bytes"], 4_u64 << 30);
        assert!(json["outside_processes"][0]["name"].is_null());
        assert!(json["outside_processes"][0]["keystone_state_dir"].is_null());
        assert_eq!(json["outside_processes_remainder"]["count"], 3);
        assert_eq!(json["outside_processes_remainder"]["bytes"], 1_u64 << 30);
        assert!(json["outside_processes"].is_array());
        assert!(outside_processes_of(&d).is_some());
        let mut older = d;
        older.outside_processes.clear();
        older.outside_processes_remainder = None;
        assert!(inventory_shape_valid(&inventory(older.clone()), "host-a"));
        assert!(outside_processes_of(&older).is_none());
        let json = serde_json::to_value(DomainView::all(&[older]).remove(0)).unwrap();
        assert!(json.get("outside_processes").is_none());
        assert!(json.get("outside_processes_remainder").is_none());
        assert!(outside_processes_valid(&pb::DomainObservation::default()));
    }

    #[test]
    fn older_host_hidden_process_text_is_dropped_without_refusing_publication() {
        for hidden in ['\u{a0}', '\u{200b}', '\u{3000}', '\u{e000}'] {
            for state_dir in [false, true] {
                let mut d = domain();
                let text = format!("legacy{hidden}text");
                if state_dir {
                    d.outside_processes[0].other_keystone = true;
                    d.outside_processes[0].keystone_state_dir = Some(text);
                } else {
                    d.outside_processes[0].name = Some(text);
                }
                assert!(inventory_shape_valid(&inventory(d.clone()), "host-a"));
                let view = DomainView::all(&[d]).remove(0);
                assert!(view.outside_processes.is_empty());
                assert!(view.outside_processes_remainder.is_none());
                assert_eq!(view.capacity_bytes, 16 << 30);
                assert_eq!(view.available_bytes, 8 << 30);
            }
        }
    }

    // T16 T26 (ADR 0035 §8 / SPEC §7.2): row/count/size bounds and safe
    // strings are checked before host data reaches management clients.
    #[test]
    fn outside_holders_are_bounded_without_granting_resident_credit() {
        let mut full = domain();
        full.outside_processes = (1..=16)
            .map(|pid| pb::OutsideProcess {
                pid,
                name: Some("\u{10400}".repeat(64)),
                bytes: 1 << 29,
                keystone_state_dir: Some(format!("/{}", "x".repeat(511))),
                other_keystone: true,
            })
            .collect();
        assert!(inventory_shape_valid(&inventory(full.clone()), "host-a"));
        let view = DomainView::all(std::slice::from_ref(&full)).remove(0);
        assert_eq!(view.outside_processes.len(), 16);
        assert!(
            view.residents.is_empty(),
            "outside holders grant no ownership credit"
        );
        for case in [
            "too_many",
            "zero_pid",
            "zero_bytes",
            "over_capacity",
            "overflow",
            "empty_rows",
            "negative_capacity",
            "long_name",
            "control_name",
            "bidi_name",
            "long_dir",
            "control_dir",
            "not_keystone",
            "zero_count",
            "zero_remainder",
            "large_remainder",
            "system",
        ] {
            let mut bad = full.clone();
            match case {
                "too_many" => bad.outside_processes.push(bad.outside_processes[0].clone()),
                "zero_pid" => bad.outside_processes[0].pid = 0,
                "empty_rows" => bad.outside_processes.clear(),
                "negative_capacity" => bad.capacity_bytes = -1,
                "zero_bytes" => bad.outside_processes[0].bytes = 0,
                "over_capacity" => bad.outside_processes[0].bytes = (16 << 30) + 1,
                "overflow" => bad.outside_processes[0].bytes = u64::MAX,
                "long_name" => bad.outside_processes[0].name = Some("x".repeat(65)),
                "control_name" => bad.outside_processes[0].name = Some("x\u{1b}[2J".into()),
                "bidi_name" => bad.outside_processes[0].name = Some("x\u{202e}".into()),
                "long_dir" => bad.outside_processes[0].keystone_state_dir = Some("x".repeat(513)),
                "control_dir" => bad.outside_processes[0].keystone_state_dir = Some("/x\n".into()),
                "not_keystone" => bad.outside_processes[0].other_keystone = false,
                "zero_count" => bad.outside_processes_remainder.as_mut().unwrap().count = 0,
                "zero_remainder" => bad.outside_processes_remainder.as_mut().unwrap().bytes = 0,
                "large_remainder" => {
                    bad.outside_processes_remainder.as_mut().unwrap().bytes = u64::MAX
                }
                "system" => {
                    bad.kind = "system".into();
                    bad.device_id.clear();
                }
                _ => unreachable!(),
            }
            assert!(
                inventory_shape_valid(&inventory(bad.clone()), "host-a"),
                "{case}"
            );
            assert!(outside_processes_of(&bad).is_none(), "{case}");
            let json = serde_json::to_value(DomainView::all(&[bad]).remove(0)).unwrap();
            assert!(json.get("outside_processes").is_none(), "{case}");
        }
    }
}
