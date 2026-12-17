//! ADR 0053 §§5–9: asynchronous video generation API (`/v1/videos`),
//! bounded per-deployment execution, private artifact staging with immediate
//! GPU lease release, TTL sweeping, and decoupled callback delivery.

use std::collections::HashMap;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use keystone_config::effective::DeploymentApi;
use keystone_config::videos::{
    validate_callback_url, CallbackRefusal, VideoArtifactsPolicy, VideoCallbacksPolicy,
};
use keystone_controller::port::engine_url;
use keystone_controller::request_leases::{LeaseEnd, RequestLease};
use keystone_store::video_artifacts::{ArtifactError, VideoArtifactStore};
use keystone_store::video_jobs::{NewVideoJob, VideoJobError, VideoJobRow, VideoJobStatus};
use keystone_store::Store;
use tokio::io::AsyncReadExt;
use tokio::sync::{watch, Semaphore};

use crate::endpoint::{api_mismatch, Endpoint};
use crate::video_callbacks::{self, CallbackEvent};
use crate::video_request::{ParsedVideoRequest, VideoRequestError};
use crate::RouterDeps;

/// Runtime configuration for [`VideoService`].
#[derive(Debug, Clone)]
pub struct VideoServiceConfig {
    pub artifacts: VideoArtifactsPolicy,
    pub callbacks: VideoCallbacksPolicy,
    /// Optional pre-loaded signing secret (overrides `callbacks.signing_secret_file`
    /// when set; otherwise `callbacks.signing_secret_file` is read at delivery).
    pub callback_signing_secret: Option<String>,
    pub poll_interval: Duration,
    pub job_timeout: Duration,
    pub sweep_interval: Duration,
    pub callback_backoff_base: Duration,
}

impl Default for VideoServiceConfig {
    fn default() -> Self {
        Self {
            artifacts: VideoArtifactsPolicy::default(),
            callbacks: VideoCallbacksPolicy::default(),
            callback_signing_secret: None,
            poll_interval: Duration::from_millis(500),
            job_timeout: Duration::from_secs(3600),
            sweep_interval: Duration::from_secs(60),
            callback_backoff_base: Duration::from_millis(500),
        }
    }
}

