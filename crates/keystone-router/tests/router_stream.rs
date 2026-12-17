//! Streaming chat (SSE pass-through) and conservative in-flight accounting
//! (T17 groundwork): client disconnect is NOT proof the engine stopped —
//! the guard stays registered until the backend stream ends or the work is
//! released.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use keystone_controller::Controller;
use keystone_router::admission::InFlight;
use keystone_router::forwarders::StaticForwarders;
use keystone_router::{QueueLimits, RouterDeps};
use keystone_store::Store;
use keystone_testkit::FakeEngine;
use tower::ServiceExt;

async fn app_streaming(
    keys: Arc<keystone_store::inference_keys::InferenceKeys>,
) -> (axum::Router, Arc<Controller>) {
    let shared = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let fake = Arc::new(FakeEngine::new());
    let controller = Arc::new(Controller::new(
        shared.clone(),
        fake.clone() as Arc<dyn keystone_adapters::EngineAdapter>,
        Arc::new(keystone_testkit::FakeLauncher::new()),
    ));
    let deps = RouterDeps {
        controller: controller.clone(),
        forwards: Arc::new(StaticForwarders(HashMap::from([(
            "fake".to_string(),
            fake.clone() as Arc<dyn keystone_adapters::ChatForward>,
        )]))),
        limits: QueueLimits {
            max_requests_per_deployment: 8,
            max_buffered_bytes_total: 64 * 1024,
        },
        inference_keys: Some(keys),
        inflight: Arc::new(keystone_router::admission::InFlight::default()),
        activation_join: Arc::new(keystone_router::WakeJoin::new()),
        tracing: keystone_trace::Tracing::off(),
    };
    (keystone_router::serve_router(deps), controller)
}

fn req(_id: &str, name: &str) -> keystone_controller::DeployRequest {
    keystone_controller::DeployRequest {
        name: name.into(),
        kind: "fake".into(),
        manifest: format!(r#"{{"kind":"model","name":"{name}"}}"#).into_bytes(),
        route_model_id: Some(name.into()),
    }
}

// T64 T17 T19: revoke after stream acceptance. Its response still ends
// normally, but the same router refuses a new request with the old key.
#[tokio::test]
async fn streaming_chat_finishes_after_revocation() {
    // (deployed through the switch task's full path in Task 11; here the
    // router dispatches the READY deployment directly)
    use keystone_store::inference_keys::{fingerprint, Actor, InferenceKeys};
    let store = Store::open_in_memory().unwrap();
    let keys = Arc::new(InferenceKeys::open(&store, fingerprint("test-key"), 10).unwrap());
    keys.create(
        &store,
        "other",
        fingerprint("other-key"),
        20,
        Actor::Administrator,
    )
    .unwrap();
    let (router, controller) = app_streaming(keys.clone()).await;
    let id = controller
        .submit_deploy(req("s1", "stream-m"))
        .await
        .unwrap();
    let op = controller
        .request_transition(&id, keystone_domain::LifecycleAction::Start)
        .await
        .unwrap();
    controller.wait_terminal(&op).await.unwrap();

    let res = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("Authorization", "Bearer test-key")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({"model": "stream-m", "stream": true,
                        "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    keys.revoke(&store, "default", 30, Actor::Administrator)
        .unwrap();
    for (token, expected) in [("test-key", 401), ("other-key", 200)] {
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::get("/v1/models")
                    .header("authorization", format!("Bearer {token}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let data_lines: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("data: "))
        .map(|l| &l[6..])
        .collect();
    assert_eq!(
        data_lines.last(),
        Some(&"[DONE]"),
        "SSE ends with [DONE]: {text}"
    );
}

#[tokio::test]
async fn abandoned_request_keeps_inflight_until_confirmed() {
    let inflight = InFlight::default();
    // Client disconnect = abandon; the guard is held until the backend
    // completes or the engine reports quiescence (SPEC §10, amended 2026-10-01).
    let guard = inflight.guard("d1");
    assert_eq!(inflight.current("d1"), 1);
    // Simulate the client leaving mid-stream: the request is abandoned but
    // the guard is still held (engine may still be working).
    let abandoned = guard.abandon();
    assert_eq!(
        inflight.current("d1"),
        1,
        "abandoned ≠ stopped: accounting retained"
    );
    // Backend stream ends → confirmed → released.
    abandoned.release();
    assert_eq!(inflight.current("d1"), 0);
}

#[tokio::test]
async fn completion_releases_accounting() {
    let inflight = InFlight::default();
    let guard = inflight.guard("d2");
    assert_eq!(inflight.current("d2"), 1);
    drop(guard); // normal completion releases
    assert_eq!(inflight.current("d2"), 0);
}
