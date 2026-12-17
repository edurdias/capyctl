//! ADR 0046 P1/P3/P5 / T59: allowlisted, cached-only desktop status.
use crate::{actions::OwnedActionSource, SnapshotUnavailable};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use keystone_config::{effective::DomainMemory, engine_policy::Engine};
use keystone_controller::{
    agent_sessions::{AgentSessions, HostSessionView},
    ownership::SharedCoordinatorState,
};
use keystone_domain::resources::MemoryObservation;
use keystone_store::snapshot::{ActionHint, HintedAction, LatestOperation, Snapshot};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
mod vocabulary;
pub use vocabulary::{public_grant_refusal, public_refusal};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub schema_version: u32,
    pub api_version: String,
    pub controller: Controller,
    pub cursor: String,
    pub collected_at_ms: i64,
    pub capabilities: Capabilities,
    pub hosts: Vec<Host>,
    pub deployments: Vec<Deployment>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controller {
    pub role: String,
    pub version: String,
    pub installation_id: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub projection_version: u32,
    pub cached_only: bool,
    pub watch: bool,
    pub actions: Vec<String>,
    /// ADR 0046 P4: this role issues and accepts desktop grants. Absence of
    /// this marker does not establish support.
    #[serde(default)]
    pub desktop_grants: bool,
    /// Which credential this read answered: `admin`, `session` or
    /// `desktop_grant`. A string, so a consumer reads a kind it does not
    /// know as unknown rather than failing; absent metadata is unknown.
    #[serde(default = "legacy_credential_kind")]
    pub credential_kind: String,
    /// For `desktop_grant` only: `read`, `operate` or `manage`.
    #[serde(default)]
    pub grant_scope: Option<String>,
}
fn legacy_credential_kind() -> String {
    "unknown".into()
}

/// The credential a status read was made with; what it advertises follows
/// from it, never from guessing a kind out of the verbs it may send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Credential {
    Admin,
    Session,
    Grant(keystone_store::desktop_grants::DesktopScope),
}
impl Credential {
    fn of(principal: &crate::ui_sessions::Principal) -> Self {
        match principal {
            crate::ui_sessions::Principal::Admin => Self::Admin,
            crate::ui_sessions::Principal::Session(_) => Self::Session,
            crate::ui_sessions::Principal::Desktop(grant) => Self::Grant(grant.scope()),
        }
    }
    fn kind(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Session => "session",
            Self::Grant(_) => "desktop_grant",
        }
    }
    fn scope(self) -> Option<&'static str> {
        use keystone_store::desktop_grants::DesktopScope::*;
        match self {
            Self::Grant(Read) => Some("read"),
            Self::Grant(Operate) => Some("operate"),
            Self::Grant(Manage) => Some("manage"),
            Self::Admin | Self::Session => None,
        }
    }
    /// The verbs the credential may send: a read grant none, operate the
    /// lifecycle verbs, and manage, admin and sessions Delete too.
    fn actions(self) -> Vec<String> {
        use keystone_store::desktop_grants::DesktopScope::*;
        let verbs: &[&str] = match self {
            Self::Grant(Read) => &[],
            Self::Grant(Operate) => &["start", "park", "stop"],
            Self::Grant(Manage) | Self::Admin | Self::Session => {
                &["start", "park", "stop", "delete"]
            }
        };
        verbs.iter().map(|verb| (*verb).to_owned()).collect()
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub connectivity: String,
    pub eligible_for_start: bool,
    pub start_refusal_code: Option<String>,
    pub domains: Vec<Domain>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub capacity_bytes: Option<u64>,
    pub in_use_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub reserved_bytes: Option<u64>,
    pub observation: Observation,
    pub outside_use: OutsideUse,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub observed_at_ms: Option<i64>,
    pub age_ms: Option<i64>,
    pub source: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideUse {
    pub status: String,
    pub bytes: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deployment {
    pub id: String,
    pub name: String,
    pub revision: String,
    pub engine_kind: String,
    pub api: String,
    pub hosts: Vec<String>,
    pub state: String,
    pub operation: Option<Operation>,
    pub last_problem: Option<Problem>,
    pub actions: Vec<Action>,
    pub instances: Vec<Instance>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub index: u32,
    pub host: Option<String>,
    pub state: String,
    pub operation: Option<Operation>,
    pub last_problem: Option<Problem>,
    pub actions: Vec<Action>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub kind: String,
    pub state: String,
    pub started_at_ms: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub kind: String,
    pub code: String,
    pub reason: String,
    pub action: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub action: String,
    pub allowed: bool,
    pub refusal: Option<Problem>,
}

fn problem(kind: &str, code: &str) -> Problem {
    let code = if keystone_domain::diagnostics::is_closed_code(code) && !unsafe_label(code) {
        code
    } else {
        "internal"
    };
    let (reason, action) = vocabulary::words(code).unwrap_or((
        "The model could not complete the action.",
        "Open the full UI to review the failure before trying again.",
    ));
    Problem {
        kind: kind.into(),
        code: code.into(),
        reason: reason.into(),
        action: action.into(),
    }
}

// ADR 0046 P4: admission is unchanged, but its detailed administrative
// diagnostics may contain source paths or host configuration. Grants receive
// the same status/code/retryability with the projection's fixed public text.
pub(crate) async fn grant_action_response(response: Response) -> Response {
    if response.status().is_success() {
        return response;
    }
    let status = response.status();
    let retry_after = response
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .cloned();
    let Ok(bytes) = to_bytes(response.into_body(), 1 << 20).await else {
        return crate::error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false);
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return crate::error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false);
    };
    let problem = problem(
        "refusal",
        value["error"]["code"].as_str().unwrap_or("internal"),
    );
    let mut response = (
        status,
        Json(serde_json::json!({"api_version":"1","error":{
            "code":problem.code,"message":problem.reason,
            "retryable":value["error"]["retryable"].as_bool().unwrap_or(false),
            "operation_id":null,"details":{}
        }})),
    )
        .into_response();
    if let Some(retry_after) = retry_after {
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, retry_after);
    }
    response
}

