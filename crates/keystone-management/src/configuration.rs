//! Stopped configuration commands only; no activation or engine callbacks.
use crate::{events::EventSource, AppState, SnapshotSource, SnapshotUnavailable};
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use keystone_controller::OwnedCoordinatorState;
use keystone_store::{
    events::{EventPage, EventReadError},
    managed_configuration::{
        HostRefusal, HostTarget, ManagedConfigurationError, ManagedConfigurationReceipt,
    },
    snapshot::Snapshot,
};
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use std::{
    error::Error,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod json_shape;
const MAX_BODY: usize = 1 << 20;
const MAX_GRANT_BODY: usize = 4 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);

/// Closed public categories; never carries raw SQL, input or provider errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigurationFailure {
    InvalidRequest,
    InvalidConfig,
    /// SPEC §15.3: the configuration was refused for a named reason, the same
    /// one `validate config` reports. The reason names fields and options,
    /// never their values.
    InvalidConfigReason {
        path: String,
        reason: String,
    },
    LlamacppSplitMemoryUnsupported {
        path: String,
        reason: String,
    },
    RemovedEngine {
        path: String,
        reason: String,
    },
    BodyTooLarge,
    QueueFull,
    DesktopActionLimit {
        retry_after_secs: u64,
    },
    DesktopBurstLimit {
        retry_after_secs: u64,
    },
    DeadlineExceeded,
    Unsupported,
    /// ADR 0046 P4: lifecycle verbs do not widen desktop grant authority.
    DesktopScopeRefused,
    NotFound,
    RevisionConflict,
    IdempotencyConflict,
    RouteConflict,
    FailedDeploymentNameHeld {
        deployment_id: String,
        name: String,
        revision: i64,
    },
    AlreadyRunning,
    RuntimeRetained,
    /// SPEC §6.3 (W6): `delete deployment` follows verified cleanup; something
    /// is still held, so the deployment must be stopped first.
    DeleteRequiresCleanup,
    ReconciliationRequired,
    HostPolicyDenied,
    CapacityBlocked,
    /// Owner decision 2026-09-25: a capacity block with its reason (which
    /// instance, which host, what it needs and what eviction could free).
    CapacityBlockedBecause(String),
    /// Owner decision 2026-09-25: nothing could be placed because no allowed
    /// host is eligible now; the message names each host and why (for a
    /// drain-only host, both versions). Not a capacity block.
    HostIneligible(String),
    /// ADR 0018 §7 (owner decision 2026-09-25): no allowed host publishes the
    /// deployment's runtime profile. Refused before anything is stored; each
    /// allowed host is listed with the profiles it publishes.
    ProfileNotPublished {
        profile: String,
        hosts: Vec<(String, Vec<String>)>,
    },
    /// Owner decision 2026-09-23: an unmeasured model too large to measure
    /// beside anything else starts only on an empty host (`--evict`).
    StartupRequiresEmptyHost,
    /// Owner decision 2026-09-23: `start --evict` could not make room (a
    /// victim did not drain within the switch drain timeout, or its release
    /// failed). Nothing was started; victims not released serve again.
    SwitchFailed,
    /// SPEC §6.4: new starts wait while a stop whose cleanup is not yet
    /// verified (or a launch whose outcome is uncertain) settles. Nothing was
    /// started; the same start succeeds once it settles.
    StillStopping,
    LifecycleConflict,
    /// The lifecycle fence or its coordinator session changed, not its policy.
    LifecycleStateChanged,
    /// ADR 0014 §7 (WE3): activation waits for the checkpoint digest.
    CheckpointDigestPending,
    /// ADR 0014 §7: the checkpoint is not the declared or recorded one.
    CheckpointMismatch,
    /// ADR 0014 §7: the checkpoint measured to its digest, but the revision's
    /// memory does not resolve with the measured weights; the reason is the
    /// resolution's own (`checkpoint_unusable`). A new revision is needed.
    CheckpointUnusable(String),
    /// ADR 0008: activation waits for the declared remote model source.
    ModelSourcePending,
    /// ADR 0008: the declared remote model source failed terminally.
    ModelSourceFailed,
    /// ADR 0040 §§9–10: preserve a chosen host's administration refusal.
    HostAdmin(crate::host_admin::Failure),
    Internal,
}
impl ConfigurationFailure {
    pub(crate) fn response(self) -> Response {
        use ConfigurationFailure::*;
        if let HostAdmin(failure) = self {
            return failure.response();
        }
        if let DesktopActionLimit { retry_after_secs } | DesktopBurstLimit { retry_after_secs } =
            &self
        {
            let (code, message) = if matches!(&self, DesktopActionLimit { .. }) {
                (
                    "desktop_action_limit",
                    "Too many actions from this desktop permission this week.",
                )
            } else {
                ("queue_full", "Keystone is busy with other requests.")
            };
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"api_version":"1","error":{
                    "code":code,"message":message,
                    "retryable":true,"operation_id":null,"details":{}}})),
            )
                .into_response();
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, (*retry_after_secs).into());
            return response;
        }
        if let InvalidConfigReason { path, reason }
        | LlamacppSplitMemoryUnsupported { path, reason }
        | RemovedEngine { path, reason } = &self
        {
            let code = match self {
                LlamacppSplitMemoryUnsupported { .. } => "llamacpp_split_memory_unsupported",
                RemovedEngine { .. } => keystone_config::registration::RETIRED_ENGINE_CODE,
                _ => "invalid_config",
            };
            let message = format!("Invalid deployment configuration: {reason}");
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"api_version":"1","error":{
                    "code":code,"message":message,"retryable":false,
                    "operation_id":null,"details":{"path":path}}})),
            )
                .into_response();
        }
        let detailed = |status: StatusCode, code: &str, message: &str| {
            (
                status,
                Json(serde_json::json!({"api_version":"1","error":{
                    "code":code,"message":message,"retryable":true,
                    "operation_id":null,"details":{}}})),
            )
                .into_response()
        };
        match &self {
            FailedDeploymentNameHeld {
                deployment_id,
                name,
                revision,
            } => {
                let message = format!(
                    "The deployment name is held by an earlier failed deployment: {name} ({deployment_id}, revision {revision}). It still exists. Retry with `keystone start deployment {deployment_id} --wait`; replace its configuration with `keystone deploy model --revision {revision} --file <deployment.yaml>`; or free the name with `keystone delete deployment {deployment_id} --stop`. Cleanup must be verified before deletion"
                );
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"api_version":"1","error":{
                        "code":"failed_deployment_name_held","message":message,"retryable":false,
                        "operation_id":null,"details":{"deployment_id":deployment_id,"name":name,"revision":revision.to_string()}}})),
                ).into_response();
            }
            CapacityBlockedBecause(reason) => {
                return detailed(StatusCode::SERVICE_UNAVAILABLE, "capacity_blocked", reason)
            }
            HostIneligible(reason) => {
                let message = if reason.is_empty() {
                    "No allowed host is eligible for placement now; `keystone list hosts` shows each host's state"
                } else {
                    reason.as_str()
                };
                return detailed(StatusCode::SERVICE_UNAVAILABLE, "host_ineligible", message);
            }
            CheckpointUnusable(reason) => {
                let message = format!(
                    "The checkpoint measured to its digest, but this revision's memory does not resolve with the measured weights: {reason}. Deploy a corrected configuration (a new revision); `keystone status deployment <name>` shows the reason"
                );
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"api_version":"1","error":{
                        "code":"checkpoint_unusable","message":message,"retryable":false,
                        "operation_id":null,"details":{}}})),
                )
                    .into_response();
            }
            ProfileNotPublished { profile, hosts } => {
                // ADR 0018 §7: name the profile, each allowed host with what it
                // publishes, and the fix. Deployments are never re-resolved
                // after `engine add`, so the operator deploys again.
                let each: Vec<String> = hosts
                    .iter()
                    .map(|(host, names)| {
                        let names = if names.is_empty() {
                            "none".to_owned()
                        } else {
                            names.join(", ")
                        };
                        format!("{host}: {names}")
                    })
                    .collect();
                let message = format!(
                    "runtime profile `{profile}` is not published by any allowed host ({}); register it on a host with `keystone engine add <path> --name {profile}`, then deploy again",
                    each.join("; ")
                );
                let details: serde_json::Map<String, Value> = hosts
                    .iter()
                    .map(|(host, names)| (host.clone(), serde_json::json!(names)))
                    .collect();
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"api_version":"1","error":{
                        "code":"profile_not_published","message":message,"retryable":false,
                        "operation_id":null,"details":{"profile":profile,"hosts":details}}})),
                )
                    .into_response();
            }
            _ => {}
        }
        let (status, code, message, retryable) = match self {
            InvalidConfigReason { .. }
            | LlamacppSplitMemoryUnsupported { .. }
            | RemovedEngine { .. }
            | CapacityBlockedBecause(_)
            | HostIneligible(_)
            | CheckpointUnusable(_)
            | ProfileNotPublished { .. }
            | FailedDeploymentNameHeld { .. }
            | HostAdmin(_) => {
                unreachable!("answered above")
            }
            LifecycleConflict => (
                StatusCode::CONFLICT,
                "lifecycle_conflict",
                "Lifecycle state does not permit this action",
                false,
            ),
            LifecycleStateChanged => (
                StatusCode::SERVICE_UNAVAILABLE,
                "reconciliation_required",
                "Lifecycle state or its coordinator session changed; inspect the deployment status and retry the action",
                true,
            ),
            InvalidRequest => (
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid request",
                false,
            ),
            InvalidConfig => (
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "Invalid deployment configuration",
                false,
            ),
            BodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "Command body exceeds limit",
                false,
            ),
            QueueFull | DesktopBurstLimit { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "queue_full",
                "Command capacity exhausted",
                true,
            ),
            DesktopActionLimit { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "desktop_action_limit",
                "Too many actions from this desktop permission this week.",
                true,
            ),
            DeadlineExceeded => (
                StatusCode::GATEWAY_TIMEOUT,
                "deadline_exceeded",
                "Command response deadline exceeded; retry with the same idempotency key",
                true,
            ),
            Unsupported => (
                StatusCode::SERVICE_UNAVAILABLE,
                "unsupported_capability",
                "Requested capability is unavailable",
                false,
            ),
            DesktopScopeRefused => (
                StatusCode::FORBIDDEN,
                "desktop_scope_refused",
                "This desktop authorization does not allow that action.",
                false,
            ),
            NotFound => (
                StatusCode::NOT_FOUND,
                "not_found",
                "Deployment not found",
                false,
            ),
            RevisionConflict => (
                StatusCode::CONFLICT,
                "revision_conflict",
                "Expected revision does not match",
                false,
            ),
            IdempotencyConflict => (
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "Idempotency key identifies a different command",
                false,
            ),
            RouteConflict => (
                StatusCode::CONFLICT,
                "route_conflict",
                "Deployment name or route is already owned",
                false,
            ),
            AlreadyRunning => (
                StatusCode::CONFLICT,
                "deployment_already_running",
                "The targeted instances are recorded as running; no start is needed. Inspect their status, or stop them before starting again",
                false,
            ),
            RuntimeRetained => (
                StatusCode::CONFLICT,
                "runtime_retained",
                "Runtime ownership requires verified cleanup",
                false,
            ),
            DeleteRequiresCleanup => (
                StatusCode::CONFLICT,
                "delete_requires_cleanup",
                "The deployment still holds a runtime, reservation, lease or unresolved step on some instance; stop the deployment (or use delete deployment --stop) and retry the delete after the stop completes with verified cleanup; a stop already sent may still be in progress, so wait for it (`keystone status deployment <name>` shows when it is stopped)",
                false,
            ),
            ReconciliationRequired => (
                StatusCode::SERVICE_UNAVAILABLE,
                "reconciliation_required",
                "Current owned state or resource policy is unavailable",
                true,
            ),
            Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Management command failed",
                false,
            ),
            CheckpointDigestPending => (
                StatusCode::SERVICE_UNAVAILABLE,
                "checkpoint_digest_pending",
                "The checkpoint digest is still being measured; retry shortly",
                true,
            ),
            CheckpointMismatch => (
                StatusCode::CONFLICT,
                "checkpoint_mismatch",
                "The checkpoint does not match its declared or recorded digest; a declared model.content_fingerprint is Keystone's checkpoint digest (over every file under the model directory), not a file hash. `keystone status deployment <name>` shows the measured digest",
                false,
            ),
            ModelSourcePending => (
                StatusCode::SERVICE_UNAVAILABLE,
                "model_source_pending",
                "The declared model source is still being downloaded and verified on its host; status shows its progress; retry shortly",
                true,
            ),
            ModelSourceFailed => (
                StatusCode::CONFLICT,
                "model_source_failed",
                "The declared model source failed on its host (status shows the reason); fix the source or the host's model_sources policy and deploy a new revision",
                false,
            ),
            HostPolicyDenied => (
                StatusCode::FORBIDDEN,
                "host_policy_denied",
                "Host policy denies this command",
                false,
            ),
            CapacityBlocked => (
                StatusCode::SERVICE_UNAVAILABLE,
                "capacity_blocked",
                // Found live 2026-09-23: the old "Endpoint capacity" wording
                // sent operators after ports when memory was the limit.
                "Capacity is unavailable (memory, device or endpoint ports on the placed host); wait, stop another deployment, or start with --evict",
                true,
            ),
            SwitchFailed => (
                StatusCode::SERVICE_UNAVAILABLE,
                "switch_failed",
                "The eviction did not complete: a victim did not drain within the switch drain timeout or its release failed; nothing was started and victims not released serve again",
                true,
            ),
            StillStopping => (
                StatusCode::SERVICE_UNAVAILABLE,
                "still_stopping",
                "A stop is still being confirmed (its engine has not yet been seen to exit), and new starts wait until it is; nothing was started. Retry after the stop finishes (`keystone status deployment <name>` shows it), or run `keystone start deployment <name> --wait`",
                true,
            ),
            StartupRequiresEmptyHost => (
                StatusCode::CONFLICT,
                "startup_requires_empty_host",
                "The model's startup peak is unmeasured and exceeds the host's managed limit, so its first start needs an empty host; start it with --evict to release the other engines there",
                false,
            ),
        };
        (status, Json(serde_json::json!({"api_version":"1","error":{"code":code,"message":message,"retryable":retryable,"operation_id":null,"details":{}}}))).into_response()
    }
}
impl From<ManagedConfigurationError> for ConfigurationFailure {
    fn from(value: ManagedConfigurationError) -> Self {
        use ManagedConfigurationError::*;
        match value {
            Invalid => Self::InvalidConfig,
            Rejected(error) => Self::from(error),
            StaleSession | PolicyConflict => Self::ReconciliationRequired,
            IdempotencyConflict => Self::IdempotencyConflict,
            RevisionConflict => Self::RevisionConflict,
            RouteConflict => Self::RouteConflict,
            FailedDeploymentNameHeld {
                deployment_id,
                name,
                revision,
            } => Self::FailedDeploymentNameHeld {
                deployment_id,
                name,
                revision,
            },
            RuntimeRetained => Self::RuntimeRetained,
            CorruptStoredData | Sql(_) => Self::Internal,
        }
    }
}

