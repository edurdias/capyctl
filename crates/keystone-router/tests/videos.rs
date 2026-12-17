//! ADR 0053 acceptance tests (T76–T79): asynchronous video generation
//! lifecycle, private artifact staging with immediate GPU lease release,
//! input/quota/key-isolation gating, cancellation/timeout/restart recovery,
//! and SSRF-hardened decoupled outbound callbacks.
//!
//! Note: CPU and mock-engine tests verify controller/router contracts only;
//! they are not live hardware qualification.

#[path = "support/ingress.rs"]
mod ingress;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use keystone_adapters::traits::WorkObservation;
use keystone_config::effective::DeploymentApi;
use keystone_config::videos::{
    sign_callback_payload, VideoArtifactsPolicy, VideoCallbacksPolicy, VideoInputKind,
};
use keystone_controller::fault::LifecycleFault;
use keystone_controller::operations::OperationHandle;
use keystone_controller::port::{LifecyclePort, RuntimeEndpoint};
use keystone_controller::request_leases::{LeaseEnd, LeaseRefused, RequestLease};
use keystone_domain::{LifecycleAction, LifecycleState};
use keystone_router::admission::InFlight;
use keystone_router::forwarders::LiveForwarders;
use keystone_router::videos::{VideoService, VideoServiceConfig};
use keystone_router::{serve_router_with_videos, QueueLimits, RouterDeps, WakeJoin};
use keystone_store::deployments::{DeploymentRow, OperationRow, PublicRoute};
use keystone_store::inference_keys::{fingerprint, Actor, InferenceKeys};
use keystone_store::video_artifacts::VideoArtifactStore;
use keystone_store::video_jobs::NewVideoJob;
use keystone_store::Store;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

const VIDEO_ROUTE: &str = "capy-video";
const CHAT_ROUTE: &str = "capy-chat";
const SERVED_MODEL: &str = "internal-video-v1";
const KEY_A: &str = "capy_secret_alpha_1234567890";
const KEY_B: &str = "capy_secret_bravo_0987654321";

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("keystone-{label}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MockAuthority {
    endpoint: Mutex<Option<String>>,
    engine_key: String,
    video_inputs: Vec<VideoInputKind>,
    max_concurrent: u32,
    activations: AtomicUsize,
    open_leases: AtomicUsize,
    closed_leases: AtomicUsize,
    lease_seq: AtomicUsize,
    body_limit: Option<usize>,
}

impl MockAuthority {
    fn new(endpoint: String, video_inputs: Vec<VideoInputKind>, max_concurrent: u32) -> Arc<Self> {
        Self::with_engine_key(
            endpoint,
            "engine-secret".into(),
            video_inputs,
            max_concurrent,
        )
    }

    fn with_engine_key(
        endpoint: String,
        engine_key: String,
        video_inputs: Vec<VideoInputKind>,
        max_concurrent: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            endpoint: Mutex::new(Some(endpoint)),
            engine_key,
            video_inputs,
            max_concurrent,
            activations: AtomicUsize::new(0),
            open_leases: AtomicUsize::new(0),
            closed_leases: AtomicUsize::new(0),
            lease_seq: AtomicUsize::new(0),
            body_limit: None,
        })
    }

    fn stop_engine(&self) {
        *self.endpoint.lock().unwrap() = None;
    }
}

#[async_trait]
impl LifecyclePort for MockAuthority {
    fn find_deployment_by_route(
        &self,
        route: &str,
    ) -> Result<Option<DeploymentRow>, LifecycleFault> {
        let (id, name) = match route {
            VIDEO_ROUTE => ("dep-video", VIDEO_ROUTE),
            CHAT_ROUTE => ("dep-chat", CHAT_ROUTE),
            _ => return Ok(None),
        };
        Ok(Some(DeploymentRow {
            id: id.into(),
            name: name.into(),
            kind: "custom".into(),
            route_model_id: Some(name.into()),
            desired_state: LifecycleState::Ready,
            observed_state: LifecycleState::Ready,
            schema_version: 1,
            current_generation: 1,
        }))
    }

    fn list_enabled_routes(&self) -> Result<Vec<PublicRoute>, LifecycleFault> {
        Ok(vec![
            PublicRoute {
                id: VIDEO_ROUTE.into(),
                api: DeploymentApi::Videos,
                field_types: Vec::new(),
                inputs: Vec::new(),
                video_inputs: self.video_inputs.clone(),
            },
            PublicRoute {
                id: CHAT_ROUTE.into(),
                api: DeploymentApi::Chat,
                field_types: Vec::new(),
                inputs: Vec::new(),
                video_inputs: Vec::new(),
            },
        ])
    }