// Labels may be operator-controlled; never turn one into a path/key disclosure.
fn unsafe_label(value: &str) -> bool {
    value.contains(['/', '\\', '\n', '\r'])
        || value.starts_with("sk-")
        || value.starts_with("hf_")
        || ["secret", "token", "bearer"].iter().any(|needle| {
            value
                .as_bytes()
                .windows(needle.len())
                .any(|part| part.eq_ignore_ascii_case(needle.as_bytes()))
        })
        || value
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|s| s.len() >= 32)
}
fn label(value: &str) -> String {
    if unsafe_label(value) {
        return "[redacted]".into();
    }
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}
fn identifier(value: &str) -> String {
    // Resource domain keys can encode a host namespace; show its local id only.
    label(keystone_domain::resources::local_domain(value))
}
fn known(state: &str) -> bool {
    matches!(
        state,
        "ready"
            | "parked"
            | "stopped"
            | "failed"
            | "starting"
            | "waking"
            | "queued"
            | "parking"
            | "stopping"
            | "uncertain"
            | "reconciling"
    )
}
/// What a Park can be, for the subject it is listed on (an instance is never
/// parked on its own, so its hint carries the refusal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parking {
    /// The revision parks (or can stop its engine to park): state decides.
    Parks,
    /// The revision cannot park, and `park deployment` says so before it looks
    /// at any instance.
    Never,
    /// `restart_only` with no launch that can park: the park is refused as
    /// unsupported only once an instance is ready, and as a state conflict
    /// until then (`ordinary_lifecycle::park`).
    OnceReady,
}
fn actions(
    hints: &[ActionHint],
    state: &str,
    deployment: bool,
    fresh: bool,
    parking: Parking,
) -> Vec<Action> {
    [
        ("start", HintedAction::Start),
        ("park", HintedAction::Park),
        ("stop", HintedAction::Stop),
        ("delete", HintedAction::Delete),
    ]
    .into_iter()
    .filter(|(name, _)| deployment || *name != "delete")
    .map(|(name, action)| {
        let mut refusal = if !known(state) {
            Some("reconciliation_required")
        } else if name == "park" && parking == Parking::Never {
            Some("unsupported_capability")
        } else {
            hints.iter().find(|hint| hint.action == action).map_or(
                Some("unsupported_capability"),
                |hint| {
                    hint.refusal
                        .map(|refusal| crate::action_hints::code(action, refusal))
                },
            )
        };
        // The park's state refusals come first for a revision that restarts.
        if refusal.is_none() && name == "park" && parking == Parking::OnceReady {
            refusal = Some("unsupported_capability");
        }
        // ADR 0046 / T61: old memory can only hold back Start/Wake, never
        // Park, Stop or Delete. The handler still performs real admission.
        if refusal.is_none() && name == "start" && !fresh {
            refusal = Some("observation_stale");
        }
        Action {
            action: name.into(),
            allowed: refusal.is_none(),
            refusal: refusal.map(|code| problem("refusal", code)),
        }
    })
    .collect()
}