impl From<keystone_config::ConfigError> for ConfigurationFailure {
    fn from(error: keystone_config::ConfigError) -> Self {
        if error.code == keystone_config::ConfigErrorCode::EngineUnavailableInRelease {
            return Self::RemovedEngine {
                path: error.path,
                reason: error.detail,
            };
        }
        let reason = error.to_string();
        let path = error.path;
        match error.code {
            keystone_config::ConfigErrorCode::LlamacppSplitMemoryUnsupported => {
                Self::LlamacppSplitMemoryUnsupported { path, reason }
            }
            _ => Self::InvalidConfigReason { path, reason },
        }
    }
}

/// Request data only. No command variant authorizes activation or cleanup.
pub enum ConfigurationCommand {
    Create {
        config_json: String,
    },
    Replace {
        deployment_id: String,
        expected_revision: i64,
        config_json: String,
    },
}

pub type ConfigurationObservations =
    std::collections::BTreeMap<String, Vec<keystone_domain::resources::MemoryObservation>>;
pub type ConfigurationObservationFuture = std::pin::Pin<
    Box<dyn Future<Output = Result<ConfigurationObservations, ConfigurationFailure>> + Send>,
>;

pub trait ConfigurationSource: Send + Sync + 'static {
    /// Persist before returning a receipt. Request cancellation must not cancel
    /// a started call; callers retain the original idempotency key for retries.
    fn accept(
        &self,
        key: &str,
        command: ConfigurationCommand,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure>;

    /// In-process generated-policy migration only. No caller-supplied source
    /// can use the accepted-revision rules of this resize.
    fn resize_for_policy(
        &self,
        _key: &str,
        _deployment_id: &str,
        _expected_revision: i64,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
        Err(ConfigurationFailure::Unsupported)
    }

    /// T52: collect host evidence without holding the store lock or starting
    /// a transaction. Sources without observations fail closed for fixed shares.
    fn observe(
        &self,
        _key: &str,
        _command: &ConfigurationCommand,
    ) -> ConfigurationObservationFuture {
        Box::pin(async { Ok(ConfigurationObservations::new()) })
    }

    fn accept_observed(
        &self,
        key: &str,
        command: ConfigurationCommand,
        _observations: ConfigurationObservations,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
        self.accept(key, command)
    }

    /// ADR 0014 §7 (WE3): the accepted revision's checkpoint digest state
    /// (`pending` is the `checkpoint_digest_pending` condition), if known.
    fn checkpoint_digest_state(&self, _deployment_id: &str, _revision: i64) -> Option<String> {
        None
    }

    /// SPEC §8.2: the deployment's current effective configuration (by id or
    /// name), raw; the handler redacts it. `Ok(None)` when unknown.
    fn effective_configuration(
        &self,
        _deployment: &str,
    ) -> Result<Option<Value>, ConfigurationFailure> {
        Err(ConfigurationFailure::Unsupported)
    }

    /// ADR 0040 §9: the accepted source document, not the frozen effective view.
    fn deployment_source(&self, deployment: &str) -> Result<Option<Value>, ConfigurationFailure>;

    /// SPEC §6.3, ADR 0008: every model-store key (`sources/...`) a deployment
    /// that still exists references. A deleted deployment's copies are not in
    /// it; that is what `keystone prune sources` may reclaim.
    fn referenced_model_sources(&self) -> Result<Vec<String>, ConfigurationFailure> {
        Err(ConfigurationFailure::Unsupported)
    }
}

