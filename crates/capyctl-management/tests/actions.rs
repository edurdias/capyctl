mod support;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use capyctl_controller::{
    coordinator::{
        CoordinatorError, CoordinatorOptions, ObservationFuture, OwnedCoordinator,
        ServiceObservation,
    },
    OwnedCoordinatorState,
};
use capyctl_domain::resources::MemoryObservation;
use capyctl_management::{
    actions::OwnedActionSource, configuration::SharedConfigurationSource, lifecycle_router,
    ManagementCredentials,
};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

use capyctl_testkit::fixture;
const MANAGEMENT: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";
struct Observations(Vec<MemoryObservation>);
impl ServiceObservation for Observations {
    fn observe(&self, _: String) -> ObservationFuture {
        let values = self.0.clone();
        Box::pin(async move { Ok(values) })
    }
}
async fn setup() -> (
    tempfile::TempDir,
    Arc<Mutex<OwnedCoordinatorState>>,
    OwnedCoordinator,
    String,
    axum::Router,
) {
    setup_with_observations(None).await
}
async fn setup_with_observations(
    observations: Option<Arc<dyn ServiceObservation>>,
) -> (
    tempfile::TempDir,
    Arc<Mutex<OwnedCoordinatorState>>,
    OwnedCoordinator,
    String,
    axum::Router,
) {
    let source = fixture::owned_source().await;
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    std::fs::copy(source.dir.path().join("srv.sqlite3"), &path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let worker = capyctl_testkit::spawn_fake_coordinator(
        owner.clone(),
        observations.unwrap_or_else(|| Arc::new(Observations(source.observations.clone()))),
        Arc::new(|| Ok::<_, CoordinatorError>(1900)),
        CoordinatorOptions::default(),
    )
    .unwrap();
    let host: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let configuration = Arc::new(
        SharedConfigurationSource::new(owner.clone(), host["input"]["host"].clone(), "owner")
            .unwrap(),
    );
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        lifecycle_router(Arc::new(
            OwnedActionSource::new(configuration, worker.commands()).unwrap(),
        )),
    );
    (dir, owner, worker, source.fence.deployment_id.clone(), app)
}

// T22 T33: exercise the real route, coordinator admission and production
// bindings, not just the error-to-response mapping.
#[tokio::test]
async fn standalone_start_route_refuses_unavailable_inventory_without_recording_work() {
    start_route_missing_inventory(false).await;
}

#[tokio::test]
async fn enrolled_start_route_refuses_unpublished_inventory_retryably_without_recording_work() {
    start_route_missing_inventory(true).await;
}

async fn start_route_missing_inventory(enrolled: bool) {
    use capyctl_controller::engine_bindings::ProfileBindings;
    use capyctl_controller::installation_gate::{EmbeddedInstallations, InstalledBindings};

    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let golden: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let host = golden["input"]["host"].clone();
    let receipt = {
        let o = owner.lock().unwrap();
        let effective =
            capyctl_config::effective::resolve_effective(&golden["input"]["deployment"], &host)
                .unwrap();
        let observations: Vec<_> = effective
            .host
            .domains
            .keys()
            .map(|domain| MemoryObservation {
                domain: domain.clone(),
                capacity_bytes: 1_i64 << 50,
                available_bytes: 1_i64 << 50,
                sampled_at_ms: 1000,
                outside_processes: None,
            })
            .collect();
        o.store()
            .import_resource_policy(o.session(), &effective.host, &observations, 1000)
            .unwrap();
        o.store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "create",
                &json!({"config": golden["input"]["deployment"]}).to_string(),
                &host,
                1700,
            )
            .unwrap()
    };
    let worker = if enrolled {
        let authority = Arc::new(capyctl_controller::enrollment::EnrollmentAuthority::new(
            owner.clone(),
            capyctl_agent::identity::CertificateAuthority::generate(100).unwrap(),
        ));
        OwnedCoordinator::spawn_with_execution_bindings(
            owner.clone(),
            Arc::new(Observations(Vec::new())),
            Arc::new(|| Ok(1900)),
            CoordinatorOptions::default(),
            capyctl_controller::remote_execution::RemoteProfileBindings::new(
                owner.clone(),
                capyctl_controller::agent_sessions::AgentSessions::new(authority),
                "controller".into(),
            ),
        )
    } else {
        OwnedCoordinator::spawn_resolved(
            owner.clone(),
            Arc::new(Observations(Vec::new())),
            Arc::new(|| Ok(1900)),
            CoordinatorOptions::default(),
            Arc::new(InstalledBindings::new(
                Arc::new(ProfileBindings::new(
                    dir.path().join("logs"),
                    dir.path().join("runtime"),
                )),
                EmbeddedInstallations::new(),
            )),
            Arc::new(|_, _| panic!("a refused start must never construct process tools")),
        )
    }
    .unwrap();
    let configuration =
        Arc::new(SharedConfigurationSource::new(owner.clone(), host, "owner").unwrap());
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        lifecycle_router(Arc::new(
            OwnedActionSource::new(configuration, worker.commands()).unwrap(),
        )),
    );
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let counts = || {
        sql.query_row(
            "SELECT (SELECT COUNT(*) FROM command_receipts), \
         (SELECT COUNT(*) FROM operations), (SELECT COUNT(*) FROM lifecycle_steps)",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap()
    };
    let before = counts();
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(request(&receipt.deployment_id, "retry", "start"))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if enrolled {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::CONFLICT
            }
        );
        let body = value(response).await;
        assert_eq!(
            body["error"]["code"],
            if enrolled {
                "placement_inventory_unpublished"
            } else {
                "placement_inventory_unavailable"
            }
        );
        assert_eq!(body["error"]["retryable"], enrolled);
        assert!(body["error"]["operation_id"].is_null());
        if !enrolled {
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("restart the standalone role"));
        }
        assert_eq!(counts(), before);
    }
    worker.shutdown().await.unwrap();
}

