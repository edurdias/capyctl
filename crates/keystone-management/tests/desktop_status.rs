//! T59 / ADR 0046: real composed route, passive observations and refusal safety.
use axum::{
    body::{to_bytes, Body},
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use keystone_controller::{
    coordinator::{
        CoordinatorError, CoordinatorOptions, EngineBindings, ObservationFuture, OwnedCoordinator,
        ServiceObservation,
    },
    installation_gate::EmbeddedInstallations,
    ownership::SharedCoordinatorState,
    OwnedCoordinatorState,
};
use keystone_management::{
    actions::OwnedActionSource,
    compose::{self, ManagementPeer, StandaloneRoutes},
    configuration::SharedConfigurationSource,
    engine_log::StandaloneEngineLogs,
    hosts::StandaloneHost,
    inference_listener::InferenceListenerView,
    metrics::LoadRead,
    ui_sessions::SessionVerifier,
    ManagementCredentials,
};
use keystone_store::Store;
use keystone_testkit::fixture;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tower::ServiceExt;
const ADMIN: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";

struct Readings {
    calls: Arc<AtomicUsize>,
    values: Vec<keystone_domain::resources::MemoryObservation>,
}
impl ServiceObservation for Readings {
    fn observe(&self, _: String) -> ObservationFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let values = self.values.clone();
        Box::pin(async move { Ok(values) })
    }
}
struct Engines {
    calls: Arc<AtomicUsize>,
    fake: Arc<dyn EngineBindings>,
}
impl EngineBindings for Engines {
    fn spec(
        &self,
        work: &keystone_store::ordinary_lifecycle::worker::InitializeWork,
    ) -> Result<keystone_adapters::resolve::AdapterSpec, CoordinatorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.fake.spec(work)
    }
    fn adapter(
        &self,
        declared: keystone_config::engine_policy::Engine,
        spec: keystone_adapters::resolve::AdapterSpec,
        tools: Arc<dyn keystone_adapters::traits::OwnedProcessLaunch>,
    ) -> Result<Arc<dyn keystone_adapters::traits::EngineAdapter>, CoordinatorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.fake.adapter(declared, spec, tools)
    }
}
struct Role {
    _dir: tempfile::TempDir,
    _worker: OwnedCoordinator,
    router: Router,
    samples: Arc<AtomicUsize>,
    inventory_samples: Arc<AtomicUsize>,
    engines: Arc<AtomicUsize>,
    owner: SharedCoordinatorState,
    id: String,
}
async fn role() -> Role {
    let f = fixture::owned_source().await;
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    std::fs::copy(f.dir.path().join("srv.sqlite3"), &path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let (samples, inventory_samples, engines) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let clock: keystone_controller::coordinator::ServiceClock = Arc::new(|| Ok(1900));
    let worker = OwnedCoordinator::spawn_resolved(
        owner.clone(),
        Arc::new(Readings {
            calls: samples.clone(),
            values: f.observations.clone(),
        }),
        clock.clone(),
        CoordinatorOptions {
            poll_interval: Duration::from_millis(10),
            ..Default::default()
        },
        Arc::new(Engines {
            calls: engines.clone(),
            fake: keystone_testkit::fake_bindings(
                clock,
                dir.path().join("logs"),
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime"),
            ),
        }),
        keystone_testkit::fake_tools_factory(),
    )
    .unwrap();
    let document: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let host = document["input"]["host"].clone();
    let configuration =
        Arc::new(SharedConfigurationSource::new(owner.clone(), host.clone(), "owner").unwrap());
    let actions = Arc::new(OwnedActionSource::new(configuration, worker.commands()).unwrap());
    let installations = EmbeddedInstallations::new();
    let counted = inventory_samples.clone();
    let verifier = SessionVerifier::open(
        ManagementCredentials::from_trusted_resolver(ADMIN, INFERENCE).unwrap(),
        Store::open(&dir.path().join("sessions.sqlite3")).unwrap(),
    )
    .unwrap();
    let router = compose::standalone(
        verifier,
        None,
        StandaloneRoutes {
            ui: Router::new(),
            playground: Router::new(),
            actions,
            check_sources: Arc::new(keystone_management::check::UnavailableSources),
            host_admin: Arc::new(keystone_management::host_admin::UnavailableHostAdmin),
            host_names: vec!["lab".into()],
            installations: installations.clone(),
            engine_logs: StandaloneEngineLogs::new(owner.clone(), dir.path().join("logs")),
            owner: owner.clone(),
            host: StandaloneHost {
                host_id: "lab".into(),
                document: Arc::new(move || host.clone()),
                installations,
                domains: Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { Vec::new() })
                }),
                memory_warnings: Default::default(),
            },
            latency: Arc::new(|_: Option<&str>| json!({})),
            load: Arc::new(|_: Option<&str>| LoadRead::Report(json!({}))),
            inference_listener: Arc::new(InferenceListenerView::default()),
        },
    )
    .layer(MockConnectInfo(ManagementPeer {
        peer: "127.0.0.1:1000".parse().unwrap(),
        local: Some("127.0.0.1:7443".parse().unwrap()),
    }));
    Role {
        _dir: dir,
        _worker: worker,
        router,
        samples,
        inventory_samples,
        engines,
        owner,
        id: f.fence.deployment_id.clone(),
    }
}
async fn exchange(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}
fn request(method: &str, path: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut r = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        r = r.header("authorization", format!("Bearer {token}"));
    }
    r.body(if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    })
    .unwrap()
}
const STATUS: &str = "/management/v1/desktop/status";