/// Router-side owner of video job state, private artifact staging, per-deployment
/// concurrency control, and decoupled webhook delivery.
pub struct VideoService {
    store: Arc<Mutex<Store>>,
    artifacts: Arc<VideoArtifactStore>,
    config: VideoServiceConfig,
    client: reqwest::Client,
    semaphores: Mutex<HashMap<(String, u32), Arc<Semaphore>>>,
    cancellations: Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl VideoService {
    /// Construct the video service, sweeping orphan temporary staging files and
    /// reconciling any active jobs left incomplete across a prior restart.
    pub fn new(
        store: Arc<Mutex<Store>>,
        artifacts: VideoArtifactStore,
        config: VideoServiceConfig,
    ) -> Result<Self, ArtifactError> {
        artifacts.sweep_orphan_temps();
        let now_ms = now_unix_ms();
        if let Ok(guard) = store.lock() {
            if let Ok(active) = guard.list_active_video_jobs() {
                for job in active {
                    match job.status {
                        VideoJobStatus::Cancelling => {
                            let _ = guard.finish_video_job_cancelled(&job.id, now_ms);
                        }
                        VideoJobStatus::Queued | VideoJobStatus::InProgress => {
                            let _ = guard.fail_video_job(
                                &job.id,
                                "controller_restarted",
                                "video job was interrupted by controller restart",
                                now_ms,
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("video HTTP client builds cleanly");
        Ok(Self {
            store,
            artifacts: Arc::new(artifacts),
            config,
            client,
            semaphores: Mutex::new(HashMap::new()),
            cancellations: Mutex::new(HashMap::new()),
        })
    }

    /// Spawn the background TTL sweeper that deletes expired artifacts and frees
    /// reserved disk quota.
    pub fn spawn_sweeper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let (_tx, rx) = watch::channel(false);
        self.spawn_sweeper_until(rx)
    }

    /// Spawn the background TTL sweeper until `cancel` signals shutdown.
    pub fn spawn_sweeper_until(
        self: &Arc<Self>,
        mut cancel: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Arc::clone(self);
        let interval = self.config.sweep_interval.max(Duration::from_millis(50));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        service.sweep_expired_now();
                    }
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }

    /// Synchronously sweep every expired video artifact whose TTL has passed.
    pub fn sweep_expired_now(&self) -> usize {
        let now_ms = now_unix_ms();
        let expired_paths = match self.store.lock() {
            Ok(guard) => guard.sweep_expired_video_jobs(now_ms).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        for rel in &expired_paths {
            self.artifacts.remove_rel(rel);
        }
        expired_paths.len()
    }

    fn deployment_semaphore(&self, deployment_id: &str, max_concurrent: u32) -> Arc<Semaphore> {
        let permits = max_concurrent.clamp(1, 16);
        let mut guard = self.semaphores.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry((deployment_id.to_owned(), permits))
            .or_insert_with(|| Arc::new(Semaphore::new(permits as usize)))
            .clone()
    }

    fn register_cancellation(&self, job_id: &str) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        self.cancellations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id.to_owned(), tx);
        rx
    }

    fn signal_cancellation(&self, job_id: &str) {
        if let Some(tx) = self
            .cancellations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_id)
        {
            let _ = tx.send(true);
        }
    }

    fn remove_cancellation(&self, job_id: &str) {
        self.cancellations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(job_id);
    }

    pub fn store(&self) -> &Arc<Mutex<Store>> {
        &self.store
    }

    pub fn artifacts(&self) -> &Arc<VideoArtifactStore> {
        &self.artifacts
    }
}

/// `POST /v1/videos`
pub(crate) async fn create_video(
    deps: &RouterDeps,
    service: &Arc<VideoService>,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let owner_key_id = authorize_video_caller(headers, deps)?;
    let limit = deps
        .controller
        .inference_body_limit()
        .map_err(crate::chat::map_controller)?
        .unwrap_or(deps.limits.max_buffered_bytes_total)
        .min(keystone_config::inference_limits::MAX_BODY_BYTES as usize);
    let too_large = || {
        video_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            &format!("request exceeds router body limit of {limit} bytes"),
        )
    };
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }
    let bytes = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| too_large())?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let parsed = ParsedVideoRequest::parse(content_type, &bytes).map_err(|err| match err {
        VideoRequestError::UnsupportedMediaType(msg) => {
            video_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request", &msg)
        }
        VideoRequestError::InvalidRequest(msg) => {
            video_error(StatusCode::BAD_REQUEST, "invalid_request", &msg)
        }
    })?;

    let deployment = deps
        .controller
        .find_deployment_by_route(&parsed.model)
        .map_err(crate::chat::map_controller)?
        .ok_or_else(|| {
            video_error(
                StatusCode::NOT_FOUND,
                "unknown_model",
                &format!("no deployment serves model id {}", parsed.model),
            )
        })?;
    let api = deps
        .controller
        .deployment_api(&deployment.id)
        .map_err(crate::chat::map_controller)?;
    if api != DeploymentApi::Videos {
        return Err(api_mismatch(api, &parsed.model, Endpoint::Videos));
    }

    let declared_inputs = deps
        .controller
        .deployment_video_inputs(&deployment.id)
        .map_err(crate::chat::map_controller)?;
    if let Err(unsupported) = parsed.check_declared_inputs(&declared_inputs) {
        return Err(video_error(
            StatusCode::BAD_REQUEST,
            "input_unsupported",
            &format!(
                "model {} does not accept `{}` inputs",
                parsed.model,
                unsupported.name()
            ),
        ));
    }

    if let Some(cb) = &parsed.callback_url {
        validate_callback_url(cb, &service.config.callbacks).map_err(|refusal| match refusal {
            CallbackRefusal::Disabled => {
                video_error(StatusCode::BAD_REQUEST, refusal.code(), &refusal.message())
            }
            CallbackRefusal::Disallowed(_) => {
                video_error(StatusCode::BAD_REQUEST, refusal.code(), &refusal.message())
            }
        })?;
    }

    let max_concurrent = deps
        .controller
        .deployment_max_concurrent_jobs(&deployment.id)
        .map_err(crate::chat::map_controller)?
        .clamp(1, 16);

    let job_id = format!("vid_{}", ulid::Ulid::new());
    let now_ms = now_unix_ms();
    let new_job = NewVideoJob {
        id: job_id.clone(),
        deployment_id: deployment.id.clone(),
        model: parsed.model.clone(),
        owner_key_id,
        callback_url: parsed.callback_url.clone(),
        reserved_artifact_bytes: service.config.artifacts.max_artifact_bytes,
    };

