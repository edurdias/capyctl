//! ADR 0044 §§4–5 / T58: installer owners share admission, not deployment identity.
mod usage;
use crate::resource_ledger::{encode, read_snapshot, ResourceStoreError};
use crate::resource_policy::{read_selected_policy, ResourcePolicyError};
use keystone_config::effective::DomainMemory;
use keystone_domain::resources::{Allocation, MemoryObservation, PhaseFootprint, ResourcePhase};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path};

#[derive(Debug, thiserror::Error)]
pub enum EngineInstallStoreError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Ledger(#[from] ResourceStoreError),
    #[error(transparent)]
    Policy(#[from] ResourcePolicyError),
    #[error("invalid installer accounting input")]
    Invalid,
    #[error("installer accounting precondition conflict")]
    Conflict,
    #[error("fresh host resource observations required")]
    ObservationUnavailable,
    #[error(
        "insufficient installer memory: requested {requested} bytes, available {available} bytes"
    )]
    InsufficientMemory { requested: i64, available: i64 },
    #[error(
        "insufficient installer disk: requested {requested} bytes, available {available} bytes"
    )]
    InsufficientDisk { requested: i64, available: i64 },
    #[error("another installation is running or awaiting reconciliation on this host")]
    Busy,
    #[error("a deployment is initializing on this host")]
    Initializing,
}
type Result<T, E = EngineInstallStoreError> = std::result::Result<T, E>;
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineInstallUsage {
    pub registered_profiles: Vec<String>,
    pub running_processes: Vec<String>,
    pub retained_bindings: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInstallCharge {
    pub operation_id: String,
    pub memory: u64,
    pub disk: u64,
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn identity(host: &str, operation: &str) -> Result<String> {
    if !valid_id(host) || !valid_id(operation) {
        return Err(EngineInstallStoreError::Invalid);
    }
    Ok(format!("engine-install:{host}:{operation}"))
}
fn now_ms() -> Result<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .ok_or(EngineInstallStoreError::Invalid)
}
fn fresh(sample: i64, now: i64, ttl: i64) -> bool {
    sample >= 0 && sample <= now && now - sample <= ttl
}
fn advance(tx: &Transaction<'_>) -> Result<()> {
    let epoch: i64 = tx.query_row(
        "SELECT epoch FROM resource_ledger_meta WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let next = epoch
        .checked_add(1)
        .ok_or(EngineInstallStoreError::Invalid)?;
    tx.execute(
        "UPDATE resource_ledger_meta SET epoch=?1 WHERE singleton=1",
        [next],
    )?;
    Ok(())
}
fn matches_profile(profile: &Value, install_id: &str, directory: &Path) -> bool {
    // ADR 0044 §5: retained path references block even manual registration.
    profile
        .get("install_receipt")
        .is_some_and(|receipt| receipt["operation_id"].as_str() == Some(install_id))
        || profile["executable"]
            .as_str()
            .is_some_and(|p| Path::new(p).starts_with(directory))
}
fn normalized(directory: &Path) -> bool {
    directory.is_absolute()
        && directory
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

impl crate::Store {
    /// Samples are trusted host measurements, never client-supplied recipe data.
    /// Reservation independently checks their age and selected policy transactionally.
    pub fn record_engine_install_observations(
        &self,
        host_id: &str,
        observations: &[MemoryObservation],
        disk_available: u64,
        now_ms: i64,
    ) -> Result<()> {
        if !valid_id(host_id) || now_ms < 0 || observations.is_empty() || observations.len() > 128 {
            return Err(EngineInstallStoreError::Invalid);
        }
        let disk = i64::try_from(disk_available).map_err(|_| EngineInstallStoreError::Invalid)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut seen = std::collections::BTreeSet::new();
        tx.execute(
            "DELETE FROM engine_install_observations WHERE host_id=?1",
            [host_id],
        )?;
        for o in observations {
            if o.domain.is_empty()
                || !seen.insert(&o.domain)
                || o.capacity_bytes <= 0
                || o.available_bytes < 0
                || o.available_bytes > o.capacity_bytes
                || o.sampled_at_ms < 0
                || o.sampled_at_ms > now_ms
            {
                return Err(EngineInstallStoreError::Invalid);
            }
            tx.execute(
                "INSERT INTO engine_install_observations VALUES(?1,?2,?3,?4,?5)",
                params![
                    host_id,
                    o.domain,
                    o.capacity_bytes,
                    o.available_bytes,
                    o.sampled_at_ms
                ],
            )?;
        }
        tx.execute("INSERT INTO engine_install_disk_observations VALUES(?1,?2,?3) ON CONFLICT(host_id) DO UPDATE SET available=excluded.available,sampled_at_ms=excluded.sampled_at_ms", params![host_id,disk,now_ms])?;
        tx.commit()?;
        Ok(())
    }

    /// ADR 0044 §4: atomic admission beside *all* real deployment commitments.
    /// No resident credit is guessed: this can conservatively refuse a busy host.
    /// Returns true only to the caller that created the reservation.
    pub fn reserve_engine_install(
        &self,
        host_id: &str,
        operation_id: &str,
        memory: u64,
        disk: u64,
    ) -> Result<bool> {
        let owner = identity(host_id, operation_id)?;
        let memory = i64::try_from(memory)
            .ok()
            .filter(|n| *n > 0)
            .ok_or(EngineInstallStoreError::Invalid)?;
        let disk = i64::try_from(disk)
            .ok()
            .filter(|n| *n > 0)
            .ok_or(EngineInstallStoreError::Invalid)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let prior: Option<(i64,i64,bool)> = tx.query_row("SELECT memory,disk,verified_end FROM engine_install_charges WHERE host_id=?1 AND operation_id=?2", params![host_id,operation_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some((m, d, ended)) = prior {
            if m != memory || d != disk || ended {
                return Err(EngineInstallStoreError::Conflict);
            }
            return Ok(false);
        }
        // ADR 0044 §4 / T58: do not admit a second compiler workload beside
        // an accepted, active or unresolved Initialize/restore on this memory pool.
        let initializing: bool = tx.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM lifecycle_runs r JOIN operations o ON o.id=r.operation_id
               LEFT JOIN deployment_instances i ON i.deployment_id=r.deployment_id AND i.instance_index=r.instance_index
               LEFT JOIN effective_revisions e ON e.deployment_id=r.deployment_id AND e.revision=r.revision
               LEFT JOIN host_effective_revisions h ON h.deployment_id=r.deployment_id AND h.revision=r.revision AND h.host_id=?1
               WHERE r.state IN ('queued','running','uncertain') AND o.kind IN ('initialize','restore')
                 AND (i.host_id=?1 OR h.host_id=?1
                   OR (i.host_id IS NULL AND json_extract(e.effective_json,'$.host.name')=?1)
                   OR EXISTS(SELECT 1 FROM group_members g WHERE g.deployment_id=r.deployment_id
                     AND g.instance_index=r.instance_index AND g.host_id=?1
                     AND g.state IN ('dispatching','launched','uncertain'))))",
            [host_id], |r| r.get(0),
        )?;
        if initializing {
            return Err(EngineInstallStoreError::Initializing);
        }
        // ADR 0044 §4: host builds serialize; never stack a fresh preview's
        // reservation over a running or uncertain earlier operation.
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_install_charges WHERE host_id=?1 AND verified_end=0)",
            [host_id], |r| r.get(0),
        )?;
        if busy {
            return Err(EngineInstallStoreError::Busy);
        }
        let policy = read_selected_policy(&tx, host_id)?
            .ok_or(EngineInstallStoreError::ObservationUnavailable)?;
        let mut ram = policy
            .controls
            .domains
            .iter()
            .filter(|(_, p)| p.memory != DomainMemory::Device);
        let (domain, limits) = ram
            .next()
            .ok_or(EngineInstallStoreError::ObservationUnavailable)?;
        if ram.next().is_some() {
            return Err(EngineInstallStoreError::ObservationUnavailable);
        }
        let now = now_ms()?;
        let sample: Option<(i64,i64,i64)> = tx.query_row("SELECT capacity,available,sampled_at_ms FROM engine_install_observations WHERE host_id=?1 AND domain=?2", params![host_id,domain], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let Some((capacity, available, sampled)) = sample else {
            return Err(EngineInstallStoreError::ObservationUnavailable);
        };
        if !fresh(sampled, now, policy.controls.observation_ttl_ms) {
            return Err(EngineInstallStoreError::ObservationUnavailable);
        }
        let ledger = read_snapshot(&tx)?;
        let mut committed = 0i128;
        for footprint in ledger.owners.values() {
            for a in &footprint.allocations {
                if &a.domain == domain {
                    committed += i128::from(a.bytes);
                }
                // Unknown namespaces are not silently ignored by host admission.
                else if crate::resource_ledger::registered_host(&tx, "domain", &a.domain)?
                    .is_none()
                    && !policy.controls.domains.contains_key(&a.domain)
                {
                    return Err(EngineInstallStoreError::ObservationUnavailable);
                }
            }
        }
        let managed = i128::from(limits.managed_limit);
        let reserve = i128::from(limits.free_reserve);
        let headroom = if managed + reserve > i128::from(capacity) {
            0 // The selected policy cannot fit on the observed host.
        } else {
            (managed.min(i128::from(available) - reserve) - committed).max(0)
        };
        if i128::from(memory) > headroom {
            return Err(EngineInstallStoreError::InsufficientMemory {
                requested: memory,
                available: i64::try_from(headroom).map_err(|_| EngineInstallStoreError::Invalid)?,
            });
        }
        let disk_sample: Option<(i64,i64)> = tx.query_row("SELECT available,sampled_at_ms FROM engine_install_disk_observations WHERE host_id=?1", [host_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        let Some((available_disk, sampled_disk)) = disk_sample else {
            return Err(EngineInstallStoreError::ObservationUnavailable);
        };
        if !fresh(sampled_disk, now, policy.controls.observation_ttl_ms) {
            return Err(EngineInstallStoreError::ObservationUnavailable);
        }
        // Conservatively include retained bytes too; never spend an uncertain charge.
        let held: i64 = tx.query_row(
            "SELECT COALESCE(SUM(retained_disk),0) FROM engine_install_charges WHERE host_id=?1",
            [host_id],
            |r| r.get(0),
        )?;
        let headroom = (available_disk - held).max(0);
        if disk > headroom {
            return Err(EngineInstallStoreError::InsufficientDisk {
                requested: disk,
                available: headroom,
            });
        }
        let footprint = PhaseFootprint {
            phase: ResourcePhase::Cold,
            allocations: vec![Allocation {
                domain: domain.clone(),
                bytes: memory,
                host_kv_bytes: 0,
            }],
            devices: Vec::new(),
        };
        tx.execute("INSERT INTO engine_install_charges(host_id,operation_id,memory,disk,retained_disk) VALUES(?1,?2,?3,?4,?4)", params![host_id,operation_id,memory,disk])?;
        tx.execute("INSERT INTO resource_owners(owner_id,footprint_json,install_host_id,install_operation_id) VALUES(?1,?2,?3,?4)", params![owner,encode(&footprint)?,host_id,operation_id])?;
        advance(&tx)?;
        tx.commit()?;
        Ok(true)
    }

    /// Withdraw a fresh reservation only after the host refused the sole start
    /// before creating a job. Unlike a verified end, this does not consume consent.
    pub fn withdraw_refused_engine_install(&self, host_id: &str, operation_id: &str) -> Result<()> {
        let owner = identity(host_id, operation_id)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // A concurrent explicit cancel/status can already have closed admission.
        if self.engine_install_verified_end(host_id, operation_id)? {
            return Ok(());
        }
        if tx.execute("DELETE FROM resource_owners WHERE owner_id=?1", [&owner])? != 1
            || tx.execute(
                "DELETE FROM engine_install_charges WHERE host_id=?1 AND operation_id=?2 AND verified_end=0 AND retained_disk=disk",
                params![host_id, operation_id],
            )? != 1
        {
            return Err(EngineInstallStoreError::Conflict);
        }
        advance(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// `verified_end` attests owned-worker exit; retained_disk attests bytes still
    /// present. Zero is permitted only after actual deletion, not profile removal.
    pub fn settle_engine_install(
        &self,
        host_id: &str,
        operation_id: &str,
        verified_end: bool,
        retained_disk: u64,
    ) -> Result<()> {
        let owner = identity(host_id, operation_id)?;
        let retained =
            i64::try_from(retained_disk).map_err(|_| EngineInstallStoreError::Invalid)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let prior: Option<(bool,i64)> = tx.query_row("SELECT verified_end,retained_disk FROM engine_install_charges WHERE host_id=?1 AND operation_id=?2", params![host_id,operation_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        let Some((ended, held)) = prior else {
            // Pre-S4 completed receipts have no store reservation to release.
            let owner_present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM resource_owners WHERE owner_id=?1)",
                [&owner],
                |r| r.get(0),
            )?;
            return if owner_present {
                Err(EngineInstallStoreError::Conflict)
            } else {
                Ok(())
            };
        };
        // SPEC §7.3 / ADR 0044 §4: uncertainty may increase, never release.
        let next = if verified_end {
            retained
        } else {
            held.max(retained)
        };
        if verified_end && !ended {
            tx.execute("DELETE FROM resource_owners WHERE owner_id=?1", [&owner])?;
            advance(&tx)?;
        }
        tx.execute("UPDATE engine_install_charges SET verified_end=?3,retained_disk=?4 WHERE host_id=?1 AND operation_id=?2", params![host_id,operation_id,ended || verified_end,next])?;
        tx.commit()?;
        Ok(())
    }

    pub fn engine_install_charges(&self, host_id: &str) -> Result<Vec<EngineInstallCharge>> {
        if !valid_id(host_id) {
            return Err(EngineInstallStoreError::Invalid);
        }
        Ok(self.conn.prepare("SELECT operation_id,CASE WHEN verified_end=1 THEN 0 ELSE memory END,retained_disk FROM engine_install_charges WHERE host_id=?1 AND (verified_end=0 OR retained_disk>0) ORDER BY operation_id")?
            .query_map([host_id], |r| Ok(EngineInstallCharge { operation_id:r.get(0)?,memory:r.get(1)?,disk:r.get(2)? }))?
            .collect::<std::result::Result<_,_>>()?)
    }

    /// The adapter supplies the current authoritative host document, never a client
    /// request. Embedded publications otherwise retain profile names only.
    pub fn record_engine_install_profiles(&self, host_id: &str, document: &Value) -> Result<()> {
        if !valid_id(host_id) {
            return Err(EngineInstallStoreError::Invalid);
        }
        let profiles = document
            .get("runtime_profiles")
            .or_else(|| document.get("host").and_then(|h| h.get("runtime_profiles")))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        if !profiles.is_object() {
            return Err(EngineInstallStoreError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if !document_available(&tx, host_id, &profiles)? {
            return Err(EngineInstallStoreError::Conflict);
        }
        tx.execute("INSERT INTO engine_install_profiles VALUES(?1,?2) ON CONFLICT(host_id) DO UPDATE SET profiles_json=excluded.profiles_json", params![host_id,serde_json::to_string(&profiles)?])?;
        tx.commit()?;
        Ok(())
    }

    /// ADR 0044 §5: consult publications, frozen revisions and retained ownership,
    /// not filesystem-wide discovery or a caller's assertion that nothing uses it.
    pub fn engine_install_usage(
        &self,
        host_id: &str,
        install_id: &str,
        directory: &Path,
    ) -> Result<EngineInstallUsage> {
        identity(host_id, install_id)?;
        if !normalized(directory) {
            return Err(EngineInstallStoreError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let usage = usage::read(&tx, host_id, install_id, directory)?;
        tx.commit()?;
        Ok(usage)
    }

    /// Claim and usage check serialize with new bindings/publications. Retain the
    /// claim across disconnects; only receipt-owned deletion may finish it.
    pub fn claim_engine_uninstall(
        &self,
        host_id: &str,
        install_id: &str,
        directory: &Path,
        digest: &str,
    ) -> Result<EngineInstallUsage> {
        identity(host_id, install_id)?;
        if !normalized(directory) || digest.is_empty() || digest.len() > 128 {
            return Err(EngineInstallStoreError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let previous: Option<(String,String)> = tx.query_row("SELECT directory,digest FROM engine_install_uninstall_claims WHERE host_id=?1 AND operation_id=?2",
            params![host_id,install_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if previous.as_ref().is_some_and(|(p, d)| {
            Path::new(p) != directory
                || (d != digest
                    && !keystone_config::engine_install::normalize_confirmation_digest(d)
                        .zip(keystone_config::engine_install::normalize_confirmation_digest(digest))
                        .is_some_and(|(stored, supplied)| stored == supplied))
        }) {
            return Err(EngineInstallStoreError::Conflict);
        }
        let usage = usage::read(&tx, host_id, install_id, directory)?;
        if usage.registered_profiles.is_empty()
            && usage.running_processes.is_empty()
            && usage.retained_bindings.is_empty()
        {
            tx.execute("INSERT INTO engine_install_uninstall_claims(host_id,operation_id,directory,digest) VALUES(?1,?2,?3,?4) ON CONFLICT(host_id,operation_id) DO NOTHING",
                params![host_id,install_id,directory.to_str().ok_or(EngineInstallStoreError::Invalid)?,digest])?;
        }
        tx.commit()?;
        Ok(usage)
    }

    /// An unknown outcome never drops its fence. A completed removal remains
    /// fenced too, because frozen stopped revisions can still name these bytes.
    pub fn finish_engine_uninstall(
        &self,
        host_id: &str,
        install_id: &str,
        verified_absent: bool,
    ) -> Result<()> {
        identity(host_id, install_id)?;
        if verified_absent {
            self.conn.execute("UPDATE engine_install_uninstall_claims SET removed=1 WHERE host_id=?1 AND operation_id=?2", params![host_id,install_id])?;
        }
        Ok(())
    }

    /// ADR 0044 §5: only host revocation of this exact consent releases the
    /// pending fence. Removed installations and newer claims stay fenced.
    pub fn release_engine_uninstall(
        &self,
        host_id: &str,
        install_id: &str,
        digest: &str,
    ) -> Result<()> {
        identity(host_id, install_id)?;
        self.conn.execute(
            "DELETE FROM engine_install_uninstall_claims WHERE host_id=?1 AND operation_id=?2 AND digest=?3 AND removed=0",
            params![host_id, install_id, digest],
        )?;
        Ok(())
    }

    pub fn pending_engine_uninstall_digest(
        &self,
        host_id: &str,
        install_id: &str,
    ) -> Result<Option<String>> {
        identity(host_id, install_id)?;
        Ok(self.conn.query_row(
            "SELECT digest FROM engine_install_uninstall_claims WHERE host_id=?1 AND operation_id=?2 AND removed=0",
            params![host_id,install_id], |r| r.get(0),
        ).optional()?)
    }

    /// Distinguish an installation publication fence from invalid configuration.
    pub fn engine_install_document_fenced(&self, host_id: &str, document: &Value) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let fenced = !document_available(&tx, host_id, document)?;
        tx.commit()?;
        Ok(fenced)
    }

    pub fn engine_install_verified_end(&self, host_id: &str, operation_id: &str) -> Result<bool> {
        identity(host_id, operation_id)?;
        Ok(self.conn.query_row(
            "SELECT verified_end FROM engine_install_charges WHERE host_id=?1 AND operation_id=?2",
            params![host_id, operation_id], |r| r.get(0),
        ).optional()?.unwrap_or(false))
    }

    pub fn pending_engine_uninstalls(&self, host_id: &str) -> Result<Vec<String>> {
        if !valid_id(host_id) {
            return Err(EngineInstallStoreError::Invalid);
        }
        Ok(self.conn.prepare("SELECT operation_id FROM engine_install_uninstall_claims WHERE host_id=?1 AND removed=0 ORDER BY operation_id")?
            .query_map([host_id], |r| r.get(0))?.collect::<std::result::Result<_,_>>()?)
    }
}
/// All publication/binding writers call this inside their committing transaction.
pub(crate) fn document_available(
    tx: &Transaction<'_>,
    host_id: &str,
    document: &Value,
) -> Result<bool> {
    let directories: Vec<String> = tx
        .prepare("SELECT directory FROM engine_install_uninstall_claims WHERE host_id=?1")?
        .query_map([host_id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(!directories
        .iter()
        .any(|directory| value_uses_directory(document, Path::new(directory))))
}

pub(crate) fn binding_available(
    tx: &Transaction<'_>,
    host_id: &str,
    deployment: &str,
    revision: i64,
) -> Result<bool> {
    let claimed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM engine_install_uninstall_claims WHERE host_id=?1)",
        [host_id],
        |r| r.get(0),
    )?;
    if !claimed {
        return Ok(true);
    }
    let documents: Vec<String> = tx.prepare(
        "SELECT effective_json FROM host_effective_revisions WHERE deployment_id=?1 AND revision=?2 AND host_id=?3 AND outcome='resolved'
         UNION ALL SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=?2
         UNION ALL SELECT effective_json FROM host_device_effective_revisions WHERE deployment_id=?1 AND revision=?2 AND host_id=?3")?
        .query_map(params![deployment,revision,host_id], |r| r.get(0))?.collect::<std::result::Result<_,_>>()?;
    if documents.is_empty() {
        return Ok(false);
    }
    for body in documents {
        if !document_available(tx, host_id, &serde_json::from_str::<Value>(&body)?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn value_uses_directory(value: &Value, directory: &Path) -> bool {
    match value {
        Value::String(s) => Path::new(s).is_absolute() && Path::new(s).starts_with(directory),
        Value::Array(a) => a.iter().any(|v| value_uses_directory(v, directory)),
        Value::Object(m) => m.values().any(|v| value_uses_directory(v, directory)),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
