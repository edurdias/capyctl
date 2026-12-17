//! ADR 0046 P4 / T61: hash-only local grants, sharing the session store and
//! credential-rotation boundary. No bearer secret is retained after issuance.
use crate::ui_sessions::SessionStore;
use crate::{error, ui_sessions::Principal};
use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
#[cfg(test)]
use keystone_store::Store;
use keystone_store::{
    desktop_grants::{DesktopGrant, DesktopScope},
    ui_sessions::{Digest, LAST_SEEN_INTERVAL_MS},
    StoreError,
};
use rand_core::{OsRng, RngCore};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::sync::{Arc, Mutex, RwLock};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, OwnedSemaphorePermit, Semaphore};

pub(crate) const TOKEN_PREFIX: &str = "desktop_";
/// ADR 0046 L6: every authenticated grant request scans this table, so its
/// size is bounded; issuing past it is a typed refusal.
pub(crate) const MAX_GRANTS: usize = 16;
/// ADR 0046 M2: event streams one grant may hold at once.
const STREAMS_PER_GRANT: usize = 2;
pub(crate) enum Attempt {
    Action,
    Stream,
}
/// ADR 0046 M1: failed grant authentications are throttled, never a lockout.
/// At most this many failing requests wait out the delay together; the others
/// are refused at once with `Retry-After`. A valid token never takes a slot.
const FAILURE_SLOTS: usize = 4;
const FAILURE_DELAY: Duration = Duration::from_millis(250);
/// One presented token may fail this often per window before it alone is
/// refused with `Retry-After`; keyed by its digest in a bounded map, so one
/// stale token cannot starve another.
const TOKEN_FAILURE_LIMIT: u32 = 8;
const TOKEN_FAILURE_WINDOW: Duration = Duration::from_secs(60);
const TOKEN_FAILURE_ENTRIES: usize = 256;

/// ADR 0046 M2: capacity that only grants draw on, so a grant cannot take
/// reads, event streams or command slots from the admin token or a browser
/// session. Each router owns one, beside its own admin and session budgets.
/// Reads cover every stream's one poll in flight plus two one-shot reads, so a
/// grant's own streams never end each other with `queue_full`.
pub(crate) struct GrantBudget {
    pub(crate) reads: Arc<Semaphore>,
    pub(crate) streams: Arc<Semaphore>,
    pub(crate) commands: Arc<Semaphore>,
    pub(crate) bodies: Arc<Semaphore>,
}
const GRANT_STREAMS: usize = 4;
impl GrantBudget {
    pub(crate) fn new() -> Self {
        Self {
            reads: Arc::new(Semaphore::new(GRANT_STREAMS + 2)),
            streams: Arc::new(Semaphore::new(GRANT_STREAMS)),
            commands: Arc::new(Semaphore::new(1)),
            bodies: Arc::new(Semaphore::new(4)),
        }
    }
}

#[derive(Clone)]
pub struct DesktopPrincipal {
    id: String,
    name: Arc<str>,
    scope: DesktopScope,
    streams: Arc<Semaphore>,
    grants: Arc<Grants>,
    limits: Arc<Mutex<GrantLimits>>,
    body: Arc<Semaphore>,
}
impl DesktopPrincipal {
    pub(crate) fn scope(&self) -> DesktopScope {
        self.scope
    }
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    /// One of this grant's [`STREAMS_PER_GRANT`] stream slots, if one is free.
    pub(crate) fn stream_permit(&self) -> Option<OwnedSemaphorePermit> {
        self.streams.clone().try_acquire_owned().ok()
    }
    pub(crate) fn body_permit(&self) -> Option<OwnedSemaphorePermit> {
        self.body.clone().try_acquire_owned().ok()
    }
    pub(crate) fn audit_attempt(&self) -> Result<(), crate::configuration::ConfigurationFailure> {
        self.limits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .audit(Instant::now())
    }
    pub(crate) fn audit_available(&self) -> Result<(), crate::configuration::ConfigurationFailure> {
        self.limits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .audit_check(Instant::now())
    }
    pub(crate) fn attempt(
        &self,
        kind: Attempt,
    ) -> Result<(), crate::configuration::ConfigurationFailure> {
        let mut limits = self.limits.lock().unwrap_or_else(|p| p.into_inner());
        let (window, limit) = match kind {
            Attempt::Action => (&mut limits.action_requests, 64),
            Attempt::Stream => (&mut limits.stream_opens, 8),
        };
        take(window, limit, Duration::from_secs(60), Instant::now())
    }
    pub(crate) fn status_read(&self) -> bool {
        self.limits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status(Instant::now())
    }
    pub(crate) fn is_active(&self) -> bool {
        self.grants
            .table
            .read()
            .is_ok_and(|table| table.iter().any(|entry| entry.grant.id == self.id))
    }
    pub(crate) async fn revoked(&self) {
        // Subscribe before checking membership, exactly as browser sessions do.
        let mut changes = self.grants.revocations.subscribe();
        loop {
            if !self.is_active() {
                return;
            }
            if matches!(
                changes.recv().await,
                Err(broadcast::error::RecvError::Closed)
            ) {
                return;
            }
        }
    }
}