    let (row, expired_paths) = {
        let store = service.store.lock().map_err(|_| {
            video_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "store poisoned",
            )
        })?;
        store
            .reserve_and_create_video_job(
                &new_job,
                service.config.artifacts.max_total_bytes,
                now_ms,
            )
            .map_err(|err| match err {
                VideoJobError::StorageFull => video_error(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "video_storage_full",
                    "video artifact staging quota is full; delete or wait for existing artifacts to expire",
                ),
                other => video_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    &format!("failed to create video job: {other}"),
                ),
            })?
    };
    for rel in expired_paths {
        service.artifacts.remove_rel(&rel);
    }

    let cancel_rx = service.register_cancellation(&job_id);
    let worker_deps = deps.clone();
    let worker_service = Arc::clone(service);
    let worker_deployment = deployment.id.clone();
    let worker_job_id = job_id.clone();
    tokio::spawn(async move {
        run_video_job(
            worker_deps,
            worker_service,
            worker_job_id,
            worker_deployment,
            max_concurrent,
            parsed,
            cancel_rx,
        )
        .await;
    });

    Ok((
        StatusCode::ACCEPTED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(job_json(&row)),
    )
        .into_response())
}

/// `GET /v1/videos/{id}`
pub(crate) async fn get_video(
    deps: &RouterDeps,
    service: &Arc<VideoService>,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let caller_key_id = authorize_video_caller(headers, deps)?;
    let row = load_owned_job(service, id, &caller_key_id)?;
    let row = expire_if_past_ttl(service, row);
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(job_json(&row)),
    )
        .into_response())
}

/// `GET /v1/videos/{id}/content`
pub(crate) async fn get_video_content(
    deps: &RouterDeps,
    service: &Arc<VideoService>,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let caller_key_id = authorize_video_caller(headers, deps)?;
    let row = load_owned_job(service, id, &caller_key_id)?;
    let row = expire_if_past_ttl(service, row);

    match row.status {
        VideoJobStatus::Expired => {
            return Err(video_error(
                StatusCode::GONE,
                "video_expired",
                "video artifact has expired or been deleted",
            ));
        }
        VideoJobStatus::Queued
        | VideoJobStatus::InProgress
        | VideoJobStatus::Cancelling
        | VideoJobStatus::Failed
        | VideoJobStatus::Cancelled => {
            return Err(video_error(
                StatusCode::CONFLICT,
                "video_not_ready",
                &format!(
                    "video content is not available while job status is `{}`",
                    row.status.as_str()
                ),
            ));
        }
        VideoJobStatus::Completed => {}
    }

    let Some(rel_path) = row.artifact_path.as_deref() else {
        let _ = expire_job_row(service, &row.id);
        return Err(video_error(
            StatusCode::GONE,
            "video_expired",
            "video artifact is no longer available",
        ));
    };
    let full_path = service.artifacts.resolve_path(rel_path).map_err(|err| {
        video_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &format!("invalid video artifact path: {err}"),
        )
    })?;
    let std_file = match File::open(&full_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = expire_job_row(service, &row.id);
            return Err(video_error(
                StatusCode::GONE,
                "video_expired",
                "video artifact is no longer available",
            ));
        }
        Err(err) => {
            return Err(video_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &format!("could not open video artifact: {err}"),
            ));
        }
    };
    let len = std_file
        .metadata()
        .map(|m| m.len())
        .unwrap_or(row.artifact_bytes.unwrap_or(0));
    let mut file = tokio::fs::File::from_std(std_file);
    let stream = async_stream::stream! {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => yield Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::copy_from_slice(&buf[..n])),
                Err(e) => {
                    yield Err(e);
                    break;
                }
            }
        }
    };

    let content_type = row
        .artifact_content_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("video/mp4");
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff");
    if let Some(sha) = &row.artifact_sha256 {
        if let Ok(etag) = HeaderValue::from_str(&format!("\"{sha}\"")) {
            builder = builder.header(header::ETAG, etag);
        }
    }
    builder.body(Body::from_stream(stream)).map_err(|_| {
        video_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to stream artifact",
        )
    })
}

