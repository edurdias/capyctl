//! Router crate: public inference surface (F1 design §5). The router owns
//! admission, queue bounds, and dispatch; it never chooses models or runs a
//! second scheduler (SPEC §10), and never imports engine crates — dispatch
//! reaches engines through adapters behind `ChatForward`. It answers chat
//! completions and, for decisions deployments, decision requests (ADR 0030),
//! and for embeddings deployments, embedding requests (ADR 0036).

pub mod admission;
pub mod balance;
// SPEC §§10, 17 (owner decision 2026-10-08): the management load read.
pub mod capacity;
pub mod chat;
// ADR 0036 §§3-4: embedding requests, their answers streamed through.
mod embeddings;
// ADR 0030 §2: the inference endpoints and the API each answers.
pub mod endpoint;
pub mod forwarders;
// SPEC §10 step 1 (W10): bounded waiting for a deployment to become servable.
pub mod queue;
// SPEC §10 (owner decision 2026-10-19): the caller's and Keystone's request IDs.
pub mod request_id;
pub mod stream;
pub mod switch;
// SPEC §17 (owner decision 2026-10-09): per-request engine metrics.
pub mod engine_metrics;
// SPEC §17 (M80): per-request timings and their bounded distributions.
pub mod timing;
// ADR 0037 §§2, 3: one request's spans.
pub(crate) mod trace;
// ADR 0053: asynchronous video generation (`/v1/videos`), request parsing,
// private artifact staging, and SSRF-hardened callbacks.
pub mod video_callbacks;
pub mod video_request;
pub mod videos;

pub use switch::WakeJoin;

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Json;

/// Queue bounds (F1 design §5 / T19): bounded queues, explicit deadlines.
#[derive(Debug, Clone)]
pub struct QueueLimits {
    pub max_requests_per_deployment: usize,
    pub max_buffered_bytes_total: usize,
}

#[derive(Clone)]
pub struct RouterDeps {
    /// The lifecycle authority, named by port rather than by implementation, so
    /// which authority runs is a wiring decision rather than a compile-time one.
    pub controller: Arc<dyn keystone_controller::LifecyclePort>,
    /// Where a request's forwarder comes from. Resolved per request rather than
    /// held as a table: a leased port and a per-launch key belong to one launch
    /// (SPEC §3), so a forwarder built at boot addresses a runtime that may no
    /// longer exist.
    pub forwards: Arc<dyn forwarders::ForwarderSource>,
    pub limits: QueueLimits,
    /// SPEC §§10, 13.3: the role's live, fingerprint-only inference keys.
    /// `None` when inference authentication is off (design §9), or for the
    /// management-authorized playground instance (ADR 0040 §12).
    pub inference_keys: Option<Arc<keystone_store::inference_keys::InferenceKeys>>,
    /// Conservative in-flight accounting (released only on confirmed end).
    pub inflight: Arc<admission::InFlight>,
    /// Activation join (T15 at the router tier): concurrent requests waking
    /// the same non-READY deployment join ONE wake — no double-spawn, no
    /// duplicate Start operations.
    pub activation_join: Arc<WakeJoin<(StatusCode, Json<serde_json::Value>)>>,
    /// ADR 0037 §1: the role's tracing; off unless its document names an
    /// endpoint, and then nothing is read, recorded or sent.
    pub tracing: keystone_trace::Tracing,
}

#[derive(Clone)]
struct AppState {
    deps: RouterDeps,
    videos: Option<Arc<videos::VideoService>>,
}

pub fn serve_router(deps: RouterDeps) -> axum::Router {
    serve_router_inner(deps, None)
}

/// Build the inference router with ADR 0053 asynchronous video generation
/// (`/v1/videos*`) enabled and backed by `video_service`.
pub fn serve_router_with_videos(
    deps: RouterDeps,
    video_service: Arc<videos::VideoService>,
) -> axum::Router {
    serve_router_inner(deps, Some(video_service))
}

fn serve_router_inner(deps: RouterDeps, videos: Option<Arc<videos::VideoService>>) -> axum::Router {
    let state = AppState { deps, videos };
    axum::Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        // ADR 0030 §2: decision requests, for `api: decisions` deployments.
        .route("/v1/systemone", post(systemone))
        // ADR 0036 §3: embedding requests, for `api: embeddings` deployments.
        .route("/v1/embeddings", post(embeddings_handler))
        // ADR 0053 §6: asynchronous video generation endpoints.
        .route("/v1/videos", post(videos_create_handler))
        .route(
            "/v1/videos/{id}",
            get(videos_get_handler).delete(videos_delete_handler),
        )
        .route("/v1/videos/{id}/content", get(videos_content_handler))
        .layer(axum::middleware::map_response(retry_after))
        .with_state(state)
}