/// How `park deployment` treats the current revision, by the store's own
/// rule (`ordinary_lifecycle::park`). A `restart_only` revision still parks
/// where a launch can stop its engine and keep what it serves from: a group,
/// or an LMCache server that keeps its cache. A revision that does not
/// decode parks nothing.
fn parking(deployment: &keystone_store::snapshot::DeploymentSnapshot) -> Parking {
    use keystone_store::snapshot::RevisionParks;
    match deployment.revision_parks {
        Some(RevisionParks::Engine) => Parking::Parks,
        Some(RevisionParks::RestartOnly) => {
            if deployment
                .instances
                .iter()
                .filter(|instance| instance.lifecycle == "active")
                .any(|instance| {
                    instance.group.is_some()
                        || instance.lmcache.as_ref().is_some_and(|lmcache| {
                            lmcache.state == "on" && lmcache.held_kv_bytes.is_some()
                        })
                })
            {
                Parking::Parks
            } else {
                Parking::OnceReady
            }
        }
        Some(RevisionParks::Never) | None => Parking::Never,
    }
}
fn operation(value: Option<&LatestOperation>) -> Option<Operation> {
    let value =
        value.filter(|v| matches!(v.state.as_str(), "pending" | "running") && !v.given_up)?;
    Some(Operation {
        id: label(&value.id),
        kind: label(&value.kind),
        state: label(&value.state),
        started_at_ms: value.accepted_at_ms,
    })
}
fn failure(value: Option<&LatestOperation>, last_error: Option<&str>) -> Option<Problem> {
    let code = value.and_then(|v| v.error_code.as_deref()).or(last_error)?;
    Some(problem("failure", code))
}

/// Bounded process-lifetime synchronous refusals, not durable operations.
#[derive(Default)]
pub(crate) struct Refusals(Mutex<BTreeMap<(String, Option<u32>), Problem>>);
impl Refusals {
    fn update(&self, id: String, instance: Option<u32>, code: Option<&str>) {
        let Ok(mut values) = self.0.lock() else {
            return;
        };
        let key = (id, instance);
        if let Some(code) = code {
            if values.len() < 4096 || values.contains_key(&key) {
                values.insert(key, problem("refusal", code));
            }
        } else if instance.is_none() {
            values.retain(|(deployment, _), _| deployment != &key.0);
        } else {
            values.remove(&key);
        }
    }
    fn get(&self, id: &str, instance: Option<u32>) -> Option<Problem> {
        self.0.lock().ok()?.get(&(id.into(), instance)).cloned()
    }
}

/// ADR 0046 L2: refusals about the request itself, not about a deployment's
/// condition. A grant can send them for any identifier, so they are never
/// retained as a deployment's last problem. A Start for a model that is
/// running, or a Park its engine cannot do, is answered to the sender and
/// leaves the model's own state, which status already shows, as it was.
fn about_the_request(code: &str) -> bool {
    matches!(
        code,
        "desktop_scope_refused"
            | "invalid_request"
            | "unauthenticated"
            | "queue_full"
            | "desktop_action_limit"
            | "not_found"
            | "method_not_allowed"
            | "unsupported_media_type"
            | "body_too_large"
            | "deployment_already_running"
            | "unsupported_capability"
    )
}

