//! Contract tests for the vLLM adapter behind the F0 EngineAdapter trait.
//! Runs against a mock engine HTTP surface; the adapter must honor the
//! deep-park policy gate, uncertainty semantics, and readiness rules.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::Json;
use harness::{run_conformance, ParkGateMode};
use keystone_adapters::traits::EngineAdapter;
use keystone_adapters::vllm::VllmAdapter;
use keystone_adapters::ParkPolicy;
use keystone_adapters::{MemberRef, ParkLevel, Readiness};
use keystone_testkit::FakeLauncher;

#[derive(Clone, Default)]
struct MockState {
    sleep_hits: Arc<AtomicUsize>,
    wake_hits: Arc<AtomicUsize>,
    rpc_hits: Arc<AtomicUsize>,
    reset_rejected: Arc<AtomicBool>,
    restore_events: Arc<Mutex<Vec<&'static str>>>,
}

async fn models() -> Json<serde_json::Value> {
    Json(serde_json::json!({"data": [{"id": "toy-model"}]}))
}

async fn do_sleep(State(st): State<MockState>) -> Json<serde_json::Value> {
    st.sleep_hits.fetch_add(1, Ordering::SeqCst);
    Json(serde_json::json!({"sleep": true}))
}

async fn do_wake(State(st): State<MockState>) -> Json<serde_json::Value> {
    st.restore_events.lock().unwrap().push("wake");
    st.wake_hits.fetch_add(1, Ordering::SeqCst);
    Json(serde_json::json!({"awake": true}))
}

async fn rpc(State(st): State<MockState>) -> Json<serde_json::Value> {
    st.restore_events.lock().unwrap().push("reload");
    st.rpc_hits.fetch_add(1, Ordering::SeqCst);
    Json(serde_json::json!({"ok": true}))
}

async fn reset_cache(State(st): State<MockState>) -> Json<serde_json::Value> {
    st.restore_events.lock().unwrap().push("reset_cache");
    Json(serde_json::json!({"success": !st.reset_rejected.load(Ordering::SeqCst)}))
}

async fn spawn_mock() -> (SocketAddr, MockState) {
    let st = MockState::default();
    let app = axum::Router::new()
        .route("/v1/models", get(models))
        .route("/sleep", post(do_sleep))
        .route("/wake_up", post(do_wake))
        .route("/collective_rpc", post(rpc))
        .route("/reset_prefix_cache", post(reset_cache))
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, st)
}

fn member() -> MemberRef {
    MemberRef {
        deployment_id: "d".into(),
        member_id: "m".into(),
    }
}

#[tokio::test]
async fn readiness_requires_served_model_not_liveness() {
    let (addr, _st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Disabled,
        "toy-model".into(),
    );
    // Mock serves "toy-model" → Ready.
    assert!(matches!(
        a.check_readiness(&member()).await.unwrap(),
        Readiness::Ready
    ));
}

// T21: SPEC §9.1 security gate — deep-park is refused when the host disables it.
#[tokio::test]
async fn park_refused_when_disabled_without_engine_call() {
    let (addr, st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Disabled,
        "toy-model".into(),
    );
    let out = a.park(&member(), ParkLevel::Two).await;
    assert!(matches!(
        out,
        Err(keystone_adapters::AdapterError::PolicyDenied)
    ));
    assert_eq!(
        st.sleep_hits.load(Ordering::SeqCst),
        0,
        "no engine call under denial"
    );
    // Level 1 (restart-level) is also policy-gated on the vllm-sleep profile:
    let out1 = a.park(&member(), ParkLevel::One).await;
    assert!(matches!(
        out1,
        Err(keystone_adapters::AdapterError::PolicyDenied)
    ));
}

// T21: SPEC §9.1 security gate — the default policy permits deep-park.
#[tokio::test]
async fn park_permitted_by_default() {
    assert_eq!(ParkPolicy::default(), ParkPolicy::Enabled);
    let (addr, st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::default(),
        "toy-model".into(),
    );
    let out = a.park(&member(), ParkLevel::Two).await;
    assert!(matches!(
        out,
        Ok(keystone_adapters::ParkOutcome::Parked { .. })
    ));
    assert_eq!(
        st.sleep_hits.load(Ordering::SeqCst),
        1,
        "engine call made under default policy"
    );
}

#[tokio::test]
async fn allowed_policy_parks_and_restores_with_collective_once() {
    let (addr, st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Enabled,
        "toy-model".into(),
    );
    let out = a.park(&member(), ParkLevel::Two).await.unwrap();
    assert!(matches!(out, keystone_adapters::ParkOutcome::Parked { .. }));
    assert_eq!(st.sleep_hits.load(Ordering::SeqCst), 1);

    // Parked-state observability: inspect reports Parked, readiness not Ready.
    let st_obs = a.inspect(&member()).await.unwrap();
    assert!(matches!(st_obs.phase, keystone_adapters::Phase::Parked));
    assert_eq!(st_obs.build_fingerprint.as_deref(), Some("vllm-test-1"));

    a.restore(&member()).await.unwrap();
    assert_eq!(st.wake_hits.load(Ordering::SeqCst), 1, "wake once");
    assert_eq!(
        st.rpc_hits.load(Ordering::SeqCst),
        1,
        "collective once via lead"
    );
    assert_eq!(
        *st.restore_events.lock().unwrap(),
        ["wake", "reload", "reset_cache"]
    );
    let after = a.inspect(&member()).await.unwrap();
    assert!(matches!(after.phase, keystone_adapters::Phase::Ready));
}