/// Uses the worker's exact owned Store/session and lifetime process lock. It does
/// not open SQLite, begin sessions, import policy or construct runtime drivers.
pub struct SharedConfigurationSource {
    state: Arc<Mutex<OwnedCoordinatorState>>,
    host: HostSource,
    principal: String,
    observations: Option<keystone_controller::coordinator::CoordinatorCommands>,
    memory: keystone_agent::memory::MemoryReader,
}
enum HostSource {
    /// ADR 0018 §5: shared with the standalone control handler, which replaces
    /// it when an engine is added or removed.
    Embedded {
        document: Arc<std::sync::RwLock<Value>>,
        id: String,
    },
    Registry,
}
impl SharedConfigurationSource {
    pub(crate) fn owned_state(&self) -> &Arc<Mutex<OwnedCoordinatorState>> {
        &self.state
    }
    pub(crate) fn principal(&self) -> &str {
        &self.principal
    }
    pub fn new(
        state: Arc<Mutex<OwnedCoordinatorState>>,
        trusted_host: Value,
        principal: &str,
    ) -> Result<Self, ConfigurationFailure> {
        Self::new_shared(
            state,
            Arc::new(std::sync::RwLock::new(trusted_host)),
            principal,
        )
    }

    /// ADR 0018 §5: the embedded host document shared with the standalone
    /// control handler, which replaces it when an engine is added or removed.
    /// The host's name is fixed here; a replacement keeps it.
    pub fn new_shared(
        state: Arc<Mutex<OwnedCoordinatorState>>,
        host: Arc<std::sync::RwLock<Value>>,
        principal: &str,
    ) -> Result<Self, ConfigurationFailure> {
        let id = {
            let document = host.read().map_err(|_| ConfigurationFailure::Internal)?;
            if !identifier(principal) || document.to_string().len() > MAX_BODY {
                return Err(ConfigurationFailure::Internal);
            }
            document
                .get("name")
                .and_then(Value::as_str)
                .filter(|id| identifier(id))
                .ok_or(ConfigurationFailure::Internal)?
                .to_owned()
        };
        Ok(Self {
            state,
            host: HostSource::Embedded { document: host, id },
            observations: None,
            memory: Arc::new(|| {
                keystone_agent::memory::read_host_memory().map_err(|error| error.to_string())
            }),
            principal: principal.into(),
        })
    }
    pub fn from_registry(
        state: Arc<Mutex<OwnedCoordinatorState>>,
        principal: &str,
    ) -> Result<Self, ConfigurationFailure> {
        if !identifier(principal) {
            return Err(ConfigurationFailure::Internal);
        }
        Ok(Self {
            state,
            host: HostSource::Registry,
            principal: principal.into(),
            observations: None,
            memory: Arc::new(|| {
                keystone_agent::memory::read_host_memory().map_err(|error| error.to_string())
            }),
        })
    }

    pub fn with_observations(
        mut self,
        observations: keystone_controller::coordinator::CoordinatorCommands,
    ) -> Self {
        self.observations = Some(observations);
        self
    }

    /// Use admission's memory source for both physical RAM and its cgroup ceiling.
    pub fn with_memory_reader(mut self, memory: keystone_agent::memory::MemoryReader) -> Self {
        self.memory = memory;
        self
    }
}
impl SnapshotSource for SharedConfigurationSource {
    fn snapshot(&self) -> Result<Snapshot, SnapshotUnavailable> {
        self.state
            .lock()
            .map_err(|_| SnapshotUnavailable)?
            .store()
            .snapshot()
            .map_err(|_| SnapshotUnavailable)
    }
}
impl EventSource for SharedConfigurationSource {
    fn events_after(&self, after: Option<&str>, limit: usize) -> Result<EventPage, EventReadError> {
        self.state
            .lock()
            .map_err(|_| EventReadError::InvalidLimit)?
            .store()
            .events_after(after, limit)
    }
}
impl ConfigurationSource for SharedConfigurationSource {
    fn resize_for_policy(
        &self,
        key: &str,
        deployment_id: &str,
        expected_revision: i64,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
        if !matches!(self.host, HostSource::Embedded { .. }) {
            return Err(ConfigurationFailure::Unsupported);
        }
        let state = self
            .state
            .lock()
            .map_err(|_| ConfigurationFailure::Internal)?;
        let store = state.store();
        let Some((_, revision, source)) = store.deployment_source(deployment_id)? else {
            return Err(ConfigurationFailure::NotFound);
        };
        if revision != expected_revision {
            return Err(ConfigurationFailure::RevisionConflict);
        }
        let (targets, _) = self.targets(store, &source.to_string(), false)?;
        let now_ms = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| ConfigurationFailure::Internal)?
                .as_millis(),
        )
        .map_err(|_| ConfigurationFailure::Internal)?;
        store
            .resize_managed_configuration_for_policy(
                state.session(),
                &self.principal,
                key,
                deployment_id,
                expected_revision,
                &targets,
                now_ms,
            )
            .map_err(Into::into)
    }

    fn deployment_source(&self, deployment: &str) -> Result<Option<Value>, ConfigurationFailure> {
        let state = self
            .state
            .lock()
            .map_err(|_| ConfigurationFailure::Internal)?;
        state
            .store()
            .deployment_source(deployment)
            .map(|found| {
                found.map(|(id, revision, config)| {
                    serde_json::json!({
                        "deployment_id": id, "revision": revision, "config": config
                    })
                })
            })
            .map_err(|_| ConfigurationFailure::Internal)
    }
    fn effective_configuration(
        &self,
        deployment: &str,
    ) -> Result<Option<Value>, ConfigurationFailure> {
        let state = self
            .state
            .lock()
            .map_err(|_| ConfigurationFailure::Internal)?;
        let Some(found) = state
            .store()
            .effective_configuration(deployment)
            .map_err(|_| ConfigurationFailure::Internal)?
        else {
            return Ok(None);
        };
        Ok(Some(serde_json::json!({
            "deployment_id": found.deployment_id,
            "revision": found.revision,
            "effective": found.effective,
            "hosts": found.hosts.into_iter().map(|host| serde_json::json!({
                "host_id": host.host_id,
                "outcome": host.outcome,
                "effective": host.effective,
                "diagnostic": host.diagnostic,
            })).collect::<Vec<_>>(),
        })))
    }
    fn referenced_model_sources(&self) -> Result<Vec<String>, ConfigurationFailure> {
        let state = self
            .state
            .lock()
            .map_err(|_| ConfigurationFailure::Internal)?;
        state
            .store()
            .referenced_model_sources()
            .map_err(|_| ConfigurationFailure::Internal)
    }
    fn checkpoint_digest_state(&self, deployment_id: &str, revision: i64) -> Option<String> {
        let state = self.state.lock().ok()?;
        let record = state
            .store()
            .checkpoint_digest(deployment_id, revision)
            .ok()??;
        serde_json::to_value(record.state)
            .ok()?
            .as_str()
            .map(str::to_owned)
    }
    fn accept(
        &self,
        key: &str,
        command: ConfigurationCommand,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
        self.accept_observed(key, command, ConfigurationObservations::new())
    }

    fn observe(&self, key: &str, command: &ConfigurationCommand) -> ConfigurationObservationFuture {
        let prepare = || -> Result<Vec<String>, ConfigurationFailure> {
            let (ConfigurationCommand::Create { config_json }
            | ConfigurationCommand::Replace { config_json, .. }) = command;
            let config: Value = serde_json::from_str(config_json)
                .map_err(|_| ConfigurationFailure::InvalidConfig)?;
            if config.pointer("/engine_config/memory/share").is_none() {
                return Ok(Vec::new());
            }
            let state = self
                .state
                .lock()
                .map_err(|_| ConfigurationFailure::Internal)?;
            let target = match command {
                ConfigurationCommand::Create { .. } => None,
                ConfigurationCommand::Replace { deployment_id, .. } => Some(deployment_id.as_str()),
            };
            if state
                .store()
                .has_configuration_receipt(&self.principal, key, target)
                .map_err(|_| ConfigurationFailure::Internal)?
            {
                return Ok(Vec::new());
            }
            let (targets, _) = self.targets(state.store(), config_json, true)?;
            Ok(targets
                .into_iter()
                .map(|target| target.host_id)
                .collect::<Vec<_>>())
        };
        let hosts = prepare();
        let commands = self.observations.clone();
        Box::pin(async move {
            let hosts = hosts?;
            let mut observations = ConfigurationObservations::new();
            if let Some(commands) = commands {
                for host in hosts {
                    let evidence = commands
                        .observe_for_configuration(host.clone())
                        .await
                        .unwrap_or_default();
                    observations.insert(host, evidence);
                }
            }
            Ok(observations)
        })
    }

    fn accept_observed(
        &self,
        key: &str,
        command: ConfigurationCommand,
        mut observations: ConfigurationObservations,
    ) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
        let state = self
            .state
            .lock()
            .map_err(|_| ConfigurationFailure::Internal)?;
        let store = state.store();
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| ConfigurationFailure::Internal)?
                .as_millis(),
        )
        .map_err(|_| ConfigurationFailure::Internal)?;
        // ADR 0018 §7: a retry of an accepted command is answered from its
        // receipt by the store, never re-checked against what hosts publish
        // now; only a new command fails fast on an unpublished profile.
        let retry = store
            .has_configuration_receipt(
                &self.principal,
                key,
                match &command {
                    ConfigurationCommand::Create { .. } => None,
                    ConfigurationCommand::Replace { deployment_id, .. } => {
                        Some(deployment_id.as_str())
                    }
                },
            )
            .map_err(|_| ConfigurationFailure::Internal)?;
        let (ConfigurationCommand::Create { config_json }
        | ConfigurationCommand::Replace { config_json, .. }) = &command;
        let (mut targets, refusals) = self.targets(store, config_json, !retry)?;
        for target in &mut targets {
            target.observations = observations.remove(&target.host_id).unwrap_or_default();
        }
        if !retry && matches!(self.host, HostSource::Embedded { .. }) {
            let mut config: Value = serde_json::from_str(config_json)
                .map_err(|_| ConfigurationFailure::InvalidConfig)?;
            keystone_config::deployment_defaults::expand(&mut config)?;
            // T52 / SPEC §8.2 / ADR 0014 A25: only this role can compare
            // physical total with its cgroup ceiling. Registry observations
            // are already bounded; remote hosts retain admission's own proof.
            if config
                .pointer("/engine_config/memory/share")
                .is_some_and(|share| !share.is_null())
                && targets.iter().try_fold(false, |unified, target| {
                    Ok::<_, ConfigurationFailure>(
                        unified || fixed_share_uses_host_memory(&config, &target.trusted_host)?,
                    )
                })?
            {
                let sample =
                    (self.memory)().map_err(|_| ConfigurationFailure::ReconciliationRequired)?;
                let (physical, ceiling) =
                    (sample.physical_capacity_bytes, sample.memory.capacity_bytes);
                if physical > ceiling {
                    return Err(ConfigurationFailure::InvalidConfigReason {
                        path: "engine_config.memory.share".into(),
                        reason: format!(
                            "fixed_share_total_exceeds_ceiling: engine memory total {physical} bytes exceeds the current {ceiling}-byte memory ceiling; run the role outside the tighter memory limit, or remove engine_config.memory.share and let the engine size itself"
                        ),
                    });
                }
            }
        }
        match command {
            ConfigurationCommand::Create { config_json } => store
                .create_managed_configuration_on_hosts(
                    state.session(),
                    &self.principal,
                    key,
                    &format!("{{\"config\":{config_json}}}"),
                    &targets,
                    &refusals,
                    now,
                )
                .map_err(Into::into),
            ConfigurationCommand::Replace {
                deployment_id,
                expected_revision,
                config_json,
            } => {
                if store
                    .get_deployment(&deployment_id)
                    .map_err(|_| ConfigurationFailure::Internal)?
                    .is_none()
                {
                    return Err(ConfigurationFailure::NotFound);
                }
                let replaced = store.replace_managed_configuration_on_hosts(
                    state.session(),
                    &self.principal,
                    key,
                    &deployment_id,
                    &format!(
                        "{{\"config\":{config_json},\"expected_revision\":{expected_revision}}}"
                    ),
                    &targets,
                    &refusals,
                    now,
                );
                // SPEC §6.3 (W6), §14: a deleted deployment keeps only a
                // tombstone, so a new revision of it finds nothing (404). An
                // exact retry was answered above from its receipt, and a key
                // reused for another request stays an idempotency conflict.
                match replaced.map_err(ConfigurationFailure::from) {
                    Err(failure)
                        if failure != ConfigurationFailure::IdempotencyConflict
                            && store.is_deleted(&deployment_id).unwrap_or(false) =>
                    {
                        Err(ConfigurationFailure::NotFound)
                    }
                    other => other,
                }
            }
        }
    }
}

