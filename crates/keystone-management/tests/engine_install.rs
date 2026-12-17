//! T58 / SPEC §14 / ADR 0044: authenticated resource and short-job contracts.
mod support;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    Router,
};
use keystone_management::{
    host_admin::{self, Failure, HostAdminSource, Operation, UnavailableHostAdmin},
    ManagementCredentials,
};
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;
const ADMIN: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";
#[derive(Default)]
struct Recorder(Mutex<Vec<(String, Operation)>>);
impl HostAdminSource for Recorder {
    fn execute(
        &self,
        host: String,
        operation: Operation,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send + '_>> {
        self.0.lock().unwrap().push((host, operation));
        Box::pin(async { Ok(json!({"accepted":true})) })
    }
}
fn router(source: Arc<dyn HostAdminSource>) -> Router {
    support::composed(
        ManagementCredentials::from_trusted_resolver(ADMIN, INFERENCE).unwrap(),
        host_admin::router(source),
    )
}
async fn call(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    credential: Option<&str>,
) -> (u16, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(credential) = credential {
        request = request.header("authorization", format!("Bearer {credential}"));
    }
    let body = if let Some(body) = body {
        request = request.header("content-type", "application/json");
        Body::from(body.to_string())
    } else {
        Body::empty()
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
// T58: exact host/operation identity survives every frontend resource.
#[tokio::test]
async fn resources_dispatch_bounded_controls_not_synchronous_builds() {
    let source = Arc::new(Recorder::default());
    let app = router(source.clone());
    for (method, path, body, expected, status) in [
        (
            "POST",
            "/management/v1/hosts/selected/engine-installs/inputs",
            Some(json!({"digest":"abc","offset":0,"hex":"00","complete":true})),
            json!({"action":"upload","digest":"abc","offset":0,"hex":"00","complete":true}),
            200,
        ),
        (
            "POST",
            "/management/v1/hosts/selected/engine-installs/preview",
            Some(json!({"spec_digest":"abc","files":[]})),
            json!({"action":"preview","spec_digest":"abc","files":[]}),
            200,
        ),
        (
            "POST",
            "/management/v1/hosts/selected/engine-installs",
            Some(json!({"digest":"a".repeat(64),"confirm_name":"sglang"})),
            json!({"action":"start","digest":format!("sha256:{}", "a".repeat(64)),"confirm_name":"sglang"}),
            202,
        ),
        (
            "GET",
            "/management/v1/hosts/selected/engine-installs",
            None,
            json!({"action":"list"}),
            200,
        ),
        (
            "GET",
            "/management/v1/operations/job-one?host=selected",
            None,
            json!({"action":"status","operation_id":"job-one"}),
            200,
        ),
        (
            "POST",
            "/management/v1/operations/job-one/cancel?host=selected",
            None,
            json!({"action":"cancel","operation_id":"job-one"}),
            200,
        ),
        (
            "POST",
            "/management/v1/hosts/selected/engine-installs/job-one/uninstall/preview",
            Some(json!({})),
            json!({"action":"uninstall_preview","operation_id":"job-one"}),
            200,
        ),
        (
            "POST",
            "/management/v1/hosts/selected/engine-installs/job-one/uninstall",
            Some(json!({"digest":format!("sha256:{}", "b".repeat(64)),"confirm_name":"job-one"})),
            json!({"action":"uninstall","operation_id":"job-one","digest":format!("sha256:{}", "b".repeat(64)),"confirm_name":"job-one"}),
            200,
        ),
    ] {
        assert_eq!(
            call(&app, method, path, body, Some(ADMIN)).await.0,
            status,
            "{path}"
        );
        assert_eq!(
            source.0.lock().unwrap().last(),
            Some(&("selected".into(), Operation::EngineInstall(expected)))
        );
    }
}
// T58: installation is management authority, not inference authority or a way
// to inject authoritative usage/accounting through a browser request.
#[tokio::test]
async fn installation_routes_keep_authentication_and_usage_boundary() {
    let source = Arc::new(Recorder::default());
    let app = router(source.clone());
    let path = "/management/v1/hosts/selected/engine-installs";
    for credential in [None, Some(INFERENCE)] {
        assert_eq!(
            call(
                &app,
                "POST",
                path,
                Some(json!({"digest":"plan","confirm_name":"sglang"})),
                credential
            )
            .await
            .0,
            401
        );
    }
    for body in [
        json!({"action":"uninstall"}),
        json!({"usage":{}}),
        json!({"usage_json":"{}"}),
        json!({"accounting":{}}),
    ] {
        assert_eq!(
            call(&app, "POST", path, Some(body), Some(ADMIN)).await.0,
            400
        );
    }
    assert!(source.0.lock().unwrap().is_empty());
}

// T58: every HTTP client, including a browser, receives the same confirmation
// errors before any installation or removal can reach the host.
#[tokio::test]
async fn missing_or_malformed_confirmation_never_dispatches() {
    let source = Arc::new(Recorder::default());
    let app = router(source.clone());
    for path in [
        "/management/v1/hosts/selected/engine-installs",
        "/management/v1/hosts/selected/engine-installs/job-one/uninstall",
    ] {
        for digest in [Value::Null, json!("short"), json!("A".repeat(64))] {
            let (status, response) = call(
                &app,
                "POST",
                path,
                Some(json!({"digest":digest,"confirm_name":"job-one"})),
                Some(ADMIN),
            )
            .await;
            assert_eq!(status, 409, "{response}");
            assert_eq!(response["error"]["code"], "confirmation_required");
        }
    }
    assert!(source.0.lock().unwrap().is_empty());
}
// T58 / ADR 0017: a server without execution support refuses by capability name.
#[tokio::test]
async fn unavailable_server_names_the_missing_install_capability() {
    let (status, value) = call(
        &router(Arc::new(UnavailableHostAdmin)),
        "POST",
        "/management/v1/hosts/selected/engine-installs/preview",
        Some(json!({"spec_digest":"abc","files":[]})),
        Some(ADMIN),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        value["error"]["code"],
        "server_capability_missing:engine_install_v1"
    );
}
