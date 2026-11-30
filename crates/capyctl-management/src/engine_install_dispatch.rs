//! SPEC §7.2 / ADR 0044 §4: builds are independent ledger owners, never evictions.
use crate::host_admin::Failure;
use capyctl_config::effective::DomainMemory;
use capyctl_controller::ownership::SharedCoordinatorState;
use capyctl_domain::resources::MemoryObservation;
use capyctl_store::engine_install::EngineInstallUsage;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

pub type Reply = Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send>>;
pub type Transport = Arc<dyn Fn(Value, EngineInstallUsage) -> Reply + Send + Sync>;

/// Large authenticated results use bounded, content-addressed chunks too. This
/// never repeats the initiating operation when a chunk response is lost.
pub fn verified_transport(raw: Transport) -> Transport {
    Arc::new(move |request, usage| {
        let raw = raw.clone();
        Box::pin(async move {
            let value = raw(request, usage).await?;
            let Some(digest) = value.get("result_digest").and_then(Value::as_str) else {
                return Ok(value);
            };
            let total = value["result_bytes"]
                .as_u64()
                .filter(|n| *n > 0 && *n <= 16 << 20)
                .ok_or_else(|| failure("Installation result exceeds the transfer bound"))?;
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(failure("Invalid installation result digest"));
            }
            let mut bytes = Vec::with_capacity(total as usize);
            while (bytes.len() as u64) < total {
                let offset = bytes.len() as u64;
                let chunk = raw(
                    json!({"action":"read_result","digest":digest,"offset":offset}),
                    EngineInstallUsage::default(),
                )
                .await?;
                let encoded = chunk["hex"]
                    .as_str()
                    .filter(|v| v.len() <= 32 << 10)
                    .ok_or_else(|| failure("Invalid installation result chunk"))?;
                let length = encoded.len() / 2;
                if length == 0
                    || !encoded.len().is_multiple_of(2)
                    || chunk["offset"].as_u64() != Some(offset)
                    || chunk["total"].as_u64() != Some(total)
                    || offset.saturating_add(length as u64) > total
                {
                    return Err(failure("Installation result chunk identity changed"));
                }
                bytes.resize(bytes.len() + length, 0);
                hex::decode_to_slice(encoded, &mut bytes[offset as usize..]).map_err(failure)?;
                if chunk["complete"].as_bool() != Some(bytes.len() as u64 == total) {
                    return Err(failure("Incomplete installation result transfer"));
                }
            }
            use sha2::{Digest, Sha256};
            if hex::encode(Sha256::digest(&bytes)) != digest {
                return Err(failure("Installation result digest mismatch"));
            }
            serde_json::from_slice(&bytes).map_err(failure)
        })
    })
}

fn failure(message: impl ToString) -> Failure {
    Failure {
        code: "engine_install_accounting".into(),
        message: message.to_string(),
    }
}
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Failure> {
    value[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| failure(format!("Missing installation {key}")))
}
fn bytes(value: &Value, key: &str) -> Result<u64, Failure> {
    value[key]
        .as_u64()
        .ok_or_else(|| failure(format!("Missing installation {key}")))
}

async fn admit(
    owner: SharedCoordinatorState,
    host: String,
    plan: Value,
    capacity: Value,
) -> Result<(), Failure> {
    tokio::task::spawn_blocking(move || {
        let owner = owner
            .lock()
            .map_err(|_| failure("Cannot read installation ledger"))?;
        let store = owner.store();
        let policy = store
            .resource_policy(&host)
            .map_err(failure)?
            .ok_or_else(|| {
                failure("Host resource policy is unavailable; installation cannot reserve capacity")
            })?;
        let sampled_at_ms = capacity["sampled_at_ms"]
            .as_i64()
            .ok_or_else(|| failure("Missing capacity sample time"))?;
        let capacity_bytes = i64::try_from(bytes(&capacity, "memory_total")?).map_err(failure)?;
        let available_bytes =
            i64::try_from(bytes(&capacity, "memory_available")?).map_err(failure)?;
        let observations: Vec<_> = policy
            .controls
            .domains
            .iter()
            .filter(|(_, domain)| domain.memory != DomainMemory::Device)
            .map(|(domain, _)| MemoryObservation {
                domain: domain.clone(),
                capacity_bytes,
                available_bytes,
                sampled_at_ms,
                outside_processes: None,
            })
            .collect();
        store
            .record_engine_install_observations(
                &host,
                &observations,
                bytes(&capacity, "disk_available")?,
                capyctl_protocol::now_unix_ms(),
            )
            .map_err(failure)?;
        store
            .reserve_engine_install(
                &host,
                text(&plan, "operation_id")?,
                bytes(&plan["limits"], "memory")?,
                bytes(&plan["limits"], "disk")?,
            )
            .map_err(failure)
    })
    .await
    .map_err(failure)?
}