/// `DELETE /v1/videos/{id}`
pub(crate) async fn delete_video(
    deps: &RouterDeps,
    service: &Arc<VideoService>,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let caller_key_id = authorize_video_caller(headers, deps)?;
    let row = load_owned_job(service, id, &caller_key_id)?;
    let now_ms = now_unix_ms();

    let next_status = match row.status {
        VideoJobStatus::Queued => {
            let cancelled = {
                let store = service.store.lock().map_err(|_| {
                    video_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        "store poisoned",
                    )
                })?;
                store
                    .cancel_queued_video_job(&row.id, now_ms)
                    .map_err(|e| {
                        video_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal",
                            &format!("cancel failed: {e}"),
                        )
                    })?
                    .is_some()
            };
            service.signal_cancellation(&row.id);
            if cancelled {
                spawn_callback_if_configured(service, &row.id);
                "cancelled"
            } else {
                if let Ok(store) = service.store.lock() {
                    let _ = store.mark_video_job_cancelling(&row.id, now_ms);
                }
                "cancelling"
            }
        }
        VideoJobStatus::InProgress | VideoJobStatus::Cancelling => {
            if let Ok(store) = service.store.lock() {
                let _ = store.mark_video_job_cancelling(&row.id, now_ms);
            }
            service.signal_cancellation(&row.id);
            "cancelling"
        }
        VideoJobStatus::Completed => {
            let old_path = service
                .store
                .lock()
                .ok()
                .and_then(|store| {
                    store
                        .delete_video_job_artifact(&row.id, now_ms)
                        .ok()
                        .flatten()
                })
                .and_then(|(_, rel)| rel);
            if let Some(rel) = old_path.or(row.artifact_path) {
                service.artifacts.remove_rel(&rel);
            }
            "expired"
        }
        VideoJobStatus::Failed | VideoJobStatus::Cancelled | VideoJobStatus::Expired => {
            if let Some(rel) = row.artifact_path {
                service.artifacts.remove_rel(&rel);
            }
            row.status.as_str()
        }
    };

    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "id": row.id,
            "object": "video",
            "deleted": true,
            "status": next_status,
        })),
    )
        .into_response())
}

async fn run_video_job(
    deps: RouterDeps,
    service: Arc<VideoService>,
    job_id: String,
    deployment_id: String,
    max_concurrent: u32,
    parsed: ParsedVideoRequest,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let semaphore = service.deployment_semaphore(&deployment_id, max_concurrent);
    let permit = tokio::select! {
        res = semaphore.clone().acquire_owned() => match res {
            Ok(p) => p,
            Err(_) => {
                finish_failed(&service, &job_id, "internal", "concurrency queue closed");
                service.remove_cancellation(&job_id);
                return;
            }
        },
        _ = cancel_rx.changed() => {
            if *cancel_rx.borrow() {
                finish_cancelled(&service, &job_id);
                service.remove_cancellation(&job_id);
                return;
            }
            match semaphore.acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    finish_failed(&service, &job_id, "internal", "concurrency queue closed");
                    service.remove_cancellation(&job_id);
                    return;
                }
            }
        }
    };

    if *cancel_rx.borrow() || job_is_cancelled_or_cancelling(&service, &job_id) {
        finish_cancelled(&service, &job_id);
        drop(permit);
        service.remove_cancellation(&job_id);
        return;
    }

    let (lease, endpoint, generation) =
        match acquire_engine_lease(&deps, &deployment_id, max_concurrent as usize).await {
            Ok(acquired) => acquired,
            Err((code, msg)) => {
                finish_failed(&service, &job_id, code, &msg);
                drop(permit);
                service.remove_cancellation(&job_id);
                return;
            }
        };

    let lease_id = lease.as_ref().map(|l| l.id().to_owned());
    let lease_end = execute_with_lease(
        &service,
        &job_id,
        &endpoint,
        generation.unwrap_or(0),
        lease_id.as_deref().unwrap_or(""),
        &parsed,
        &mut cancel_rx,
    )
    .await;

    // ADR 0053 §7: release the GPU request lease and concurrency slot
    // immediately after staging completes (or fails/cancels), strictly BEFORE
    // outbound callback delivery or client download.
    if let Some(lease) = lease {
        let _ = deps.controller.close_request_lease(lease, lease_end).await;
    }
    drop(permit);
    service.remove_cancellation(&job_id);

    // ADR 0053 §8: decoupled async callback delivery.
    spawn_callback_if_configured(&service, &job_id);
}

