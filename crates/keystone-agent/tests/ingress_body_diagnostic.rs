use axum::{extract::Request, routing::post, Router};
use keystone_adapters::{
    forward::{engine_forwarder_on, CacheSalt, RequestIdLane},
    request::InferenceRequest,
    traits::{AdapterError, DeliveryFailed, EmbeddingSink},
};
use keystone_agent::ingress::{Ingress, IngressScope};
use std::sync::Mutex;

static EVENTS: Mutex<Vec<serde_json::Value>> = Mutex::new(Vec::new());
fn capture(event: &serde_json::Value) -> Option<String> {
    if event["event"] == "inference_forward_failed" {
        EVENTS.lock().unwrap().push(event.clone());
    }
    None
}
struct Sink;
#[async_trait::async_trait]
impl EmbeddingSink for Sink {
    async fn send(&mut self, _: Vec<u8>) -> Result<(), DeliveryFailed> {
        Ok(())
    }
}
async fn serve(router: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, task)
}

// T19 T47 T37: a body above 8 MiB crosses the real ingress, and a failure
// after that upload still emits only the existing content-free diagnostic.
// No request or response content, native key, or destination is retained.
#[tokio::test]
async fn large_upload_through_ingress_keeps_the_failure_diagnostic_content_free() {
    keystone_domain::role_log::set_formatter(capture);
    keystone_domain::role_log::set_mode(keystone_domain::role_log::Mode::Text);
    let engine = Router::new().route(
        "/v1/embeddings",
        post(|request: Request| async {
            let body = axum::body::to_bytes(request.into_body(), 16 << 20)
                .await
                .unwrap();
            assert!(body.len() > 8 << 20);
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["model"], "served");
            (
                [("content-type", "application/json")],
                "response-content-must-not-be-logged",
            )
        }),
    );
    let (target, engine_task) = serve(engine).await;
    let ingress = Ingress::new().unwrap();
    ingress.set_body_limit(16 << 20).unwrap();
    let scope = IngressScope {
        host_id: "host".into(),
        deployment_id: "deployment".into(),
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        member_id: "head".into(),
        generation: 1,
        revision: 1,
        instance_index: 0,
    };
    ingress
        .register(scope.clone(), target, "served".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&scope).unwrap();
    let (address, ingress_task) = serve(ingress.router()).await;
    let forward = engine_forwarder_on(
        format!("http://{address}").parse().unwrap(),
        "served".into(),
        Some(hex::encode([1; 32])),
        CacheSalt::for_launch(None, "deployment", 1),
        RequestIdLane::IngressWithoutAbort,
    );
    let raw = format!(
        r#"{{"model":"public","input":"request-content-must-not-be-logged{}"}}"#,
        "a".repeat(9 << 20)
    );
    let body = InferenceRequest::parse(raw.into()).unwrap();
    assert!(matches!(
        forward.forward_embedding(&body, &mut Sink).await,
        Err(AdapterError::Uncertain(_))
    ));
    let events = EVENTS.lock().unwrap();
    let event = events
        .iter()
        .find(|event| event["reason"] == "malformed_answer")
        .expect("failure diagnostic after a large upload");
    assert!(event["request_body_bytes"].as_u64().unwrap() > 8 << 20);
    assert_eq!(event["endpoint"], "/v1/embeddings");
    assert!(event["bytes_sent"].is_null());
    let logged = event.to_string();
    for private in [
        "request-content-must-not-be-logged".to_owned(),
        "response-content-must-not-be-logged".to_owned(),
        target.to_string(),
        address.to_string(),
        hex::encode([1; 32]),
        hex::encode([2; 32]),
    ] {
        assert!(!logged.contains(&private));
    }
    ingress_task.abort();
    engine_task.abort();
}