    fn deployment_api(&self, deployment: &str) -> Result<DeploymentApi, LifecycleFault> {
        match deployment {
            "dep-video" => Ok(DeploymentApi::Videos),
            "dep-chat" => Ok(DeploymentApi::Chat),
            other => Err(LifecycleFault::NotFound(other.into())),
        }
    }

    fn inference_body_limit(&self) -> Result<Option<usize>, LifecycleFault> {
        Ok(self.body_limit)
    }

    fn deployment_field_types(
        &self,
        _deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::FieldType>, LifecycleFault> {
        Ok(Vec::new())
    }

    fn deployment_inputs(
        &self,
        _deployment: &str,
    ) -> Result<Vec<keystone_config::extractions::InputKind>, LifecycleFault> {
        Ok(Vec::new())
    }

    fn deployment_video_inputs(
        &self,
        deployment: &str,
    ) -> Result<Vec<VideoInputKind>, LifecycleFault> {
        if deployment == "dep-video" {
            Ok(self.video_inputs.clone())
        } else {
            Ok(Vec::new())
        }
    }

    fn deployment_max_concurrent_jobs(&self, _deployment: &str) -> Result<u32, LifecycleFault> {
        Ok(self.max_concurrent)
    }

    fn get_deployment(&self, id: &str) -> Result<Option<DeploymentRow>, LifecycleFault> {
        let route = match id {
            "dep-video" => VIDEO_ROUTE,
            "dep-chat" => CHAT_ROUTE,
            _ => return Ok(None),
        };
        self.find_deployment_by_route(route)
    }

    fn latest_operation(
        &self,
        _deployment_id: &str,
    ) -> Result<Option<OperationRow>, LifecycleFault> {
        Ok(None)
    }

    fn ready_deployments_excluding(
        &self,
        _deployment: &str,
    ) -> Result<Vec<String>, LifecycleFault> {
        Ok(Vec::new())
    }

    fn runtime_endpoint(
        &self,
        deployment: &str,
    ) -> Result<Option<RuntimeEndpoint>, LifecycleFault> {
        if deployment != "dep-video" {
            return Ok(None);
        }
        let guard = self.endpoint.lock().unwrap();
        Ok(guard.as_ref().map(|ep| RuntimeEndpoint {
            endpoint: ep.clone(),
            served_model: SERVED_MODEL.into(),
            engine_key: Some(self.engine_key.clone()),
            incarnation: "inc-1".into(),
            engine: Some("custom".into()),
            deployment_id: deployment.into(),
            revision: 1,
            request_abort: false,
            engine_trace: false,
            cache_salt_supported: false,
        }))
    }

    async fn open_request_lease(
        &self,
        _deployment: &str,
        _max_per_deployment: usize,
    ) -> Result<Option<RequestLease>, LeaseRefused> {
        let seq = self.lease_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.open_leases.fetch_add(1, Ordering::SeqCst);
        Ok(Some(RequestLease::unrecorded(&format!("lease-{seq}"))))
    }

    async fn close_request_lease(
        &self,
        _lease: RequestLease,
        _end: LeaseEnd,
    ) -> Result<(), LeaseRefused> {
        self.open_leases.fetch_sub(1, Ordering::SeqCst);
        self.closed_leases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn clear_suspension(&self, _deployment: &str) -> Result<(), LifecycleFault> {
        Ok(())
    }

    fn journal(
        &self,
        _host_id: Option<&str>,
        _operation_id: Option<&str>,
        _state: Option<&str>,
        _evidence: &str,
    ) -> Result<(), LifecycleFault> {
        Ok(())
    }

    async fn observe_adapter(&self, _deployment: &str) -> Result<WorkObservation, LifecycleFault> {
        Ok(WorkObservation::Idle)
    }

    async fn idle_stop(&self, _deployment: &str) -> Result<OperationHandle, LifecycleFault> {
        Err(LifecycleFault::Unavailable("unused".into()))
    }

    async fn wait_terminal(
        &self,
        _handle: &OperationHandle,
    ) -> Result<LifecycleState, LifecycleFault> {
        Ok(LifecycleState::Ready)
    }

    async fn auto_activate(&self, _deployment: &str) -> Result<OperationHandle, LifecycleFault> {
        self.activations.fetch_add(1, Ordering::SeqCst);
        Err(LifecycleFault::Unavailable("unused".into()))
    }

    async fn request_transition(
        &self,
        _deployment: &str,
        _action: LifecycleAction,
    ) -> Result<OperationHandle, LifecycleFault> {
        Err(LifecycleFault::Unavailable("unused".into()))
    }

    async fn activate_for_request(&self, _deployment: &str) -> Result<(), LifecycleFault> {
        self.activations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

type RecordedBody = (String, Vec<u8>);

#[derive(Clone)]
struct MockEngineState {
    expected_key: String,
    jobs: Arc<Mutex<HashMap<String, MockEngineJob>>>,
    received_bodies: Arc<Mutex<Vec<RecordedBody>>>,
    deleted_ids: Arc<Mutex<Vec<String>>>,
    gate_complete: Arc<AtomicBool>,
    notify_created: Arc<Notify>,
    payload: Arc<Vec<u8>>,
    fail_on_poll: Arc<AtomicBool>,
}

struct MockEngineJob {
    status: String,
    progress: u8,
}

struct MockVideoEngine {
    endpoint: String,
    state: MockEngineState,
    task: tokio::task::JoinHandle<()>,
}

impl MockVideoEngine {
    async fn start(payload: Vec<u8>, start_completed: bool) -> Self {
        Self::start_with_key(payload, start_completed, "engine-secret".into()).await
    }

    async fn start_with_key(payload: Vec<u8>, start_completed: bool, expected_key: String) -> Self {
        let state = MockEngineState {
            expected_key,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            received_bodies: Arc::new(Mutex::new(Vec::new())),
            deleted_ids: Arc::new(Mutex::new(Vec::new())),
            gate_complete: Arc::new(AtomicBool::new(start_completed)),
            notify_created: Arc::new(Notify::new()),
            payload: Arc::new(payload),
            fail_on_poll: Arc::new(AtomicBool::new(false)),
        };
        let app = Router::new()
            .route("/v1/videos", post(engine_create))
            .route("/v1/videos/{id}", get(engine_status).delete(engine_delete))
            .route("/v1/videos/{id}/content", get(engine_content))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            endpoint,
            state,
            task,
        }
    }

    fn shutdown(self) {
        self.task.abort();
    }
}

async fn engine_create(
    State(state): State<MockEngineState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let expected_auth = format!("Bearer {}", state.expected_key);
    assert_eq!(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some(expected_auth.as_str()),
        "engine must receive its launch bearer key"
    );
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    state
        .received_bodies
        .lock()
        .unwrap()
        .push((ct, body.to_vec()));
    let id = format!("eng_{}", ulid::Ulid::new());
    let status = if state.gate_complete.load(Ordering::SeqCst) {
        "completed"
    } else {
        "in_progress"
    };
    state.jobs.lock().unwrap().insert(
        id.clone(),
        MockEngineJob {
            status: status.into(),
            progress: if status == "completed" { 100 } else { 25 },
        },
    );
    state.notify_created.notify_waiters();
    (
        StatusCode::ACCEPTED,
        Json(json!({"id": id, "status": "queued"})),
    )
        .into_response()
}

async fn engine_status(State(state): State<MockEngineState>, Path(id): Path<String>) -> Response {
    let mut jobs = state.jobs.lock().unwrap();
    let Some(job) = jobs.get_mut(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if state.fail_on_poll.load(Ordering::SeqCst) {
        job.status = "failed".into();
        return Json(json!({
            "id": id,
            "status": "failed",
            "error": {"message": "synthetic engine OOM"}
        }))
        .into_response();
    }
    if job.status == "in_progress" && state.gate_complete.load(Ordering::SeqCst) {
        job.status = "completed".into();
        job.progress = 100;
    }
    Json(json!({
        "id": id,
        "status": job.status,
        "progress": job.progress,
    }))
    .into_response()
}

async fn engine_content(State(state): State<MockEngineState>, Path(id): Path<String>) -> Response {
    let exists = state.jobs.lock().unwrap().contains_key(&id);
    if !exists {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "video/mp4")],
        state.payload.as_ref().clone(),
    )
        .into_response()
}

async fn engine_delete(State(state): State<MockEngineState>, Path(id): Path<String>) -> Response {
    state.jobs.lock().unwrap().remove(&id);
    state.deleted_ids.lock().unwrap().push(id);
    StatusCode::NO_CONTENT.into_response()
}

fn build_test_stack(
    dir: &TempDir,
    authority: Arc<MockAuthority>,
    config: VideoServiceConfig,
    with_keys: bool,
) -> (Router, Arc<VideoService>) {
    let store = Store::open(&dir.path().join("srv.sqlite3")).unwrap();
    let keys = if with_keys {
        let keys = InferenceKeys::open(&store, fingerprint(KEY_A), 1).unwrap();
        keys.create(&store, "bravo", fingerprint(KEY_B), 2, Actor::Administrator)
            .unwrap();
        Some(Arc::new(keys))
    } else {
        None
    };
    let artifacts = VideoArtifactStore::open(dir.path().join("video_artifacts")).unwrap();
    let service =
        Arc::new(VideoService::new(Arc::new(Mutex::new(store)), artifacts, config).unwrap());
    let deps = RouterDeps {
        controller: authority.clone(),
        forwards: Arc::new(LiveForwarders::new(authority)),
        limits: QueueLimits {
            max_requests_per_deployment: 4,
            max_buffered_bytes_total: 4 * 1024 * 1024,
        },
        inference_keys: keys,
        inflight: Arc::new(InFlight::default()),
        activation_join: Arc::new(WakeJoin::new()),
        tracing: keystone_trace::Tracing::off(),
    };
    let router = serve_router_with_videos(deps, service.clone());
    (router, service)
}

async fn send_req(
    router: &Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let req = builder.body(Body::from(body)).unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn wait_for_status(router: &Router, id: &str, key: Option<&str>, target: &str) -> Value {
    for _ in 0..100 {
        let (status, _, bytes) = send_req(
            router,
            "GET",
            &format!("/v1/videos/{id}"),
            key,
            None,
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if body["status"].as_str() == Some(target) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_, _, bytes) = send_req(
        router,
        "GET",
        &format!("/v1/videos/{id}"),
        key,
        None,
        vec![],
    )
    .await;
    panic!(
        "timed out waiting for status `{target}`; last body: {}",
        String::from_utf8_lossy(&bytes)
    );
}

// T76: video lifecycle, private 0600 staging, immediate GPU lease release,
// serving content after engine stop, and TTL expiration.
#[tokio::test]
async fn t76_video_lifecycle_staging_immediate_gpu_release_and_ttl() {
    let dir = TempDir::new("t76");
    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42synthetic-video-payload-bytes".to_vec();
    let engine = MockVideoEngine::start(mp4_bytes.clone(), false).await;
    let authority = MockAuthority::new(
        engine.endpoint.clone(),
        vec![VideoInputKind::Text, VideoInputKind::Image],
        1,
    );
    let config = VideoServiceConfig {
        artifacts: VideoArtifactsPolicy {
            ttl_seconds: 1,
            max_artifact_bytes: 1024 * 1024,
            max_total_bytes: 4 * 1024 * 1024,
        },
        poll_interval: Duration::from_millis(20),
        ..VideoServiceConfig::default()
    };
    let (router, service) = build_test_stack(&dir, authority.clone(), config, false);

    // Discovery exposes keystone.api = "videos" and declared inputs.
    let (status, _, body) = send_req(&router, "GET", "/v1/models", None, None, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let models: Value = serde_json::from_slice(&body).unwrap();
    let video_entry = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == VIDEO_ROUTE)
        .unwrap();
    assert_eq!(video_entry["keystone"]["api"], "videos");
    assert_eq!(video_entry["keystone"]["inputs"], json!(["text", "image"]));

    // Submit async video generation job.
    let notified = engine.state.notify_created.notified();
    let req_body = serde_json::to_vec(&json!({
        "model": VIDEO_ROUTE,
        "prompt": "a capybara explaining gpu scheduling"
    }))
    .unwrap();
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        req_body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let created: Value = serde_json::from_slice(&body).unwrap();
    let job_id = created["id"].as_str().unwrap().to_owned();
    assert!(job_id.starts_with("vid_"));
    assert_eq!(created["model"], VIDEO_ROUTE);

    // Wait for worker to dispatch to engine and verify GPU lease is actively held.
    notified.await;
    let in_prog = wait_for_status(&router, &job_id, None, "in_progress").await;
    assert_eq!(in_prog["progress"], 25);
    assert_eq!(authority.open_leases.load(Ordering::SeqCst), 1);

    // Engine received served model name, not public route.
    let received = engine.state.received_bodies.lock().unwrap().clone();
    assert_eq!(received.len(), 1);
    let engine_json: Value = serde_json::from_slice(&received[0].1).unwrap();
    assert_eq!(engine_json["model"], SERVED_MODEL);

    // Content is 409 video_not_ready while in_progress.
    let (status, _, body) = send_req(
        &router,
        "GET",
        &format!("/v1/videos/{job_id}/content"),
        None,
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let err: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err["code"], "video_not_ready");

    // Allow mock engine to complete; verify staging and IMMEDIATE GPU lease release.
    engine.state.gate_complete.store(true, Ordering::SeqCst);
    let completed = wait_for_status(&router, &job_id, None, "completed").await;
    assert_eq!(completed["progress"], 100);
    assert_eq!(completed["keystone"]["size_bytes"], mp4_bytes.len() as u64);
    let sha = completed["keystone"]["sha256"].as_str().unwrap();
    assert_eq!(sha.len(), 64);

    // Wait briefly for post-commit lease close + best-effort engine DELETE.
    for _ in 0..50 {
        if authority.open_leases.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        authority.open_leases.load(Ordering::SeqCst),
        0,
        "GPU request lease must be released immediately after staging"
    );
    assert_eq!(authority.closed_leases.load(Ordering::SeqCst), 1);
    assert_eq!(engine.state.deleted_ids.lock().unwrap().len(), 1);

    // Verify private 0700 directory and 0600 staged artifact file permissions.
    let dir_mode = std::fs::metadata(service.artifacts().root())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    let staged_path = service.artifacts().root().join(format!("{job_id}.mp4"));
    let file_mode = std::fs::metadata(&staged_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    // Shut down the video engine completely (simulating GPU reclamation by an LLM).
    authority.stop_engine();
    engine.shutdown();

    // GET /v1/videos/{id}/content STILL serves the staged MP4!
    let (status, headers, downloaded) = send_req(
        &router,
        "GET",
        &format!("/v1/videos/{job_id}/content"),
        None,
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(downloaded, mp4_bytes);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("video/mp4")
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers.get(header::ETAG).and_then(|v| v.to_str().ok()),
        Some(format!("\"{sha}\"").as_str())
    );

    // Wait for 1s TTL to pass and sweep; content becomes 410 video_expired and file is gone.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(service.sweep_expired_now(), 1);
    assert!(!staged_path.exists());
    let (status, _, body) = send_req(
        &router,
        "GET",
        &format!("/v1/videos/{job_id}/content"),
        None,
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    let err: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err["code"], "video_expired");
}

// T77: input modality gating, multipart upload, api_mismatch, quota 507, and
// cross-key isolation returning 404.
#[tokio::test]
async fn t77_input_gating_multipart_quota_and_key_isolation() {
    let dir = TempDir::new("t77");
    let mp4_bytes = vec![0x42u8; 64];
    let engine = MockVideoEngine::start(mp4_bytes.clone(), true).await;
    let authority = MockAuthority::new(
        engine.endpoint.clone(),
        vec![VideoInputKind::Text, VideoInputKind::Image],
        1,
    );
    // Quota allows exactly one 100-byte reservation at a time (actual file is 64 bytes).
    let config = VideoServiceConfig {
        artifacts: VideoArtifactsPolicy {
            ttl_seconds: 3600,
            max_artifact_bytes: 100,
            max_total_bytes: 120,
        },
        poll_interval: Duration::from_millis(15),
        ..VideoServiceConfig::default()
    };
    let (router, _) = build_test_stack(&dir, authority.clone(), config, true);

    // Missing auth is 401.
    let (status, _, _) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Undeclared input modality (`audio`) refused BEFORE activation.
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        Some(KEY_A),
        Some("application/json"),
        serde_json::to_vec(&json!({
            "model": VIDEO_ROUTE,
            "prompt": "hello",
            "audio": "data:audio/wav;base64,AAAA"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let err: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err["code"], "input_unsupported");
    assert_eq!(authority.activations.load(Ordering::SeqCst), 0);

    // Non-video route on /v1/videos is 400 api_mismatch; video route on chat is 400 api_mismatch.
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        Some(KEY_A),
        Some("application/json"),
        serde_json::to_vec(&json!({"model": CHAT_ROUTE, "prompt": "hi"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "api_mismatch"
    );

    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/chat/completions",
        Some(KEY_A),
        Some("application/json"),
        serde_json::to_vec(&json!({
            "model": VIDEO_ROUTE,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "api_mismatch"
    );

    // Multipart upload with text + image succeeds under KEY_A.
    let boundary = "----CapyBoundaryT77";
    let multipart_body = b"------CapyBoundaryT77\r\n\
        Content-Disposition: form-data; name=\"model\"\r\n\r\n\
        capy-video\r\n\
        ------CapyBoundaryT77\r\n\
        Content-Disposition: form-data; name=\"prompt\"\r\n\r\n\
        sunset wave\r\n\
        ------CapyBoundaryT77\r\n\
        Content-Disposition: form-data; name=\"image\"; filename=\"frame.png\"\r\n\
        Content-Type: image/png\r\n\r\n\
        \x89PNG\r\n\
        ------CapyBoundaryT77--\r\n"
        .to_vec();
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        Some(KEY_A),
        Some(&format!("multipart/form-data; boundary={boundary}")),
        multipart_body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = serde_json::from_slice::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = wait_for_status(&router, &job_id, Some(KEY_A), "completed").await;

    // Cross-key isolation: KEY_B receives 404 video_not_found on status, content, and delete.
    for (method, path) in [
        ("GET", format!("/v1/videos/{job_id}")),
        ("GET", format!("/v1/videos/{job_id}/content")),
        ("DELETE", format!("/v1/videos/{job_id}")),
    ] {
        let (status, _, body) = send_req(&router, method, &path, Some(KEY_B), None, vec![]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["code"],
            "video_not_found"
        );
    }

    // Storage quota enforcement: 64 bytes stored + 100 bytes new reservation > 120 -> 507!
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        Some(KEY_A),
        Some("application/json"),
        serde_json::to_vec(&json!({"model": VIDEO_ROUTE, "prompt": "second clip"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "video_storage_full"
    );

    // Deleting the completed artifact frees quota immediately so the next job succeeds.
    let (status, _, _) = send_req(
        &router,
        "DELETE",
        &format!("/v1/videos/{job_id}"),
        Some(KEY_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_req(
        &router,
        "POST",
        "/v1/videos",
        Some(KEY_A),
        Some("application/json"),
        serde_json::to_vec(&json!({"model": VIDEO_ROUTE, "prompt": "second clip"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    engine.shutdown();
}

// T78: in-progress cancellation, job timeout, and restart recovery of orphaned
// active jobs and temp files.
#[tokio::test]
async fn t78_cancellation_timeout_and_restart_recovery() {
    let dir = TempDir::new("t78");
    let engine = MockVideoEngine::start(vec![1, 2, 3], false).await;
    let authority = MockAuthority::new(engine.endpoint.clone(), vec![VideoInputKind::Text], 1);
    let config = VideoServiceConfig {
        poll_interval: Duration::from_millis(20),
        job_timeout: Duration::from_millis(120),
        ..VideoServiceConfig::default()
    };
    let (router, _) = build_test_stack(&dir, authority.clone(), config, false);

    // 1. In-progress cancellation forwards DELETE to engine and releases lease.
    let notified = engine.state.notify_created.notified();
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({"model": VIDEO_ROUTE, "prompt": "cancel me"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let cancel_id = serde_json::from_slice::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    notified.await;
    let _ = wait_for_status(&router, &cancel_id, None, "in_progress").await;

    let (status, _, _) = send_req(
        &router,
        "DELETE",
        &format!("/v1/videos/{cancel_id}"),
        None,
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = wait_for_status(&router, &cancel_id, None, "cancelled").await;
    for _ in 0..50 {
        if authority.open_leases.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(authority.open_leases.load(Ordering::SeqCst), 0);
    assert_eq!(engine.state.deleted_ids.lock().unwrap().len(), 1);

    // 2. Job timeout transitions to failed with `video_job_timeout` and releases lease.
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({"model": VIDEO_ROUTE, "prompt": "timeout me"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let timeout_id = serde_json::from_slice::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed = wait_for_status(&router, &timeout_id, None, "failed").await;
    assert_eq!(failed["error"]["code"], "video_job_timeout");
    for _ in 0..50 {
        if authority.open_leases.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(authority.open_leases.load(Ordering::SeqCst), 0);

    // 3. Restart recovery reconciles orphaned active jobs and cleans .tmp files.
    let dir2 = TempDir::new("t78-recovery");
    let store = Store::open(&dir2.path().join("srv.sqlite3")).unwrap();
    let orphan_id = "vid_01TESTORPHANRECOVERY0000000";
    let (row, _) = store
        .reserve_and_create_video_job(
            &NewVideoJob {
                id: orphan_id.into(),
                deployment_id: "dep-video".into(),
                model: VIDEO_ROUTE.into(),
                owner_key_id: None,
                reserved_artifact_bytes: 1024,
                callback_url: None,
            },
            10_000,
            100,
        )
        .unwrap();
    assert_eq!(row.id, orphan_id);
    store
        .bind_video_job_dispatch(orphan_id, 1, "lease-old", "eng-old", 101)
        .unwrap();

    let artifacts_dir = dir2.path().join("video_artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    let orphan_tmp = artifacts_dir.join("vid_partial.tmp");
    std::fs::write(&orphan_tmp, b"partial").unwrap();

    let artifacts = VideoArtifactStore::open(artifacts_dir).unwrap();
    let recovered = VideoService::new(
        Arc::new(Mutex::new(store)),
        artifacts,
        VideoServiceConfig::default(),
    )
    .unwrap();
    assert!(
        !orphan_tmp.exists(),
        "orphan .tmp file must be swept on boot"
    );
    let after = recovered
        .store()
        .lock()
        .unwrap()
        .get_video_job(orphan_id)
        .unwrap()
        .unwrap();
    assert_eq!(after.status.as_str(), "failed");
    assert_eq!(after.error_code.as_deref(), Some("controller_restarted"));
    assert_eq!(after.reserved_artifact_bytes, 0);

    engine.shutdown();
}

// T79: webhook SSRF refusals, HMAC-SHA256 verification, status-only payload,
// and decoupled delivery (slow webhook never holds GPU lease).
#[tokio::test]
async fn t79_callback_ssrf_hmac_and_decoupled_gpu_release() {
    let dir = TempDir::new("t79");
    let engine = MockVideoEngine::start(b"mp4-binary-content".to_vec(), true).await;
    let authority = MockAuthority::new(engine.endpoint.clone(), vec![VideoInputKind::Text], 1);

    // 1. Disabled callbacks refuse callback_url with 400 video_callback_disabled.
    let (router_disabled, _) = build_test_stack(
        &dir,
        authority.clone(),
        VideoServiceConfig::default(),
        false,
    );
    let (status, _, body) = send_req(
        &router_disabled,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({
            "model": VIDEO_ROUTE,
            "prompt": "hi",
            "callback_url": "https://hooks.example.test/done"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "video_callback_disabled"
    );
    assert_eq!(authority.activations.load(Ordering::SeqCst), 0);

    // 2. Start a loopback webhook receiver that records open_leases AT callback arrival!
    type WebhookDelivery = (String, String, Vec<u8>, usize);
    #[derive(Clone)]
    struct WebhookState {
        authority: Arc<MockAuthority>,
        received: Arc<Mutex<Vec<WebhookDelivery>>>,
        delay: Duration,
    }
    let webhook_state = WebhookState {
        authority: authority.clone(),
        received: Arc::new(Mutex::new(Vec::new())),
        delay: Duration::from_millis(120),
    };
    let wh_app =
        Router::new()
            .route(
                "/hook",
                post(
                    |State(st): State<WebhookState>,
                     headers: HeaderMap,
                     body: axum::body::Bytes| async move {
                        let open_at_arrival = st.authority.open_leases.load(Ordering::SeqCst);
                        tokio::time::sleep(st.delay).await;
                        let ts = headers
                            .get("x-keystone-timestamp")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let sig = headers
                            .get("x-keystone-signature")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        st.received
                            .lock()
                            .unwrap()
                            .push((ts, sig, body.to_vec(), open_at_arrival));
                        StatusCode::OK
                    },
                ),
            )
            .with_state(webhook_state.clone());
    let wh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    let wh_task = tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_app).await;
    });

    let dir2 = TempDir::new("t79-enabled");
    let secret = "webhook-hmac-signing-key";
    let config = VideoServiceConfig {
        callbacks: VideoCallbacksPolicy {
            enabled: true,
            allowed_hosts: vec!["127.0.0.1".into()],
            allow_http_loopback: true,
            timeout_seconds: 5,
            max_attempts: 2,
            max_concurrent: 4,
            signing_secret_file: None,
        },
        callback_signing_secret: Some(secret.into()),
        poll_interval: Duration::from_millis(15),
        callback_backoff_base: Duration::from_millis(20),
        ..VideoServiceConfig::default()
    };
    let (router, _) = build_test_stack(&dir2, authority.clone(), config, false);

    // Disallowed metadata URL is refused with 400 video_callback_disallowed before activation.
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({
            "model": VIDEO_ROUTE,
            "prompt": "ssrf",
            "callback_url": "https://169.254.169.254/latest/meta-data"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["code"],
        "video_callback_disallowed"
    );

    // Submit valid job with allowlisted loopback callback_url.
    let hook_url = format!("http://{wh_addr}/hook");
    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({
            "model": VIDEO_ROUTE,
            "prompt": "secret prompt must not leak to webhook",
            "callback_url": hook_url
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = serde_json::from_slice::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait for completion and callback delivery.
    let _ = wait_for_status(&router, &job_id, None, "completed").await;
    for _ in 0..100 {
        if !webhook_state.received.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let deliveries = webhook_state.received.lock().unwrap().clone();
    assert_eq!(deliveries.len(), 1);
    let (ts_str, sig, raw_payload, open_leases_at_arrival) = &deliveries[0];

    // GPU lease was ALREADY 0 when the webhook arrived (strictly decoupled)!
    assert_eq!(
        *open_leases_at_arrival, 0,
        "GPU lease must be closed BEFORE webhook delivery starts"
    );

    // Verify HMAC-SHA256 signature.
    let ts: i64 = ts_str.parse().unwrap();
    let expected_sig = sign_callback_payload(secret.as_bytes(), ts, raw_payload);
    assert_eq!(sig, &expected_sig);

    // Payload is status-only: contains job id/status, NEVER prompt or video bytes.
    let payload_str = std::str::from_utf8(raw_payload).unwrap();
    assert!(!payload_str.contains("secret prompt"));
    assert!(!payload_str.contains("mp4-binary-content"));
    let payload: Value = serde_json::from_slice(raw_payload).unwrap();
    assert_eq!(payload["event"], "video.completed");
    assert_eq!(payload["job_id"], job_id);
    assert_eq!(payload["status"], "completed");

    // Engine never saw callback_url in its forwarded JSON!
    let engine_reqs = engine.state.received_bodies.lock().unwrap().clone();
    assert_eq!(engine_reqs.len(), 1);
    let engine_json: Value = serde_json::from_slice(&engine_reqs[0].1).unwrap();
    assert!(engine_json.get("callback_url").is_none());

    // Job status records callback delivered with HTTP 200.
    let mut final_row = json!({});
    for _ in 0..50 {
        let (_, _, bytes) = send_req(
            &router,
            "GET",
            &format!("/v1/videos/{job_id}"),
            None,
            None,
            vec![],
        )
        .await;
        final_row = serde_json::from_slice(&bytes).unwrap();
        if final_row["keystone"]["callback"]["status"] == "delivered" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(final_row["keystone"]["callback"]["status"], "delivered");
    assert_eq!(final_row["keystone"]["callback"]["last_status_code"], 200);

    wh_task.abort();
    engine.shutdown();
}

// T76 (remote boundary): router -> authenticated host ingress -> mock video engine.
#[tokio::test]
async fn t76_remote_host_ingress_forwards_video_lifecycle_and_streams_content() {
    let dir = TempDir::new("t76-ingress");
    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42remote-ingress-streamed-mp4".to_vec();
    let native_key = "02".repeat(32);
    let engine = MockVideoEngine::start_with_key(mp4_bytes.clone(), true, native_key).await;
    let ingress = ingress::HostIngress::start(
        &engine.endpoint,
        "dep-video",
        SERVED_MODEL,
        1,
        DeploymentApi::Videos,
    )
    .await;
    let authority = MockAuthority::with_engine_key(
        ingress.endpoint.clone(),
        ingress::gate_key(),
        vec![VideoInputKind::Text],
        1,
    );
    let config = VideoServiceConfig {
        poll_interval: Duration::from_millis(15),
        ..VideoServiceConfig::default()
    };
    let (router, _) = build_test_stack(&dir, authority.clone(), config, false);

    let (status, _, body) = send_req(
        &router,
        "POST",
        "/v1/videos",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({"model": VIDEO_ROUTE, "prompt": "remote video"})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = serde_json::from_slice::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = wait_for_status(&router, &job_id, None, "completed").await;
    for _ in 0..50 {
        if authority.open_leases.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(authority.open_leases.load(Ordering::SeqCst), 0);
    assert_eq!(ingress.current_requests(), 0);

    // Stop remote ingress + engine; content still serves from router staging.
    drop(ingress);
    engine.shutdown();

    let (status, _, downloaded) = send_req(
        &router,
        "GET",
        &format!("/v1/videos/{job_id}/content"),
        None,
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(downloaded, mp4_bytes);
}