async fn acquire_engine_lease(
    deps: &RouterDeps,
    deployment_id: &str,
    max_per_deployment: usize,
) -> Result<
    (
        Option<RequestLease>,
        keystone_controller::port::RuntimeEndpoint,
        Option<i64>,
    ),
    (&'static str, String),
> {
    if let Some(found) = try_open_ready_instance(deps, deployment_id, max_per_deployment).await {
        return Ok(found);
    }

    if let Err(err) = deps.controller.activate_for_request(deployment_id).await {
        return Err((
            "activation_failed",
            format!("video deployment failed to activate: {err}"),
        ));
    }

    if let Some(found) = try_open_ready_instance(deps, deployment_id, max_per_deployment).await {
        return Ok(found);
    }

    let lease = deps
        .controller
        .open_request_lease(deployment_id, max_per_deployment)
        .await
        .map_err(|e| {
            (
                "lease_refused",
                format!("could not open request lease: {e:?}"),
            )
        })?;
    let endpoint = match deps.controller.runtime_endpoint(deployment_id) {
        Ok(Some(ep)) => ep,
        Ok(None) => {
            if let Some(lease) = lease {
                let _ = deps
                    .controller
                    .close_request_lease(lease, LeaseEnd::NotAccepted)
                    .await;
            }
            return Err((
                "engine_unavailable",
                "video engine endpoint is not running".into(),
            ));
        }
        Err(err) => {
            if let Some(lease) = lease {
                let _ = deps
                    .controller
                    .close_request_lease(lease, LeaseEnd::NotAccepted)
                    .await;
            }
            return Err((
                "internal",
                format!("failed to read runtime endpoint: {err}"),
            ));
        }
    };
    Ok((lease, endpoint, None))
}

async fn try_open_ready_instance(
    deps: &RouterDeps,
    deployment_id: &str,
    max_per_deployment: usize,
) -> Option<(
    Option<RequestLease>,
    keystone_controller::port::RuntimeEndpoint,
    Option<i64>,
)> {
    let instances = deps.controller.serving_instances(deployment_id).ok()??;
    for inst in instances
        .into_iter()
        .filter(|i| i.dispatch_open && i.host_live)
    {
        if let Ok(lease) = deps
            .controller
            .open_instance_lease(deployment_id, inst.generation, max_per_deployment)
            .await
        {
            if let Ok(Some(ep)) = deps
                .controller
                .instance_endpoint(deployment_id, inst.generation)
            {
                return Some((lease, ep, Some(inst.generation)));
            }
            if let Some(lease) = lease {
                let _ = deps
                    .controller
                    .close_request_lease(lease, LeaseEnd::NotAccepted)
                    .await;
            }
        }
    }
    None
}

async fn execute_with_lease(
    service: &Arc<VideoService>,
    job_id: &str,
    endpoint: &keystone_controller::port::RuntimeEndpoint,
    generation: i64,
    lease_id: &str,
    parsed: &ParsedVideoRequest,
    cancel_rx: &mut watch::Receiver<bool>,
) -> LeaseEnd {
    let Some(base_url) = engine_url(&endpoint.endpoint) else {
        finish_failed(
            service,
            job_id,
            "engine_error",
            "invalid engine endpoint URL",
        );
        return LeaseEnd::NotAccepted;
    };

    let (content_type, body) = match parsed.render_for_engine(&endpoint.served_model) {
        Ok(rendered) => rendered,
        Err(msg) => {
            finish_failed(service, job_id, "internal", &msg);
            return LeaseEnd::NotAccepted;
        }
    };

    let create_url = match base_url.join("v1/videos") {
        Ok(u) => u,
        Err(_) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                "malformed engine video URL",
            );
            return LeaseEnd::NotAccepted;
        }
    };

    let mut req = service
        .client
        .post(create_url)
        .header(header::CONTENT_TYPE, content_type)
        .body(body);
    if let Some(key) = &endpoint.engine_key {
        req = req.bearer_auth(key);
    }

    let create_resp = match tokio::time::timeout(Duration::from_secs(60), req.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                &format!("failed to submit video job to engine: {err}"),
            );
            return LeaseEnd::Uncertain;
        }
        Err(_) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                "timed out submitting video job to engine",
            );
            return LeaseEnd::Uncertain;
        }
    };

    if !create_resp.status().is_success() {
        let status = create_resp.status();
        let detail = create_resp.text().await.unwrap_or_default();
        let code = if status.is_client_error() {
            "engine_rejected"
        } else {
            "engine_error"
        };
        let msg = extract_engine_message(&detail)
            .unwrap_or_else(|| format!("engine rejected video job with HTTP {status}"));
        finish_failed(service, job_id, code, &msg);
        return LeaseEnd::Completed;
    }

    let created_json: serde_json::Value = match create_resp.json().await {
        Ok(v) => v,
        Err(err) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                &format!("engine returned invalid JSON for video job creation: {err}"),
            );
            return LeaseEnd::Uncertain;
        }
    };
    let Some(engine_job_id) = created_json
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| is_safe_job_id(s))
        .map(str::to_owned)
    else {
        finish_failed(
            service,
            job_id,
            "engine_error",
            "engine video creation response omitted a valid `id`",
        );
        return LeaseEnd::Uncertain;
    };

    if let Ok(store) = service.store.lock() {
        let _ = store.bind_video_job_dispatch(
            job_id,
            generation,
            lease_id,
            &engine_job_id,
            now_unix_ms(),
        );
    }

    let deadline = tokio::time::Instant::now() + service.config.job_timeout;
    let status_url = match base_url.join(&format!("v1/videos/{engine_job_id}")) {
        Ok(u) => u,
        Err(_) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                "malformed engine status URL",
            );
            return LeaseEnd::Uncertain;
        }
    };
    let mut consecutive_poll_errors: u32 = 0;

    loop {
        if *cancel_rx.borrow() || job_is_cancelled_or_cancelling(service, job_id) {
            let deleted = best_effort_delete_engine_job(
                &service.client,
                &status_url,
                endpoint.engine_key.as_deref(),
            )
            .await;
            finish_cancelled(service, job_id);
            return if deleted {
                LeaseEnd::Completed
            } else {
                LeaseEnd::Uncertain
            };
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = best_effort_delete_engine_job(
                &service.client,
                &status_url,
                endpoint.engine_key.as_deref(),
            )
            .await;
            finish_failed(
                service,
                job_id,
                "video_job_timeout",
                "video generation exceeded job timeout",
            );
            return LeaseEnd::Uncertain;
        }

        let mut poll_req = service.client.get(status_url.clone());
        if let Some(key) = &endpoint.engine_key {
            poll_req = poll_req.bearer_auth(key);
        }

        match tokio::time::timeout(Duration::from_secs(30), poll_req.send()).await {
            Ok(Ok(resp)) if resp.status().is_success() => {
                consecutive_poll_errors = 0;
                match resp.json::<serde_json::Value>().await {
                    Ok(v) => {
                        let status = v
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("in_progress");
                        if let Some(p) = v.get("progress").and_then(serde_json::Value::as_u64) {
                            let progress = u8::try_from(p.min(100)).unwrap_or(100);
                            if let Ok(store) = service.store.lock() {
                                let _ = store.update_video_job_progress(
                                    job_id,
                                    Some(progress),
                                    now_unix_ms(),
                                );
                            }
                        }
                        match status {
                            "completed" | "succeeded" => break,
                            "failed" => {
                                let msg = v
                                    .get("error")
                                    .and_then(|e| {
                                        e.get("message")
                                            .and_then(serde_json::Value::as_str)
                                            .or_else(|| e.as_str())
                                    })
                                    .unwrap_or("engine reported video generation failure");
                                finish_failed(service, job_id, "engine_error", msg);
                                return LeaseEnd::Completed;
                            }
                            "cancelled" | "canceled" => {
                                finish_cancelled(service, job_id);
                                return LeaseEnd::Completed;
                            }
                            _ => {}
                        }
                    }
                    Err(err) => {
                        consecutive_poll_errors += 1;
                        if consecutive_poll_errors >= 5 {
                            finish_failed(
                                service,
                                job_id,
                                "engine_error",
                                &format!("engine returned malformed video status JSON: {err}"),
                            );
                            return LeaseEnd::Uncertain;
                        }
                    }
                }
            }
            Ok(Ok(resp)) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                finish_failed(
                    service,
                    job_id,
                    "engine_error",
                    "video job disappeared from engine before completion",
                );
                return LeaseEnd::Completed;
            }
            _ => {
                consecutive_poll_errors += 1;
                if consecutive_poll_errors >= 5 {
                    finish_failed(
                        service,
                        job_id,
                        "engine_error",
                        "engine stopped answering video status polls",
                    );
                    return LeaseEnd::Uncertain;
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(service.config.poll_interval) => {}
            _ = cancel_rx.changed() => {}
        }
    }

    // Stream completed artifact from engine into Keystone's private staging store.
    let content_url = match base_url.join(&format!("v1/videos/{engine_job_id}/content")) {
        Ok(u) => u,
        Err(_) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                "malformed engine content URL",
            );
            return LeaseEnd::Completed;
        }
    };
    let mut content_req = service.client.get(content_url);
    if let Some(key) = &endpoint.engine_key {
        content_req = content_req.bearer_auth(key);
    }
    let content_resp = match tokio::time::timeout(Duration::from_secs(60), content_req.send()).await
    {
        Ok(Ok(resp)) if resp.status().is_success() => resp,
        Ok(Ok(resp)) => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                &format!(
                    "engine returned HTTP {} fetching completed video content",
                    resp.status()
                ),
            );
            return LeaseEnd::Completed;
        }
        _ => {
            finish_failed(
                service,
                job_id,
                "engine_error",
                "failed to download completed video content from engine",
            );
            return LeaseEnd::Completed;
        }
    };
    let content_type = content_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| "video/mp4".to_owned());

    let mut writer = match service
        .artifacts
        .begin_write(job_id, service.config.artifacts.max_artifact_bytes)
    {
        Ok(w) => w,
        Err(err) => {
            finish_failed(
                service,
                job_id,
                "internal",
                &format!("could not create staging artifact: {err}"),
            );
            return LeaseEnd::Completed;
        }
    };

    let mut stream = content_resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(err) => {
                writer.abort();
                finish_failed(
                    service,
                    job_id,
                    "engine_error",
                    &format!("interrupted while streaming video artifact from engine: {err}"),
                );
                return LeaseEnd::Completed;
            }
        };
        if let Err(err) = writer.write_chunk(&chunk) {
            writer.abort();
            let (code, msg) = match err {
                ArtifactError::TooLarge { limit } => (
                    "artifact_too_large",
                    format!("completed video exceeded max artifact limit of {limit} bytes"),
                ),
                other => (
                    "internal",
                    format!("failed writing staging artifact: {other}"),
                ),
            };
            finish_failed(service, job_id, code, &msg);
            return LeaseEnd::Completed;
        }
    }

    let staged = match writer.finish() {
        Ok(staged) => staged,
        Err(err) => {
            finish_failed(
                service,
                job_id,
                "internal",
                &format!("failed finalizing staging artifact: {err}"),
            );
            return LeaseEnd::Completed;
        }
    };

    let now_ms = now_unix_ms();
    let ttl_ms = i64::try_from(service.config.artifacts.ttl_seconds)
        .unwrap_or(3600)
        .saturating_mul(1000);
    let expires_at_ms = now_ms.saturating_add(ttl_ms);

    let recorded = service.store.lock().ok().and_then(|store| {
        store
            .complete_video_job_artifact(
                job_id,
                &staged.rel_path,
                staged.bytes,
                &staged.sha256,
                &content_type,
                expires_at_ms,
                now_ms,
            )
            .ok()
            .flatten()
    });
    if recorded.is_none() {
        service.artifacts.remove_rel(&staged.rel_path);
        finish_failed(
            service,
            job_id,
            "internal",
            "failed to persist completed video artifact record",
        );
    }

    // Best-effort cleanup of the engine's own temporary artifact.
    let _ =
        best_effort_delete_engine_job(&service.client, &status_url, endpoint.engine_key.as_deref())
            .await;

    LeaseEnd::Completed
}