/// Whether the deployment (and instance, when named) is on record, as the
/// status projection lists it: not deleted, with that instance row.
pub(crate) fn on_record(store: &keystone_store::Store, id: &str, instance: Option<u32>) -> bool {
    store
        .get_deployment(id)
        .ok()
        .flatten()
        .is_some_and(|row| row.kind != "deleted")
        && instance.is_none_or(|index| {
            store
                .deployment_instances(id)
                .is_ok_and(|rows| rows.iter().any(|row| row.index == index))
        })
}

/// A short store read, off the async threads. It never waits on a busy owner:
/// a refusal that arrives because the owner is occupied (a command deadline)
/// must not wait for the owner as well, so after a brief try it is not retained.
async fn recorded(source: &OwnedActionSource, id: String, instance: Option<u32>) -> bool {
    let owner = source.configuration().owned_state().clone();
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        loop {
            match owner.try_lock() {
                Ok(owner) => return on_record(owner.store(), &id, instance),
                Err(std::sync::TryLockError::WouldBlock)
                    if started.elapsed() < std::time::Duration::from_millis(100) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Track only the existing authenticated lifecycle responses. Never retain a
/// response message: it may contain paths, process diagnostics or engine text.
pub(crate) async fn track(
    State(source): State<Arc<OwnedActionSource>>,
    request: Request,
    next: Next,
) -> Response {
    if !crate::authorized(&request) {
        return next.run(request).await;
    }
    let target = request
        .uri()
        .path()
        .strip_prefix("/management/v1/deployments/")
        .and_then(|path| path.strip_suffix("/actions"))
        .and_then(|path| {
            let (id, instance) = match path.split_once("/instances/") {
                Some((id, index)) => (id, Some(index.parse::<u32>().ok()?)),
                None => (path, None),
            };
            id.parse::<ulid::Ulid>().ok()?;
            Some((id.to_owned(), instance))
        });
    let response = next.run(request).await;
    let Some((id, instance)) = target else {
        return response;
    };
    if response.status().is_success() {
        source.refusals.update(id, instance, None);
        return response;
    }
    let (parts, body) = response.into_parts();
    // Existing error envelopes are bounded; preserve bytes and headers unchanged.
    match to_bytes(body, 1 << 20).await {
        Ok(bytes) => {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(code) = value["error"]["code"].as_str() {
                    if !about_the_request(code) && recorded(&source, id.clone(), instance).await {
                        source.refusals.update(id, instance, Some(code));
                    }
                }
            }
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(_) => crate::error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false),
    }
}

struct DesktopState {
    owner: SharedCoordinatorState,
    actions: Arc<OwnedActionSource>,
    inventory: Inventory,
    reads: Arc<tokio::sync::Semaphore>,
    /// ADR 0046 M2: grants read on their own budget, not the admin and
    /// browser-session one.
    grant_reads: Arc<tokio::sync::Semaphore>,
}
enum Inventory {
    Standalone(String),
    Server(Arc<AgentSessions>),
}

pub(crate) fn standalone_router(
    owner: SharedCoordinatorState,
    actions: Arc<OwnedActionSource>,
    host: String,
) -> Router {
    router(owner, actions, Inventory::Standalone(host))
}
pub(crate) fn server_router(
    owner: SharedCoordinatorState,
    actions: Arc<OwnedActionSource>,
    sessions: Arc<AgentSessions>,
) -> Router {
    router(owner, actions, Inventory::Server(sessions))
}
fn router(
    owner: SharedCoordinatorState,
    actions: Arc<OwnedActionSource>,
    inventory: Inventory,
) -> Router {
    Router::new()
        .route(
            "/management/v1/desktop/status",
            get(read).head(crate::method_denied),
        )
        .method_not_allowed_fallback(crate::method_denied)
        .layer(middleware::from_fn(crate::authenticate))
        .with_state(Arc::new(DesktopState {
            owner,
            actions,
            inventory,
            reads: Arc::new(tokio::sync::Semaphore::new(2)),
            grant_reads: Arc::new(tokio::sync::Semaphore::new(2)),
        }))
}
async fn read(State(state): State<Arc<DesktopState>>, request: Request) -> Response {
    if request.uri().query().is_some() {
        return crate::error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    let Some(credential) = request
        .extensions()
        .get::<crate::ui_sessions::Principal>()
        .map(Credential::of)
    else {
        return crate::error(StatusCode::UNAUTHORIZED, "unauthenticated", false);
    };
    let granted = matches!(credential, Credential::Grant(_));
    if let Some(crate::ui_sessions::Principal::Desktop(grant)) =
        request.extensions().get::<crate::ui_sessions::Principal>()
    {
        if !grant.status_read() {
            return crate::error(StatusCode::TOO_MANY_REQUESTS, "queue_full", true);
        }
    }
    let budget = if granted {
        &state.grant_reads
    } else {
        &state.reads
    };
    let Ok(permit) = budget.clone().try_acquire_owned() else {
        return crate::error(StatusCode::TOO_MANY_REQUESTS, "queue_full", true);
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        collect(&state, keystone_protocol::now_unix_ms(), credential)
    })
    .await
    {
        Ok(Ok(status)) => Json(status).into_response(),
        _ => crate::error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false),
    }
}

struct DomainInput {
    id: String,
    kind: String,
    sample: Option<MemoryObservation>,
    source: &'static str,
    reserved: Option<u64>,
    outside_use: Option<u64>,
}
struct HostInput {
    id: String,
    name: String,
    connectivity: String,
    start_refusal_code: Option<&'static str>,
    domains: Vec<DomainInput>,
}
fn domain(input: DomainInput, now: i64) -> Domain {
    let sample = input.sample.filter(|s| {
        s.capacity_bytes > 0
            && s.available_bytes >= 0
            && s.available_bytes <= s.capacity_bytes
            && s.sampled_at_ms > 0
    });
    Domain {
        id: identifier(&input.id),
        kind: input.kind,
        status: if sample.is_some() {
            "available"
        } else {
            "unavailable"
        }
        .into(),
        capacity_bytes: sample.as_ref().map(|s| s.capacity_bytes as u64),
        in_use_bytes: sample
            .as_ref()
            .map(|s| (s.capacity_bytes - s.available_bytes) as u64),
        free_bytes: sample.as_ref().map(|s| s.available_bytes as u64),
        reserved_bytes: input.reserved,
        observation: Observation {
            observed_at_ms: sample.as_ref().map(|s| s.sampled_at_ms),
            age_ms: sample
                .as_ref()
                .map(|s| now.saturating_sub(s.sampled_at_ms).max(0)),
            source: if sample.is_some() {
                input.source
            } else {
                "unavailable"
            }
            .into(),
        },
        outside_use: OutsideUse {
            status: if sample.is_some() && input.outside_use.is_some() {
                "available"
            } else {
                "unavailable"
            }
            .into(),
            bytes: sample.as_ref().and(input.outside_use),
        },
    }
}

// ADR 0046: explain the existing eligibility verdict, in the specified order.
fn start_refusal(
    revoked: bool,
    session: Option<&HostSessionView>,
    drain_pending: bool,
) -> Option<&'static str> {
    if revoked {
        Some("host_policy_denied")
    } else if session.is_none_or(|s| !s.online) || session.is_some_and(|s| s.unresponsive) {
        Some("observation_stale")
    } else if session.is_some_and(|s| !s.reconciled) {
        Some("reconciliation_required")
    } else if drain_pending || session.is_some_and(|s| s.drain_pending) {
        Some("host_policy_denied")
    } else if session.is_some_and(|s| matches!(s.compatibility, "upgrade_required" | "refused")) {
        Some("host_upgrade_required")
    } else if session.is_some_and(|s| !s.eligible) {
        Some("host_ineligible")
    } else {
        None
    }
}