/// SPEC §13.3, T37: the inference key is compared in constant time, and the
/// `Bearer` scheme is matched case-insensitively (RFC 9110 §11.1).
fn authorized(headers: &HeaderMap, deps: &RouterDeps) -> bool {
    authorize_identity(headers, deps).is_some()
}

/// Authenticate the caller in constant time and return `Some(owner_key_id)`
/// (`Some(None)` when inference auth is disabled; `Some(Some(id))` when a named
/// key matched; `None` when unauthorized).
pub(crate) fn authorize_identity(headers: &HeaderMap, deps: &RouterDeps) -> Option<Option<String>> {
    match &deps.inference_keys {
        // Design §9: the operator may disable the inference listener's key
        // check. ADR 0040 §12: management also uses a separate keyless
        // instance, reachable only through its session authorization.
        None => Some(None),
        Some(expected) => headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .and_then(|(_, key)| expected.identify(key.trim_start()))
            .map(Some),
    }
}

fn err_json(code: &str, message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        match code {
            "unauthorized" => StatusCode::UNAUTHORIZED,
            "unknown_model" => StatusCode::NOT_FOUND,
            // SPEC §10 (T19): bounded queues answer "too many requests, retry";
            // only an oversized body is 413, since retrying it cannot succeed.
            "queue_full" => StatusCode::TOO_MANY_REQUESTS,
            "request_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            // SPEC §14: a malformed request is the client's error, not a 500.
            // ADR 0041 §3: contract and shape refusals precede activation.
            "invalid_request" | "api_mismatch" | "field_type_unsupported" | "input_unsupported" => {
                StatusCode::BAD_REQUEST
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        },
        Json(if code == "queue_full" {
            serde_json::json!({ "code": code, "message": message, "retryable": true })
        } else {
            serde_json::json!({ "code": code, "message": message })
        }),
    )
}

/// SPEC §10 (T19): every 429 the router answers (a full queue, admission
/// blocked for resources) tells the client when to retry.
async fn retry_after(mut response: axum::response::Response) -> axum::response::Response {
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .entry(axum::http::header::RETRY_AFTER)
            .or_insert(axum::http::HeaderValue::from_static(RETRY_AFTER_SECONDS));
    }
    response
}

/// How long a refused client should wait before retrying (seconds).
const RETRY_AFTER_SECONDS: &str = "1";

/// `GET /v1/models` — lists enabled public ids; NEVER wakes a deployment.
/// ADR 0030 §5: each entry names the API its deployment answers, so a client
/// can tell which endpoint serves it.
async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !authorized(&headers, &state.deps) {
        return Err(err_json("unauthorized", "missing or invalid api key"));
    }
    let routes = state
        .deps
        .controller
        .list_enabled_routes()
        .map_err(|e| err_json("internal", &format!("store: {e}")))?;
    let data: Vec<serde_json::Value> = routes
        .into_iter()
        .map(|route| {
            let mut entry = serde_json::json!({
                "id": route.id,
                "object": "model",
                "keystone": {"api": route.api.name()},
            });
            // ADR 0041 §6: other APIs retain their discovery shape.
            if route.api == keystone_config::effective::DeploymentApi::Extractions {
                entry["keystone"]["field_types"] = serde_json::json!(route.field_types);
                entry["keystone"]["inputs"] = serde_json::json!(route.inputs);
            }
            // ADR 0053 §3: video deployments expose their declared input modalities.
            if route.api == keystone_config::effective::DeploymentApi::Videos {
                entry["keystone"]["inputs"] = serde_json::json!(route.video_inputs);
            }
            entry
        })
        .collect();
    Ok(Json(serde_json::json!({ "object": "list", "data": data })))
}