fn fixed_share_uses_host_memory(
    config: &Value,
    host: &Value,
) -> Result<bool, ConfigurationFailure> {
    let normalized = keystone_config::deployment_defaults::for_host(config, host)?;
    if normalized
        .pointer("/resources/ready/allocations")
        .and_then(Value::as_array)
        .is_some_and(|allocations| {
            allocations.iter().any(|allocation| {
                allocation["domain"].as_str().is_some_and(|domain| {
                    host["resource_policy"]["domains"][domain]["memory"] == "device"
                })
            })
        })
    {
        return Ok(false);
    }
    let device_memory = normalized["devices"].as_array().is_some_and(|devices| {
        devices.iter().any(|device| {
            let Some(id) = device["id"].as_str() else {
                return false;
            };
            let policy = &host["resource_policy"];
            let Some(domain) = policy["devices"][id]["domain"].as_str() else {
                return false;
            };
            policy["domains"][domain]["memory"] == "device"
        })
    });
    Ok(!device_memory)
}
impl SharedConfigurationSource {
    /// ADR 0040 §9: a host without its first observation still has a
    /// document to validate against; the fit check reports it as unknown.
    pub(crate) fn check_targets(
        &self,
        store: &keystone_store::Store,
        config_json: &str,
    ) -> Result<(Vec<HostTarget>, Vec<HostRefusal>), ConfigurationFailure> {
        match self.targets(store, config_json, false) {
            Err(ConfigurationFailure::ReconciliationRequired) => match &self.host {
                HostSource::Embedded { document, id } => Ok((
                    vec![HostTarget {
                        host_id: id.clone(),
                        host_name: id.clone(),
                        trusted_host: document
                            .read()
                            .map_err(|_| ConfigurationFailure::Internal)?
                            .clone(),
                        scoped: false,
                        observations: Vec::new(),
                    }],
                    Vec::new(),
                )),
                HostSource::Registry => Err(ConfigurationFailure::ReconciliationRequired),
            },
            result => result,
        }
    }
    /// ADR 0013 §3: every allowed host `config_json` is resolved against
    /// (the embedded host, or the registry's), with the refusals recorded
    /// beside them. `fail_fast` refuses a profile no allowed host publishes
    /// (ADR 0018 §7). Shared by the deploy and the deployment check (ADR
    /// 0040 §9).
    pub(crate) fn targets(
        &self,
        store: &keystone_store::Store,
        config_json: &str,
        fail_fast: bool,
    ) -> Result<(Vec<HostTarget>, Vec<HostRefusal>), ConfigurationFailure> {
        match &self.host {
            HostSource::Embedded { document, id } => {
                let policy = store
                    .resource_policy(id)
                    .map_err(|_| ConfigurationFailure::Internal)?
                    .ok_or(ConfigurationFailure::ReconciliationRequired)?;
                // A snapshot of the current document: an engine added or
                // removed later does not change this request.
                let document = document
                    .read()
                    .map_err(|_| ConfigurationFailure::Internal)?
                    .clone();
                // ADR 0028 §2: standalone is one host and cannot run a group.
                keystone_config::topology::refuse_in_standalone(&keystone_config::parse_strict(
                    keystone_config::ConfigKind::Deployment,
                    config_json,
                )?)?;
                // ADR 0018 §7 (owner decision 2026-09-25): fail fast, storing
                // nothing, when the embedded host does not publish the profile.
                if fail_fast {
                    require_published(config_json, vec![(id.clone(), document.clone())])?;
                }
                let host = keystone_config::effective::compose_current_resource_controls(
                    &document,
                    &policy.context,
                    &policy.controls,
                )
                .map_err(|_| ConfigurationFailure::ReconciliationRequired)?;
                Ok((
                    vec![HostTarget {
                        host_id: id.clone(),
                        host_name: id.clone(),
                        trusted_host: host,
                        scoped: false,
                        observations: Vec::new(),
                    }],
                    Vec::new(),
                ))
            }
            HostSource::Registry => registry_targets(store, config_json, fail_fast),
        }
    }
}

