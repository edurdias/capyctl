//! ADR 0029 contract for the llama.cpp adapter (T42): readiness from
//! `/health`, `/v1/models` and `/props` with the rendered-value check, the
//! `/metrics` idle gate and quiescence, the restart-only surface, the
//! `cache_salt` refusal, SSE comments, and the launch-time `config.ini`
//! refusal. Exercised against a local axum engine with llama-server v1.1.0's
//! shapes (`tools/server/server-context.cpp`, `server-http.cpp`,
//! `server-task.cpp`) and a scripted process tool; nothing here qualifies a
//! native engine recipe (only the live rows LC1–LC6 do).

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Json;
use serde_json::{json, Value};

use keystone_adapters::llamacpp::{
    LlamacppAdapter, PlanInputLlamacpp, EFFECTIVE_ARGS_MISMATCH, ENGINE_CONFIG_FILE,
};
use keystone_adapters::traits::{
    AdapterError, ChatForward, ChatSink, DeliveryFailed, EngineAdapter, EngineWork, MemberRef,
    OwnedProcessLaunch, ParkLevel, RenderedCommand, RuntimeAction, RuntimeCommand, RuntimeError,
    StreamEnded,
};
use keystone_domain::completion::{
    ExecutionIdentities, Milestone, Presence, ProcessIdentity, StepExecutionContext,
    TransitionToken,
};

/// A port nobody is listening on: bound to learn a free one, then released.
async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

/// A process tool that records what it was asked to spawn and answers from a
/// script. It never signals or inspects a real process.
struct ScriptedTool {
    present: Presence,
    spawned: OnceLock<RenderedCommand>,
}

impl ScriptedTool {
    fn new(present: Presence) -> Arc<Self> {
        Arc::new(Self {
            present,
            spawned: OnceLock::new(),
        })
    }
}

impl OwnedProcessLaunch for ScriptedTool {
    fn spawn_durable(
        &self,
        _incarnation: &str,
        cmd: &RenderedCommand,
    ) -> Result<ProcessIdentity, RuntimeError> {
        self.spawned
            .set(cmd.clone())
            .map_err(|_| RuntimeError::Uncertain("spawned twice".into()))?;
        Ok(api_identity())
    }

    fn present(&self, _identity: &ProcessIdentity) -> Presence {
        self.present
    }

    fn observe_group(&self, _api: &ProcessIdentity) -> Result<Vec<ProcessIdentity>, RuntimeError> {
        Ok(vec![api_identity()])
    }

    fn terminate_owned(
        &self,
        _identities: &[ProcessIdentity],
        _grace: Duration,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }
}

fn api_identity() -> ProcessIdentity {
    ProcessIdentity {
        role: "api".into(),
        pid: 4242,
        boot_id: "boot".into(),
        start_ticks: 99,
    }
}

fn url(port: u16) -> reqwest::Url {
    format!("http://127.0.0.1:{port}").parse().unwrap()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// What the stub reports; tests change it while the stub runs.
#[derive(Default)]
struct Reported {
    /// Requests answered 503 `Loading model` before the model is loaded.
    loading: AtomicUsize,
    /// `/v1/models` reads, after loading, that do not list the model yet.
    unlisted: AtomicUsize,
    total_slots: AtomicU64,
    n_ctx: AtomicU64,
    n_ctx_train: AtomicU64,
    endpoint_metrics: AtomicBool,
    cache_salt: AtomicBool,
    processing: AtomicU64,
    deferred: AtomicU64,
    /// `/metrics` without the work gauges.
    no_gauges: AtomicBool,
    /// `/metrics` never answers.
    hung_metrics: AtomicBool,
    reasoning_only: AtomicBool,
    /// ADR 0030: what `/v1/systemone` answers (a decision model).
    decision: std::sync::Mutex<Option<Value>>,
    /// ADR 0036 §5: what `/v1/embeddings` answers (an embedding server).
    embedding: std::sync::Mutex<Option<Value>>,
}

/// Take one from `counter` while it is positive.
fn take(counter: &AtomicUsize) -> bool {
    counter
        .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

#[derive(Clone)]
struct Stub {
    model: String,
    reported: Arc<Reported>,
    health_reads: Arc<AtomicUsize>,
    chats: Arc<AtomicUsize>,
    chat_bodies: Arc<std::sync::Mutex<Vec<Value>>>,
    decisions: Arc<AtomicUsize>,
    embeddings: Arc<AtomicUsize>,
}

impl Stub {
    /// llama-server answers every route 503 until its model is loaded.
    fn loading(&self) -> Option<axum::response::Response> {
        take(&self.reported.loading).then(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(
                    serde_json::from_str::<Value>(include_str!(
                        "fixtures/llama-server-1.x-health-loading.json"
                    ))
                    .unwrap(),
                ),
            )
                .into_response()
        })
    }
}