fn engine_kind(engine: Engine) -> &'static str {
    match engine {
        Engine::Vllm => "vllm",
        Engine::Sglang => "sglang",
        Engine::Tensorfold => "tensorfold",
        Engine::Llamacpp => "llamacpp",
        Engine::Custom => "custom",
    }
}
fn project(
    snapshot: &Snapshot,
    role: &str,
    hosts: Vec<HostInput>,
    refusals: &Refusals,
    now: i64,
    credential: Credential,
) -> Status {
    // ADR 0046 / T61: what Start admission judges. A standalone role reads its
    // host's memory itself at Start admission (host memory live, a GPU
    // through its collector), so the age of the last cached reading is no part
    // of that decision; a reading that was never obtained still is (the
    // sampler is unproven). An enrolled host's report is the only evidence the
    // server has, so it must be recent.
    let standalone = role == "standalone";
    let fresh = |instance: &keystone_store::snapshot::InstanceSnapshot| {
        let host_fresh = |id: &str| {
            hosts.iter().any(|host| {
                host.id == id
                    && host.connectivity == "online"
                    && host.start_refusal_code.is_none()
                    && !host.domains.is_empty()
                    && host.domains.iter().all(|domain| {
                        matches!(
                            domain.kind.as_str(),
                            "unified" | "discrete_gpu" | "host_ram"
                        ) && domain.sample.as_ref().is_some_and(|sample| {
                            sample.capacity_bytes > 0
                                && sample.available_bytes >= 0
                                && sample.available_bytes <= sample.capacity_bytes
                                && sample.sampled_at_ms > 0
                                && (standalone
                                    || now.saturating_sub(sample.sampled_at_ms).max(0) <= 30_000)
                        })
                    })
            })
        };
        let placed = instance.host_id.is_some()
            || instance
                .group
                .as_ref()
                .is_some_and(|group| !group.members.is_empty());
        placed
            && instance.host_id.as_deref().is_none_or(host_fresh)
            && instance
                .group
                .as_ref()
                .is_none_or(|group| group.members.iter().all(|member| host_fresh(&member.host)))
    };
    Status {
        schema_version: 1,
        api_version: "1".into(),
        controller: Controller {
            role: role.into(),
            version: keystone_controller::agent_sessions::SERVER_VERSION.into(),
            installation_id: snapshot.cursor.incarnation.clone(),
        },
        cursor: snapshot.cursor.to_string(),
        collected_at_ms: now,
        capabilities: Capabilities {
            projection_version: 1,
            cached_only: true,
            watch: true,
            actions: credential.actions(),
            desktop_grants: true,
            credential_kind: credential.kind().into(),
            grant_scope: credential.scope().map(str::to_owned),
        },
        deployments: snapshot
            .deployments
            .iter()
            .map(|d| {
                let deployment_fresh = !d.instances.is_empty() && d.instances.iter().all(&fresh);
                let instances: Vec<_> = d
                    .instances
                    .iter()
                    .map(|i| Instance {
                        id: format!("{}:{}", label(&d.id), i.index),
                        name: format!("{} #{}", label(&d.name), i.index),
                        index: i.index,
                        host: i.host_id.as_deref().map(label),
                        state: label(&i.observed_state),
                        operation: operation(i.latest_operation.as_ref()),
                        last_problem: refusals.get(&d.id, Some(i.index)).or_else(|| {
                            failure(i.latest_operation.as_ref(), i.last_error.as_deref())
                        }),
                        actions: actions(
                            &i.actions,
                            &i.observed_state,
                            false,
                            fresh(i),
                            Parking::Parks,
                        ),
                    })
                    .collect();
                // Group members are also placements; never expose their rendezvous,
                // process identities or raw group payload.
                let hosts: BTreeSet<_> = d
                    .instances
                    .iter()
                    .flat_map(|i| {
                        i.host_id.iter().chain(
                            i.group
                                .iter()
                                .flat_map(|g| g.members.iter().map(|m| &m.host)),
                        )
                    })
                    .map(|h| label(h))
                    .collect();
                Deployment {
                    id: label(&d.id),
                    name: label(&d.name),
                    revision: d.revision.clone(),
                    engine_kind: d
                        .revision_summary
                        .map_or("unavailable", |(engine, _)| engine_kind(engine))
                        .into(),
                    api: d
                        .revision_summary
                        .map_or("unavailable", |(_, api)| api.name())
                        .into(),
                    hosts: hosts.into_iter().collect(),
                    state: label(&d.observed_state),
                    operation: operation(d.latest_operation.as_ref()),
                    last_problem: refusals
                        .get(&d.id, None)
                        .or_else(|| failure(d.latest_operation.as_ref(), None)),
                    actions: actions(
                        &d.actions,
                        &d.observed_state,
                        true,
                        deployment_fresh,
                        parking(d),
                    ),
                    instances,
                }
            })
            .collect(),
        hosts: hosts
            .into_iter()
            .map(|h| Host {
                id: label(&h.id),
                name: label(&h.name),
                connectivity: h.connectivity,
                eligible_for_start: h.start_refusal_code.is_none(),
                start_refusal_code: h.start_refusal_code.map(str::to_owned),
                domains: h.domains.into_iter().map(|d| domain(d, now)).collect(),
            })
            .collect(),
    }
}