/// ADR 0013 §3: every allowed host a registry deployment is resolved against.
///
/// The allowed set is `placement.hosts` (or the `host` shorthand), else every
/// enrolled host; a host whose published labels do not satisfy the selector
/// is not a candidate. Each allowed host that cannot be resolved against now
/// (not enrolled or published, no runtime profile, no current resource
/// policy, a label mismatch) is returned as a refusal with its closed reason,
/// so the deploy records it and status shows it. A single named host that
/// refuses keeps the answer a single-host deploy always gave. A group (ADR
/// 0028 §2) is refused as a whole by the first named host that refuses, and
/// by any named host that cannot run group members ([`check_group_targets`]).
fn registry_targets(
    store: &keystone_store::Store,
    config_json: &str,
    fail_fast: bool,
) -> Result<(Vec<HostTarget>, Vec<HostRefusal>), ConfigurationFailure> {
    let config =
        keystone_config::parse_strict(keystone_config::ConfigKind::Deployment, config_json)?;
    let api = keystone_config::decisions::check_document(&config)?;
    let decisions = api == keystone_config::effective::DeploymentApi::Decisions;
    // ADR 0036 §1: an embeddings deployment goes only to a host that
    // declared `embeddings`.
    let embeddings = api == keystone_config::effective::DeploymentApi::Embeddings;
    // ADR 0041 §1: an extraction custom engine needs both host capabilities.
    let extractions = api == keystone_config::effective::DeploymentApi::Extractions;
    // ADR 0053 §2: a video custom engine needs `videos_v1` and `custom_engines`.
    let videos = api == keystone_config::effective::DeploymentApi::Videos;
    let spec = keystone_config::instances::parse_instance_spec(&config)?;
    let group = spec.group.as_ref();
    let allowed: Vec<String> = match &spec.placement.hosts {
        Some(hosts) => hosts.clone(),
        None => store
            .enrolled_hosts()
            .map_err(|_| ConfigurationFailure::Internal)?
            .into_iter()
            .filter(|host| !host.revoked)
            .map(|host| host.host_id)
            .collect(),
    };
    if allowed.iter().any(|host| !identifier(host)) {
        return Err(ConfigurationFailure::InvalidConfig);
    }
    // ADR 0018 §7 (owner decision 2026-09-25): a profile no allowed host
    // publishes is refused as a whole before anything is stored. A host set
    // none of which has published at all keeps its per-host answer
    // (`host_unpublished`): registering an engine would not fix that.
    let mut published = Vec::new();
    let mut any_published = false;
    for selector in &allowed {
        let publication = store
            .host_publication_source(selector)
            .map_err(|_| ConfigurationFailure::Internal)?;
        let document = publication
            .and_then(|publication| serde_json::from_str::<Value>(&publication.config_json).ok())
            .unwrap_or(Value::Null);
        if spec.placement.selector_matches(
            &keystone_config::instances::host_labels(&document).unwrap_or_default(),
        ) {
            any_published |= !document.is_null();
            published.push((selector.clone(), document));
        }
    }
    let profile = if fail_fast && any_published {
        Some(require_published(config_json, published)?)
    } else {
        None
    };
    let mut targets = Vec::new();
    let mut refusals = Vec::new();
    let mut single = None;
    for selector in &allowed {
        // ADR 0028 §2: every named host of a group must resolve, so the
        // first that cannot refuses the whole deploy with its own answer.
        if group.is_some() && !refusals.is_empty() {
            break;
        }
        let refuse =
            |failure: ConfigurationFailure, reason: &str, refusals: &mut Vec<HostRefusal>| {
                refusals.push(HostRefusal {
                    host_id: selector.clone(),
                    diagnostic: reason.into(),
                });
                failure
            };
        let Some(publication) = store
            .host_publication(selector)
            .map_err(|_| ConfigurationFailure::Internal)?
        else {
            single = Some(refuse(
                ConfigurationFailure::ReconciliationRequired,
                "host_unpublished",
                &mut refusals,
            ));
            continue;
        };
        let original: Value = serde_json::from_str(&publication.config_json)
            .map_err(|_| ConfigurationFailure::Internal)?;
        let labels = keystone_config::instances::host_labels(&original).unwrap_or_default();
        if !spec.placement.selector_matches(&labels) {
            single = Some(refuse(
                ConfigurationFailure::HostPolicyDenied,
                "selector_mismatch",
                &mut refusals,
            ));
            continue;
        }
        // The retained source supplies diagnostics only; executable authority
        // below still comes exclusively from the filtered approved document.
        let source: Value = serde_json::from_str(
            &store
                .host_publication_source(selector)
                .map_err(|_| ConfigurationFailure::Internal)?
                .ok_or(ConfigurationFailure::ReconciliationRequired)?
                .config_json,
        )
        .map_err(|_| ConfigurationFailure::Internal)?;
        let host_profile = config["runtime_profile"].as_str().and_then(|requested| {
            keystone_config::deployment_defaults::profile_on_host(requested, &source)
        });
        // SPEC R01/T68; ADR 0038 amendment A3: a held-out profile refuses
        // this host without vetoing another host's runnable match.
        if let Some(name) = host_profile.as_deref() {
            if let Some(error) = keystone_config::registration::retired_profile_error(
                name,
                source["runtime_profiles"][name]["engine"].as_str(),
            ) {
                let reason = error.to_string();
                single = Some(refuse(error.into(), &reason, &mut refusals));
                continue;
            }
        }
        if original["runtime_profiles"]
            .as_object()
            .is_none_or(|profiles| profiles.is_empty())
        {
            single = Some(refuse(
                ConfigurationFailure::HostPolicyDenied,
                "no_runtime_profiles",
                &mut refusals,
            ));
            continue;
        }
        // ADR 0018 §7: another allowed host publishes the profile; this one
        // does not, so it is recorded refused with its reason. Owner decision
        // 2026-09-25: an engine family (`engine: vllm`) names the host's one
        // profile of that family.
        if profile.as_ref().is_some_and(|profile| {
            keystone_config::deployment_defaults::profile_on_host(profile, &original).is_none()
        }) {
            single = Some(refuse(
                ConfigurationFailure::HostPolicyDenied,
                "profile_not_published",
                &mut refusals,
            ));
            continue;
        }
        // ADR 0030 §1, ADR 0031 §9: a decisions deployment is never placed
        // on a host that did not declare `decisions`, nor one on a custom
        // engine on a host that did not declare `custom_engines` (ADR 0017);
        // such a host is recorded refused, typed, and is sent nothing. A
        // decisions custom engine needs both. ADR 0039 §15: nor one on a
        // TensorFold native profile on a host that did not declare
        // `tensorfold_native`.
        let published = |name: &String| &original["runtime_profiles"][name];
        let custom = host_profile.as_ref().is_some_and(|name| {
            published(name)["engine"].as_str()
                == Some(keystone_config::engine_policy::Engine::Custom.name())
        });
        let native = host_profile.as_ref().is_some_and(|name| {
            published(name)["engine"].as_str()
                == Some(keystone_config::engine_policy::Engine::Tensorfold.name())
                && published(name)["line"].as_str()
                    == Some(keystone_config::tensorfold_native::TensorfoldLine::Native.name())
        });
        if decisions || embeddings || extractions || videos || custom || native {
            let declared: std::collections::BTreeSet<String> = store
                .host_version(&publication.host_id)
                .map_err(|_| ConfigurationFailure::Internal)?
                .map(|version| version.capabilities.into_iter().collect())
                .unwrap_or_default();
            let refusal = decisions
                .then(|| keystone_protocol::capabilities::decisions_refusal(&declared))
                .flatten()
                .map(|code| {
                    let detail = format!(
                        "{code}: host `{selector}` cannot serve decision models; upgrade its agent"
                    );
                    (code, "api", detail)
                })
                .or_else(|| {
                    embeddings
                        .then(|| keystone_protocol::capabilities::embeddings_refusal(&declared))
                        .flatten()
                        .map(|code| {
                            let detail = format!(
                                "{code}: host `{selector}` cannot serve embedding models; upgrade its agent"
                            );
                            (code, "api", detail)
                        })
                })
                .or_else(|| {
                    extractions
                        .then(|| keystone_protocol::capabilities::extractions_refusal(&declared))
                        .flatten()
                        .map(|code| {
                            let detail = format!(
                                "{code}: host `{selector}` cannot serve extraction models; upgrade its agent"
                            );
                            (code, "api", detail)
                        })
                })
                .or_else(|| {
                    videos
                        .then(|| keystone_protocol::capabilities::videos_refusal(&declared))
                        .flatten()
                        .map(|code| {
                            let detail = format!(
                                "{code}: host `{selector}` cannot serve video generation models; upgrade its agent"
                            );
                            (code, "api", detail)
                        })
                })
                .or_else(|| {
                    (custom || extractions || videos)
                        .then(|| keystone_protocol::capabilities::custom_engines_refusal(&declared))
                        .flatten()
                        .map(|code| {
                            let detail = format!(
                                "{code}: host `{selector}` cannot run custom engines; upgrade its agent"
                            );
                            (code, "runtime_profile", detail)
                        })
                })
                .or_else(|| {
                    keystone_protocol::capabilities::tensorfold_native_refusal(&declared, native)
                        .map(|code| {
                            let detail = format!(
                                "{code}: host `{selector}` cannot run TensorFold's native line; \
                                 upgrade its agent"
                            );
                            (code, "runtime_profile", detail)
                        })
                });
            if let Some((code, path, detail)) = refusal {
                single = Some(refuse(
                    keystone_config::ConfigError::new(
                        keystone_config::ConfigErrorCode::UnsupportedCombination,
                        path,
                        detail,
                    )
                    .into(),
                    &code,
                    &mut refusals,
                ));
                continue;
            }
        }
        // ADR 0033 §§9, 10, 13: `lmcache: required` is never placed on a host
        // that did not declare `lmcache`, whose published `lmcache` is `off`,
        // or beside zero retention, and `retention: zero` never on a host that
        // did not declare `retention`; such a host is recorded refused, typed,
        // and is sent nothing.
        let (mode, retention) = keystone_config::lmcache::deployment_settings(&config);
        if mode == keystone_config::lmcache::LmcacheMode::Required
            || retention == keystone_config::lmcache::Retention::Zero
        {
            let declared: std::collections::BTreeSet<String> = store
                .host_version(&publication.host_id)
                .map_err(|_| ConfigurationFailure::Internal)?
                .map(|version| version.capabilities.into_iter().collect())
                .unwrap_or_default();
            if let Some((code, path, detail)) =
                lmcache_refusal(&config, &original, &declared, selector)
            {
                single = Some(refuse(
                    keystone_config::ConfigError::new(
                        keystone_config::ConfigErrorCode::UnsupportedCombination,
                        path,
                        detail,
                    )
                    .into(),
                    code,
                    &mut refusals,
                ));
                continue;
            }
        }
        let Ok(trusted) =
            keystone_config::remote_resources::scope_host_document(&publication.host_id, &original)
        else {
            single = Some(refuse(
                ConfigurationFailure::HostPolicyDenied,
                "host_policy_denied",
                &mut refusals,
            ));
            continue;
        };
        let Some(policy) = store
            .resource_policy(&publication.host_id)
            .map_err(|_| ConfigurationFailure::Internal)?
        else {
            single = Some(refuse(
                ConfigurationFailure::ReconciliationRequired,
                "resource_policy_unavailable",
                &mut refusals,
            ));
            continue;
        };
        let Ok(host) = keystone_config::effective::compose_current_resource_controls(
            &trusted,
            &policy.context,
            &policy.controls,
        ) else {
            single = Some(refuse(
                ConfigurationFailure::ReconciliationRequired,
                "resource_policy_unavailable",
                &mut refusals,
            ));
            continue;
        };
        let host_name = store
            .enrolled_hosts()
            .map_err(|_| ConfigurationFailure::Internal)?
            .into_iter()
            .find(|enrolled| enrolled.host_id == publication.host_id)
            .map(|enrolled| enrolled.host_name)
            .unwrap_or_else(|| publication.host_id.clone());
        targets.push(HostTarget {
            host_id: publication.host_id,
            host_name,
            trusted_host: host,
            scoped: true,
            observations: Vec::new(),
        });
    }
    if group.is_some() {
        check_group_targets(store, &targets, &refusals, single.take())?;
    }
    if targets.is_empty() {
        return Err(match (allowed.len(), single) {
            (1, Some(failure)) => failure,
            (0, _) => ConfigurationFailure::ReconciliationRequired,
            _ => ConfigurationFailure::HostPolicyDenied,
        });
    }
    Ok((targets, refusals))
}