// T59: all real role wiring participates. Counters sit on both sampling paths
// and the existing Fake engine bindings, not an invented alternate status source.
#[tokio::test]
async fn repeated_reads_do_not_sample_hardware_or_call_an_engine() {
    let r = role().await;
    for _ in 0..3 {
        let (code, value) =
            exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
        assert_eq!(code, StatusCode::OK, "{value}");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["api_version"], "1");
        assert_eq!(value["capabilities"]["cached_only"], true);
        assert_eq!(value["capabilities"]["watch"], true);
        assert_eq!(
            value["controller"]["installation_id"],
            r.owner
                .lock()
                .unwrap()
                .store()
                .snapshot()
                .unwrap()
                .cursor
                .incarnation
        );
        assert_eq!(value["hosts"][0]["eligible_for_start"], true);
        assert!(value["hosts"][0]["start_refusal_code"].is_null());
        for deployment in value["deployments"].as_array().unwrap() {
            assert_eq!(deployment["engine_kind"], "vllm");
            assert_eq!(deployment["api"], "chat");
        }
        let domains = value["hosts"][0]["domains"].as_array().unwrap();
        assert!(!domains.is_empty());
        assert!(domains
            .iter()
            .all(|d| d["status"] == "unavailable" && d["free_bytes"].is_null()));
        assert!(domains.iter().all(|d| {
            d["outside_use"]["status"] == "unavailable" && d["outside_use"]["bytes"].is_null()
        }));
    }
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
    // An ordinary explicit controller observation refreshes the passive cache.
    r._worker
        .commands()
        .observe_for_configuration("lab".into())
        .await
        .unwrap();
    assert_eq!(r.samples.swap(0, Ordering::SeqCst), 1);
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    // The policy's GPU and RAM share this single physical domain; the
    // composed read must not manufacture a second GPU capacity row.
    assert_eq!(value["hosts"][0]["domains"].as_array().unwrap().len(), 1);
    assert_eq!(value["hosts"][0]["domains"][0]["kind"], "unified");
    assert_eq!(
        value["hosts"][0]["domains"][0]["capacity_bytes"],
        1_u64 << 50
    );
    assert_eq!(value["hosts"][0]["domains"][0]["status"], "available");
    assert_eq!(
        value["hosts"][0]["domains"][0]["observation"]["observed_at_ms"],
        1000
    );
    assert!(
        value["hosts"][0]["domains"][0]["observation"]["age_ms"]
            .as_i64()
            .unwrap()
            > 0
    );
    assert_eq!(
        value["hosts"][0]["domains"][0]["outside_use"]["status"],
        "unavailable"
    );
    assert!(value["hosts"][0]["domains"][0]["outside_use"]["bytes"].is_null());
    // The ordinary observation cache owns attribution reduction, including a
    // bounded remainder. The route receives no process identities to serialize.
    let cache = r.owner.lock().unwrap().observations();
    let (mut sample, _) = cache.for_host("lab").remove(0);
    for (outside, expected) in [
        (None, None),
        (
            Some(keystone_domain::resources::OutsideProcesses {
                complete: false,
                processes: vec![],
                remainder: None,
            }),
            None,
        ),
        (
            Some(keystone_domain::resources::OutsideProcesses {
                complete: true,
                processes: vec![],
                remainder: None,
            }),
            Some(0_u64),
        ),
        (
            Some(keystone_domain::resources::OutsideProcesses {
                complete: true,
                processes: vec![keystone_domain::resources::OutsideProcess {
                    pid: 4_294_967_291,
                    name: Some("outside-holder-canary".into()),
                    bytes: 23,
                    keystone_state_dir: Some("/private/outside-state".into()),
                    other_keystone: true,
                }],
                remainder: Some(keystone_domain::resources::OutsideProcessRemainder {
                    count: 31,
                    bytes: 7,
                }),
            }),
            Some(30),
        ),
    ] {
        sample.outside_processes = outside;
        cache.record("lab", std::slice::from_ref(&sample));
        let (_, summary) =
            exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
        let outside = &summary["hosts"][0]["domains"][0]["outside_use"];
        assert_eq!(outside["bytes"].as_u64(), expected);
        assert_eq!(
            outside["status"],
            if expected.is_some() {
                "available"
            } else {
                "unavailable"
            }
        );
        let text = summary.to_string();
        for excluded in [
            "outside-holder-canary",
            "4294967291",
            "/private/outside-state",
            "processes",
            "remainder",
            "\"count\"",
        ] {
            assert!(!text.contains(excluded), "{excluded}");
        }
    }
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
    assert!(!r
        .owner
        .lock()
        .unwrap()
        .observations()
        .for_host("lab")
        .is_empty());
}

