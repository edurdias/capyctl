//! SPEC §7.2 / ADR 0044 §4: builds are independent ledger owners, never evictions.
use crate::host_admin::Failure;
use keystone_config::effective::DomainMemory;
use keystone_controller::ownership::{OwnedCoordinatorState, SharedCoordinatorState};
use keystone_domain::resources::MemoryObservation;
use keystone_store::engine_install::{EngineInstallStoreError, EngineInstallUsage};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, MutexGuard, TryLockError, Weak},
    time::Duration,
};

pub type Reply = Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send>>;
pub type Transport = Arc<dyn Fn(Value, EngineInstallUsage) -> Reply + Send + Sync>;

const RECOVERY_WAITING: u8 = 0;
const RECOVERY_RUNNING: u8 = 1;
const RECOVERY_READY: u8 = 2;
const INITIAL_RECONCILE_BOUND: Duration = Duration::from_millis(250);

/// A role admits installer mutations only after its initial recovery pass.
#[derive(Default)]
pub struct RecoveryGate(std::sync::atomic::AtomicU8);

impl RecoveryGate {
    pub fn begin(&self) -> bool {
        self.0
            .compare_exchange(
                RECOVERY_WAITING,
                RECOVERY_RUNNING,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn complete(&self) {
        self.0
            .store(RECOVERY_READY, std::sync::atomic::Ordering::Release);
    }

    /// Keep the initial scan supervised and gated across transient read errors.
    pub async fn recover<F, Fut>(&self, inspections: &InspectionSpawner, mut scan: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), Failure>>,
    {
        let mut cancel = inspections.cancel.clone();
        let mut delay = Duration::from_millis(250);
        loop {
            if *cancel.borrow() {
                return;
            }
            match scan().await {
                Ok(()) => {
                    if !*cancel.borrow() {
                        self.complete();
                    }
                    return;
                }
                Err(error) => {
                    if *cancel.borrow() {
                        return;
                    }
                    keystone_domain::role_log::notice(
                        keystone_domain::role_log::Level::Warning,
                        &format!(
                            "Installation recovery could not read saved state ({}); retrying in {} ms",
                            error.code,
                            delay.as_millis()
                        ),
                    );
                }
            }
            tokio::select! {
                _ = cancel.changed() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }

    pub fn admit(&self, request: &Value, inspections: &InspectionSpawner) -> Result<(), Failure> {
        let phase = self.0.load(std::sync::atomic::Ordering::Acquire);
        let active = !*inspections.cancel.borrow() && inspections.tasks.strong_count() != 0;
        if active
            && (phase == RECOVERY_READY
                || (phase == RECOVERY_RUNNING
                    && read_only(request["action"].as_str().unwrap_or(""))))
        {
            Ok(())
        } else {
            Err(Failure {
                code: "installation_busy".into(),
                message: if active && phase == RECOVERY_RUNNING {
                    "Installation recovery is running; saved-state failures are retried automatically. Inspect status and try again shortly."
                } else {
                    "Installation changes are unavailable while this role starts or stops."
                }
                .into(),
            })
        }
    }
}

fn read_only(action: &str) -> bool {
    matches!(
        action,
        "status" | "list" | "capacity" | "resolve" | "read_result"
    )
}

fn recovering() -> Failure {
    Failure {
        code: "installation_busy".into(),
        message: "This installation's pending removal is still being reconciled; inspect its status before retrying".into(),
    }
}

async fn pending_removal(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    inspections: &InspectionSpawner,
) -> Result<Option<String>, Failure> {
    inspections
        .blocking(owner, move |owner| {
            owner
                .store()
                .pending_engine_uninstall_digest(&host, &id)
                .map_err(failure)
        })
        .await?
}

async fn removal_reconciled(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    inspections: &InspectionSpawner,
) -> Result<(), Failure> {
    if pending_removal(owner, host, id, inspections)
        .await?
        .is_some()
    {
        Err(recovering())
    } else {
        Ok(())
    }
}
type HostAdmissions = Arc<Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>>;

/// SPEC §4.3 / ADR 0044 §4: role-owned inspection tasks, not installation
/// workers. Shutdown retains durable charges and only stops their inspectors.
pub struct InspectionTasks {
    tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
    cancel: tokio::sync::watch::Sender<bool>,
    admissions: HostAdmissions,
}

impl Default for InspectionTasks {
    fn default() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(tokio::task::JoinSet::new())),
            cancel: tokio::sync::watch::channel(false).0,
            admissions: Default::default(),
        }
    }
}

impl InspectionTasks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawner(&self) -> InspectionSpawner {
        InspectionSpawner {
            tasks: Arc::downgrade(&self.tasks),
            cancel: self.cancel.subscribe(),
            admissions: self.admissions.clone(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    /// Stop inspections within the role's supervision bound, then abort and
    /// join them. Lock waiters stop on cancellation; transactions that already
    /// hold the coordinator lock finish before their owned-state clones drop.
    pub async fn join(self, bound: Duration) -> usize {
        self.cancel();
        let mut tasks = std::mem::take(
            &mut *self
                .tasks
                .lock()
                .expect("installation inspection task lock"),
        );
        if tokio::time::timeout(bound, async { while tasks.join_next().await.is_some() {} })
            .await
            .is_ok()
        {
            return 0;
        }
        let aborted = tasks.len();
        tasks.shutdown().await;
        aborted
    }
}

/// A non-owning registration handle; dropping the role's task set aborts its
/// inspectors even when an admin/router clone remains elsewhere.
#[derive(Clone)]
pub struct InspectionSpawner {
    tasks: Weak<Mutex<tokio::task::JoinSet<()>>>,
    cancel: tokio::sync::watch::Receiver<bool>,
    admissions: HostAdmissions,
}

impl InspectionSpawner {
    // A same-host retry or recovery must not inspect (and durably abandon) a
    // preview between reserving it and receiving the host's admission decision.
    async fn host_admission(&self, host: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let gate = {
            let mut gates = self
                .admissions
                .lock()
                .expect("installation admission gates");
            if let Some(gate) = gates.get(host).and_then(Weak::upgrade) {
                gate
            } else {
                gates.retain(|_, gate| gate.strong_count() != 0);
                let gate = Arc::new(tokio::sync::Mutex::new(()));
                gates.insert(host.to_owned(), Arc::downgrade(&gate));
                gate
            }
        };
        gate.lock_owned().await
    }

    fn register(&self, spawn: impl FnOnce(&mut tokio::task::JoinSet<()>)) {
        let Some(tasks) = self.tasks.upgrade() else {
            return;
        };
        let mut tasks = tasks.lock().expect("installation inspection task lock");
        if *self.cancel.borrow() {
            return;
        }
        while tasks.try_join_next().is_some() {}
        spawn(&mut tasks);
    }

    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.register(move |tasks| {
            tasks.spawn(task);
        });
    }

    pub async fn blocking<T: Send + 'static>(
        &self,
        owner: SharedCoordinatorState,
        task: impl FnOnce(&OwnedCoordinatorState) -> T + Send + 'static,
    ) -> Result<T, Failure> {
        let (send, receive) = tokio::sync::oneshot::channel();
        let cancel = self.cancel.clone();
        self.register(move |tasks| {
            tasks.spawn_blocking(move || {
                let result = lock_coordinator(&owner, &cancel).map(|owner| task(&owner));
                let _ = send.send(result);
            });
        });
        receive.await.map_err(failure)?
    }
}

/// Waiting for ownership is not a transaction. Cancellation may abandon that
/// wait, but never ledger work after this guard has been returned.
fn lock_coordinator<'a>(
    owner: &'a SharedCoordinatorState,
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> Result<MutexGuard<'a, OwnedCoordinatorState>, Failure> {
    loop {
        if *cancel.borrow() {
            return Err(failure("Installation inspection is stopping"));
        }
        match owner.try_lock() {
            Ok(guard) => {
                // Shutdown may have arrived while ownership was being acquired.
                if *cancel.borrow() {
                    return Err(failure("Installation inspection is stopping"));
                }
                return Ok(guard);
            }
            Err(TryLockError::Poisoned(_)) => {
                return Err(failure("Cannot access installation ledger"));
            }
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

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
    inspections: &InspectionSpawner,
) -> Result<bool, Failure> {
    // ADR 0044 §4: age is measured on receipt, independently of host clocks.
    let sampled_at_ms = keystone_protocol::now_unix_ms();
    inspections.blocking(owner, move |owner| {
        let store = owner.store();
        let policy = store
            .resource_policy(&host)
            .map_err(failure)?
            .ok_or_else(|| {
                failure("Host resource policy is unavailable; installation cannot reserve capacity")
            })?;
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
                keystone_protocol::now_unix_ms(),
            )
            .map_err(failure)?;
        store
            .reserve_engine_install(
                &host,
                text(&plan, "operation_id")?,
                bytes(&plan["limits"], "memory")?,
                bytes(&plan["limits"], "disk")?,
            )
            .map_err(|error| match error {
                EngineInstallStoreError::Initializing => Failure {
                    code: "installation_busy".into(),
                    message: "A deployment is initializing on this host; wait for it to finish before installing an engine".into(),
                },
                EngineInstallStoreError::Busy => Failure {
                    code: "installation_busy".into(),
                    message: error.to_string(),
                },
                EngineInstallStoreError::InsufficientMemory { .. } => Failure {
                    code: "insufficient_memory_headroom".into(),
                    message: error.to_string(),
                },
                EngineInstallStoreError::InsufficientDisk { .. } => Failure {
                    code: "insufficient_disk_headroom".into(),
                    message: error.to_string(),
                },
                error => failure(error),
            })
    })
    .await?
}

async fn usage(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    directory: PathBuf,
    inspections: &InspectionSpawner,
) -> Result<EngineInstallUsage, Failure> {
    inspections
        .blocking(owner, move |owner| {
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
        .await?
}

pub async fn settle(
    owner: SharedCoordinatorState,
    host: String,
    value: Value,
    inspections: &InspectionSpawner,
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
    inspections
        .blocking(owner, move |owner| {
            // A delayed terminal build report predates a pending removal. It
            // is not evidence that the remaining installation bytes are gone.
            let verified = verified
                && (removed
                    || owner
                        .store()
                        .pending_engine_uninstall_digest(&host, &id)
                        .map_err(failure)?
                        .is_none());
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
        .await??;
    Ok(())
}

/// ADR 0044 §5: revoke the exact durable consent before releasing its fence.
/// Ordinary status cannot prove a queued removal will not execute later.
async fn reconcile_removal(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    transport: Transport,
    inspections: &InspectionSpawner,
) -> Result<bool, Failure> {
    let read_owner = owner.clone();
    let read_host = host.clone();
    let read_id = id.clone();
    let digest = inspections
        .blocking(read_owner, move |owner| {
            owner
                .store()
                .pending_engine_uninstall_digest(&read_host, &read_id)
                .map_err(failure)
        })
        .await??;
    let Some(digest) = digest else {
        return Ok(true);
    };
    let value = transport(
        json!({"action":"reconcile_uninstall","operation_id":id,"digest":digest}),
        EngineInstallUsage::default(),
    )
    .await?;
    if value.get("job").unwrap_or(&value)["state"] == "pending" {
        // Lock contention proves no end state and must not replace recorded
        // memory or disk accounting with an incomplete observation.
        return Ok(false);
    }
    settle(owner.clone(), host.clone(), value.clone(), inspections).await?;
    let job = value.get("job").unwrap_or(&value);
    if job["state"] == "uninstalled" && job["charged"].as_bool() == Some(false) {
        return Ok(true);
    }
    // Legacy claims retain a bare hash. Compare confirmation identities, but
    // keep the original stored spelling for the conditional deletion below.
    let confirmed_digest = job["digest"]
        .as_str()
        .and_then(keystone_config::engine_install::normalize_confirmation_digest);
    let stored_digest = keystone_config::engine_install::normalize_confirmation_digest(&digest);
    if job["operation_id"] == id
        && confirmed_digest
            .zip(stored_digest)
            .is_some_and(|(confirmed, stored)| confirmed == stored)
        && job["uninstall_pending"].as_bool() == Some(false)
    {
        inspections
            .blocking(owner, move |owner| {
                owner
                    .store()
                    .release_engine_uninstall(&host, &id, &digest)
                    .map_err(failure)
            })
            .await??;
        return Ok(true);
    }
    Ok(false)
}

/// Poll only evidence for an already admitted operation. Never replay start.
fn watch(
    owner: SharedCoordinatorState,
    host: String,
    id: String,
    transport: Transport,
    until_removed: bool,
    inspections: &InspectionSpawner,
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
    struct WatchGuard(WatchKey);
    impl Drop for WatchGuard {
        fn drop(&mut self) {
            if let Ok(mut active) = WATCHING.lock() {
                active.remove(&self.0);
            }
        }
    }
    let guard = WatchGuard(key);
    let mut cancel = inspections.cancel.clone();
    let tasks = inspections.clone();
    inspections.spawn(async move {
        // Role/runtime shutdown must not leave a stale dedup key.
        let _guard = guard;
        loop {
            if *cancel.borrow() {
                break;
            }
            tokio::select! {
                _ = cancel.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            if until_removed {
                if matches!(
                    reconcile_removal(
                        owner.clone(),
                        host.clone(),
                        id.clone(),
                        transport.clone(),
                        &tasks,
                    )
                    .await,
                    Ok(true)
                ) {
                    break;
                }
                continue;
            }
            if let Ok(value) = transport(
                json!({"action":"status","operation_id":id}),
                EngineInstallUsage::default(),
            )
            .await
            {
                if settle(owner.clone(), host.clone(), value.clone(), &tasks)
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
                let ended = tasks
                    .blocking(owner, move |owner| {
                        owner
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
    });
}

/// Reconcile every memory-charged engine installation on `host` once, settling
/// only operations whose worker exit the host proves (SPEC §13.2; ADR 0044 §4).
/// Used before generated-policy migration so an exited build from a prior run
/// or boot does not wedge startup, while a running or unverifiable build keeps
/// its charge and still blocks policy replacement.
pub async fn reconcile_charged_once(
    owner: SharedCoordinatorState,
    host: String,
    transport: Transport,
    inspections: &InspectionSpawner,
) {
    let admission = inspections.host_admission(&host).await;
    let read_owner = owner.clone();
    let read_host = host.clone();
    let charges = match inspections
        .blocking(read_owner, move |owner| {
            owner
                .store()
                .engine_install_charges(&read_host)
                .map_err(failure)
        })
        .await
    {
        Ok(Ok(charges)) => charges,
        _ => return,
    };
    drop(admission);
    for charge in charges.into_iter().filter(|c| c.memory != 0) {
        let Ok(Ok(value)) = tokio::time::timeout(
            INITIAL_RECONCILE_BOUND,
            transport(
                json!({"action": "status", "operation_id": charge.operation_id}),
                EngineInstallUsage::default(),
            ),
        )
        .await
        else {
            continue;
        };
        let _ = settle(owner.clone(), host.clone(), value, inspections).await;
    }
}

pub async fn resume(
    owner: SharedCoordinatorState,
    host: String,
    transport: Transport,
    inspections: &InspectionSpawner,
) -> Result<(), Failure> {
    let admission = inspections.host_admission(&host).await;
    let read_owner = owner.clone();
    let read_host = host.clone();
    let (charges, removals) = inspections
        .blocking(read_owner, move |owner| {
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
        .await??;
    for charge in charges.into_iter().filter(|c| c.memory != 0) {
        watch(
            owner.clone(),
            host.clone(),
            charge.operation_id,
            transport.clone(),
            false,
            inspections,
        );
    }
    drop(admission);
    for id in removals {
        let reconciled = matches!(
            tokio::time::timeout(
                INITIAL_RECONCILE_BOUND,
                reconcile_removal(
                    owner.clone(),
                    host.clone(),
                    id.clone(),
                    transport.clone(),
                    inspections,
                ),
            )
            .await,
            Ok(Ok(true))
        );
        if !reconciled {
            watch(
                owner.clone(),
                host.clone(),
                id,
                transport.clone(),
                true,
                inspections,
            );
        }
    }
    Ok(())
}

pub async fn execute(
    owner: SharedCoordinatorState,
    host: String,
    request: Value,
    transport: Transport,
    inspections: &InspectionSpawner,
) -> Result<Value, Failure> {
    let action = text(&request, "action")?.to_owned();
    if action == "cancel" {
        removal_reconciled(
            owner.clone(),
            host.clone(),
            text(&request, "operation_id")?.to_owned(),
            inspections,
        )
        .await?;
    }
    if action == "start" {
        let digest = text(&request, "digest")?;
        // ADR 0044 §3: ask the host to verify any supplied input identities
        // against its immutable snapshot before status, capacity or admission.
        let mut resolve = json!({"action":"resolve","digest":digest});
        for key in ["spec_digest", "files"] {
            if let Some(value) = request.get(key) {
                resolve[key] = value.clone();
            }
        }
        let plan = transport(resolve, EngineInstallUsage::default()).await?;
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
        // SPEC §15.3 / ADR 0044 §4: a typo must not reserve or abandon
        // this preview. Status of a missing job durably closes host admission.
        if request["confirm_name"] != plan["spec"]["engine"] {
            return Err(Failure {
                code: "confirmation_required".into(),
                message: "Type the engine name from the installation preview".into(),
            });
        }
        let _admission = inspections.host_admission(&host).await;
        removal_reconciled(owner.clone(), host.clone(), id.clone(), inspections).await?;
        let ended_owner = owner.clone();
        let ended_host = host.clone();
        let ended_id = id.clone();
        let ended = inspections
            .blocking(ended_owner, move |owner| {
                owner
                    .store()
                    .engine_install_verified_end(&ended_host, &ended_id)
                    .map_err(failure)
            })
            .await??;
        if ended {
            let status = transport(
                json!({"action":"status","operation_id":id}),
                EngineInstallUsage::default(),
            )
            .await?;
            settle(owner, host, status.clone(), inspections).await?;
            return Ok(status);
        }
        let read_owner = owner.clone();
        let read_host = host.clone();
        let prior = inspections
            .blocking(read_owner, move |owner| {
                owner
                    .store()
                    .engine_install_charges(&read_host)
                    .map_err(failure)
            })
            .await??;
        for charge in prior
            .into_iter()
            .filter(|charge| charge.memory != 0 && charge.operation_id != id)
        {
            let status = transport(
                json!({"action":"status","operation_id":charge.operation_id}),
                EngineInstallUsage::default(),
            )
            .await?;
            settle(owner.clone(), host.clone(), status, inspections).await?;
        }
        let capacity =
            transport(json!({"action":"capacity"}), EngineInstallUsage::default()).await?;
        let fresh = admit(owner.clone(), host.clone(), plan, capacity, inspections).await?;
        // One dispatch per durable owner. An earlier attempt may still be on
        // the wire; only the host's fenced status can resolve that uncertainty.
        let result = if fresh {
            let result = transport(request, EngineInstallUsage::default()).await;
            if result.as_ref().is_err_and(|error| {
                matches!(
                    error.code.as_str(),
                    "insufficient_memory_headroom" | "insufficient_disk_headroom"
                )
            }) {
                // Both host checks precede job creation. There is no worker to
                // watch: polling this preview would permanently abandon it.
                inspections
                    .blocking(owner, move |owner| {
                        owner
                            .store()
                            .withdraw_refused_engine_install(&host, &id)
                            .map_err(failure)
                    })
                    .await??;
                return result;
            }
            result
        } else {
            transport(
                json!({"action":"status","operation_id":id}),
                EngineInstallUsage::default(),
            )
            .await
        };
        // All other failures may have followed admission; retain the charge.
        watch(
            owner.clone(),
            host.clone(),
            id,
            transport.clone(),
            false,
            inspections,
        );
        let value = result?;
        settle(owner, host, value.clone(), inspections).await?;
        return Ok(value);
    }
    if matches!(action.as_str(), "uninstall_preview" | "uninstall") {
        let id = text(&request, "operation_id")?.to_owned();
        let pending = pending_removal(owner.clone(), host.clone(), id.clone(), inspections).await?;
        let status = transport(
            json!({"action":"status","operation_id":id}),
            EngineInstallUsage::default(),
        )
        .await?;
        let job = status.get("job").unwrap_or(&status);
        if job["state"] == "uninstalled" {
            settle(owner, host, status.clone(), inspections).await?;
            return Ok(status);
        }
        if pending.is_some() && job["uninstall_pending"] != true {
            return Err(recovering());
        }
        if job["state"] == "cancelled" && job["error"] == "never_started" {
            return Err(Failure {
                code: "operation_not_found".into(),
                message:
                    "The preview was cancelled before installation; there is nothing to remove."
                        .into(),
            });
        }
        // ADR 0044 §5: public status omits host paths; only the trusted
        // control-only resolver supplies the authoritative uninstall location.
        let resolved = transport(
            json!({"action":"resolve","operation_id":id}),
            EngineInstallUsage::default(),
        )
        .await?;
        // Reuse rather than replace the original fence. Only the trusted
        // resolver can prove that this is that same interrupted removal.
        match (pending.as_deref(), resolved["uninstall_claim"].as_str()) {
            (None, None) => {}
            (Some(stored), Some(host))
                if keystone_config::engine_install::normalize_confirmation_digest(stored)
                    .zip(keystone_config::engine_install::normalize_confirmation_digest(host))
                    .is_some_and(|(a, b)| a == b) => {}
            _ => return Err(recovering()),
        }
        let directory = PathBuf::from(text(&resolved, "directory")?);
        let mut usage = usage(
            owner.clone(),
            host.clone(),
            id.clone(),
            directory.clone(),
            inspections,
        )
        .await?;
        if action == "uninstall" {
            // The host validates the retained nonce-bound preview under its
            // start lock. Generating a new preview here would replace consent.
            let digest = text(&request, "digest")?.to_owned();
            if request["confirm_name"] != id {
                return Err(Failure {
                    code: "confirmation_stale".into(),
                    message: "Uninstall preview or typed installation identity changed".into(),
                });
            }
            let read_owner = owner.clone();
            let read_host = host.clone();
            let read_id = id.clone();
            let claim_digest = pending.unwrap_or(digest);
            usage = inspections
                .blocking(read_owner, move |owner| {
                    owner
                        .store()
                        .claim_engine_uninstall(&read_host, &read_id, &directory, &claim_digest)
                        .map_err(failure)
                })
                .await??;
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
        }
        let result = transport(request.clone(), usage).await;
        if action == "uninstall" && result.is_err() {
            // Even a refusal can race a queued duplicate. Revoke this exact
            // consent under the host lock before clearing its fence.
            let _ = reconcile_removal(
                owner.clone(),
                host.clone(),
                id.clone(),
                transport.clone(),
                inspections,
            )
            .await;
        }
        if action == "uninstall" {
            watch(
                owner.clone(),
                host.clone(),
                text(&request, "operation_id")?.to_owned(),
                transport.clone(),
                true,
                inspections,
            );
        }
        let value = result?;
        settle(owner, host, value.clone(), inspections).await?;
        return Ok(value);
    }
    let value = transport(request, EngineInstallUsage::default()).await?;
    if action == "list" {
        if let Some(jobs) = value["installations"].as_array() {
            for job in jobs {
                settle(owner.clone(), host.clone(), job.clone(), inspections).await?;
            }
        }
    } else if matches!(action.as_str(), "status" | "cancel") {
        settle(owner, host, value.clone(), inspections).await?;
    }
    Ok(value)
}

#[cfg(test)]
#[path = "engine_install_dispatch_tests.rs"]
mod orchestration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // T58 / ADR 0044 §4: a large result crosses bounded verified frames,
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

    // T58: corrupt result data is a refusal, not a reason to restart a build.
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