async fn health(State(stub): State<Stub>) -> axum::response::Response {
    stub.health_reads.fetch_add(1, Ordering::SeqCst);
    if let Some(loading) = stub.loading() {
        return loading;
    }
    // T42: source-literal body, shared by v0.9.0, v1.0.0 and v1.1.0.
    Json(
        serde_json::from_str::<Value>(include_str!("fixtures/llama-server-1.x-health-ready.json"))
            .unwrap(),
    )
    .into_response()
}

async fn models(State(stub): State<Stub>) -> axum::response::Response {
    if let Some(loading) = stub.loading() {
        return loading;
    }
    let reported = &stub.reported;
    if take(&reported.unlisted) {
        return Json(json!({"object": "list", "data": []})).into_response();
    }
    Json(json!({"models": [{"name": stub.model, "model": stub.model}], "object": "list",
        "data": [{"id": stub.model, "aliases": [stub.model], "object": "model", "owned_by": "llamacpp",
            "meta": {"vocab_type": 2, "n_vocab": 151936, "n_ctx": reported.n_ctx.load(SeqCst),
                "n_ctx_train": reported.n_ctx_train.load(SeqCst), "n_embd": 1024,
                "n_params": 1, "size": 1}}]}))
    .into_response()
}

async fn props(State(stub): State<Stub>) -> axum::response::Response {
    if let Some(loading) = stub.loading() {
        return loading;
    }
    let reported = &stub.reported;
    Json(
        json!({"default_generation_settings": {"n_ctx": reported.n_ctx.load(SeqCst)},
        "total_slots": reported.total_slots.load(SeqCst), "model_alias": stub.model,
        "model_path": "/srv/models/qwen/qwen-Q4_K_M.gguf", "endpoint_slots": true,
        "endpoint_props": false, "endpoint_metrics": reported.endpoint_metrics.load(SeqCst),
        "cache_salt": reported.cache_salt.load(SeqCst),
        "ui": false, "chat_template": "{{ messages }}", "build_info": "b1-d812350",
        // T42: source constructors add metadata, not readiness requirements.
        "connect_code": "", "voices": [], "ui_agent": false,
        "is_sleeping": false}),
    )
    .into_response()
}

async fn metrics(State(stub): State<Stub>) -> axum::response::Response {
    if let Some(loading) = stub.loading() {
        return loading;
    }
    let reported = &stub.reported;
    if reported.hung_metrics.load(SeqCst) {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    let mut text = String::from(
        "# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed, excluding cached tokens\n\
         # TYPE llamacpp:prompt_tokens_total counter\n\
         llamacpp:prompt_tokens_total 12\n",
    );
    if !reported.no_gauges.load(SeqCst) {
        text.push_str(&format!(
            "# HELP llamacpp:requests_processing Number of requests processing\n\
             # TYPE llamacpp:requests_processing gauge\n\
             llamacpp:requests_processing {}\n\
             # HELP llamacpp:requests_deferred Number of requests deferred\n\
             # TYPE llamacpp:requests_deferred gauge\n\
             llamacpp:requests_deferred {}\n",
            reported.processing.load(SeqCst),
            reported.deferred.load(SeqCst),
        ));
    }
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        text,
    )
        .into_response()
}

fn chunk(model: &str, delta: Value, finish: Value) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
        "model": model, "system_fingerprint": "b1-d812350",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

async fn chat(State(stub): State<Stub>, Json(body): Json<Value>) -> axum::response::Response {
    stub.chats.fetch_add(1, Ordering::SeqCst);
    stub.chat_bodies.lock().unwrap().push(body.clone());
    if let Some(loading) = stub.loading() {
        return loading;
    }
    assert_eq!(
        body["model"], stub.model,
        "the forwarded request keeps the served name"
    );
    let delta = if stub.reported.reasoning_only.load(SeqCst) {
        json!({"reasoning_content": "The user wants"})
    } else {
        json!({"content": "Ready."})
    };
    let mut end = chunk(&stub.model, json!({}), json!("length"));
    end["timings"] = json!({"cache_n": 0, "prompt_n": 3, "prompt_ms": 4.2,
        "predicted_n": 8, "predicted_ms": 80.0, "predicted_per_second": 100.0});
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        chunk(
            &stub.model,
            json!({"role": "assistant", "content": null}),
            Value::Null
        ),
        chunk(&stub.model, delta, Value::Null),
        end
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

async fn systemone(State(stub): State<Stub>, Json(body): Json<Value>) -> axum::response::Response {
    stub.decisions.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        body["model"], stub.model,
        "the probe names the served model"
    );
    assert_eq!(body["questions"]["route"]["type"], "choice");
    match stub.reported.decision.lock().unwrap().clone() {
        Some(answer) => Json(answer).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"code": 404, "message": "File Not Found"}})),
        )
            .into_response(),
    }
}