async fn best_effort_delete_engine_job(
    client: &reqwest::Client,
    status_url: &reqwest::Url,
    engine_key: Option<&str>,
) -> bool {
    let mut req = client.delete(status_url.clone());
    if let Some(key) = engine_key {
        req = req.bearer_auth(key);
    }
    matches!(
        tokio::time::timeout(Duration::from_secs(5), req.send()).await,
        Ok(Ok(resp)) if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND
    )
}

fn finish_failed(service: &VideoService, job_id: &str, code: &str, message: &str) {
    if let Ok(store) = service.store.lock() {
        let _ = store.fail_video_job(job_id, code, message, now_unix_ms());
    }
}

fn finish_cancelled(service: &VideoService, job_id: &str) {
    if let Ok(store) = service.store.lock() {
        let _ = store.finish_video_job_cancelled(job_id, now_unix_ms());
    }
}

fn job_is_cancelled_or_cancelling(service: &VideoService, job_id: &str) -> bool {
    service
        .store
        .lock()
        .ok()
        .and_then(|store| store.get_video_job(job_id).ok().flatten())
        .is_some_and(|row| {
            matches!(
                row.status,
                VideoJobStatus::Cancelled | VideoJobStatus::Cancelling
            )
        })
}

fn spawn_callback_if_configured(service: &Arc<VideoService>, job_id: &str) {
    let event = service
        .store
        .lock()
        .ok()
        .and_then(|store| store.get_video_job(job_id).ok().flatten())
        .and_then(|row| CallbackEvent::from_row(&row));
    if let Some(event) = event {
        let store = Arc::clone(&service.store);
        let policy = service.config.callbacks.clone();
        let secret = service.config.callback_signing_secret.clone();
        let backoff = service.config.callback_backoff_base;
        tokio::spawn(async move {
            video_callbacks::deliver(store, policy, secret, event, backoff).await;
        });
    }
}