async fn usage(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    directory: PathBuf,
) -> Result<EngineInstallUsage, Failure> {
    tokio::task::spawn_blocking(move || {
        let owner = owner
            .lock()
            .map_err(|_| failure("Cannot read installation usage"))?;
        let store = owner.store();
        if let Some(publication) = store.host_publication(&host).map_err(failure)? {
            let document: Value =
                serde_json::from_str(&publication.config_json).map_err(failure)?;
            store
                .record_engine_install_profiles(&host, &document)
                .map_err(failure)?;
        }
        store
            .engine_install_usage(&host, &id, &directory)
            .map_err(failure)
    })
    .await
    .map_err(failure)?
}

pub async fn settle(
    owner: SharedCoordinatorState,
    host: String,
    value: Value,
) -> Result<(), Failure> {
    let job = value.get("job").unwrap_or(&value);
    let Some(id) = job["operation_id"].as_str() else {
        return Ok(());
    };
    let removed = job["state"] == "uninstalled";
    let terminal = removed
        || matches!(
            job["state"].as_str(),
            Some("installed" | "failed" | "cancelled")
        );
    let verified = terminal && job["charged"].as_bool() == Some(false);
    let disk = job["disk_bytes"].as_u64().unwrap_or(0);
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let owner = owner
            .lock()
            .map_err(|_| failure("Cannot update installation ledger"))?;
        owner
            .store()
            .settle_engine_install(&host, &id, verified, disk)
            .map_err(failure)?;
        if removed && verified {
            owner
                .store()
                .finish_engine_uninstall(&host, &id, true)
                .map_err(failure)?;
        }
        Ok::<(), Failure>(())
    })
    .await
    .map_err(failure)??;
    Ok(())
}

/// Poll only evidence for an already admitted operation. Never replay start.
fn watch(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    transport: Transport,
    until_removed: bool,
) {
    // A listing or reconnect may request reconciliation repeatedly; keep one
    // inspector per durable owner, not an unbounded collection of pollers.
    type WatchKey = (usize, String, String, bool);
    static WATCHING: LazyLock<Mutex<BTreeSet<WatchKey>>> = LazyLock::new(Default::default);
    let key = (
        Arc::as_ptr(&owner) as usize,
        host.clone(),
        id.clone(),
        until_removed,
    );
    let watching = &*WATCHING;
    if !watching
        .lock()
        .is_ok_and(|mut active| active.insert(key.clone()))
    {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Ok(value) = transport(
                json!({"action":"status","operation_id":id}),
                EngineInstallUsage::default(),
            )
            .await
            {
                if settle(owner.clone(), host.clone(), value.clone())
                    .await
                    .is_err()
                {
                    continue;
                }
                let job = value.get("job").unwrap_or(&value);
                if job["state"] == "uninstalled"
                    || (!until_removed && job["charged"].as_bool() == Some(false))
                {
                    break;
                }
            } else if !until_removed {
                let owner = owner.clone();
                let host = host.clone();
                let id = id.clone();
                let ended = tokio::task::spawn_blocking(move || {
                    owner
                        .lock()
                        .ok()?
                        .store()
                        .engine_install_charges(&host)
                        .ok()
                        .map(|charges| {
                            !charges
                                .iter()
                                .any(|charge| charge.operation_id == id && charge.memory != 0)
                        })
                })
                .await
                .ok()
                .flatten()
                .unwrap_or(false);
                if ended {
                    break;
                }
            }
        }
        if let Ok(mut active) = watching.lock() {
            active.remove(&key);
        }
    });
}