// T08 T16 T30: a memory-refused queued Initialize is superseded through verified
// cleanup before its smaller replacement starts.
#[tokio::test]
async fn a_memory_refused_deployment_starts_after_replacing_its_request() {
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let golden: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut host = golden["input"]["host"].clone();
    host["runtime_profiles"]["local"]["build_fingerprint"] = json!("qualification-fake-v1");
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
        json!("secret://another-admin");
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "24GiB",
                   "free_reserve": "1GiB", "host_kv_limit": "4GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "16GiB",
                 "free_reserve": "1GiB"}
    });
    host["resource_policy"]["devices"] = json!({
        "gpu0": {"domain": "gpu0", "sharing": "shared",
                 "physical_gpu_uuid": "GPU-00000000-0000-0000-0000-000000000000"}
    });
    let observations = vec![
        MemoryObservation {
            domain: "system".into(),
            capacity_bytes: 32 << 30,
            available_bytes: 30 << 30,
            sampled_at_ms: 1900,
            outside_processes: None,
        },
        MemoryObservation {
            domain: "gpu0".into(),
            capacity_bytes: 24 << 30,
            available_bytes: 4 << 30,
            sampled_at_ms: 1900,
            outside_processes: None,
        },
    ];
    let mut config = golden["input"]["deployment"].clone();
    config.as_object_mut().unwrap().remove("resources");
    config["devices"] = json!([{"id": "gpu0", "sharing": "shared"}]);
    config["residency"] = json!("restart_only");
    config["engine_config"] = json!({"memory": {"request": "4GiB", "kv_cache": "256MiB"}});
    let id = {
        let o = owner.lock().unwrap();
        o.store()
            .import_resource_policy(
                o.session(),
                &capyctl_config::effective::normalize_host_policy(&host).unwrap(),
                &observations,
                1900,
            )
            .unwrap();
        o.store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "create",
                &json!({"config": config}).to_string(),
                &host,
                1900,
            )
            .unwrap()
            .deployment_id
    };
    // SPEC T54 / ADR 0019: a discrete loader needs its stat-walk size before
    // admission. This Fake fixture has no checkpoint measurement service.
    let size_checkpoint = |revision| {
        let o = owner.lock().unwrap();
        let host = o
            .store()
            .checkpoint_digest(&id, revision)
            .unwrap()
            .unwrap()
            .host_id;
        assert!(o
            .store()
            .record_checkpoint_weights(
                o.session(),
                &id,
                revision,
                &host,
                256 << 20,
                None,
                None,
                1900,
            )
            .unwrap());
    };
    size_checkpoint(1);
    let worker = capyctl_testkit::spawn_fake_coordinator(
        owner.clone(),
        Arc::new(Observations(observations)),
        Arc::new(|| Ok::<_, CoordinatorError>(1900)),
        CoordinatorOptions::default(),
    )
    .unwrap();
    let configuration =
        Arc::new(SharedConfigurationSource::new(owner.clone(), host.clone(), "owner").unwrap());
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        lifecycle_router(Arc::new(
            OwnedActionSource::new(configuration, worker.commands()).unwrap(),
        )),
    );
    let refused = value(
        app.clone()
            .oneshot(request(&id, "too-large", "start"))
            .await
            .unwrap(),
    )
    .await;
    assert!(refused["operation_id"].is_string(), "{refused}");
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let attempted: bool = sql
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM journal_entries WHERE state='given_up')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if attempted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let failure: String = sql
        .query_row(
            "SELECT evidence FROM journal_entries WHERE state='attempt_failed' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(failure.contains("insufficient_device_memory"), "{failure}");
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .is_empty());
    config["engine_config"]["memory"]["request"] = json!("1GiB");
    {
        let o = owner.lock().unwrap();
        o.store()
            .replace_stopped_managed_configuration(
                o.session(),
                "owner",
                "replace",
                &id,
                &json!({"expected_revision": 1, "config": config}).to_string(),
                &host,
                1900,
            )
            .unwrap();
    }
    size_checkpoint(2);
    let mut start = request(&id, "smaller", "start");
    *start.body_mut() = Body::from(
        json!({"expected_revision": 2, "action": "start", "deadline_ms": 10000}).to_string(),
    );
    let response = app.oneshot(start).await.unwrap();
    let status = response.status();
    let started = value(response).await;
    if status != 202 {
        assert_eq!(status, 409, "{started}; worker: {:?}", worker.status());
        assert_eq!(started["error"]["code"], "runtime_retained", "{started}");
        assert!(started["error"]["message"]
            .as_str()
            .unwrap()
            .contains("verified cleanup"));
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let ready: bool = sql.query_row(
                "SELECT revision=2 AND observed_state='ready' FROM deployment_instances WHERE deployment_id=?1",
                [&id],
                |r| r.get(0),
            ).unwrap();
            if ready {
                break;
            }
            assert!(matches!(worker.status(), capyctl_controller::coordinator::WorkerStatus::Running),
                "worker stopped: {:?}", worker.status());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the smaller revision starts after its predecessor's cleanup");
    let cancelled: bool = sql.query_row(
        "SELECT state='failed' AND error_code='stopped_before_initialize_armed' FROM operations WHERE id=?1",
        [refused["operation_id"].as_str().unwrap()],
        |r| r.get(0),
    ).unwrap();
    assert!(
        cancelled,
        "the old queued initialization was cancelled without executing"
    );
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .resource_snapshot()
            .unwrap()
            .owners[&id]
            .phase,
        capyctl_domain::resources::ResourcePhase::Ready
    );
    worker.shutdown().await.unwrap();
}