async fn embeddings(
    State(stub): State<Stub>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    stub.embeddings.fetch_add(1, Ordering::SeqCst);
    // ADR 0036 §5: the fixed version-1 request; ADR 0029 §4: no key.
    assert_eq!(
        body,
        keystone_adapters::embedding_probe::request(&stub.model)
    );
    assert!(headers.get("authorization").is_none());
    match stub.reported.embedding.lock().unwrap().clone() {
        Some(answer) => Json(answer).into_response(),
        None => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": {"code": 501, "message": "This server does not support embeddings. Start it with `--embeddings`"}})),
        )
            .into_response(),
    }
}

fn reported() -> Reported {
    let reported = Reported::default();
    reported.total_slots.store(4, SeqCst);
    // pad256(8000) = 8192, the slot window `plan` renders.
    reported.n_ctx.store(8192, SeqCst);
    reported.n_ctx_train.store(32768, SeqCst);
    reported.endpoint_metrics.store(true, SeqCst);
    reported
}

async fn serve(app: axum::Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

async fn stub_engine(change: impl FnOnce(&Reported)) -> (Stub, u16) {
    let state = reported();
    change(&state);
    let stub = Stub {
        model: "qwen".into(),
        reported: Arc::new(state),
        health_reads: Arc::default(),
        chats: Arc::default(),
        chat_bodies: Arc::default(),
        decisions: Arc::default(),
        embeddings: Arc::default(),
    };
    let app = axum::Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/props", get(props))
        .route("/metrics", get(metrics))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/systemone", post(systemone))
        .route("/v1/embeddings", post(embeddings))
        .with_state(stub.clone());
    let port = serve(app).await;
    (stub, port)
}

fn plan(port: u16) -> PlanInputLlamacpp {
    PlanInputLlamacpp {
        engine_bin: "/opt/llama.cpp/bin/llama-server".into(),
        engine_path_extra: Some("/opt/llama.cpp/bin".into()),
        model_file: "/srv/models/qwen/qwen-Q4_K_M.gguf".into(),
        served_model_name: "qwen".into(),
        port,
        context_length: 8000,
        slots: 4,
        cache_type: "f16".into(),
        config_dir: "/var/lib/keystone/engines/llamacpp/config".into(),
        cache_dir: "/var/lib/keystone/engines/llamacpp/cache".into(),
        ..PlanInputLlamacpp::default()
    }
}

/// An adapter for `port` that looks for `etc/llama.cpp/config.ini` under
/// `root`, never under the machine's own `/`.
fn adapter(port: u16, root: &std::path::Path) -> LlamacppAdapter {
    LlamacppAdapter::new(url(port), "1.1.0+17152752".into(), "qwen".into())
        .with_system_root(root.to_path_buf())
}

fn launching(port: u16, root: &std::path::Path, tool: Arc<ScriptedTool>) -> LlamacppAdapter {
    adapter(port, root).with_launch(plan(port)).with_tools(tool)
}

fn initialize_command(deadline_in_ms: i64) -> RuntimeCommand {
    RuntimeCommand {
        action: RuntimeAction::Initialize,
        context: StepExecutionContext {
            token: TransitionToken {
                deployment_id: "d-1".into(),
                revision: 1,
                generation: 1,
                operation_id: "o-1".into(),
                step_id: "s-1".into(),
            },
            binding_id: "b-1".into(),
            incarnation: "i-1".into(),
            issued_at_ms: now_ms(),
            deadline_ms: now_ms() + deadline_in_ms,
            identities: ExecutionIdentities::OwnedLaunch,
            completion_target: None,
            grant_id: Some("g-1".into()),
            launch_settings: Some(keystone_testkit::llamacpp_launch_settings()),
        },
    }
}

fn member() -> MemberRef {
    MemberRef {
        deployment_id: "d-1".into(),
        member_id: "b-1".into(),
    }
}

// T42 (ADR 0029 §10, SPEC §6.1): spawn the rendered command, wait through
// `/health` 503 `Loading model` and a model list that does not name the
// served model yet, verify the slot settings, probe, and report the one
// process; no key reaches the engine.
#[tokio::test]
async fn initialize_waits_for_health_and_the_served_name() {
    let (stub, port) = stub_engine(|r| {
        r.loading.store(3, SeqCst);
        r.unlisted.store(2, SeqCst);
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let tool = ScriptedTool::new(Presence::Alive);
    let observation = launching(port, root.path(), tool.clone())
        .execute_persisted(&initialize_command(30_000))
        .await
        .unwrap();
    assert!(
        stub.health_reads.load(Ordering::SeqCst) >= 4,
        "a listening port is not readiness"
    );
    assert_eq!(observation.identities, vec![api_identity()]);
    assert!(observation.facts.contains(&Milestone::ModelUsable));
    assert!(observation.receipt.contains("slots verified"));
    let spawned = tool.spawned.get().expect("one spawn");
    let argv = &spawned.argv;
    assert_eq!(argv[0], "/opt/llama.cpp/bin/llama-server");
    assert!(argv.windows(2).any(|w| w == ["--ctx-size", "32768"]));
    assert!(argv.windows(2).any(|w| w == ["--parallel", "4"]));
    assert!(!spawned.env.keys().any(|k| k.contains("KEY")));
    assert_eq!(
        spawned.env.get("XDG_CONFIG_HOME").map(String::as_str),
        Some("/var/lib/keystone/engines/llamacpp/config")
    );
}

/// One way the stub reports other settings than rendered.
type Change = fn(&Reported);

// T42 T14 (ADR 0029 §10, SPEC §8.2): a `/props` slot count, a `/v1/models`
// window or an endpoint switch other than rendered fails Initialize with
// `effective_args_mismatch`, before the probe.
#[tokio::test]
async fn other_slot_settings_than_rendered_fail_effective_args_mismatch() {
    let cases: [(&str, Change); 4] = [
        ("total_slots", |r| r.total_slots.store(2, SeqCst)),
        ("n_ctx", |r| r.n_ctx.store(2048, SeqCst)),
        ("n_ctx", |r| r.n_ctx.store(32768, SeqCst)),
        ("endpoint_metrics", |r| {
            r.endpoint_metrics.store(false, SeqCst)
        }),
    ];
    for (what, change) in cases {
        let (stub, port) = stub_engine(change).await;
        let root = tempfile::tempdir().unwrap();
        let error = launching(port, root.path(), ScriptedTool::new(Presence::Alive))
            .execute_persisted(&initialize_command(30_000))
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains(EFFECTIVE_ARGS_MISMATCH) && text.contains(what),
            "{what}: {text}"
        );
        assert_eq!(stub.chats.load(Ordering::SeqCst), 0, "{what}: no probe");
    }
}

// T42 (ADR 0029 §10): llama-server caps each slot's window at the training
// context while it keeps the cache; that capped window is the rendered one.
#[tokio::test]
async fn a_window_capped_at_the_training_context_is_the_rendered_one() {
    let (_stub, port) = stub_engine(|r| {
        r.n_ctx.store(8000, SeqCst);
        r.n_ctx_train.store(8000, SeqCst);
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    launching(port, root.path(), ScriptedTool::new(Presence::Alive))
        .execute_persisted(&initialize_command(30_000))
        .await
        .unwrap();
}

// T42 (ADR 0029 §10): reasoning tokens alone are an answer.
#[tokio::test]
async fn a_reasoning_only_probe_answer_is_an_answer() {
    let (_stub, port) = stub_engine(|r| r.reasoning_only.store(true, SeqCst)).await;
    let root = tempfile::tempdir().unwrap();
    launching(port, root.path(), ScriptedTool::new(Presence::Alive))
        .execute_persisted(&initialize_command(30_000))
        .await
        .unwrap();
}

fn decision(choice: &str, billing: f64, shipping: f64, technical: f64) -> Value {
    json!({"model": "qwen", "answers": {"route": {"type": "choice", "choice": choice,
        "probabilities": {"billing": billing, "shipping": shipping, "technical": technical},
        "confidence": 0.9}}, "usage": {"input_tokens": 40, "output_tokens": 0}})
}

// T43 (ADR 0030 §3, SPEC §6.1): a decisions launch is ready only on a
// complete, well-formed answer to the fixed decision, whatever it picks,
// and is never sent a chat probe; its canary is that decision.
#[tokio::test]
async fn a_decisions_launch_is_ready_only_on_a_well_formed_decision() {
    use keystone_adapters::completion_probe::CanaryEvidence;
    use keystone_config::effective::DeploymentApi;
    let cases = [
        (Some(decision("billing", 0.9503, 0.0157, 0.034)), true),
        (Some(decision("technical", 0.2, 0.2, 0.6)), true),
        (Some(decision("billing", 0.9, 0.2, 0.1)), false),
        (Some(decision("other", 0.9503, 0.0157, 0.034)), false),
        (
            Some(json!({"answers": {"route": {"type": "noul", "noul": 0.6}}})),
            false,
        ),
        (None, false),
    ];
    for (answer, ready) in cases {
        let (stub, port) = stub_engine(|r| *r.decision.lock().unwrap() = answer.clone()).await;
        let root = tempfile::tempdir().unwrap();
        let adapter = launching(port, root.path(), ScriptedTool::new(Presence::Alive))
            .with_api(DeploymentApi::Decisions);
        let command = initialize_command(30_000);
        let result = adapter.execute_persisted(&command).await;
        assert_eq!(result.is_ok(), ready, "{answer:?}: {result:?}");
        assert_eq!(stub.chats.load(Ordering::SeqCst), 0, "{answer:?}: no chat");
        assert!(stub.decisions.load(Ordering::SeqCst) >= 1, "{answer:?}");
        if ready {
            let canary = adapter
                .wake_canary(&command.context, 8, Duration::from_secs(5))
                .await
                .unwrap();
            assert!(matches!(canary.answer, CanaryEvidence::Decision(_)));
            assert_eq!(stub.chats.load(Ordering::SeqCst), 0);
        }
    }
}

fn embedding(entries: Value) -> Value {
    json!({"model": "qwen", "object": "list", "data": entries,
        "usage": {"prompt_tokens": 17, "total_tokens": 17}})
}

// T47 (ADR 0036 §2, §5, SPEC §6.1): an embeddings launch renders
// `--embeddings` and is ready only on a well-formed answer to the fixed
// embedding, sent with no key, and is never sent a chat probe; its canary is
// that embedding.
#[tokio::test]
async fn an_embeddings_launch_is_ready_only_on_a_well_formed_embedding() {
    use keystone_adapters::completion_probe::CanaryEvidence;
    use keystone_config::effective::DeploymentApi;
    let entry = |vector: Value| json!({"index": 0, "embedding": vector, "object": "embedding", "encoding_format": "float"});
    let cases = [
        (Some(embedding(json!([entry(json!([0.6, 0.8]))]))), true),
        (Some(embedding(json!([entry(json!([1e-8, 0.0]))]))), false),
        (
            Some(embedding(json!([entry(json!([0.6])), entry(json!([0.8]))]))),
            false,
        ),
        (
            Some(embedding(
                json!([{"index": 1, "embedding": [0.6, 0.8], "object": "embedding"}]),
            )),
            false,
        ),
        (Some(json!({"object": "list", "data": []})), false),
        (None, false),
    ];
    for (answer, ready) in cases {
        let (stub, port) = stub_engine(|r| *r.embedding.lock().unwrap() = answer.clone()).await;
        let root = tempfile::tempdir().unwrap();
        let tool = ScriptedTool::new(Presence::Alive);
        let adapter = adapter(port, root.path())
            .with_launch(PlanInputLlamacpp {
                api: DeploymentApi::Embeddings,
                ..plan(port)
            })
            .with_tools(tool.clone())
            .with_api(DeploymentApi::Embeddings);
        let command = initialize_command(30_000);
        let result = adapter.execute_persisted(&command).await;
        assert_eq!(result.is_ok(), ready, "{answer:?}: {result:?}");
        let argv = &tool.spawned.get().expect("one spawn").argv;
        assert!(argv.iter().any(|a| a == "--embeddings"), "{argv:?}");
        assert_eq!(stub.chats.load(Ordering::SeqCst), 0, "{answer:?}: no chat");
        assert_eq!(stub.decisions.load(Ordering::SeqCst), 0, "{answer:?}");
        assert_eq!(stub.embeddings.load(Ordering::SeqCst), 1, "{answer:?}");
        let canary = adapter
            .wake_canary(&command.context, 8, Duration::from_secs(5))
            .await;
        if ready {
            let CanaryEvidence::Embedding(answer) = canary.unwrap().answer else {
                panic!("an embeddings launch's canary is its embedding");
            };
            assert_eq!(answer.vector, vec![0.6, 0.8]);
        } else {
            assert!(
                matches!(canary, Err(RuntimeError::Uncertain(_))),
                "{canary:?}"
            );
        }
        assert_eq!(stub.chats.load(Ordering::SeqCst), 0);
    }
}

// T50 / ADR 0041 §1: a native extraction canary never falls back to chat.
#[tokio::test]
async fn an_extractions_canary_is_unsupported_without_an_engine_probe() {
    use keystone_config::effective::DeploymentApi;
    let (stub, port) = stub_engine(|_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let adapter = adapter(port, root.path()).with_api(DeploymentApi::Extractions);
    let result = adapter
        .wake_canary(
            &initialize_command(30_000).context,
            8,
            Duration::from_secs(5),
        )
        .await;
    assert!(
        matches!(result, Err(RuntimeError::Unsupported)),
        "{result:?}"
    );
    assert_eq!(stub.chats.load(Ordering::SeqCst), 0);
    assert_eq!(stub.decisions.load(Ordering::SeqCst), 0);
    assert_eq!(stub.embeddings.load(Ordering::SeqCst), 0);
}

// T42 (SPEC §6.4): an engine that exits before readiness fails the launch
// with its summary, naming the option llama-server's parser refused.
#[tokio::test]
async fn an_engine_that_exits_reports_the_rejected_argument() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("engine.log");
    std::fs::write(&log, "error: invalid argument: --bogus-flag\n").unwrap();
    let port = free_port().await;
    let mut launch = plan(port);
    launch.engine_log = Some(log.to_string_lossy().into_owned());
    let error = adapter(port, root.path())
        .with_launch(launch)
        .with_tools(ScriptedTool::new(Presence::Gone))
        .execute_persisted(&initialize_command(30_000))
        .await
        .unwrap_err();
    let RuntimeError::LaunchFailed(text) = error else {
        panic!("a launch failure, not {error:?}");
    };
    assert!(text.contains("rejected argument --bogus-flag"), "{text}");
}

// T42 T37 (ADR 0029 §6): a launch on a root holding `etc/llama.cpp/config.ini`
// is refused `engine_config_file` before any process starts.
#[tokio::test]
async fn a_system_config_file_refuses_the_launch_before_any_process() {
    let (stub, port) = stub_engine(|_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let file = keystone_config::llamacpp::system_config_file(root.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "[server]\napi-key = x\n").unwrap();
    let tool = ScriptedTool::new(Presence::Alive);
    let error = launching(port, root.path(), tool.clone())
        .execute_persisted(&initialize_command(30_000))
        .await
        .unwrap_err();
    assert_eq!(error, RuntimeError::Refused(ENGINE_CONFIG_FILE.into()));
    assert!(error.to_string().contains("config.ini"), "{error}");
    assert!(tool.spawned.get().is_none(), "nothing started");
    assert_eq!(stub.health_reads.load(Ordering::SeqCst), 0);
}

// T42 (ADR 0029 §10, ADR 0023 §6): idle needs `requests_processing` and
// `requests_deferred` both 0; either one reporting work is busy; an engine
// that does not listen or answers 503 serves nothing; `/metrics` without the
// gauges proves nothing.
#[tokio::test]
async fn idle_before_signal_reads_the_metrics_gauges() {
    let (stub, port) = stub_engine(|_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let engine = adapter(port, root.path());
    let one = member();
    let work = || engine.idle_before_signal(&one);
    assert_eq!(work().await, Some(EngineWork::Idle));
    let reported = &stub.reported;
    reported.processing.store(1, SeqCst);
    assert_eq!(work().await, Some(EngineWork::Busy));
    reported.processing.store(0, SeqCst);
    reported.deferred.store(2, SeqCst);
    assert_eq!(work().await, Some(EngineWork::Busy));
    assert!(!engine.prepare_park(&member()).await.unwrap().quiescent);
    reported.deferred.store(0, SeqCst);
    reported.no_gauges.store(true, SeqCst);
    assert_eq!(work().await, Some(EngineWork::Unanswered));
    reported.no_gauges.store(false, SeqCst);
    reported.loading.store(1, SeqCst);
    assert_eq!(work().await, Some(EngineWork::NotListening));
    let gone = adapter(free_port().await, root.path());
    assert_eq!(
        gone.idle_before_signal(&member()).await,
        Some(EngineWork::NotListening)
    );
}

// T42 (ADR 0029 §10, ADR 0023 §6): the wait before a stop signal: a hung
// `/metrics` is signalled once the bound passes; an engine still busy at the
// bound is not, and the cleanup stays uncertain.
#[tokio::test]
async fn the_wait_signals_a_hung_engine_at_the_bound_and_never_a_busy_one() {
    use keystone_adapters::tensorfold::wait_idle;
    let root = tempfile::tempdir().unwrap();
    let (_hung, hung_port) = stub_engine(|r| r.hung_metrics.store(true, SeqCst)).await;
    let started = Instant::now();
    assert!(
        wait_idle(
            &adapter(hung_port, root.path()),
            &member(),
            Duration::from_millis(500),
            std::future::pending()
        )
        .await
    );
    assert!(started.elapsed() >= Duration::from_millis(500));
    let (_busy, busy_port) = stub_engine(|r| r.processing.store(1, SeqCst)).await;
    assert!(
        !wait_idle(
            &adapter(busy_port, root.path()),
            &member(),
            Duration::from_millis(500),
            std::future::pending()
        )
        .await
    );
    let (_idle, idle_port) = stub_engine(|_| {}).await;
    let started = Instant::now();
    assert!(
        wait_idle(
            &adapter(idle_port, root.path()),
            &member(),
            Duration::from_secs(20),
            std::future::pending()
        )
        .await
    );
    assert!(started.elapsed() < Duration::from_secs(5), "idle at once");
}

// T42 T21 (ADR 0029 §10): restart-only; no park, restore or reload path.
#[tokio::test]
async fn there_is_no_park_path() {
    let root = tempfile::tempdir().unwrap();
    let engine = adapter(1, root.path());
    assert!(matches!(
        engine.park(&member(), ParkLevel::Two).await,
        Err(AdapterError::UnsupportedCapability)
    ));
    assert!(matches!(
        engine.restore(&member()).await,
        Err(AdapterError::UnsupportedCapability)
    ));
    assert!(matches!(
        engine.reload_weights(&member()).await,
        Err(AdapterError::UnsupportedCapability)
    ));
    for action in [
        RuntimeAction::Park,
        RuntimeAction::Restore,
        RuntimeAction::ReloadWeights,
    ] {
        let mut command = initialize_command(1_000);
        command.action = action;
        assert_eq!(
            engine.execute_persisted(&command).await.unwrap_err(),
            RuntimeError::Unsupported
        );
    }
}

// T42 T37 (ADR 0029 §11, SPEC §10, review focus 6): a request with
// `cache_salt` is refused `cache_salt_unsupported`; the engine receives
// nothing.
#[tokio::test]
async fn cache_salt_is_refused_for_llamacpp() {
    let (stub, port) = stub_engine(|_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let engine = adapter(port, root.path());
    let request = json!({"model": "public", "messages": [{"role": "user", "content": "hi"}],
        "cache_salt": "tenant-a"});
    assert_eq!(
        engine
            .forward_chat(&request.clone().into())
            .await
            .unwrap_err(),
        AdapterError::CacheSaltUnsupported
    );
    let mut sink = Collect::default();
    assert!(matches!(
        engine
            .forward_chat_stream_async(&request.clone().into(), &mut sink)
            .await,
        Err(AdapterError::CacheSaltUnsupported)
    ));
    assert_eq!(stub.chats.load(Ordering::SeqCst), 0);
    // Without it the request reaches the engine under the served name.
    let plain = request.clone();
    let mut plain = plain;
    plain.as_object_mut().unwrap().remove("cache_salt");
    let answer = engine.forward_chat(&plain.clone().into()).await.unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "Ready.");
    assert_eq!(stub.chats.load(Ordering::SeqCst), 1);
}

// SPEC §10: when llama-server reports `"cache_salt": true` in `/props`,
// Initialize records `cache_salt_supported = true` and a configured adapter
// forwards the namespaced `effective_cache_salt` (never the raw caller salt).
// When `/props` omits it or reports false, `cache_salt_supported` stays false.
#[tokio::test]
async fn cache_salt_capability_is_probed_and_forwarded_when_verified() {
    use keystone_adapters::forward::{effective_cache_salt, CacheSalt};

    // Unpatched server: cache_salt_supported is false.
    let (_stub_off, port_off) = stub_engine(|_| {}).await;
    let root = tempfile::tempdir().unwrap();
    let engine_off = launching(port_off, root.path(), ScriptedTool::new(Presence::Alive));
    let obs_off = engine_off
        .execute_persisted(&initialize_command(10_000))
        .await
        .unwrap();
    assert!(!obs_off.cache_salt_supported);

    // Patched server advertising cache_salt: true in /props.
    let (stub_on, port_on) = stub_engine(|r| {
        r.cache_salt.store(true, SeqCst);
    })
    .await;
    let engine_on = launching(port_on, root.path(), ScriptedTool::new(Presence::Alive));
    let obs_on = engine_on
        .execute_persisted(&initialize_command(10_000))
        .await
        .unwrap();
    assert!(obs_on.cache_salt_supported);

    // With verified CacheSalt enabled, both non-streaming and streaming forward
    // the hashed effective_cache_salt.
    let verified = adapter(port_on, root.path()).with_cache_salt(CacheSalt::for_verified_launch(
        Some("llamacpp"),
        obs_on.cache_salt_supported,
        "dep-7",
        2,
    ));
    let request = json!({
        "model": "public",
        "messages": [{"role": "user", "content": "hi"}],
        "cache_salt": "tenant-a",
    });
    verified
        .forward_chat(&request.clone().into())
        .await
        .unwrap();
    let mut sink = Collect::default();
    verified
        .forward_chat_stream_async(&request.clone().into(), &mut sink)
        .await
        .unwrap();
    let bodies = stub_on.chat_bodies.lock().unwrap();
    // Skip the startup probe (first request); last two are our salted calls.
    let salted = &bodies[bodies.len() - 2..];
    let expected = effective_cache_salt("dep-7", 2, "tenant-a");
    for body in salted {
        assert_eq!(body["cache_salt"], expected.as_str());
        assert_ne!(body["cache_salt"], "tenant-a");
    }
}

/// A sink that keeps every chunk and counts progress; once `hang_up` is set
/// it fails delivery, as a client that left does.
#[derive(Default)]
struct Collect {
    chunks: Vec<String>,
    progressed: usize,
    hang_up: Option<Arc<AtomicBool>>,
}

#[async_trait::async_trait]
impl ChatSink for Collect {
    async fn send(&mut self, chunk: String) -> Result<(), DeliveryFailed> {
        if self.hang_up.as_ref().is_some_and(|gone| gone.load(SeqCst)) {
            return Err(DeliveryFailed);
        }
        self.chunks.push(chunk);
        Ok(())
    }
    fn progressed(&mut self) {
        self.progressed += 1;
    }
}

/// A stream that sends `pings` SSE comments, as llama-server's writer does
/// while nothing else is ready (`--sse-ping-interval`), then its reply.
async fn pinging_engine(pings: usize, pause: Duration) -> u16 {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            let events = futures::stream::iter(0..pings + 1).then(move |at| async move {
                tokio::time::sleep(pause).await;
                let text = if at < pings {
                    ": ping\n\n".to_owned()
                } else {
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        chunk(
                            "qwen",
                            json!({"role": "assistant", "content": "Hi"}),
                            Value::Null
                        ),
                        chunk("qwen", json!({}), json!("stop"))
                    )
                };
                Ok::<_, std::convert::Infallible>(text)
            });
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                axum::body::Body::from_stream(events),
            )
        }),
    );
    serve(app).await
}

use futures::StreamExt;

// T42 (ADR 0029 §4, SPEC §10): an SSE `:` comment is not backend progress, so
// a stream that only pings before its first output is bounded by the request
// deadline, never cut by the idle bound measured from progress.
#[tokio::test]
async fn sse_pings_are_not_progress() {
    let port = pinging_engine(3, Duration::from_millis(50)).await;
    let root = tempfile::tempdir().unwrap();
    let engine = adapter(port, root.path());
    let mut sink = Collect::default();
    let ended = engine
        .forward_chat_stream_async(
            &json!({"model": "public", "messages": [{"role": "user", "content": "hi"}]}).into(),
            &mut sink,
        )
        .await
        .unwrap();
    assert_eq!(ended, StreamEnded::Completed);
    assert_eq!(sink.chunks.len(), 2, "{:?}", sink.chunks);
    assert!(
        sink.chunks.iter().all(|chunk| !chunk.contains("ping")),
        "comments are not relayed"
    );
    // The two data events and the terminator; none of the three pings.
    assert_eq!(sink.progressed, 3);
}

/// An engine whose stream keeps running until the client hangs up; the
/// gauges count it as processing while its connection is open, as
/// llama-server cancels a task when its connection closes.
async fn cancellable_engine() -> (Arc<AtomicU64>, u16) {
    let processing = Arc::new(AtomicU64::new(0));
    struct Running(Arc<AtomicU64>);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.fetch_sub(1, SeqCst);
        }
    }
    let counted = processing.clone();
    let metrics_view = processing.clone();
    let app = axum::Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, SeqCst);
                    let running = Running(counted.clone());
                    let events = futures::stream::unfold(running, |running| async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let event = format!(
                            "data: {}\n\n",
                            chunk("qwen", json!({"content": "x"}), Value::Null)
                        );
                        Some((Ok::<_, std::convert::Infallible>(event), running))
                    });
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(events),
                    )
                }
            }),
        )
        .route(
            "/metrics",
            get(move || {
                let view = metrics_view.clone();
                async move {
                    let processing = view.load(SeqCst);
                    format!(
                        "llamacpp:requests_processing {processing}\nllamacpp:requests_deferred 0\n"
                    )
                }
            }),
        );
    (processing, serve(app).await)
}