/// One inference request read and checked before anything else is touched.
struct Received {
    /// SPEC §10: when the request arrived; its deadline counts from here.
    at: tokio::time::Instant,
    timing: timing::RequestTiming,
    request: keystone_adapters::request::InferenceRequest,
    model: String,
    /// The size of the body as received.
    body_bytes: usize,
    endpoint: endpoint::Endpoint,
    resolved: Option<(
        keystone_store::deployments::DeploymentRow,
        keystone_config::effective::DeploymentApi,
    )>,
}

/// Authenticate, check the caller's request ID, read the body under its
/// bound and parse it. ADR 0041 §3: System One looks up the frozen deployment
/// before selecting and validating its contract, still before accounting or activation.
async fn receive(
    deps: &RouterDeps,
    headers: &HeaderMap,
    ids: &request_id::RequestIds,
    body: axum::body::Body,
    endpoint: endpoint::Endpoint,
) -> Result<Received, (StatusCode, Json<serde_json::Value>)> {
    // SPEC §10: a stream's first event is due by the request deadline,
    // counted from arrival, so activation is included.
    let at = tokio::time::Instant::now();
    // SPEC §17 (M80): the router's clock starts when the handler does.
    let timing = timing::RequestTiming::start(deps.inflight.latency.clone());
    if !authorized(headers, deps) {
        return Err(err_json(
            "unauthorized",
            "missing or valid api key required",
        ));
    }
    // ADR 0037 §2: the trace headers are read only after authentication, so
    // an unauthenticated client cannot make Keystone record or export
    // anything; a malformed one is ignored, never refused.
    ids.begin_trace(&deps.tracing, headers, endpoint);
    // SPEC §10 (owner decision 2026-10-19): a malformed `X-Request-Id` is the
    // client's error, refused before the body is read.
    ids.check()?;
    // SPEC §10 (T19): the body is read under the router's configured bound
    // and no other. axum's implicit 2 MiB `Bytes` limit would refuse a
    // multimodal body the configured bound admits (with a plain-text 413) and
    // ignore a smaller one. An oversized declared length is refused before
    // any of it is read; the request is buffered once, then parsed.
    let limit = deps
        .controller
        .inference_body_limit()
        .map_err(chat::map_controller)?
        .unwrap_or(deps.limits.max_buffered_bytes_total)
        .min(keystone_config::inference_limits::MAX_BODY_BYTES as usize);
    let too_large = || {
        err_json(
            "request_too_large",
            &format!("request exceeds router body limit of {limit} bytes"),
        )
    };
    if headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse::<u64>().ok())
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let body = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| too_large())?;
    // Issue #220: the engine receives these bytes, not a re-encoding, so the
    // caller's key order survives; a duplicated key is refused, so what is
    // validated here is what an engine reads.
    let body_bytes = body.len();
    let request = keystone_adapters::request::InferenceRequest::parse(body)
        .map_err(|e| err_json("invalid_request", &format!("bad json: {e}")))?;
    let Some(model) = request["model"].as_str().map(str::to_owned) else {
        return Err(err_json("invalid_request", "model is required"));
    };
    let mut resolved = None;
    if endpoint == endpoint::Endpoint::Decisions && model.is_empty() {
        return Err(err_json("invalid_request", "model is required"));
    }
    // ADR 0041 §3: System One selects its contract only after looking up
    // the frozen deployment API; unknown_model precedes contract errors.
    let endpoint = if endpoint == endpoint::Endpoint::Decisions {
        let deployment = deps
            .controller
            .find_deployment_by_route(&model)
            .map_err(chat::map_controller)?
            .ok_or_else(|| {
                err_json(
                    "unknown_model",
                    &format!("no deployment serves model id {model}"),
                )
            })?;
        let api = deps
            .controller
            .deployment_api(&deployment.id)
            .map_err(chat::map_controller)?;
        let selected = match api {
            keystone_config::effective::DeploymentApi::Extractions => {
                endpoint::Endpoint::Extractions
            }
            keystone_config::effective::DeploymentApi::Decisions => endpoint::Endpoint::Decisions,
            _ => {
                return Err(endpoint::api_mismatch(api, &model, endpoint));
            }
        };
        if api == keystone_config::effective::DeploymentApi::Extractions {
            if let Some(trace) = ids.trace() {
                trace.extraction();
            }
        }
        if let Some(key) = keystone_adapters::extraction_request::other_api_key(api, &request) {
            return Err(err_json(
                "api_mismatch",
                &format!(
                    "model {model} answers {} requests with `{}`, not `{key}`; use POST /v1/systemone",
                    api.name(),
                    if api == keystone_config::effective::DeploymentApi::Extractions { "fields" } else { "questions" },
                ),
            ));
        }
        if selected == endpoint::Endpoint::Extractions {
            let types = deps
                .controller
                .deployment_field_types(&deployment.id)
                .map_err(chat::map_controller)?;
            let inputs = deps
                .controller
                .deployment_inputs(&deployment.id)
                .map_err(chat::map_controller)?;
            keystone_adapters::extraction_request::validate_extraction_request(&request, &types, &inputs)
                .map_err(|refusal| {
                    let code = match refusal {
                        keystone_adapters::extraction_request::ExtractionRequestRefusal::FieldTypeUnsupported { .. } => "field_type_unsupported",
                        keystone_adapters::extraction_request::ExtractionRequestRefusal::InputUnsupported { .. } => "input_unsupported",
                        _ => "invalid_request",
                    };
                    err_json(code, &refusal.to_string())
                })?;
        } else {
            selected.validate(&request)?;
        }
        resolved = Some((deployment, api));
        selected
    } else {
        endpoint.validate(&request)?;
        endpoint
    };
    // The parsed request retains the caller's raw bytes for forwarding.
    Ok(Received {
        at,
        timing,
        request,
        model,
        body_bytes,
        endpoint,
        resolved,
    })
}