#[tokio::test]
async fn rejected_cache_reset_does_not_release_parked_readiness() {
    let (addr, st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Enabled,
        "toy-model".into(),
    );
    a.park(&member(), ParkLevel::Two).await.unwrap();
    st.reset_rejected.store(true, Ordering::SeqCst);
    assert!(
        a.restore(&member()).await.is_err(),
        "HTTP 200 with success=false is not restoration"
    );
    assert!(matches!(
        a.check_readiness(&member()).await.unwrap(),
        Readiness::Initializing
    ));
}

#[tokio::test]
async fn park_state_is_per_member_not_per_profile() {
    // The adapter is a per-profile singleton shared by deployments riding
    // the same profile: member A's park must never make member B report
    // Initializing purely from A's park state (the fake's per-member state
    // mirrored; F1 design §3 parked-state observability).
    let (addr, _st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Enabled,
        "toy-model".into(),
    );
    let ma = MemberRef {
        deployment_id: "da".into(),
        member_id: "da-head".into(),
    };
    let mb = MemberRef {
        deployment_id: "db".into(),
        member_id: "db-head".into(),
    };

    // Member A parks (sleep applied → A's park flag set).
    a.park(&ma, ParkLevel::Two).await.unwrap();
    assert!(
        matches!(
            a.check_readiness(&ma).await.unwrap(),
            Readiness::Initializing
        ),
        "A parked → never Ready (parked-state observability)"
    );

    // Member B shares the adapter: A's park must not leak — the mock
    // lists the served model, so B reads Ready.
    assert!(
        matches!(a.check_readiness(&mb).await.unwrap(), Readiness::Ready),
        "B must not inherit A's park state (per-member observability)"
    );

    // B parks independently; A stays parked until restored.
    a.park(&mb, ParkLevel::Two).await.unwrap();
    assert!(matches!(
        a.check_readiness(&mb).await.unwrap(),
        Readiness::Initializing
    ));
    a.restore(&ma).await.unwrap();
    assert!(matches!(
        a.check_readiness(&ma).await.unwrap(),
        Readiness::Ready
    ));
    assert!(matches!(
        a.check_readiness(&mb).await.unwrap(),
        Readiness::Initializing
    ));
}

#[tokio::test]
async fn cancel_without_ack_is_uncertain_no_call() {
    let (addr, _st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Disabled,
        "toy-model".into(),
    );
    let out = a
        .cancel_work(
            &member(),
            &keystone_adapters::RequestRef { id: "r1".into() },
            false,
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        keystone_adapters::CancellationOutcome::Uncertain
    ));
}

#[tokio::test]
async fn passes_conformance_suite() {
    let (addr, _st) = spawn_mock().await;
    let a = VllmAdapter::new(
        format!("http://{addr}").parse().unwrap(),
        None,
        "vllm-test-1".into(),
        ParkPolicy::Disabled,
        "toy-model".into(),
    );
    let launcher = FakeLauncher::new();
    let results = run_conformance(&a, &launcher, ParkGateMode::ProfileGated).await;
    let failures: Vec<_> = results.iter().filter(|r| !r.passed()).collect();
    assert!(failures.is_empty(), "conformance failures: {failures:?}");
}

/// Spec §3 and SPEC §6.1: the engine guards `/v1` with the per-launch key, so the
/// adapter's own readiness probe must present it. Found live on host-a: the
/// probe went out without the key, the engine answered 401, and a healthy launch
/// failed as uncertain. The guarded mock answers `/v1/models` only under the exact
/// bearer token this adapter was given.
// T10
#[tokio::test]
async fn readiness_probe_carries_the_engine_key() {
    use axum::http::{HeaderMap, StatusCode};
    const KEY: &str = "0f0e0d0c0b0a09080706050403020100ffeeddccbbaa99887766554433221100";
    async fn guarded(headers: HeaderMap) -> Result<Json<serde_json::Value>, StatusCode> {
        match headers.get("authorization").and_then(|v| v.to_str().ok()) {
            Some(value) if value == format!("Bearer {KEY}") => Ok(Json(serde_json::json!({
                "object": "list", "data": [{"id": "toy-model"}]
            }))),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    }
    let app = axum::Router::new().route("/v1/models", get(guarded));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(socket, app).await.unwrap();
    });
    let build = || {
        VllmAdapter::new(
            format!("http://{addr}").parse().unwrap(),
            None,
            "vllm-test-1".into(),
            ParkPolicy::Disabled,
            "toy-model".into(),
        )
    };
    // Without the key the probe is refused, and a refusal is an error, never a
    // quiet "still initializing" that a launch would wait out.
    assert!(build().check_readiness(&member()).await.is_err());
    let keyed = build().with_engine_key(KEY.into());
    assert!(matches!(
        keyed.check_readiness(&member()).await.unwrap(),
        Readiness::Ready
    ));
}