struct Entry {
    digest: Digest,
    grant: DesktopGrant,
    name: Arc<str>,
    streams: Arc<Semaphore>,
    limits: Arc<Mutex<GrantLimits>>,
    body: Arc<Semaphore>,
}
impl Entry {
    fn new(digest: Digest, grant: DesktopGrant) -> Self {
        Self {
            digest,
            name: Arc::from(grant.name.as_str()),
            grant,
            streams: Arc::new(Semaphore::new(STREAMS_PER_GRANT)),
            limits: Arc::new(Mutex::new(GrantLimits::default())),
            body: Arc::new(Semaphore::new(1)),
        }
    }
}

/// T61 / ADR 0046: shared by every principal clone and router using this grant.
/// Request and stream windows cover work that never reaches the audit log.
struct GrantLimits {
    audits: VecDeque<Instant>,
    reads: VecDeque<Instant>,
    action_requests: VecDeque<Instant>,
    stream_opens: VecDeque<Instant>,
}
impl Default for GrantLimits {
    fn default() -> Self {
        Self {
            audits: VecDeque::with_capacity(2_000),
            reads: VecDeque::new(),
            action_requests: VecDeque::new(),
            stream_opens: VecDeque::new(),
        }
    }
}
/// Drop expired entries before admission. A refused attempt never extends its
/// window. Only work admitted to the window allocates a record.
fn take(
    window: &mut VecDeque<Instant>,
    limit: usize,
    span: Duration,
    now: Instant,
) -> Result<(), crate::configuration::ConfigurationFailure> {
    while window
        .front()
        .is_some_and(|at| now.duration_since(*at) >= span)
    {
        window.pop_front();
    }
    if window.len() == limit {
        let remaining = span - now.duration_since(window[0]);
        return Err(
            crate::configuration::ConfigurationFailure::DesktopBurstLimit {
                retry_after_secs: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
            },
        );
    }
    window.push_back(now);
    Ok(())
}