/// `POST /v1/chat/completions` — authenticate → resolve → admit → dispatch.
/// SPEC §10 (owner decision 2026-10-19): every answer, error or success,
/// carries the request's IDs.
async fn chat_completions(
    state: axum::extract::State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = chat_completion(&state.deps, &headers, body, &ids).await;
    // ADR 0037 §3: the request span ends with the answer (a stream's at its
    // own end).
    ids.end_trace(&outcome);
    ids.stamp(outcome)
}

async fn chat_completion(
    deps: &RouterDeps,
    headers: &HeaderMap,
    body: axum::body::Body,
    ids: &Arc<request_id::RequestIds>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    let endpoint = endpoint::Endpoint::ChatCompletions;
    let Received {
        at: received,
        mut timing,
        request: v,
        model,
        body_bytes,
        endpoint: _,
        resolved: _,
    } = receive(deps, headers, ids, body, endpoint).await?;
    if v["stream"].as_bool() == Some(true) {
        // Streaming path: resolve + activate, then bridge the engine's SSE.
        // SPEC §10 step 1 and T19: a request that must wait holds its body's
        // bytes, and one that finds the in-flight bound reached waits for a
        // slot in arrival order within its deadline. Accounting is registered
        // before the response is built; the stream guard releases when the
        // backend stream ends.
        let (deployment_id, guard, view) = chat::admit_timed(
            deps,
            endpoint,
            &model,
            body_bytes,
            received,
            &mut timing,
            ids,
        )
        .await?;
        // ADR 0013 §10 (I3): choose an instance; SPEC §10: its durable lease is
        // held from before the first byte reaches the engine until the backend
        // stream ends. Refusals before any offer are ordinary HTTP errors.
        let started = std::time::Instant::now();
        let deadline = received + deps.inflight.waiting.limits().deadline;
        let mut plan = balance::Plan::new(
            deps,
            &deployment_id,
            view,
            ids.clone(),
            deadline,
            body_bytes,
        )?;
        timing.selected(started.elapsed());
        let started = std::time::Instant::now();
        let first = plan.next().await?.check_request_body(&v, endpoint).await?;
        timing.leased(started.elapsed());
        // SPEC §17: the phases known before the first byte; the rest follow
        // in the stream's timing comment.
        let header = timing.header_enabled().then(|| timing.header_value());
        let bounds = stream::StreamBounds::for_request(received, &deps.inflight.waiting.limits());
        let sse = stream::stream_planned_timed(first, Some(plan), v, guard, timing, bounds);
        // ADR 0037 §3: the stream ends the request span at its last byte.
        if let Some(trace) = ids.trace() {
            trace.defer();
        }
        let mut response = sse.into_response();
        if let Some(value) = header.and_then(|h| h.parse().ok()) {
            response.headers_mut().insert(timing::TIMING_HEADER, value);
        }
        return Ok(response);
    }
    let (mut answer, timing) = chat::dispatch_timed(
        deps,
        endpoint,
        &model,
        v,
        body_bytes,
        received,
        timing,
        ids.clone(),
    )
    .await?;
    // ADR 0037 §5: the answer's token counts and finish reasons.
    trace::record_answer(ids, &answer);
    // SPEC §17 (owner decision 2026-10-09): every answer carries its figures.
    engine_metrics::attach(&mut answer, &timing);
    Ok(with_timing(chat::relay(&answer)?, &timing))
}