/// ADR 0033 §§9, 10, 13: why the deployment document `config` may not be
/// placed on the host `selector` that publishes `host_document` and declared
/// `declared`: the closed code, the field it concerns and the message that
/// leads with the code. `None` when it may.
fn lmcache_refusal(
    config: &Value,
    host_document: &Value,
    declared: &std::collections::BTreeSet<String>,
    selector: &str,
) -> Option<(&'static str, &'static str, String)> {
    use keystone_config::lmcache as l;
    let (mode, retention) = l::deployment_settings(config);
    let (host_lmcache, host_retention) = l::host_settings(host_document);
    let code = keystone_protocol::capabilities::lmcache_refusal(
        declared,
        mode,
        retention,
        host_lmcache,
        host_retention,
    )?;
    let (path, why) = match code {
        l::REFUSED_HOST_OFF => (
            "lmcache",
            format!("host `{selector}` has `lmcache: off`; use `lmcache: auto` to run without LMCache there, or another host"),
        ),
        l::REFUSED_RETENTION_ZERO if retention == l::Retention::Zero => (
            "lmcache",
            "`lmcache: required` cannot run beside the deployment's `retention: zero`".to_owned(),
        ),
        l::REFUSED_RETENTION_ZERO => (
            "lmcache",
            format!("host `{selector}` has `retention: zero`, which never runs LMCache; use `lmcache: auto` or another host"),
        ),
        l::MISSING_LMCACHE => (
            "lmcache",
            format!("host `{selector}` predates LMCache support; upgrade its agent"),
        ),
        _ => (
            "retention",
            format!("host `{selector}` cannot honour `retention: zero`; upgrade its agent"),
        ),
    };
    Some((code, path, format!("{code}: {why}")))
}

/// ADR 0028 §2, spec §16: a group deploy is refused as a whole when a named
/// host cannot resolve it: the profile not published there is
/// `group_profile_mismatch` (the store compares builds and checks every
/// host's peer address); any other refusal is that host's own answer, as a
/// single named host gives it. A named host whose latest session did not
/// declare `engine_groups` is `host_capability_missing:engine_groups` and is
/// sent nothing (Task 7's `group_refusal`).
fn check_group_targets(
    store: &keystone_store::Store,
    targets: &[HostTarget],
    refusals: &[HostRefusal],
    failure: Option<ConfigurationFailure>,
) -> Result<(), ConfigurationFailure> {
    if let Some(refusal) = refusals.first() {
        return Err(if refusal.diagnostic == "profile_not_published" {
            keystone_config::topology::GroupRefusal::ProfileMismatch
                .at(
                    "runtime_profile",
                    &format!(
                        "the runtime profile is not published by host `{}`",
                        refusal.host_id
                    ),
                )
                .into()
        } else {
            failure.unwrap_or(ConfigurationFailure::HostPolicyDenied)
        });
    }
    for target in targets {
        let declared: std::collections::BTreeSet<String> = store
            .host_version(&target.host_id)
            .map_err(|_| ConfigurationFailure::Internal)?
            .map(|version| version.capabilities.into_iter().collect())
            .unwrap_or_default();
        if let Some(code) = keystone_protocol::capabilities::group_refusal(&declared) {
            return Err(keystone_config::ConfigError::new(
                keystone_config::ConfigErrorCode::UnsupportedCombination,
                "placement.hosts",
                format!(
                    "{code}: host `{}` cannot run group members; upgrade its agent",
                    target.host_name
                ),
            )
            .into());
        }
    }
    Ok(())
}

/// ADR 0018 §7: the runtime profile the deployment names, when some host in
/// `published` (host, its published document) carries it (owner decision
/// 2026-09-25: by name, or as the host's one profile of an engine family);
/// otherwise the whole deploy is refused `profile_not_published`.
fn require_published(
    config_json: &str,
    published: Vec<(String, Value)>,
) -> Result<String, ConfigurationFailure> {
    let config =
        keystone_config::parse_strict(keystone_config::ConfigKind::Deployment, config_json)?;
    let profile = config["runtime_profile"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut held_out = None;
    for (_, document) in &published {
        if let Some(name) =
            keystone_config::deployment_defaults::profile_on_host(&profile, document)
        {
            // SPEC R01/T68; ADR 0038 amendment A3: only refuse the whole
            // deployment when no eligible host offers a runnable match.
            if let Some(error) = keystone_config::registration::retired_profile_error(
                &name,
                document["runtime_profiles"][&name]["engine"].as_str(),
            ) {
                held_out = Some(error);
                continue;
            }
            return Ok(profile);
        }
    }
    if let Some(error) = held_out {
        Err(error.into())
    } else {
        Err(ConfigurationFailure::ProfileNotPublished {
            profile,
            hosts: published
                .into_iter()
                .map(|(host, document)| (host, profile_names(&document)))
                .collect(),
        })
    }
}

/// The runtime profile names a host document publishes, in document order.
fn profile_names(document: &Value) -> Vec<String> {
    document["runtime_profiles"]
        .as_object()
        .map(|profiles| profiles.keys().cloned().collect())
        .unwrap_or_default()
}

fn identifier(value: &str) -> bool {
    !value.trim().is_empty()
        && keystone_config::custom::validate_build_fingerprint(value, 256, false).is_ok()
}
fn single_header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    let mut values = request.headers().get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create<'a> {
    #[serde(borrow)]
    config: &'a RawValue,
    activate: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replace<'a> {
    #[serde(borrow)]
    config: &'a RawValue,
    expected_revision: i64,
}

/// What replaces a secret in the effective view.
const REDACTED: &str = "[redacted]";