fn authorize_video_caller(
    headers: &HeaderMap,
    deps: &RouterDeps,
) -> Result<Option<String>, (StatusCode, Json<serde_json::Value>)> {
    match crate::authorize_identity(headers, deps) {
        Some(owner_key_id) => Ok(owner_key_id),
        None => Err(video_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or valid api key required",
        )),
    }
}

fn load_owned_job(
    service: &VideoService,
    id: &str,
    caller_key_id: &Option<String>,
) -> Result<VideoJobRow, (StatusCode, Json<serde_json::Value>)> {
    if !is_safe_job_id(id) {
        return Err(video_error(
            StatusCode::NOT_FOUND,
            "video_not_found",
            "video job not found",
        ));
    }
    let row = service
        .store
        .lock()
        .map_err(|_| {
            video_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "store poisoned",
            )
        })?
        .get_video_job(id)
        .map_err(|e| {
            video_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &format!("store error: {e}"),
            )
        })?;
    match row {
        Some(row) if row.owner_key_id == *caller_key_id => Ok(row),
        // ADR 0053 §9: cross-key lookup returns 404 without leaking existence.
        _ => Err(video_error(
            StatusCode::NOT_FOUND,
            "video_not_found",
            "video job not found",
        )),
    }
}

fn expire_if_past_ttl(service: &VideoService, row: VideoJobRow) -> VideoJobRow {
    if row.status == VideoJobStatus::Completed
        && row.expires_at_ms.is_some_and(|exp| now_unix_ms() >= exp)
    {
        if let Some(updated) = expire_job_row(service, &row.id) {
            return updated;
        }
    }
    row
}