pub async fn resume(
    owner: SharedCoordinatorState,
    host: String,
    transport: Transport,
) -> Result<(), Failure> {
    let read_owner = owner.clone();
    let read_host = host.clone();
    let (charges, removals) = tokio::task::spawn_blocking(move || {
        let owner = read_owner
            .lock()
            .map_err(|_| failure("Cannot read installation ledger"))?;
        Ok::<_, Failure>((
            owner
                .store()
                .engine_install_charges(&read_host)
                .map_err(failure)?,
            owner
                .store()
                .pending_engine_uninstalls(&read_host)
                .map_err(failure)?,
        ))
    })
    .await
    .map_err(failure)??;
    for charge in charges.into_iter().filter(|c| c.memory != 0) {
        watch(
            owner.clone(),
            host.clone(),
            charge.operation_id,
            transport.clone(),
            false,
        );
    }
    for id in removals {
        watch(owner.clone(), host.clone(), id, transport.clone(), true);
    }
    Ok(())
}

pub async fn execute(
    owner: SharedCoordinatorState,
    host: String,
    request: Value,
    transport: Transport,
) -> Result<Value, Failure> {
    let action = text(&request, "action")?.to_owned();
    if action == "start" {
        let digest = text(&request, "digest")?;
        let plan = transport(
            json!({"action":"resolve","digest":digest}),
            EngineInstallUsage::default(),
        )
        .await?;
        let id = text(&plan, "operation_id")?.to_owned();
        if request
            .get("operation_id")
            .is_some_and(|value| value != &id)
        {
            return Err(Failure {
                code: "confirmation_stale".into(),
                message: "Confirmation names a different installation operation".into(),
            });
        }
        // Reconnect inspects first. Its immutable id never means a second build.
        if let Ok(existing) = transport(
            json!({"action":"status","operation_id":id}),
            EngineInstallUsage::default(),
        )
        .await
        {
            settle(owner.clone(), host.clone(), existing.clone()).await?;
            return Ok(existing);
        }
        let capacity =
            transport(json!({"action":"capacity"}), EngineInstallUsage::default()).await?;
        admit(owner.clone(), host.clone(), plan, capacity).await?;
        // An uncertain/lost acknowledgement retains the charge. The watchdog
        // only inspects; it never resends an execution request.
        watch(
            owner.clone(),
            host.clone(),
            id.clone(),
            transport.clone(),
            false,
        );
        let value = match transport(request, EngineInstallUsage::default()).await {
            Ok(value) => value,
            Err(error) => {
                // These are authoritative pre-effect host refusals. A lost
                // reply or any uncertain worker error must retain its owner.
                if matches!(
                    error.code.as_str(),
                    "confirmation_stale" | "confirmation_required"
                ) {
                    let release_owner = owner.clone();
                    let release_host = host.clone();
                    tokio::task::spawn_blocking(move || {
                        let owner = release_owner
                            .lock()
                            .map_err(|_| failure("Cannot update installation ledger"))?;
                        owner
                            .store()
                            .settle_engine_install(&release_host, &id, true, 0)
                            .map_err(failure)
                    })
                    .await
                    .map_err(failure)??;
                }
                return Err(error);
            }
        };
        settle(owner, host, value.clone()).await?;
        return Ok(value);
    }
    if matches!(action.as_str(), "uninstall_preview" | "uninstall") {
        let id = text(&request, "operation_id")?.to_owned();
        let status = transport(
            json!({"action":"status","operation_id":id}),
            EngineInstallUsage::default(),
        )
        .await?;
        let job = status.get("job").unwrap_or(&status);
        if job["state"] == "uninstalled" {
            settle(owner, host, status.clone()).await?;
            return Ok(status);
        }
        let directory = PathBuf::from(text(job, "directory")?);
        let mut usage = usage(owner.clone(), host.clone(), id.clone(), directory.clone()).await?;
        if action == "uninstall" {
            // Revalidate consent before taking the durable fence. Then acquire
            // that fence and recompute usage atomically with binding writers.
            let preview = transport(
                json!({"action":"uninstall_preview","operation_id":id}),
                usage.clone(),
            )
            .await?;
            if preview["digest"] != request["digest"] || request["confirm_name"] != id {
                return Err(Failure {
                    code: "confirmation_stale".into(),
                    message: "Uninstall preview or typed installation identity changed".into(),
                });
            }
            let read_owner = owner.clone();
            let read_host = host.clone();
            let read_id = id.clone();
            usage = tokio::task::spawn_blocking(move || {
                let owner = read_owner
                    .lock()
                    .map_err(|_| failure("Cannot fence installation removal"))?;
                owner
                    .store()
                    .claim_engine_uninstall(&read_host, &read_id, &directory)
                    .map_err(failure)
            })
            .await
            .map_err(failure)??;
            if !usage.registered_profiles.is_empty()
                || !usage.running_processes.is_empty()
                || !usage.retained_bindings.is_empty()
            {
                return Err(Failure {
                    code: "installation_in_use".into(),
                    message: format!(
                    "Installation is used by profiles {:?}, processes {:?}, retained bindings {:?}",
                    usage.registered_profiles,usage.running_processes,usage.retained_bindings),
                });
            }
            watch(
                owner.clone(),
                host.clone(),
                id.clone(),
                transport.clone(),
                true,
            );
        }
        let value = transport(request.clone(), usage).await?;
        if action == "uninstall" {
            tokio::task::spawn_blocking(move || {
                let owner = owner
                    .lock()
                    .map_err(|_| failure("Cannot update installation ledger"))?;
                owner
                    .store()
                    .settle_engine_install(&host, &id, true, 0)
                    .map_err(failure)?;
                owner
                    .store()
                    .finish_engine_uninstall(&host, &id, true)
                    .map_err(failure)
            })
            .await
            .map_err(failure)??;
        }
        return Ok(value);
    }
    let value = transport(request, EngineInstallUsage::default()).await?;
    if action == "list" {
        if let Some(jobs) = value["installations"].as_array() {
            for job in jobs {
                settle(owner.clone(), host.clone(), job.clone()).await?;
            }
        }
        resume(owner, host, transport).await?;
    } else if matches!(action.as_str(), "status" | "cancel") {
        settle(owner, host, value.clone()).await?;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // T56 / ADR 0044 §4: a large result crosses bounded verified frames,
    // without repeating the operation that produced it.
    #[tokio::test]
    async fn large_results_are_verified_without_replaying_the_operation() {
        let expected = json!({"plan":"x".repeat(80*1024)});
        let bytes = Arc::new(serde_json::to_vec(&expected).unwrap());
        let digest = hex::encode(Sha256::digest(bytes.as_slice()));
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        let raw: Transport = Arc::new(move |request, _| {
            let bytes = bytes.clone();
            let digest = digest.clone();
            let count = count.clone();
            Box::pin(async move {
                if request["action"] != "read_result" {
                    count.fetch_add(1, Ordering::SeqCst);
                    return Ok(json!({"result_digest":digest,"result_bytes":bytes.len()}));
                }
                assert_eq!(request["digest"], digest);
                let offset = request["offset"].as_u64().unwrap() as usize;
                let end = (offset + (16 << 10)).min(bytes.len());
                Ok(
                    json!({"offset":offset,"total":bytes.len(),"complete":end==bytes.len(),"hex":hex::encode(&bytes[offset..end])}),
                )
            })
        });
        let actual =
            verified_transport(raw)(json!({"action":"start"}), EngineInstallUsage::default())
                .await
                .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    // T56: corrupt result data is a refusal, not a reason to restart a build.
    #[tokio::test]
    async fn corrupt_or_lost_chunks_do_not_retry_start() {
        for lost in [false, true] {
            let starts = Arc::new(AtomicUsize::new(0));
            let count = starts.clone();
            let raw: Transport = Arc::new(move |request, _| {
                let count = count.clone();
                Box::pin(async move {
                    if request["action"] != "read_result" {
                        count.fetch_add(1, Ordering::SeqCst);
                        return Ok(json!({"result_digest":"0".repeat(64),"result_bytes":2}));
                    }
                    if lost {
                        return Err(Failure {
                            code: "outcome_unknown".into(),
                            message: "Disconnected".into(),
                        });
                    }
                    Ok(json!({"offset":0,"total":2,"complete":true,"hex":"7b7d"}))
                })
            });
            assert!(verified_transport(raw)(
                json!({"action":"start"}),
                EngineInstallUsage::default()
            )
            .await
            .is_err());
            assert_eq!(starts.load(Ordering::SeqCst), 1);
        }
    }
}