/// Field and option names whose values are secrets or references to them,
/// matched on whole words so `max_total_tokens` or `tokenizer_workers` stay
/// visible while `hf_token`, `api_key` or `credential_ref` do not.
fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('-', "_");
    let words: Vec<&str> = name.split('_').filter(|w| !w.is_empty()).collect();
    words.iter().enumerate().any(|(index, word)| match *word {
        "credential" | "credentials" | "secret" | "secrets" | "password" | "passwd" | "token"
        | "apikey" => true,
        "key" => index > 0 && matches!(words[index - 1], "api" | "private" | "admin" | "access"),
        _ => false,
    })
}

/// SPEC §8.2 / §13.3: redact secrets from an effective configuration before it
/// leaves the service: any field whose name marks a secret or credential
/// reference, and the value of any engine argument whose option name does
/// (`--hf-token value`, `--api-key=value`). ADR 0028 §2.1 (R10): every engine
/// environment value too; its name and source stay visible.
pub fn redact_effective(value: &mut Value) {
    keystone_config::engine_env::redact_values(value);
    redact_secrets(value);
}

fn redact_secrets(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                if secret_name(name) && !field.is_null() {
                    *field = Value::String(REDACTED.into());
                } else {
                    redact_secrets(field);
                }
            }
        }
        Value::Array(items) => {
            let mut redact_next = false;
            for item in items.iter_mut() {
                if let Value::String(token) = item {
                    if redact_next && !token.starts_with("--") {
                        *token = REDACTED.into();
                        redact_next = false;
                        continue;
                    }
                    redact_next = false;
                    if let Some(option) = token.strip_prefix("--") {
                        match option.split_once('=') {
                            Some((name, _)) if secret_name(name) => {
                                *token = format!("--{name}={REDACTED}");
                            }
                            Some(_) => {}
                            None => redact_next = secret_name(option),
                        }
                    }
                } else {
                    redact_next = false;
                    redact_secrets(item);
                }
            }
        }
        _ => {}
    }
}

/// SPEC §6.3, ADR 0008: `GET /management/v1/model-sources`, the store keys
/// of every declared remote source a deployment that still exists references.
pub(crate) async fn model_sources(State(state): State<Arc<AppState>>) -> Response {
    use ConfigurationFailure::*;
    let Some(source) = state.configuration.clone() else {
        return Unsupported.response();
    };
    let Ok(permit) = state.reads.clone().try_acquire_owned() else {
        return QueueFull.response();
    };
    match accept_blocking(permit, move || source.referenced_model_sources()).await {
        Ok(keys) => (
            StatusCode::OK,
            Json(serde_json::json!({"api_version": "1", "referenced": keys})),
        )
            .into_response(),
        Err(error) => error.response(),
    }
}

/// ADR 0031 §8: beside a custom engine's resolved configuration, the command
/// it runs (`custom_command`): the executable, the rendered arguments with the
/// key redacted, and the environment names with their sources.
fn add_custom_commands(view: &mut Value) {
    let add = |effective: &mut Value| {
        if let Some(command) = keystone_config::custom::command_view(effective) {
            effective["custom_command"] = command;
        }
    };
    add(&mut view["effective"]);
    if let Some(hosts) = view["hosts"].as_array_mut() {
        for host in hosts {
            if host["effective"].is_object() {
                add(&mut host["effective"]);
            }
        }
    }
}

/// SPEC §8.2: `GET /management/v1/deployments/{id}/effective-config`, the
/// resolved configuration with provenance, secrets redacted.
pub(crate) async fn effective_config(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    use ConfigurationFailure::*;
    let Some(source) = state.configuration.clone() else {
        return Unsupported.response();
    };
    if !identifier(&id) {
        return InvalidRequest.response();
    }
    let Ok(permit) = state.reads.clone().try_acquire_owned() else {
        return QueueFull.response();
    };
    match accept_blocking(permit, move || source.effective_configuration(&id)).await {
        Ok(Some(mut view)) => {
            add_custom_commands(&mut view);
            redact_effective(&mut view);
            view["api_version"] = Value::String("1".into());
            (StatusCode::OK, Json(view)).into_response()
        }
        Ok(None) => NotFound.response(),
        Err(error) => error.response(),
    }
}

pub(crate) async fn accept(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let source = state.configuration.clone();
    match accept_inner(state, request).await {
        Ok(receipt) => {
            let mut body = serde_json::json!({"api_version":"1", "operation_id":receipt.operation_id,"deployment_id":receipt.deployment_id,"revision":receipt.revision.to_string(),"joined":false});
            // ADR 0014 §7 (WE3): the deploy returns with its checkpoint digest
            // state; `pending` until a host holding the checkpoint measures it.
            if let Some(digest) = source.and_then(|source| {
                source.checkpoint_digest_state(&receipt.deployment_id, receipt.revision)
            }) {
                body["checkpoint_digest"] = serde_json::json!(digest);
            }
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        Err(error) => error.response(),
    }
}

async fn accept_inner(
    state: Arc<AppState>,
    request: Request,
) -> Result<ManagedConfigurationReceipt, ConfigurationFailure> {
    use ConfigurationFailure::*;
    let target = if request.method() == Method::PUT {
        let id = request
            .uri()
            .path()
            .strip_prefix("/management/v1/deployments/")
            .ok_or(InvalidRequest)?;
        let parsed = id.parse::<ulid::Ulid>().map_err(|_| InvalidRequest)?;
        if parsed.to_string() != id {
            return Err(InvalidRequest);
        }
        Some(id.to_owned())
    } else {
        None
    };
    let (key, body, permit) = read_command(&state, request).await?;
    let command = if let Some(deployment_id) = target {
        let input: Replace<'_> = serde_json::from_slice(&body).map_err(|_| InvalidRequest)?;
        if input.expected_revision < 1 {
            return Err(InvalidRequest);
        }
        ConfigurationCommand::Replace {
            deployment_id,
            expected_revision: input.expected_revision,
            config_json: input.config.get().into(),
        }
    } else {
        let input: Create<'_> = serde_json::from_slice(&body).map_err(|_| InvalidRequest)?;
        if input.activate {
            return Err(Unsupported);
        }
        ConfigurationCommand::Create {
            config_json: input.config.get().into(),
        }
    };
    let source = state.configuration.clone().ok_or(Unsupported)?;
    let observations = tokio::time::timeout(ACCEPT_TIMEOUT, source.observe(&key, &command))
        .await
        .map_err(|_| DeadlineExceeded)??;
    let receipt = accept_blocking(permit, move || {
        source.accept_observed(&key, command, observations)
    })
    .await?;
    if receipt.version != 1
        || receipt.revision < 1
        || receipt.generation < 1
        || receipt.resource_policy_revision < 1
        || receipt.accepted_at_ms < 0
        || ![&receipt.operation_id, &receipt.deployment_id]
            .iter()
            .all(|id| {
                id.parse::<ulid::Ulid>()
                    .is_ok_and(|parsed| parsed.to_string() == **id)
            })
    {
        return Err(Internal);
    }
    Ok(receipt)
}

/// Shared command budget, wire validation and body deadline for every mutation.
pub(crate) async fn read_command(
    state: &Arc<AppState>,
    request: Request,
) -> Result<(String, axum::body::Bytes, tokio::sync::OwnedSemaphorePermit), ConfigurationFailure> {
    use ConfigurationFailure::*;
    if request.uri().query().is_some() {
        return Err(InvalidRequest);
    }
    let key = single_header(&request, "idempotency-key")
        .filter(|key| identifier(key))
        .ok_or(InvalidRequest)?
        .to_owned();
    let content_type = single_header(&request, "content-type").ok_or(InvalidRequest)?;
    if !matches!(
        content_type.to_ascii_lowercase().as_str(),
        "application/json" | "application/json; charset=utf-8"
    ) {
        return Err(InvalidRequest);
    }
    if request.headers().contains_key("content-encoding") {
        return Err(InvalidRequest);
    }
    // T61 / ADR 0046: four bounded grant body readers cannot hold the
    // command slot; acquire that only after the bounded JSON shape check.
    let desktop = request
        .extensions()
        .get::<crate::ui_sessions::Principal>()
        .is_some_and(|principal| principal.desktop_scope().is_some());
    let grant_body_permit = match request.extensions().get::<crate::ui_sessions::Principal>() {
        Some(crate::ui_sessions::Principal::Desktop(grant)) => {
            Some(grant.body_permit().ok_or(QueueFull)?)
        }
        _ => None,
    };
    let body_permit = if desktop {
        Some(
            state
                .grant_budget
                .bodies
                .clone()
                .try_acquire_owned()
                .map_err(|_| QueueFull)?,
        )
    } else {
        None
    };
    let admin_permit = if desktop {
        None
    } else {
        Some(
            state
                .commands_for(false)
                .try_acquire_owned()
                .map_err(|_| QueueFull)?,
        )
    };
    let body_limit = if desktop { MAX_GRANT_BODY } else { MAX_BODY };
    let body = tokio::time::timeout(BODY_TIMEOUT, to_bytes(request.into_body(), body_limit))
        .await
        .map_err(|_| DeadlineExceeded)?
        .map_err(|error| {
            if error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                BodyTooLarge
            } else {
                InvalidRequest
            }
        })?;
    json_shape::validate(&body).map_err(|_| InvalidRequest)?;
    let permit = match admin_permit {
        Some(permit) => permit,
        None => state
            .commands_for(true)
            .try_acquire_owned()
            .map_err(|_| QueueFull)?,
    };
    drop(body_permit);
    drop(grant_body_permit);
    Ok((key, body, permit))
}