/// `POST /v1/systemone` — ADR 0041 §3: decisions and extractions are admitted,
/// leased and settled identically. The deployment selects the closed contract.
/// The answer keeps the engine's bytes, with the public `model` and the same
/// non-generative `keystone.metrics`; usage and probabilities retain their spelling
/// (SPEC §10, issue #223).
async fn systemone(
    state: axum::extract::State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = decision(&state.deps, &headers, body, &ids).await;
    ids.end_trace(&outcome);
    ids.stamp(outcome)
}

async fn decision(
    deps: &RouterDeps,
    headers: &HeaderMap,
    body: axum::body::Body,
    ids: &Arc<request_id::RequestIds>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    let endpoint = endpoint::Endpoint::Decisions;
    let received = receive(deps, headers, ids, body, endpoint).await?;
    let endpoint = received.endpoint;
    let (mut answer, timing) = chat::dispatch_resolved_timed(
        deps,
        endpoint,
        &received.model,
        received.request,
        received.body_bytes,
        received.at,
        received.timing,
        ids.clone(),
        received.resolved,
    )
    .await?;
    trace::record_answer(ids, &answer);
    engine_metrics::attach_decision(&mut answer, &timing);
    Ok(with_timing(chat::relay(&answer)?, &timing))
}

/// `POST /v1/embeddings` — ADR 0036 §§3-4: an embedding request, admitted,
/// leased and failed over exactly as a decision, for `api: embeddings`
/// deployments only. Its answer is streamed through as it arrives, checked
/// as it passes, with `model` the public name; `keystone.metrics` (§9) and the
/// closing brace come only after the last check passed. It carries the
/// request's IDs as a chat answer does (SPEC §10).
async fn embeddings_handler(
    state: axum::extract::State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = embedding(&state.deps, &headers, body, &ids).await;
    ids.end_trace(&outcome);
    ids.stamp(outcome)
}

async fn embedding(
    deps: &RouterDeps,
    headers: &HeaderMap,
    body: axum::body::Body,
    ids: &Arc<request_id::RequestIds>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    let endpoint = endpoint::Endpoint::Embeddings;
    let received = receive(deps, headers, ids, body, endpoint).await?;
    embeddings::dispatch(
        deps,
        &received.model,
        received.request,
        received.body_bytes,
        received.at,
        received.timing,
        ids.clone(),
    )
    .await
}

/// SPEC §17: the request's timing header, when the operator enabled it.
fn with_timing(
    mut response: axum::response::Response,
    timing: &timing::RequestTiming,
) -> axum::response::Response {
    if timing.header_enabled() {
        if let Ok(value) = timing.header_value().parse() {
            response.headers_mut().insert(timing::TIMING_HEADER, value);
        }
    }
    response
}

fn require_video_service(
    state: &AppState,
) -> Result<&Arc<videos::VideoService>, (StatusCode, Json<serde_json::Value>)> {
    state.videos.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "code": "video_service_unavailable",
                "message": "asynchronous video generation service is not configured on this router"
            })),
        )
    })
}

async fn videos_create_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = match require_video_service(&state) {
        Ok(service) => videos::create_video(&state.deps, service, &headers, body).await,
        Err(err) => Err(err),
    };
    ids.stamp(outcome)
}

async fn videos_get_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = match require_video_service(&state) {
        Ok(service) => videos::get_video(&state.deps, service, &headers, &id).await,
        Err(err) => Err(err),
    };
    ids.stamp(outcome)
}

async fn videos_content_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = match require_video_service(&state) {
        Ok(service) => videos::get_video_content(&state.deps, service, &headers, &id).await,
        Err(err) => Err(err),
    };
    ids.stamp(outcome)
}

async fn videos_delete_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let ids = Arc::new(request_id::RequestIds::read(&headers));
    let outcome = match require_video_service(&state) {
        Ok(service) => videos::delete_video(&state.deps, service, &headers, &id).await,
        Err(err) => Err(err),
    };
    ids.stamp(outcome)
}