impl GrantLimits {
    fn audit_check(
        &mut self,
        now: Instant,
    ) -> Result<(), crate::configuration::ConfigurationFailure> {
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        while self
            .audits
            .front()
            .is_some_and(|at| now.duration_since(*at) >= week)
        {
            self.audits.pop_front();
        }
        if self.audits.len() >= 2_000 {
            let elapsed = now.duration_since(*self.audits.front().expect("full audit window"));
            return Err(
                crate::configuration::ConfigurationFailure::DesktopActionLimit {
                    retry_after_secs: (week - elapsed).as_secs() + 1,
                },
            );
        }
        if self.audits.len() >= 8 {
            let oldest = self.audits[self.audits.len() - 8];
            let elapsed = now.duration_since(oldest);
            let minute = Duration::from_secs(60);
            if elapsed < minute {
                return Err(
                    crate::configuration::ConfigurationFailure::DesktopBurstLimit {
                        retry_after_secs: (minute - elapsed).as_secs() + 1,
                    },
                );
            }
        }
        Ok(())
    }
    fn audit(&mut self, now: Instant) -> Result<(), crate::configuration::ConfigurationFailure> {
        self.audit_check(now)?;
        self.audits.push_back(now);
        Ok(())
    }
    fn status(&mut self, now: Instant) -> bool {
        take(&mut self.reads, 8, Duration::from_secs(1), now).is_ok()
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use crate::configuration::ConfigurationFailure;

    // T61 / ADR 0046: rolling limits reset on a synthetic monotonic clock;
    // refused attempts do not consume another grant's allowance.
    #[test]
    fn rolling_action_and_status_limits_are_independent_and_bounded() {
        let start = Instant::now();
        let mut limits = GrantLimits::default();
        for _ in 0..8 {
            assert_eq!(limits.audit(start), Ok(()));
            assert!(limits.status(start));
        }
        assert_eq!(
            limits.audit(start),
            Err(ConfigurationFailure::DesktopBurstLimit {
                retry_after_secs: 61
            })
        );
        assert_eq!(
            limits.audit(start + Duration::from_secs(30)),
            Err(ConfigurationFailure::DesktopBurstLimit {
                retry_after_secs: 31
            })
        );
        assert!(!limits.status(start));
        assert!(limits.status(start + Duration::from_secs(1)));
        assert_eq!(limits.audit(start + Duration::from_secs(60)), Ok(()));
        let mut other = GrantLimits::default();
        assert_eq!(other.audit(start), Ok(()));
        for index in 9..2_000 {
            assert_eq!(
                limits.audit(start + Duration::from_secs(index * 60)),
                Ok(())
            );
        }
        assert_eq!(limits.audits.len(), 2_000);
        assert_eq!(
            limits.audit(start + Duration::from_secs(2_001 * 60)),
            Err(ConfigurationFailure::DesktopActionLimit {
                retry_after_secs: (7 * 24 * 60 * 60) - (2_001 * 60) + 1,
            })
        );
        assert_eq!(
            limits.audit(start + Duration::from_secs(7 * 24 * 60 * 60)),
            Ok(())
        );
        assert!(limits.audits.len() <= 2_000);
        assert_eq!(GrantLimits::default().audit(start), Ok(()));
    }

    // T61 / ADR 0046: seed only private monotonic history, then traverse the
    // full standalone composition's bearer authentication, grant middleware
    // and canonical response. No lowered limit or thousands of audit writes.
    #[tokio::test]
    async fn weekly_full_compose_refusal_preserves_retry_after_without_planting_a_problem() {
        use axum::{body::Body, extract::connect_info::MockConnectInfo, http::Request};
        use keystone_controller::{
            coordinator::{CoordinatorOptions, OwnedCoordinator, ServiceClock, ServiceObservation},
            OwnedCoordinatorState,
        };
        use std::os::unix::fs::PermissionsExt;
        use tower::ServiceExt;
        struct NoObservations;
        impl ServiceObservation for NoObservations {
            fn observe(&self, _: String) -> keystone_controller::coordinator::ObservationFuture {
                Box::pin(async { Ok(Vec::new()) })
            }
        }
        let fixture = keystone_testkit::fixture::owned_source().await;
        let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("srv.sqlite3");
        std::fs::copy(fixture.dir.path().join("srv.sqlite3"), &path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
        let clock: ServiceClock = Arc::new(|| Ok(1900));
        let worker = OwnedCoordinator::spawn_resolved(
            owner.clone(),
            Arc::new(NoObservations),
            clock.clone(),
            CoordinatorOptions::default(),
            keystone_testkit::fake_bindings(
                clock,
                dir.path().join("logs"),
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime"),
            ),
            keystone_testkit::fake_tools_factory(),
        )
        .unwrap();
        let document: serde_json::Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let configuration = Arc::new(
            crate::configuration::SharedConfigurationSource::new(
                owner.clone(),
                document["input"]["host"].clone(),
                "owner",
            )
            .unwrap(),
        );
        let actions = Arc::new(
            crate::actions::OwnedActionSource::new(configuration, worker.commands()).unwrap(),
        );
        const ADMIN: &str = "management-credential-012345678901234567890";
        let verifier = crate::ui_sessions::SessionVerifier::open(
            crate::ManagementCredentials::from_trusted_resolver(
                ADMIN,
                "inference-credential-0123456789012345678901",
            )
            .unwrap(),
            Store::open_in_memory().unwrap(),
        )
        .unwrap();
        let grants = verifier.grants.clone();
        let installations = keystone_controller::installation_gate::EmbeddedInstallations::new();
        let host = document["input"]["host"].clone();
        let router = crate::compose::standalone(
            verifier,
            None,
            crate::compose::StandaloneRoutes {
                ui: Router::new(),
                playground: crate::playground::router(Router::new()),
                actions,
                check_sources: Arc::new(crate::check::UnavailableSources),
                host_admin: Arc::new(crate::host_admin::UnavailableHostAdmin),
                host_names: vec!["lab".into(), "standalone".into()],
                installations: installations.clone(),
                engine_logs: crate::engine_log::StandaloneEngineLogs::new(
                    owner.clone(),
                    dir.path().join("logs"),
                ),
                owner,
                host: crate::hosts::StandaloneHost {
                    host_id: "lab".into(),
                    document: Arc::new(move || host.clone()),
                    installations,
                    domains: Arc::new(|| Box::pin(async { Vec::new() })),
                    memory_warnings: Arc::new(std::sync::OnceLock::from(Vec::new())),
                },
                latency: Arc::new(|_: Option<&str>| serde_json::json!({"api_version": "1"})),
                load: Arc::new(|_: Option<&str>| {
                    crate::metrics::LoadRead::Report(serde_json::json!({"api_version": "1"}))
                }),
                inference_listener: Arc::new(
                    crate::inference_listener::InferenceListenerView::default(),
                ),
            },
        )
        .layer(MockConnectInfo(crate::compose::ManagementPeer {
            peer: "127.0.0.1:50000".parse().unwrap(),
            local: Some("127.0.0.1:7443".parse().unwrap()),
        }));
        let (token, _) = grants
            .issue("weekly".into(), DesktopScope::Operate)
            .await
            .ok()
            .unwrap();
        let Resolution::Accepted(grant) = grants.resolve(&token, 0) else {
            panic!("issued grant resolves");
        };
        for (weekly, expected_code, expected_reason) in [
            (false, "queue_full", "Keystone is busy with other requests."),
            (
                true,
                "desktop_action_limit",
                "Too many actions from this desktop permission this week.",
            ),
        ] {
            {
                let mut limits = grant.limits.lock().unwrap();
                limits.audits.clear();
                let now = Instant::now();
                if weekly {
                    let start = now - Duration::from_secs(2_000 * 60);
                    limits
                        .audits
                        .extend((0..2_000).map(|index| start + Duration::from_secs(index * 60)));
                } else {
                    limits.audits.extend(std::iter::repeat_n(now, 8));
                }
            }
            let request = Request::builder()
                .method("POST")
                .uri(format!(
                    "/management/v1/deployments/{}/actions",
                    fixture.fence.deployment_id
                ))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("idempotency-key", "budget-refusal")
                .body(Body::from(r#"{"expected_revision":1,"action":"stop"}"#))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            let retry_after: u64 = response.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            if weekly {
                assert!(retry_after > 5 * 24 * 60 * 60 && retry_after <= 7 * 24 * 60 * 60);
            } else {
                assert!((1..=61).contains(&retry_after));
            }
            let value: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(value["error"]["code"], expected_code);
            assert_eq!(value["error"]["retryable"], true);
            assert_eq!(value["error"]["message"], expected_reason);
            for credential in [ADMIN, token.as_str()] {
                let request = Request::builder()
                    .uri("/management/v1/desktop/status")
                    .header("authorization", format!("Bearer {credential}"))
                    .body(Body::empty())
                    .unwrap();
                let response = router.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let value: serde_json::Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                        .unwrap();
                let row = value["deployments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["id"] == fixture.fence.deployment_id)
                    .unwrap();
                assert!(row["last_problem"].is_null(), "{row}");
                assert!(
                    row["instances"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|instance| instance["last_problem"].is_null()),
                    "{row}"
                );
            }
        }
    }
}
/// Failed-authentication throttle (ADR 0046 M1).
struct Failures {
    slots: Arc<Semaphore>,
    /// Per presented-token digest: window start on the monotonic clock, count.
    tokens: Mutex<HashMap<Digest, (Instant, u32)>>,
}
pub(crate) enum Resolution {
    Accepted(DesktopPrincipal),
    /// No grant has this token; carries the digest of what was presented.
    Unknown(Digest),
}
/// How a failed grant authentication is answered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    Unauthenticated,
    Limited { retry_after_secs: u64 },
}
pub(crate) enum IssueError {
    Limit,
    NameTaken,
    Internal,
}
pub(crate) struct Grants {
    store: Arc<Mutex<SessionStore>>,
    fingerprint: Digest,
    // A complete scan uses constant-time digest comparison, not HashMap's Eq.
    table: RwLock<Vec<Entry>>,
    failures: Failures,
    revocations: broadcast::Sender<()>,
}
impl Grants {
    pub(crate) fn open(
        store: Arc<Mutex<SessionStore>>,
        fingerprint: Digest,
    ) -> Result<Arc<Self>, StoreError> {
        let table = {
            let store = store.lock().unwrap_or_else(|p| p.into_inner());
            store.sweep_desktop_grants(&fingerprint)?;
            store.desktop_grant_digests()?
        };
        Ok(Arc::new(Self {
            store,
            fingerprint,
            table: RwLock::new(
                table
                    .into_iter()
                    .map(|(digest, grant)| Entry::new(digest, grant))
                    .collect(),
            ),
            failures: Failures {
                slots: Arc::new(Semaphore::new(FAILURE_SLOTS)),
                tokens: Mutex::new(HashMap::new()),
            },
            revocations: broadcast::channel(64).0,
        }))
    }

    /// Look the token up first: a match is never charged to any failure
    /// budget. A failure is answered by [`Grants::reject`].
    pub(crate) fn resolve(self: &Arc<Self>, token: &str, now: i64) -> Resolution {
        let presented: Digest = Sha256::digest(token.as_bytes()).into();
        let Some(digest) = token_digest(token) else {
            return Resolution::Unknown(presented);
        };
        let (id, name, scope, streams, limits, body, due) = {
            let table = self.table.read().unwrap_or_else(|p| p.into_inner());
            let mut found = None;
            for (index, entry) in table.iter().enumerate() {
                if digest_matches(&entry.digest, &digest) {
                    found = Some(index);
                }
            }
            let Some(entry) = found.map(|index| &table[index]) else {
                return Resolution::Unknown(presented);
            };
            (
                entry.grant.id.clone(),
                Arc::clone(&entry.name),
                entry.grant.scope,
                entry.streams.clone(),
                entry.limits.clone(),
                entry.body.clone(),
                last_use_due(&entry.grant, now),
            )
        };
        if due {
            let mut table = self.table.write().unwrap_or_else(|p| p.into_inner());
            if let Some(grant) = table
                .iter_mut()
                .map(|entry| &mut entry.grant)
                .find(|grant| grant.id == id)
                .filter(|grant| last_use_due(grant, now))
            {
                grant.last_used_at_ms = Some(now);
                // Update the cache before scheduling, bounding writes to one/minute
                // per grant even when many status reads arrive concurrently.
                let (store, id) = (self.store.clone(), id.clone());
                tokio::task::spawn_blocking(move || {
                    if let Ok(store) = store.lock() {
                        let _ = store.record_desktop_grant_used(&id, now);
                    }
                });
            }
        }
        Resolution::Accepted(DesktopPrincipal {
            id,
            name,
            scope,
            streams,
            limits,
            body,
            grants: self.clone(),
        })
    }

    /// ADR 0046 M1: answer a failed authentication as a throttle. Failing
    /// requests are served a few at a time after a short delay; past that, or
    /// when one token keeps failing, they are refused with `Retry-After`.
    /// Only the monotonic clock is used.
    pub(crate) async fn reject(&self, presented: Digest) -> Rejection {
        self.reject_at(presented, Instant::now(), FAILURE_DELAY)
            .await
    }
    async fn reject_at(&self, presented: Digest, now: Instant, delay: Duration) -> Rejection {
        {
            let mut tokens = self
                .failures
                .tokens
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if tokens.len() >= TOKEN_FAILURE_ENTRIES && !tokens.contains_key(&presented) {
                tokens.retain(|_, (since, _)| now.duration_since(*since) < TOKEN_FAILURE_WINDOW);
            }
            if let Some((since, count)) = tokens.get_mut(&presented) {
                let elapsed = now.duration_since(*since);
                if elapsed >= TOKEN_FAILURE_WINDOW {
                    (*since, *count) = (now, 0);
                } else if *count >= TOKEN_FAILURE_LIMIT {
                    return Rejection::Limited {
                        retry_after_secs: (TOKEN_FAILURE_WINDOW - elapsed).as_secs() + 1,
                    };
                }
                *count += 1;
            } else if tokens.len() < TOKEN_FAILURE_ENTRIES {
                tokens.insert(presented, (now, 1));
            }
        }
        let Ok(slot) = self.failures.slots.clone().try_acquire_owned() else {
            return Rejection::Limited {
                retry_after_secs: 1,
            };
        };
        tokio::time::sleep(delay).await;
        drop(slot);
        Rejection::Unauthenticated
    }

    fn list(&self) -> Vec<DesktopGrant> {
        let mut grants: Vec<_> = self
            .table
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|entry| entry.grant.clone())
            .collect();
        grants.sort_by(|a, b| (a.created_at_ms, &a.id).cmp(&(b.created_at_ms, &b.id)));
        grants
    }

    async fn issue(
        self: &Arc<Self>,
        name: String,
        scope: DesktopScope,
    ) -> Result<(String, DesktopGrant), IssueError> {
        let mut random = [0_u8; 32];
        OsRng
            .try_fill_bytes(&mut random)
            .map_err(|_| IssueError::Internal)?;
        let token = format!("{TOKEN_PREFIX}{}", hex::encode(random));
        let digest: Digest = Sha256::digest(token.as_bytes()).into();
        let grants = self.clone();
        let grant = tokio::task::spawn_blocking(move || {
            let store = grants.store.lock().map_err(|_| IssueError::Internal)?;
            let mut table = grants.table.write().map_err(|_| IssueError::Internal)?;
            if table.iter().any(|entry| entry.grant.name == name) {
                return Err(IssueError::NameTaken);
            }
            if table.len() >= MAX_GRANTS {
                return Err(IssueError::Limit);
            }
            let grant = store
                .issue_desktop_grant(
                    &digest,
                    &grants.fingerprint,
                    &name,
                    scope,
                    crate::ui_sessions::now_ms(),
                )
                .map_err(|_| IssueError::Internal)?;
            table.push(Entry::new(digest, grant.clone()));
            Ok(grant)
        })
        .await
        .map_err(|_| IssueError::Internal)??;
        Ok((token, grant))
    }

    async fn revoke(self: &Arc<Self>, name_or_id: Option<String>) -> Result<usize, ()> {
        let grants = self.clone();
        tokio::task::spawn_blocking(move || {
            let store = grants.store.lock().map_err(|_| ())?;
            let mut table = grants.table.write().map_err(|_| ())?;
            let count = if let Some(key) = name_or_id {
                let count = usize::from(store.revoke_desktop_grant(&key).map_err(|_| ())?);
                table.retain(|entry| entry.grant.id != key && entry.grant.name != key);
                count
            } else {
                let count = store.revoke_all_desktop_grants().map_err(|_| ())?;
                table.clear();
                count
            };
            let _ = grants.revocations.send(());
            Ok(count)
        })
        .await
        .map_err(|_| ())?
    }
}

fn last_use_due(grant: &DesktopGrant, now: i64) -> bool {
    grant
        .last_used_at_ms
        .is_none_or(|last| now.saturating_sub(last) >= LAST_SEEN_INTERVAL_MS)
}

// T61: security comparison is explicit and shared by every grant lookup.
fn digest_matches(left: &Digest, right: &Digest) -> bool {
    bool::from(left.ct_eq(right))
}
fn token_digest(token: &str) -> Option<Digest> {
    let random = token.strip_prefix(TOKEN_PREFIX)?;
    (random.len() == 64
        && random
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| Sha256::digest(token.as_bytes()).into())
}

pub(crate) fn router(grants: Arc<Grants>) -> Router {
    Router::new()
        .route("/management/v1/desktop/grants", get(list).post(issue))
        .route(
            "/management/v1/desktop/grants/{name_or_id}/revoke",
            post(revoke),
        )
        .route("/management/v1/desktop/grants/revoke-all", post(revoke_all))
        .with_state(grants)
}
fn admin(request: &Request) -> bool {
    matches!(
        request.extensions().get::<Principal>(),
        Some(Principal::Admin)
    )
}
async fn body(request: Request) -> Result<axum::body::Bytes, ()> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        to_bytes(request.into_body(), 1024),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    name: Option<String>,
    scope: DesktopScope,
}
async fn issue(State(grants): State<Arc<Grants>>, request: Request) -> Response {
    if !admin(&request) {
        return error(StatusCode::FORBIDDEN, "admin_required", false);
    }
    if request.uri().query().is_some() {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    let Ok(bytes) = body(request).await else {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    };
    let Ok(command) = serde_json::from_slice::<Issue>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    };
    let name = command
        .name
        .unwrap_or_else(|| format!("desktop-{}", ulid::Ulid::new()));
    if name.is_empty()
        || matches!(name.as_str(), "." | "..")
        || name.len() > 128
        || name.trim() != name
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        || name.parse::<ulid::Ulid>().is_ok()
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    match grants.issue(name, command.scope).await {
        Ok((token, grant)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "api_version":"1", "grant":view(&grant), "token":token,
            })),
        )
            .into_response(),
        Err(IssueError::Limit) => error(StatusCode::CONFLICT, "desktop_grant_limit", false),
        Err(IssueError::NameTaken) => {
            error(StatusCode::CONFLICT, "desktop_grant_name_taken", false)
        }
        Err(IssueError::Internal) => error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false),
    }
}
fn view(grant: &DesktopGrant) -> serde_json::Value {
    serde_json::json!({"id":grant.id,"name":grant.name,"scope":grant.scope,
        "created_at_ms":grant.created_at_ms,"last_used_at_ms":grant.last_used_at_ms})
}
async fn list(State(grants): State<Arc<Grants>>, request: Request) -> Response {
    if !admin(&request) {
        return error(StatusCode::FORBIDDEN, "admin_required", false);
    }
    if request.uri().query().is_some() || !matches!(body(request).await, Ok(b) if b.is_empty()) {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    Json(serde_json::json!({"api_version":"1","grants":grants.list().iter().map(view).collect::<Vec<_>>()})).into_response()
}
async fn revoke(
    State(grants): State<Arc<Grants>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    request: Request,
) -> Response {
    if !admin(&request) {
        return error(StatusCode::FORBIDDEN, "admin_required", false);
    }
    let Ok(Path(key)) = path else {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    };
    revoke_command(grants, Some(key), request).await
}
async fn revoke_all(State(grants): State<Arc<Grants>>, request: Request) -> Response {
    if !admin(&request) {
        return error(StatusCode::FORBIDDEN, "admin_required", false);
    }
    revoke_command(grants, None, request).await
}
async fn revoke_command(grants: Arc<Grants>, key: Option<String>, request: Request) -> Response {
    if request.uri().query().is_some() || !matches!(body(request).await, Ok(b) if b.is_empty()) {
        return error(StatusCode::BAD_REQUEST, "invalid_request", false);
    }
    let all = key.is_none();
    match grants.revoke(key).await {
        Ok(count) => Json(serde_json::json!({"api_version":"1","revoked":if all { serde_json::json!(count) } else { serde_json::json!(count > 0) }})).into_response(),
        Err(()) => error(StatusCode::INTERNAL_SERVER_ERROR, "internal", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // T61 / ADR 0046: a grant shares one body reader across authenticated
    // principal clones, without borrowing another grant's body allowance.
    #[tokio::test]
    async fn body_allowance_is_shared_only_with_the_same_grant() {
        let grants = Grants::open(
            Arc::new(Mutex::new(SessionStore::Direct(
                Store::open_in_memory().unwrap(),
            ))),
            [1; 32],
        )
        .unwrap();
        let (first, _) = grants
            .issue("first".into(), DesktopScope::Operate)
            .await
            .ok()
            .unwrap();
        let (second, _) = grants
            .issue("second".into(), DesktopScope::Operate)
            .await
            .ok()
            .unwrap();
        let resolve = |token: &str| match grants.resolve(token, 0) {
            Resolution::Accepted(principal) => principal,
            Resolution::Unknown(_) => panic!("issued grant resolves"),
        };
        let repeated = resolve(&first);
        let first = resolve(&first);
        let held = first.body_permit().unwrap();
        assert!(first.clone().body_permit().is_none());
        assert!(repeated.body_permit().is_none());
        assert!(resolve(&second).body_permit().is_some());
        drop(held);
        assert!(first.body_permit().is_some());
    }
    // T61: comparison uses subtle::ConstantTimeEq by construction, not timing.
    #[test]
    fn digest_comparison_and_token_grammar() {
        assert!(digest_matches(&[7; 32], &[7; 32]));
        for index in 0..32 {
            let mut different = [7; 32];
            different[index] ^= 1;
            assert!(!digest_matches(&[7; 32], &different));
        }
        assert!(token_digest(&format!("desktop_{}", "a".repeat(64))).is_some());
        assert!(token_digest(&"a".repeat(64)).is_none());
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    // T61: high-frequency reads update cached usage without scheduling a write
    // for every read. The first use is recorded, then only once per minute.
    #[tokio::test]
    async fn last_used_is_coalesced() {
        let grants = Grants::open(
            Arc::new(Mutex::new(SessionStore::Direct(
                Store::open_in_memory().unwrap(),
            ))),
            [1; 32],
        )
        .unwrap();
        let (token, _) = grants
            .issue("desktop".into(), DesktopScope::Read)
            .await
            .ok()
            .unwrap();
        let now = crate::ui_sessions::now_ms();
        assert!(matches!(
            grants.resolve(&token, now),
            Resolution::Accepted(_)
        ));
        assert_eq!(grants.list()[0].last_used_at_ms, Some(now));
        for offset in 1..100 {
            assert!(matches!(
                grants.resolve(&token, now + offset),
                Resolution::Accepted(_)
            ));
        }
        assert_eq!(grants.list()[0].last_used_at_ms, Some(now));
        assert!(matches!(
            grants.resolve(&token, now + 60_000),
            Resolution::Accepted(_)
        ));
        assert_eq!(grants.list()[0].last_used_at_ms, Some(now + 60_000));
    }

    async fn grants() -> Arc<Grants> {
        Grants::open(
            Arc::new(Mutex::new(SessionStore::Direct(
                Store::open_in_memory().unwrap(),
            ))),
            [1; 32],
        )
        .unwrap()
    }

    // T61 / ADR 0046 M1: the failure throttle is not a lockout. With every
    // failure slot held and one stale token over its own limit, a valid token
    // still resolves, and another failing token is throttled on its own.
    #[tokio::test]
    async fn valid_grant_resolves_while_the_failure_budget_is_exhausted() {
        let grants = grants().await;
        let (token, _) = grants
            .issue("desktop".into(), DesktopScope::Read)
            .await
            .ok()
            .unwrap();
        let now = crate::ui_sessions::now_ms();
        let held = grants
            .failures
            .slots
            .clone()
            .try_acquire_many_owned(FAILURE_SLOTS as u32)
            .unwrap();
        let base = Instant::now();
        // Every slot is taken: any failing request is refused, never a valid one.
        assert_eq!(
            grants
                .reject_at(Sha256::digest(b"other").into(), base, Duration::ZERO)
                .await,
            Rejection::Limited {
                retry_after_secs: 1
            }
        );
        assert!(matches!(
            grants.resolve(&token, now),
            Resolution::Accepted(_)
        ));
        assert!(matches!(
            grants.resolve("desktop_unknown", now),
            Resolution::Unknown(_)
        ));
        drop(held);
        assert_eq!(
            grants
                .reject_at(Sha256::digest(b"other").into(), base, Duration::ZERO)
                .await,
            Rejection::Unauthenticated
        );
    }

    // M1: a stale token that keeps failing is refused with Retry-After on its
    // own digest; other tokens and a later window are unaffected. The monotonic
    // clock decides, and the map stays bounded.
    #[tokio::test]
    async fn one_stale_token_is_limited_alone_on_the_monotonic_clock() {
        let grants = grants().await;
        let base = Instant::now();
        let stale: Digest = Sha256::digest(b"desktop_stale").into();
        let fresh: Digest = Sha256::digest(b"desktop_fresh").into();
        for _ in 0..TOKEN_FAILURE_LIMIT {
            assert_eq!(
                grants.reject_at(stale, base, Duration::ZERO).await,
                Rejection::Unauthenticated
            );
        }
        assert_eq!(
            grants
                .reject_at(stale, base + Duration::from_secs(10), Duration::ZERO)
                .await,
            Rejection::Limited {
                retry_after_secs: 51
            }
        );
        assert_eq!(
            grants.reject_at(fresh, base, Duration::ZERO).await,
            Rejection::Unauthenticated
        );
        assert_eq!(
            grants
                .reject_at(stale, base + TOKEN_FAILURE_WINDOW, Duration::ZERO)
                .await,
            Rejection::Unauthenticated
        );
        for index in 0..TOKEN_FAILURE_ENTRIES * 2 {
            let digest: Digest = Sha256::digest(index.to_be_bytes()).into();
            assert_eq!(
                grants.reject_at(digest, base, Duration::ZERO).await,
                Rejection::Unauthenticated
            );
        }
        let entries = |grants: &Grants| grants.failures.tokens.lock().unwrap().len();
        assert_eq!(entries(&grants), TOKEN_FAILURE_ENTRIES);
        // Expired entries are reclaimed before a new digest is refused room.
        let later = base + TOKEN_FAILURE_WINDOW * 2;
        assert_eq!(
            grants
                .reject_at(Sha256::digest(b"late").into(), later, Duration::ZERO)
                .await,
            Rejection::Unauthenticated
        );
        assert_eq!(entries(&grants), 1);
    }

    // M1: a failing request waits out the short delay while holding a slot.
    #[tokio::test]
    async fn a_failing_request_is_delayed() {
        let grants = grants().await;
        let started = Instant::now();
        assert_eq!(
            grants.reject(Sha256::digest(b"desktop_x").into()).await,
            Rejection::Unauthenticated
        );
        assert!(started.elapsed() >= FAILURE_DELAY);
    }

    // L6: the table a request scans is bounded, with a typed refusal.
    #[tokio::test]
    async fn grants_are_bounded_in_number() {
        let grants = grants().await;
        for index in 0..MAX_GRANTS {
            assert!(grants
                .issue(format!("grant-{index}"), DesktopScope::Read)
                .await
                .is_ok());
        }
        assert!(matches!(
            grants.issue("one-more".into(), DesktopScope::Read).await,
            Err(IssueError::Limit)
        ));
        assert_eq!(grants.list().len(), MAX_GRANTS);
        grants.revoke(Some("grant-0".into())).await.unwrap();
        assert!(grants
            .issue("one-more".into(), DesktopScope::Read)
            .await
            .is_ok());
    }

    // M2: one grant holds at most two streams; another grant has its own two.
    #[tokio::test]
    async fn streams_are_capped_per_grant() {
        let grants = grants().await;
        let mut principals = Vec::new();
        for name in ["first", "second"] {
            let (token, _) = grants
                .issue(name.into(), DesktopScope::Read)
                .await
                .ok()
                .unwrap();
            let Resolution::Accepted(principal) = grants.resolve(&token, 1) else {
                panic!("issued token resolves");
            };
            principals.push(principal);
        }
        let held: Vec<_> = (0..STREAMS_PER_GRANT)
            .map(|_| principals[0].stream_permit().unwrap())
            .collect();
        assert!(principals[0].stream_permit().is_none());
        assert!(principals[1].stream_permit().is_some());
        drop(held);
        assert!(principals[0].stream_permit().is_some());
    }
}