fn collect(
    state: &DesktopState,
    now: i64,
    credential: Credential,
) -> Result<Status, SnapshotUnavailable> {
    // Session inspection reads durable drain state through the owner itself.
    // Never call it while holding that same non-reentrant ownership mutex.
    let mut sessions: BTreeMap<_, _> = match &state.inventory {
        Inventory::Server(sessions) => sessions
            .snapshot()
            .into_iter()
            .map(|session| (session.host_id.clone(), session))
            .collect(),
        Inventory::Standalone(_) => BTreeMap::new(),
    };
    let owner = state.owner.lock().map_err(|_| SnapshotUnavailable)?;
    let store = owner.store();
    let snapshot = store.snapshot().map_err(|_| SnapshotUnavailable)?;
    // Aggregate once, not once per domain or deployment. Legacy uncertainty is
    // null rather than a fabricated zero. Host-KV bytes are part of bytes.
    let mut reserved: BTreeMap<&str, Option<u64>> = BTreeMap::new();
    for allocation in snapshot.reservations.iter().flat_map(|r| &r.allocations) {
        let total = reserved.entry(&allocation.domain).or_insert(Some(0));
        *total = total.and_then(|n| n.checked_add(allocation.bytes.parse::<u64>().ok()?));
    }
    let legacy_unknown = snapshot
        .legacy_reservations
        .iter()
        .any(|r| r.domain_id.is_none());
    for allocation in &snapshot.legacy_reservations {
        if let Some(id) = &allocation.domain_id {
            let total = reserved.entry(id).or_insert(Some(0));
            *total = total.and_then(|n| n.checked_add(allocation.bytes.parse::<u64>().ok()?));
        }
    }
    let role = match &state.inventory {
        Inventory::Standalone(_) => "standalone",
        Inventory::Server(_) => "server",
    };
    let inventory: Vec<_> = match &state.inventory {
        Inventory::Standalone(id) => vec![(id.clone(), id.clone(), "online", None)],
        Inventory::Server(_) => store
            .enrolled_hosts()
            .map_err(|_| SnapshotUnavailable)?
            .into_iter()
            .map(|h| {
                let session = sessions.remove(&h.host_id);
                let connectivity = if h.revoked {
                    "revoked"
                } else if session.as_ref().is_some_and(|s| s.online) {
                    "online"
                } else {
                    "offline"
                };
                (h.host_id, h.host_name, connectivity, session)
            })
            .collect(),
    };
    if inventory.len() > 4096 {
        return Err(SnapshotUnavailable);
    }
    let cache = owner.observations();
    let mut hosts = Vec::with_capacity(inventory.len());
    for (id, name, connectivity, session) in inventory {
        // Policy supplies domain kind even when no observation has ever arrived.
        let policy = store
            .resource_policy(&id)
            .map_err(|_| SnapshotUnavailable)?;
        let samples = match &state.inventory {
            Inventory::Standalone(_) => cache.for_host(&id),
            Inventory::Server(_) => Vec::new(),
        };
        let drain_pending = store
            .host_drain_pending(&id)
            .map_err(|_| SnapshotUnavailable)?;
        let start_refusal_code = match &state.inventory {
            Inventory::Server(_) => {
                start_refusal(connectivity == "revoked", session.as_ref(), drain_pending)
            }
            Inventory::Standalone(_) => {
                // Existing standalone inventory treats the embedded host as
                // reconciled. There is no global instance-reconciliation gate;
                // reuse only the start handler's missing-policy guard and drain.
                if policy.is_none() {
                    Some("reconciliation_required")
                } else if drain_pending {
                    Some("host_policy_denied")
                } else {
                    None
                }
            }
        };
        let mut domains = Vec::new();
        if let Some(policy) = policy {
            for (key, policy) in policy.controls.domains {
                let local = keystone_domain::resources::local_domain(&key);
                // Memory and outside-use bytes are copied under one cache lock;
                // never pair a retained age with a concurrent sample's aggregate.
                let (sample, outside_use) = match &state.inventory {
                    Inventory::Standalone(_) => samples
                        .iter()
                        .find(|(s, _)| s.domain == key || s.domain == local)
                        .cloned(),
                    Inventory::Server(_) => session
                        .as_ref()
                        .and_then(|s| {
                            s.domains
                                .iter()
                                .find(|d| d.domain_id == local || d.domain_id == key)
                        })
                        .map(|d| {
                            (
                                MemoryObservation {
                                    domain: key.clone(),
                                    capacity_bytes: d.capacity_bytes,
                                    available_bytes: d.available_bytes,
                                    sampled_at_ms: d.observed_at_unix_ms,
                                    outside_processes: None,
                                },
                                // Remote reports have no qualified attribution.
                                None,
                            )
                        }),
                }
                .map_or((None, None), |(sample, outside)| (Some(sample), outside));
                domains.push(DomainInput {
                    id: local.into(),
                    kind: match policy.memory {
                        DomainMemory::Unified => "unified",
                        DomainMemory::Distinct => "host_ram",
                        DomainMemory::Device => "discrete_gpu",
                    }
                    .into(),
                    sample,
                    source: if role == "server" {
                        "host_report"
                    } else {
                        "controller_observation"
                    },
                    reserved: if legacy_unknown {
                        None
                    } else {
                        reserved.get(key.as_str()).copied().unwrap_or(Some(0))
                    },
                    outside_use,
                });
                if domains.len() > 4096 {
                    return Err(SnapshotUnavailable);
                }
            }
        }
        hosts.push(HostInput {
            id,
            name,
            connectivity: connectivity.into(),
            start_refusal_code,
            domains,
        });
    }
    Ok(project(
        &snapshot,
        role,
        hosts,
        &state.actions.refusals,
        now,
        credential,
    ))
}

#[cfg(test)]
#[path = "desktop/tests.rs"]
mod tests;

#[cfg(test)]
mod grant_response_tests {
    use super::*;
    // T61: ordinary admission refusals must not disclose configuration through
    // an operate grant, even though the privileged handler keeps its details.
    #[tokio::test]
    async fn grant_action_diagnostics_use_only_projection_vocabulary() {
        let response = crate::configuration::ConfigurationFailure::HostIneligible(
            "/private/model/path secret diagnostic".into(),
        )
        .response();
        let status = response.status();
        let response = grant_action_response(response).await;
        assert_eq!(response.status(), status);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(!text.contains("/private") && !text.contains("secret diagnostic"));
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], "host_ineligible");
        assert_eq!(value["error"]["details"], serde_json::json!({}));
    }
}