fn expire_job_row(service: &VideoService, job_id: &str) -> Option<VideoJobRow> {
    let store = service.store.lock().ok()?;
    let (updated, old_rel) = store
        .delete_video_job_artifact(job_id, now_unix_ms())
        .ok()??;
    drop(store);
    if let Some(rel) = old_rel {
        service.artifacts.remove_rel(&rel);
    }
    Some(updated)
}

fn is_safe_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn job_json(row: &VideoJobRow) -> serde_json::Value {
    let error = match (&row.error_code, &row.error_message) {
        (Some(code), Some(message)) => serde_json::json!({ "code": code, "message": message }),
        (Some(code), None) => serde_json::json!({ "code": code, "message": code }),
        _ => serde_json::Value::Null,
    };
    let mut keystone = serde_json::json!({
        "callback_status": row.callback_status.map(|s| s.as_str()).unwrap_or("none"),
    });
    if let Some(size) = row.artifact_bytes {
        keystone["size_bytes"] = serde_json::json!(size);
    }
    if let Some(sha) = &row.artifact_sha256 {
        keystone["sha256"] = serde_json::json!(sha);
    }
    if let Some(cb_status) = row.callback_status {
        keystone["callback"] = serde_json::json!({
            "status": cb_status.as_str(),
            "attempts": row.callback_attempts,
            "last_status_code": row.callback_last_status_code,
        });
    }
    serde_json::json!({
        "id": row.id,
        "object": "video",
        "model": row.model,
        "status": row.status.as_str(),
        "progress": row.progress,
        "created_at": row.created_at_ms / 1000,
        "completed_at": row.completed_at_ms.map(|ms| ms / 1000),
        "expires_at": row.expires_at_ms.map(|ms| ms / 1000),
        "error": error,
        "keystone": keystone,
    })
}

fn extract_engine_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get("error")
        .and_then(|e| e.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| v.get("message").and_then(serde_json::Value::as_str))
        .map(|s| s.chars().take(512).collect())
}

fn video_error(
    status: StatusCode,
    code: &str,
    message: &str,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({ "code": code, "message": message })),
    )
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