pub(crate) async fn accept_blocking<T: Send + 'static>(
    permit: tokio::sync::OwnedSemaphorePermit,
    work: impl FnOnce() -> Result<T, ConfigurationFailure> + Send + 'static,
) -> Result<T, ConfigurationFailure> {
    use ConfigurationFailure::*;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    });
    // Timeout/disconnect abandons observation, not an already-started transaction.
    tokio::time::timeout(ACCEPT_TIMEOUT, result)
        .await
        .map_err(|_| DeadlineExceeded)?
        .map_err(|_| Internal)?
}

#[cfg(test)]
mod lmcache_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn declared(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    // T45 T36 T34 (ADR 0033 §§9, 10, 13, 14): the registry refuses a host
    // for each closed code, before anything is sent, with the field it
    // concerns and a message that leads with the code; a host that can run
    // the deployment as declared, and every `auto` deployment, pass.
    #[test]
    fn lmcache_refusal_names_each_code_and_its_field() {
        let current = declared(&["heartbeats", "lmcache", "retention"]);
        let older = declared(&["heartbeats"]);
        let required = json!({"lmcache": "required"});
        let zero = json!({"retention": "zero"});
        let cases = [
            (
                &required,
                json!({"lmcache": "off"}),
                &current,
                Some(("lmcache_unavailable:host_off", "lmcache")),
            ),
            (
                &required,
                json!({"retention": "zero"}),
                &current,
                Some(("retention_zero:lmcache", "lmcache")),
            ),
            (
                &json!({"lmcache": "required", "retention": "zero"}),
                json!({}),
                &current,
                Some(("retention_zero:lmcache", "lmcache")),
            ),
            (
                &required,
                json!({}),
                &older,
                Some(("host_capability_missing:lmcache", "lmcache")),
            ),
            (
                &zero,
                json!({}),
                &older,
                Some(("host_capability_missing:retention", "retention")),
            ),
            (&required, json!({}), &current, None),
            (&zero, json!({"lmcache": "off"}), &current, None),
            (
                &json!({}),
                json!({"lmcache": "off", "retention": "zero"}),
                &older,
                None,
            ),
        ];
        for (config, host, declared, expected) in cases {
            let refusal = lmcache_refusal(config, &host, declared, "host-a");
            assert_eq!(
                refusal.as_ref().map(|(code, path, _)| (*code, *path)),
                expected,
                "{config} on {host}"
            );
            if let Some((code, path, detail)) = refusal {
                assert!(detail.starts_with(&format!("{code}: ")), "{detail}");
                assert!(
                    detail.contains("host-a") || code == "retention_zero:lmcache",
                    "{detail}"
                );
                // The deploy answers `invalid_config` with the code leading
                // the reason, which the CLI maps to exit 5.
                let failure = ConfigurationFailure::from(keystone_config::ConfigError::new(
                    keystone_config::ConfigErrorCode::UnsupportedCombination,
                    path,
                    detail,
                ));
                let ConfigurationFailure::InvalidConfigReason { path: at, reason } = failure else {
                    panic!("{code}");
                };
                assert_eq!(at, path);
                assert!(reason.contains(code), "{reason}");
            }
        }
    }
}

#[cfg(test)]
mod fixed_share_cgroup_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // T52 / SPEC §8.2: a proven tighter cgroup refuses before persistence.
    #[tokio::test]
    async fn tighter_cgroup_refuses_submission_without_deployment_or_operation() {
        for engine in ["vllm", "sglang"] {
            let directory = tempfile::Builder::new()
                .prefix("keystone-fixed-share-")
                .tempdir_in(std::env::var_os("HOME").unwrap())
                .unwrap();
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let owner = Arc::new(Mutex::new(
                OwnedCoordinatorState::open(directory.path()).unwrap(),
            ));
            let fixture: Value = serde_json::from_str(include_str!(
                "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
            ))
            .unwrap();
            let mut config = fixture["input"]["deployment"].clone();
            config.as_object_mut().unwrap().remove("resources");
            let mut host = fixture["input"]["host"].clone();
            host["runtime_profiles"]["local"]["engine"] = Value::from(engine);
            host["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
            host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
                serde_json::json!("secret://admin");
            config["engine_config"]["context_length"] = serde_json::json!(4096);
            config["engine_config"]["memory"] = serde_json::json!({"share": 0.15});
            let effective = keystone_config::effective::resolve_effective(
                &fixture["input"]["deployment"],
                &fixture["input"]["host"],
            )
            .unwrap();
            {
                let state = owner.lock().unwrap();
                state
                    .store()
                    .import_resource_policy(
                        state.session(),
                        &effective.host,
                        &[keystone_domain::resources::MemoryObservation {
                            domain: "unified".into(),
                            capacity_bytes: 100_i64 << 30,
                            available_bytes: 100_i64 << 30,
                            sampled_at_ms: 1000,
                            outside_processes: None,
                        }],
                        1000,
                    )
                    .unwrap();
            }
            let source = SharedConfigurationSource::new(owner.clone(), host, "owner")
                .unwrap()
                .with_memory_reader(Arc::new(|| {
                    let mut sample = keystone_agent::memory::parse_meminfo(
                        "MemTotal: 127926272 kB\nMemAvailable: 127926272 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                        1000,
                    )
                    .unwrap();
                    sample.memory.capacity_bytes = 100_i64 << 30;
                    sample.memory.available_bytes = 100_i64 << 30;
                    Ok(sample)
                }));
            let failure = source
                .accept(
                    "cgroup-refusal",
                    ConfigurationCommand::Create {
                        config_json: config.to_string(),
                    },
                )
                .unwrap_err();
            let response = failure.response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"]["code"], "invalid_config");
            assert_eq!(body["error"]["operation_id"], Value::Null);
            assert_eq!(body["error"]["retryable"], false);
            assert_eq!(
                body["error"]["details"]["path"],
                "engine_config.memory.share"
            );
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("fixed_share_total_exceeds_ceiling:"));
            assert!(!message.contains("fixed_share_memory_total_changed"));
            assert!(message.contains("outside the tighter memory limit"));
            assert!(message.contains("let the engine size itself"));
            let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
            assert!(snapshot.deployments.is_empty());
            assert!(snapshot.operations.is_empty());
            assert!(snapshot.reservations.is_empty());
            // The same submitted share succeeds when the injected physical
            // total fits the ceiling, even on a constrained test runner.
            let source = source.with_memory_reader(Arc::new(|| {
                keystone_agent::memory::parse_meminfo(
                    "MemTotal: 104857600 kB\nMemAvailable: 104857600 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                    1000,
                )
                .map_err(|error| error.to_string())
            }));
            let now = i64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap();
            let receipt = source
                .accept_observed(
                    "without-cgroup-refusal",
                    ConfigurationCommand::Create {
                        config_json: config.to_string(),
                    },
                    ConfigurationObservations::from([(
                        effective.host.name.clone(),
                        vec![keystone_domain::resources::MemoryObservation {
                            domain: "unified".into(),
                            capacity_bytes: 100_i64 << 30,
                            available_bytes: 100_i64 << 30,
                            sampled_at_ms: now,
                            outside_processes: None,
                        }],
                    )]),
                )
                .unwrap();
            assert!(!receipt.deployment_id.is_empty());
        }
    }
}

#[cfg(test)]
mod fixed_share_domain_tests {
    use super::*;

    // T52 / SPEC §8.2: defaulted discrete device shares size against GPU
    // memory, not the role's physical host RAM or its tighter cgroup.
    #[test]
    fn an_omitted_device_uses_the_normalized_host_default_memory_domain() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = fixture["input"]["host"].clone();
        let config = serde_json::json!({
            "runtime_profile": "local",
            "engine_config": {"memory": {"share": 0.15}}
        });
        assert!(fixed_share_uses_host_memory(&config, &host).unwrap());
        host["resource_policy"]["domains"]["unified"]["memory"] = Value::from("device");
        assert!(!fixed_share_uses_host_memory(&config, &host).unwrap());
    }
}

#[cfg(test)]
mod desktop_identifier_tests {
    // T61 / ADR 0046: the command boundary shares diagnostic printable-text
    // rules, including invisible and bidirectional format characters.
    #[test]
    fn idempotency_identifiers_reject_hidden_text() {
        for key in [
            "key\u{202e}hidden",
            "key\u{200b}hidden",
            "key\u{2066}hidden",
            "key\u{feff}hidden",
            "key\nhidden",
        ] {
            assert!(!super::identifier(key));
        }
        assert!(super::identifier("desktop-key-1"));
        assert!(super::identifier("visible-模型"));
    }
}