struct BeforeArm {
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}
impl ServiceObservation for BeforeArm {
    fn observe(&self, _: String) -> ObservationFuture {
        let entered = self.entered.clone();
        let release = self.release.clone();
        Box::pin(async move {
            entered.add_permits(1);
            release.acquire().await.unwrap().forget();
            Ok(vec![])
        })
    }
}

#[tokio::test]
async fn authenticated_stop_before_arm_retains_until_old_task_exits_without_effects() {
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (dir, owner, worker, id, app) = setup_with_observations(Some(Arc::new(BeforeArm {
        entered: entered.clone(),
        release: release.clone(),
    })))
    .await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let epoch = owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .epoch;
    let start = value(
        app.clone()
            .oneshot(request(&id, "start", "start"))
            .await
            .unwrap(),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(30), entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let response = app
        .clone()
        .oneshot(request(&id, "stop", "stop"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202, "{}", value(response).await);
    let stop = value(
        app.clone()
            .oneshot(request(&id, "stop", "stop"))
            .await
            .unwrap(),
    )
    .await;
    let retained: (String, String, i64, i64) = sql.query_row("SELECT d.desired_state,b.state,d.current_generation,(SELECT COUNT(*) FROM endpoint_leases WHERE binding_id=b.id) FROM deployments d JOIN runtime_bindings b ON b.deployment_id=d.id WHERE d.id=?1 AND b.state!='released'",[&id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(retained, ("stopped".into(), "reserved".into(), 2, 1));
    assert_eq!(
        sql.query_row(
            "SELECT state FROM operations WHERE id=?1",
            [stop["operation_id"].as_str().unwrap()],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
    release.add_permits(1);
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    assert_eq!(
        sql.query_row(
            "SELECT error_code FROM operations WHERE id=?1",
            [start["operation_id"].as_str().unwrap()],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "stopped_before_initialize_armed"
    );
    assert_eq!(
        sql.query_row("SELECT COUNT(*) FROM endpoint_leases", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(sql.query_row("SELECT COUNT(*) FROM lifecycle_evidence WHERE step_id IN (SELECT id FROM lifecycle_steps WHERE operation_id IN (?1,?2))",rusqlite::params![start["operation_id"].as_str().unwrap(),stop["operation_id"].as_str().unwrap()],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .resource_snapshot()
            .unwrap()
            .epoch,
        epoch
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while worker.status() != capyctl_controller::coordinator::WorkerStatus::Running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    worker.shutdown().await.unwrap();
    assert_eq!(
        value(app.oneshot(request(&id, "stop", "stop")).await.unwrap()).await,
        stop
    );
}
fn request(id: &str, key: &str, action: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/management/v1/deployments/{id}/actions"))
        .header("authorization", format!("Bearer {MANAGEMENT}"))
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(
            json!({"expected_revision":1,"action":action,"deadline_ms":10000}).to_string(),
        ))
        .unwrap()
}
async fn value(response: axum::response::Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}
async fn operation(owner: &Arc<Mutex<OwnedCoordinatorState>>, id: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let done = {
                let owner = owner.lock().unwrap();
                owner
                    .store()
                    .snapshot()
                    .unwrap()
                    .operations
                    .iter()
                    .any(|op| op.id == id && op.state == "succeeded")
            };
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
// T10 T18: found live (Phase B). `capyctl stop` then `capyctl start` left the
// operator's stop mark set, so a later ordinary stop (`capyctl drain host`)
// read as an explicit stop and inference never re-activated the deployment.
// SPEC §6.3: a start enables the deployment; it lifts the earlier stop.
#[tokio::test]
async fn a_management_start_lifts_an_earlier_management_stop() {
    let (_dir, owner, worker, id, app) = setup().await;
    let start = value(
        app.clone()
            .oneshot(request(&id, "start-1", "start"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    let stop = value(
        app.clone()
            .oneshot(request(&id, "stop-1", "stop"))
            .await
            .unwrap(),
    )
    .await;
    assert!(owner.lock().unwrap().store().is_admin_stopped(&id).unwrap());
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    let response = app
        .clone()
        .oneshot(request(&id, "start-2", "start"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert!(!owner.lock().unwrap().store().is_admin_stopped(&id).unwrap());
    let restart = value(response).await;
    operation(&owner, restart["operation_id"].as_str().unwrap()).await;
    worker.shutdown().await.unwrap();
}

#[tokio::test]
// T10: accepted Stops expose their existing operation kind; a normal Stop
// does not claim that cleanup is deferred behind initialization.
async fn authenticated_actions_start_and_stop_the_owned_fake() {
    let (dir, owner, worker, id, app) = setup().await;
    let response = app
        .clone()
        .oneshot(request(&id, "start", "start"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let start = value(response).await;
    assert_eq!(start.as_object().unwrap().len(), 5);
    assert_eq!(start["revision"], "1");
    assert_eq!(start["joined"], false);
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .resource_snapshot()
            .unwrap()
            .owners[&id]
            .phase,
        capyctl_domain::resources::ResourcePhase::Ready
    );
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "start", "start"))
                .await
                .unwrap()
        )
        .await,
        start
    );
    let response = app
        .clone()
        .oneshot(request(&id, "stop", "stop"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let stop = value(response).await;
    assert!(stop["operation_kind"]
        .as_str()
        .is_some_and(|kind| !kind.is_empty()));
    assert!(stop.get("notice").is_none(), "{stop}");
    // T18 / SPEC §6.3: an explicit management stop suppresses inference autoactivation
    // in the acceptance transaction, before asynchronous cleanup has finished.
    assert!(owner.lock().unwrap().store().is_admin_stopped(&id).unwrap());
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .is_empty());
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "stop", "stop"))
                .await
                .unwrap()
        )
        .await,
        stop
    );
    for (key, action, code) in [
        ("start", "stop", "idempotency_conflict"),
        ("stop", "start", "idempotency_conflict"),
    ] {
        assert_eq!(
            value(
                app.clone()
                    .oneshot(request(&id, key, action))
                    .await
                    .unwrap()
            )
            .await["error"]["code"],
            code
        );
    }
    worker.shutdown().await.unwrap();
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    assert_eq!(sql.query_row("SELECT COUNT(*) FROM management_events WHERE kind IN ('ordinary_cleanup_accepted','ordinary_cleanup_armed','ordinary_cleanup_completed')",[],|r|r.get::<_,i64>(0)).unwrap(),3);
    assert_eq!(
        sql.query_row("SELECT COUNT(*) FROM endpoint_leases", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "stop", "stop"))
                .await
                .unwrap()
        )
        .await,
        stop
    );
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "new-stop", "stop"))
                .await
                .unwrap()
        )
        .await["error"]["code"],
        "reconciliation_required"
    );
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "start", "start"))
                .await
                .unwrap()
        )
        .await,
        start
    );
}