// T59: no unauthenticated inventory, no forwarding bypass, no query/method
// expansion. An authenticated synchronous refusal is visible with actual state.
#[tokio::test]
async fn authentication_refusals_and_failed_intents_preserve_state() {
    let r = role().await;
    for token in [None, Some(INFERENCE)] {
        assert_eq!(
            exchange(&r.router, request("GET", STATUS, token, Value::Null))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    let mut forwarded = request("GET", STATUS, Some(ADMIN), Value::Null);
    forwarded
        .headers_mut()
        .insert("forwarded", "for=127.0.0.1".parse().unwrap());
    assert_eq!(
        exchange(&r.router, forwarded).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        exchange(
            &r.router,
            request(
                "GET",
                &format!("{STATUS}?refresh=1"),
                Some(ADMIN),
                Value::Null
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (status, error) =
        exchange(&r.router, request("POST", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(error["error"]["code"], "method_not_allowed");
    let path = format!("/management/v1/deployments/{}/actions", r.id);
    let mut refused = request(
        "POST",
        &path,
        Some(ADMIN),
        json!({"action":"start", "expected_revision":999,"deadline_ms":100000}),
    );
    refused
        .headers_mut()
        .insert("idempotency-key", "desktop-refusal".parse().unwrap());
    let (code, refusal) = exchange(&r.router, refused).await;
    assert!(!code.is_success(), "{refusal}");
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    let row = value["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == r.id)
        .unwrap();
    assert_eq!(row["state"], "stopped");
    assert_eq!(row["last_problem"]["code"], refusal["error"]["code"]);
    assert!(row["last_problem"]["reason"].is_string());
    assert!(row["last_problem"]["action"].is_string());
}

// T59: embedded drain is durable, advisory, cached-only host eligibility.
#[tokio::test]
async fn standalone_host_eligibility_follows_durable_drain() {
    let r = role().await;
    r.owner
        .lock()
        .unwrap()
        .store()
        .begin_host_drain("lab", "desktop-drain", 1900)
        .unwrap();
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(value["hosts"][0]["eligible_for_start"], false);
    assert_eq!(
        value["hosts"][0]["start_refusal_code"],
        "host_policy_denied"
    );
    r.owner
        .lock()
        .unwrap()
        .store()
        .complete_host_drain("lab", "desktop-drain", 1901)
        .unwrap();
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(value["hosts"][0]["eligible_for_start"], true);
    assert!(value["hosts"][0]["start_refusal_code"].is_null());
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
}

// T59: the existing missing-policy start guard takes precedence over drain.
// Instance uncertainty is not promoted to a new whole-host admission policy.
#[tokio::test]
async fn standalone_without_published_policy_requires_reconciliation() {
    let r = role().await;
    r.owner
        .lock()
        .unwrap()
        .store()
        .begin_host_drain("lab", "desktop-drain", 1900)
        .unwrap();
    let writer = rusqlite::Connection::open(r._dir.path().join("srv.sqlite3")).unwrap();
    writer
        .execute("DELETE FROM host_resource_policies", [])
        .unwrap();
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(value["hosts"][0]["eligible_for_start"], false);
    assert_eq!(
        value["hosts"][0]["start_refusal_code"],
        "reconciliation_required"
    );
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
}

// T60/P3: the watch broker uses precisely these two composed routes. Keep the
// same coordinator sampler, inventory sampler and engine counters as T59.
#[tokio::test]
async fn event_subscription_and_projection_rereads_remain_passive() {
    let r = role().await;
    let (code, initial) =
        exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(code, StatusCode::OK);
    let response = r
        .router
        .clone()
        .oneshot(request(
            "GET",
            &format!(
                "/management/v1/events?after={}",
                initial["cursor"].as_str().unwrap()
            ),
            Some(ADMIN),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
    for index in 0..3 {
        // An abandoned, empty drain emits a real durable management event,
        // without starting/stopping a deployment or requesting an observation.
        {
            let owner = r.owner.lock().unwrap();
            let key = format!("passive-watch-{index}");
            owner
                .store()
                .begin_host_drain_until("lab", &key, 1900, Some(2000))
                .unwrap();
            assert_eq!(
                owner.store().expire_host_drain_intents(2000).unwrap(),
                vec![("lab".into(), key)]
            );
        }
        let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("durable event delivered within seconds")
            .unwrap()
            .unwrap();
        let frame = std::str::from_utf8(frame.data_ref().unwrap()).unwrap();
        assert!(
            frame.contains("event: host_drain_intent_expired\n"),
            "{frame}"
        );
        let event_cursor = frame
            .lines()
            .find_map(|line| line.strip_prefix("id: "))
            .unwrap();
        for _ in 0..3 {
            let (code, value) =
                exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(value["cursor"], event_cursor);
            assert_eq!(value["capabilities"]["cached_only"], true);
            assert_eq!(value["capabilities"]["watch"], true);
        }
        assert_eq!(r.samples.load(Ordering::SeqCst), 0);
        assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
        assert_eq!(r.engines.load(Ordering::SeqCst), 0);
    }
    drop(body);
    assert_eq!(r.samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.inventory_samples.load(Ordering::SeqCst), 0);
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
}

// T61 / ADR 0046 L2: an operate grant cannot plant a problem on a deployment.
// Scope refusals, malformed commands and invented identifiers leave the last
// problem alone; only a genuine refusal of an existing deployment is recorded.
#[tokio::test]
async fn an_operate_grant_cannot_plant_problems_on_deployments() {
    let r = role().await;
    let (code, issued) = exchange(
        &r.router,
        request(
            "POST",
            "/management/v1/desktop/grants",
            Some(ADMIN),
            json!({"scope":"operate","name":"widget"}),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    let token = issued["token"].as_str().unwrap().to_owned();
    let post = |path: String, body: Value| {
        let mut command = request("POST", &path, Some(&token), body);
        command
            .headers_mut()
            .insert("idempotency-key", "grant-problem".parse().unwrap());
        command
    };
    let actions = format!("/management/v1/deployments/{}/actions", r.id);
    let instance = format!("/management/v1/deployments/{}/instances/0/actions", r.id);
    let invented = ulid::Ulid::new();
    let good = json!({"action":"start","expected_revision":1});
    for (path, body, expected, refused) in [
        (
            actions.clone(),
            json!({"action":"start","evict":true,"expected_revision":1}),
            StatusCode::FORBIDDEN,
            "desktop_scope_refused",
        ),
        (
            instance.clone(),
            json!({"action":"park","expected_revision":1}),
            StatusCode::FORBIDDEN,
            "desktop_scope_refused",
        ),
        (
            actions.clone(),
            json!({"action":"start"}),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            format!("/management/v1/deployments/{invented}/actions"),
            good.clone(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            format!("/management/v1/deployments/{invented}/instances/3/actions"),
            good.clone(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let (code, value) = exchange(&r.router, post(path, body)).await;
        assert_eq!(code, expected, "{value}");
        assert_eq!(value["error"]["code"], refused);
    }
    let deployment = |value: &Value| {
        value["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == r.id)
            .unwrap()
            .clone()
    };
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(&token), Value::Null)).await;
    let row = deployment(&value);
    assert!(row["last_problem"].is_null(), "{row}");
    for instance in row["instances"].as_array().unwrap() {
        assert!(instance["last_problem"].is_null(), "{instance}");
    }
    // A genuine refusal of the existing deployment is still recorded.
    let (code, refusal) = exchange(
        &r.router,
        post(actions, json!({"action":"start","expected_revision":999})),
    )
    .await;
    assert!(!code.is_success(), "{refusal}");
    let (_, value) = exchange(&r.router, request("GET", STATUS, Some(&token), Value::Null)).await;
    assert_eq!(
        deployment(&value)["last_problem"]["code"],
        refusal["error"]["code"]
    );
}

// ADR 0046 / T61: on a standalone role Start admission takes its own reading
// of the host's memory before memory admission, so the age of the status
// cache's last reading (taken only when a model changes state, as on a host
// with no GPU to poll) must not make the Start hint say the view is stale. The
// same Start, sent as the hint says it can be, is admitted and runs.
#[tokio::test]
async fn a_standalone_start_hint_agrees_with_admission_however_old_the_cached_reading() {
    let r = role().await;
    r._worker
        .commands()
        .observe_for_configuration("lab".into())
        .await
        .unwrap();
    // A model that has already run on this host keeps its placement when stopped.
    rusqlite::Connection::open(r._dir.path().join("srv.sqlite3"))
        .unwrap()
        .execute("UPDATE deployment_instances SET host_id='lab'", [])
        .unwrap();
    let (_, status) = exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
    assert_eq!(status["capabilities"]["credential_kind"], "admin");
    let domain = &status["hosts"][0]["domains"][0];
    assert!(
        domain["observation"]["age_ms"].as_i64().unwrap() > 30_000,
        "{domain}"
    );
    let row = status["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == r.id)
        .unwrap();
    assert_eq!(row["state"], "stopped");
    let hint = &row["actions"][0];
    assert_eq!(hint["action"], "start");
    assert_eq!(hint["allowed"], true, "{hint}");
    assert!(hint["refusal"].is_null());
    let mut start = request(
        "POST",
        &format!("/management/v1/deployments/{}/actions", r.id),
        Some(ADMIN),
        json!({"action":"start","expected_revision":1,"deadline_ms":100000}),
    );
    start
        .headers_mut()
        .insert("idempotency-key", "stale-cache-start".parse().unwrap());
    let (code, accepted) = exchange(&r.router, start).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{accepted}");
    let mut last = Value::Null;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (_, status) =
                exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
            let row = status["deployments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == r.id)
                .unwrap()
                .clone();
            if row["state"] == "ready" {
                return;
            }
            last = row;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the accepted start did not run: {last}"));
}

// ADR 0046 / T61: start an actual frozen Custom revision through the composed
// HTTP route. The normal worker builds its real launch plan and the injected
// bindings drive only a Fake. Park then performs real admission, refuses with
// the same code under admin/grant credentials, and leaves last_problem alone.
// CPU/Fake coverage, not qualification of a custom engine.
#[tokio::test]
async fn an_unsupported_custom_park_keeps_stop_and_does_not_plant_a_last_problem() {
    use keystone_config::custom::{CustomManifest, CustomProfile};
    use keystone_config::registration::{custom_profile_document, CustomProfileSpec};
    let r = role().await;
    let fence = {
        let document: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = document["input"]["host"].clone();
        let mut deployment = document["input"]["deployment"].clone();
        deployment["name"] = json!("custom-model");
        deployment["routes"] = json!(["custom-model"]);
        let manifest = CustomManifest::from_value(json!({
            "kind":"custom_engine", "schema_version":1, "api":"chat",
            "args":["--host","{host}","--port","{port}","--model","{model_dir}"]
        }))
        .unwrap();
        let mut profile = custom_profile_document(&CustomProfileSpec {
            executable: "/opt/serve/bin/serve".into(),
            custom: CustomProfile::new(manifest),
            installation_drift: keystone_config::effective::InstallationDrift::Warn,
            env: Default::default(),
            approved_env: vec![],
        });
        profile["revision"] = deployment["runtime_profile_revision"].clone();
        host["runtime_profiles"]["local"] = profile;
        deployment.as_object_mut().unwrap().remove("residency");
        deployment.as_object_mut().unwrap().remove("engine_config");
        let owner = r.owner.lock().unwrap();
        let store = owner.store();
        store
            .create_stopped_managed_configuration(
                owner.session(),
                "owner",
                "custom-model",
                &json!({"config":deployment}).to_string(),
                &host,
                1900,
            )
            .unwrap()
    };
    assert_eq!(r.engines.load(Ordering::SeqCst), 0);
    let mut start = request(
        "POST",
        &format!("/management/v1/deployments/{}/actions", fence.deployment_id),
        Some(ADMIN),
        json!({
            "action":"start",
            "expected_revision":fence.revision,
            "deadline_ms":100_000
        }),
    );
    start
        .headers_mut()
        .insert("idempotency-key", "custom-start".parse().unwrap());
    let (code, accepted) = exchange(&r.router, start).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{accepted}");
    let mut last = Value::Null;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (_, status) =
                exchange(&r.router, request("GET", STATUS, Some(ADMIN), Value::Null)).await;
            let row = status["deployments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == fence.deployment_id)
                .unwrap()
                .clone();
            if row["state"] == "ready" && row["operation"].is_null() {
                return;
            }
            last = row;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the Custom revision did not reach Ready through Fake: {last}"));
    let engine_calls = r.engines.load(Ordering::SeqCst);
    assert!(
        engine_calls > 0,
        "normal Start must build and drive the Fake binding"
    );
    let (code, issued) = exchange(
        &r.router,
        request(
            "POST",
            "/management/v1/desktop/grants",
            Some(ADMIN),
            json!({"scope":"operate","name":"custom-operator"}),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{issued}");
    let token = issued["token"].as_str().unwrap();
    for credential in [ADMIN, token] {
        let (_, status) = exchange(
            &r.router,
            request("GET", STATUS, Some(credential), Value::Null),
        )
        .await;
        let row = status["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == fence.deployment_id)
            .unwrap();
        assert_eq!(row["engine_kind"], "custom");
        assert_eq!(row["state"], "ready");
        let park = row["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == "park")
            .unwrap();
        assert_eq!(park["allowed"], false);
        assert_eq!(park["refusal"]["code"], "unsupported_capability");
        assert!(row["last_problem"].is_null());
        assert!(row["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "stop" && a["allowed"] == true));
        let mut body = json!({"action":"park","expected_revision":fence.revision});
        if credential == ADMIN {
            body["deadline_ms"] = json!(100_000);
        }
        let mut park = request(
            "POST",
            &format!("/management/v1/deployments/{}/actions", fence.deployment_id),
            Some(credential),
            body,
        );
        let key = if credential == ADMIN {
            "custom-admin-park"
        } else {
            "custom-grant-park"
        };
        park.headers_mut()
            .insert("idempotency-key", key.parse().unwrap());
        let (code, refusal) = exchange(&r.router, park).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{refusal}");
        assert_eq!(refusal["error"]["code"], "unsupported_capability");
        let (_, status) = exchange(
            &r.router,
            request("GET", STATUS, Some(credential), Value::Null),
        )
        .await;
        let row = status["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == fence.deployment_id)
            .unwrap();
        assert_eq!(row["state"], "ready");
        assert!(row["last_problem"].is_null(), "{row}");
        assert!(row["instances"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["last_problem"].is_null()));
    }
    assert_eq!(r.engines.load(Ordering::SeqCst), engine_calls);
}