// T42 T17 (SPEC §10 amended 2026-10-01, ADR 0029 §10): after the client hangs
// up the forwarder closes the engine connection; the request is not reported
// quiescent while the gauges still count it, and is once they read 0.
#[tokio::test]
async fn a_hang_up_is_quiescent_once_the_gauges_read_zero() {
    let (processing, port) = cancellable_engine().await;
    let root = tempfile::tempdir().unwrap();
    let engine = adapter(port, root.path());
    let hang_up = Arc::new(AtomicBool::new(false));
    let mut sink = Collect {
        hang_up: Some(hang_up.clone()),
        ..Collect::default()
    };
    let request: keystone_adapters::request::InferenceRequest =
        json!({"model": "public", "messages": [{"role": "user", "content": "hi"}]}).into();
    // While the stream runs, the engine is busy; then the client hangs up.
    let watcher = async {
        while processing.load(SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!engine.engine_quiescent(&member(), now_ms()).await);
        hang_up.store(true, SeqCst);
    };
    let (ended, ()) = tokio::join!(
        engine.forward_chat_stream_async(&request, &mut sink),
        watcher
    );
    assert_eq!(ended.unwrap(), StreamEnded::Cancelled);
    let until = Instant::now() + Duration::from_secs(5);
    while !engine.engine_quiescent(&member(), now_ms()).await {
        assert!(
            Instant::now() < until,
            "the closed connection ends the task"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(processing.load(SeqCst), 0);
}