#[tokio::test]
async fn action_rejections_are_typed_before_any_new_receipt() {
    let (dir, owner, worker, id, app) = setup().await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let count = || {
        sql.query_row("SELECT COUNT(*) FROM command_receipts", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = count();
    for (target, body, code) in [
        (
            ulid::Ulid::new().to_string(),
            json!({"expected_revision":1,"action":"start","deadline_ms":10000}),
            "not_found",
        ),
        (
            id.clone(),
            json!({"expected_revision":2,"action":"start","deadline_ms":10000}),
            "revision_conflict",
        ),
        (
            id.clone(),
            json!({"expected_revision":1,"action":"suspend","deadline_ms":10000}),
            "unsupported_capability",
        ),
        // W5: park is supported; a deployment with no READY instance has
        // nothing to park, and nothing is recorded.
        (
            id.clone(),
            json!({"expected_revision":1,"action":"park","deadline_ms":10000}),
            "lifecycle_conflict",
        ),
        (
            id.clone(),
            json!({"expected_revision":1,"action":"unknown","deadline_ms":10000}),
            "invalid_request",
        ),
    ] {
        let mut req = request(&target, "denied", "start");
        *req.body_mut() = Body::from(body.to_string());
        assert_eq!(
            value(app.clone().oneshot(req).await.unwrap()).await["error"]["code"],
            code
        );
    }
    assert_eq!(count(), before);
    let attached = capyctl_domain::DeploymentId::new();
    owner
        .lock()
        .unwrap()
        .store()
        .accept_deployment(capyctl_store::AcceptDeployment {
            id: attached,
            name: "attached".into(),
            kind: "attachment".into(),
            route_model_id: None,
            desired_state: capyctl_domain::LifecycleState::Stopped,
            schema_version: 1,
            idempotency_key: "attached".into(),
            initial_operation_id: capyctl_domain::OperationId(ulid::Ulid::new().to_string()),
        })
        .unwrap();
    for action in ["start", "stop"] {
        assert_eq!(
            value(
                app.clone()
                    .oneshot(request(&attached.to_string(), "attached-action", action))
                    .await
                    .unwrap()
            )
            .await["error"]["code"],
            "unsupported_capability"
        );
    }
    let start = value(
        app.clone()
            .oneshot(request(&id, "start", "start"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "another", "start"))
                .await
                .unwrap()
        )
        .await["error"]["code"],
        "runtime_retained"
    );
    // A deployment whose profile named no qualification catalog entry was once
    // refused here with unsupported_capability. ADR 0011 decision 1 removed that
    // gate: every binding identity is now declared from the deployment's own
    // effective configuration, so there is no such refusal to assert.
    let stop = value(
        app.clone()
            .oneshot(request(&id, "stop", "stop"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_action_wires_and_credentials_do_not_mutate_owned_state() {
    let (dir, _owner, worker, id, app) = setup().await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let count = || {
        sql.query_row("SELECT (SELECT COUNT(*) FROM command_receipts)+(SELECT COUNT(*) FROM operations)+(SELECT COUNT(*) FROM management_events)",[],|r| r.get::<_,i64>(0)).unwrap()
    };
    let before = count();
    for body in [
        r#"{"expected_revision":true,"action":"start","deadline_ms":10000}"#,
        r#"{"expected_revision":1.0,"action":"start","deadline_ms":10000}"#,
        r#"{"expected_revision":"1","action":"start","deadline_ms":10000}"#,
        r#"{"expected_revision":0,"action":"start","deadline_ms":10000}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":9223372036854775808}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":false}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":1.0}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":"10000"}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":0}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":10000,"generation":1}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":10000,"principal":"owner"}"#,
        r#"{"expected_revision":1,"action":"start","deadline_ms":10000,"evidence":{}}"#,
        r#"{"expected_revision":1,"expected_revision":1,"action":"start","deadline_ms":10000}"#,
    ] {
        let mut req = request(&id, "bad", "start");
        *req.body_mut() = Body::from(body);
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), 400, "{body}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }
    for token in [None, Some(INFERENCE)] {
        let mut req = request(&id, "bad", "start");
        req.headers_mut().remove("authorization");
        if let Some(token) = token {
            req.headers_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
        }
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 401);
    }
    for path in [
        format!("/management/v1/deployments/{id}/actions?x=1"),
        format!("/management/v1/deployments/{}/actions", id.to_lowercase()),
        format!("/management/v1/deployments/%30{}/actions", &id[1..]),
    ] {
        let mut req = request(&id, "bad", "start");
        *req.uri_mut() = path.parse().unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 400);
    }
    for header in ["idempotency-key", "content-type"] {
        let mut req = request(&id, "bad", "start");
        req.headers_mut()
            .append(header, "duplicate".parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 400);
        let mut req = request(&id, "bad", "start");
        req.headers_mut().remove(header);
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 400);
    }
    assert_eq!(count(), before);
    worker.shutdown().await.unwrap();
}

#[tokio::test]
// Deliberately hold the service mutex to test requests waiting in spawn_blocking.
#[allow(clippy::await_holding_lock)]
async fn actions_share_capacity_with_configuration_and_retain_cancelled_work() {
    let (_dir, owner, worker, id, app) = setup().await;
    let guard = owner.lock().unwrap();
    let first = tokio::spawn(app.clone().oneshot(request(&id, "cancelled-1", "start")));
    let second = tokio::spawn(app.clone().oneshot(request(&id, "cancelled-2", "start")));
    tokio::time::sleep(Duration::from_millis(100)).await;
    first.abort();
    second.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert!(second.await.unwrap_err().is_cancelled());
    for (path, body) in [(
        "/management/v1/deployments",
        json!({"config":{},"activate":false}),
    )] {
        let mut req = request(&id, "capacity", "start");
        *req.uri_mut() = path.parse().unwrap();
        *req.body_mut() = Body::from(body.to_string());
        assert_eq!(
            value(app.clone().oneshot(req).await.unwrap()).await["error"]["code"],
            "queue_full"
        );
    }
    drop(guard);
    let start = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = app
                .clone()
                .oneshot(request(&id, "cancelled-1", "start"))
                .await
                .unwrap();
            if response.status() == 202 {
                break value(response).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    let stop = value(
        app.clone()
            .oneshot(request(&id, "stop", "stop"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    worker.shutdown().await.unwrap();
}

#[tokio::test]
// Deliberately hold the service mutex past the HTTP observation deadline.
#[allow(clippy::await_holding_lock)]
async fn action_response_and_body_deadlines_retain_or_release_the_correct_permits() {
    let (_dir, owner, worker, id, app) = setup().await;
    let guard = owner.lock().unwrap();
    let blocked = tokio::spawn(app.clone().oneshot(request(&id, "timed-out", "start")));
    let blocked2 = tokio::spawn(app.clone().oneshot(request(&id, "timed-out-2", "start")));
    assert_eq!(
        value(blocked.await.unwrap().unwrap()).await["error"]["code"],
        "deadline_exceeded"
    );
    assert_eq!(
        value(blocked2.await.unwrap().unwrap()).await["error"]["code"],
        "deadline_exceeded"
    );
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "full", "start"))
                .await
                .unwrap()
        )
        .await["error"]["code"],
        "queue_full"
    );
    drop(guard);
    let start = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = app
                .clone()
                .oneshot(request(&id, "timed-out", "start"))
                .await
                .unwrap();
            if response.status() == 202 {
                break value(response).await;
            }
            let body = value(response).await;
            assert_eq!(body["error"]["code"], "queue_full", "{body}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    let mut slow = request(&id, "slow", "start");
    *slow.body_mut() = Body::from_stream(futures::stream::pending::<
        Result<axum::body::Bytes, std::io::Error>,
    >());
    assert_eq!(
        value(app.clone().oneshot(slow).await.unwrap()).await["error"]["code"],
        "deadline_exceeded"
    );
    let mut large = request(&id, "large", "start");
    *large.body_mut() = Body::from(vec![b' '; (1 << 20) + 1]);
    assert_eq!(app.clone().oneshot(large).await.unwrap().status(), 413);
    let stop = value(
        app.clone()
            .oneshot(request(&id, "stop", "stop"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, stop["operation_id"].as_str().unwrap()).await;
    worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_sources_reject_mismatched_owned_state_and_stale_sessions() {
    let (_dir, owner, worker, id, app) = setup().await;
    let (_other_dir, other, other_worker, _, _) = setup().await;
    let host: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let source = Arc::new(
        SharedConfigurationSource::new(other, host["input"]["host"].clone(), "owner").unwrap(),
    );
    assert!(OwnedActionSource::new(source, worker.commands()).is_err());
    owner
        .lock()
        .unwrap()
        .store()
        .begin_coordinator_session()
        .unwrap();
    assert_eq!(
        value(app.oneshot(request(&id, "stale", "stop")).await.unwrap()).await["error"]["code"],
        "reconciliation_required"
    );
    worker.shutdown().await.unwrap();
    other_worker.shutdown().await.unwrap();
}

#[tokio::test]
async fn store_failure_is_redacted_and_closes_new_command_admission() {
    let (dir, _owner, worker, id, app) = setup().await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    sql.execute_batch("CREATE TRIGGER fail_action BEFORE INSERT ON command_receipts WHEN NEW.idempotency_key='fail' BEGIN SELECT RAISE(ABORT,'/private/credential-secret'); END;").unwrap();
    let result = value(
        app.clone()
            .oneshot(request(&id, "fail", "start"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(result["error"]["code"], "internal");
    assert!(!result.to_string().contains("credential-secret"));
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "later", "stop"))
                .await
                .unwrap()
        )
        .await["error"]["code"],
        "reconciliation_required"
    );
    assert_eq!(
        sql.query_row(
            "SELECT COUNT(*) FROM operations WHERE kind='initialize'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    worker.shutdown().await.unwrap();
}

/// SPEC §6.3 (W5): `park` and `preinitialize` are deployment actions. A park
/// the engine refuses before any effect (this Fake parks only after a drain it
/// is never sent) fails with `park_refused` and the deployment keeps serving;
/// an exact retry replays the receipt.
// T16 T20
#[tokio::test]
async fn park_is_accepted_and_an_engine_refusal_leaves_the_deployment_serving() {
    let (_dir, owner, worker, id, app) = setup().await;
    let start = value(
        app.clone()
            .oneshot(request(&id, "start", "start"))
            .await
            .unwrap(),
    )
    .await;
    operation(&owner, start["operation_id"].as_str().unwrap()).await;
    let response = app
        .clone()
        .oneshot(request(&id, "park", "park"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let park = value(response).await;
    assert_eq!(
        value(
            app.clone()
                .oneshot(request(&id, "park", "park"))
                .await
                .unwrap()
        )
        .await,
        park,
        "an exact retry replays the receipt"
    );
    let operation_id = park["operation_id"].as_str().unwrap().to_owned();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let failed = {
                let o = owner.lock().unwrap();
                o.store()
                    .get_operation(&operation_id)
                    .unwrap()
                    .is_some_and(|op| op.error_code.as_deref() == Some("park_refused"))
            };
            if failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the refused park settles");
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    assert_eq!(deployment.observed_state, "ready");
    assert!(deployment.dispatch_enabled);
    // Preinitialize is accepted as its own operation.
    let response = app
        .clone()
        .oneshot(request(&id, "pre", "preinitialize"))
        .await
        .unwrap();
    assert_eq!(response.status(), 202, "{}", value(response).await);
    worker.shutdown().await.unwrap();
}
