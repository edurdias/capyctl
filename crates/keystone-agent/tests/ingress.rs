use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
    routing::post,
    Router,
};
use keystone_agent::ingress::{EngineAccess, Ingress, IngressScope};
use keystone_config::effective::DeploymentApi;
use std::sync::{Arc, Mutex};
fn scope(generation: i64) -> IngressScope {
    IngressScope {
        host_id: "host".into(),
        deployment_id: "deployment".into(),
        binding_id: format!("binding-{generation}"),
        incarnation: format!("incarnation-{generation}"),
        member_id: "head".into(),
        generation,
        revision: generation,
        instance_index: 0,
    }
}
async fn serve(router: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, task)
}

// T47 T18 (ADR 0036 §10, SPEC §10): engine backpressure must not add a
// hidden TCP deadline ahead of the ingress's head bound or router's bounds.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_ingress_embedding_upload_survives_engine_backpressure_beyond_thirty_seconds() {
    use std::time::Duration;

    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(16).unwrap();
    let native_addr = listener.local_addr().unwrap();
    let native = Router::new()
        .route(
            "/v1/embeddings",
            post(|body: axum::body::Bytes| async move {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["input"].as_str().unwrap().len(), 10 << 20);
                (
                    [("content-type", "application/json")],
                    r#"{"object":"list","model":"model","data":[{"object":"embedding","index":0,"embedding":[0.5]}]}"#,
                )
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::max(16 << 20));
    let native_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(35)).await;
        axum::serve(listener, native).await.unwrap();
    });
    let ingress = Ingress::new().unwrap();
    ingress.set_body_limit(64 << 20).unwrap();
    let first = scope(1);
    ingress
        .register(first.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&first).unwrap();
    let (address, task) = serve(ingress.router()).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(hex::encode([1; 32]))
        .json(&serde_json::json!({"model":"model","input":"a".repeat(10 << 20)}))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let answer = response.json::<serde_json::Value>().await.unwrap();
    task.abort();
    native_task.abort();
    assert_eq!(
        status,
        StatusCode::OK,
        "engine backpressure must not impose an implicit 30-second deadline: {answer}"
    );
    assert_eq!(answer["data"][0]["embedding"], serde_json::json!([0.5]));
}
// T47 T18 (SPEC §10, ADR 0036 §10): do not reuse an engine socket whose idle
// expiration can reset an upload before its protocol receives those bytes.
#[tokio::test]
async fn an_ingress_embedding_upload_avoids_an_expired_keepalive_connection() {
    const ANSWER: &str = r#"{"object":"list","model":"model","data":[{"object":"embedding","index":0,"embedding":[0.5]},{"object":"embedding","index":1,"embedding":[0.25]}]}"#;
    let peer = keystone_testkit::held_engine::ExpiredKeepaliveEngine::start(ANSWER).await;
    let ingress = Ingress::new().unwrap();
    ingress.set_body_limit(64 << 20).unwrap();
    let first = scope(1);
    ingress
        .register(
            first.clone(),
            peer.address(),
            "model".into(),
            [1; 32],
            [2; 32],
        )
        .unwrap();
    ingress.open(&first).unwrap();
    let (address, task) = serve(ingress.router()).await;
    let client = reqwest::Client::new();
    for input in [
        serde_json::json!(["a", "b"]),
        serde_json::json!(["a".repeat(10 << 20), "b"]),
    ] {
        let response = client
            .post(format!("http://{address}/v1/embeddings"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&serde_json::json!({"model":"model","input":input}))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let answer = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer, ANSWER);
    }
    task.abort();
    assert_eq!(
        peer.counts(),
        (2, 2, 0),
        "two fresh requests, with no reset or replay of a reused upload"
    );
}

// T18, T21, T37: generation-bound inference authority never exposes engine administration.
#[tokio::test]
async fn ingress_requires_current_open_generation_and_replaces_internal_headers() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let native = Router::new().route(
        "/v1/chat/completions",
        post(move |request: Request<Body>| {
            let seen = captured.clone();
            async move {
                seen.lock().unwrap().push(request.headers().clone());
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from("data: {\"ok\":true}\n\ndata: [DONE]\n\n"))
                    .unwrap()
            }
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let first = scope(1);
    ingress
        .register(first.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let client = reqwest::Client::new();
    let send = |token: String, path: &str| {
        client
            .post(format!("http://{address}{path}"))
            .bearer_auth(token)
            .header("x-keystone-generation", "999")
            .header("x-keystone-admin-key", "must-not-forward")
            // SPEC §10 (owner decision 2026-10-19): request IDs are Keystone's;
            // neither reaches the engine.
            .header("x-request-id", "caller-1")
            .header("x-keystone-request-id", "01JAAAAAAAAAAAAAAAAAAAAAAA")
            .json(&serde_json::json!({"model":"model","messages":[],"stream":true}))
            .send()
    };
    let token = hex::encode([1; 32]);
    assert_eq!(
        send(token.clone(), "/v1/chat/completions")
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    ingress.open(&first).unwrap();
    let response = send(token.clone(), "/v1/chat/completions").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().ends_with("data: [DONE]\n\n"));
    let headers = seen.lock().unwrap()[0].clone();
    assert_eq!(
        headers["authorization"],
        format!("Bearer {}", hex::encode([2; 32]))
    );
    assert!(!headers.contains_key("x-keystone-generation"));
    assert!(!headers.contains_key("x-keystone-admin-key"));
    assert!(!headers.contains_key("x-request-id"));
    assert!(!headers.contains_key("x-keystone-request-id"));
    // T21: vLLM's development controls are never reachable through ingress,
    // default-on deep parking included (ADR 0012).
    for path in [
        "/release_memory_occupation",
        "/sleep",
        "/wake_up",
        "/collective_rpc",
        "/v1/chat/completions?admin=true",
        "/%76%31/chat/completions",
    ] {
        assert!(!send(token.clone(), path)
            .await
            .unwrap()
            .status()
            .is_success());
    }
    let second = scope(2);
    ingress
        .register(
            second.clone(),
            native_addr,
            "model".into(),
            [3; 32],
            [4; 32],
        )
        .unwrap();
    assert!(ingress.open(&first).is_err());
    ingress.open(&second).unwrap();
    assert_eq!(
        send(token, "/v1/chat/completions").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    ingress.close(&second).unwrap();
    assert_eq!(
        send(hex::encode([3; 32]), "/v1/chat/completions")
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(ingress
        .register(
            scope(3),
            "192.0.2.1:8000".parse().unwrap(),
            "model".into(),
            [5; 32],
            [6; 32]
        )
        .is_err());
    task.abort();
    native_task.abort();
}

// T18, T38: a streamed response retains its forwarding slot after gate closure.
#[tokio::test]
async fn active_response_prevents_replacing_the_generation_until_body_drop() {
    use futures::StreamExt;
    let native = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = futures::stream::once(async {
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                    b"data: first\n\n",
                ))
            })
            .chain(futures::stream::pending());
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let first = scope(1);
    ingress
        .register(first.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&first).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let mut response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(hex::encode([1; 32]))
        .json(&serde_json::json!({"model":"model","messages":[],"stream":true}))
        .send()
        .await
        .unwrap();
    assert!(response.chunk().await.unwrap().is_some());
    ingress.close(&first).unwrap();
    assert_eq!(ingress.current_requests(&first).unwrap(), 1);
    assert!(ingress
        .register(scope(2), native_addr, "model".into(), [3; 32], [4; 32])
        .is_err());
    drop(response);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while ingress.current_requests(&first).unwrap() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    ingress
        .register(scope(2), native_addr, "model".into(), [3; 32], [4; 32])
        .unwrap();
    task.abort();
    native_task.abort();
}

// T16 T18 T20 (U5 recovery live run, host-a): a failed launch keeps its
// generation, so the retry registers the same deployment member at the same
// generation under a new binding. The terminated launch's entry outlived it and
// the retry was refused as stale, so no engine ever started. Once the host has
// gone evidence the entry is retired and the retry registers; a live entry, an
// open gate or a mismatched scope is never retired.
#[test]
fn a_terminated_launch_entry_is_retired_so_the_same_generation_can_launch_again() {
    let ingress = Ingress::new().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:8100".parse().unwrap();
    let failed = IngressScope {
        binding_id: "failed-binding".into(),
        incarnation: "failed".into(),
        ..scope(1)
    };
    let retry = IngressScope {
        binding_id: "retry-binding".into(),
        incarnation: "retry".into(),
        ..scope(1)
    };
    ingress
        .register(failed.clone(), target, "model".into(), [1; 32], [2; 32])
        .unwrap();
    // The live failure: the retry at the same generation is refused.
    assert!(ingress
        .register(retry.clone(), target, "model".into(), [3; 32], [4; 32])
        .is_err());
    // An open gate or another scope never retires the entry.
    ingress.open(&failed).unwrap();
    assert!(!ingress.retire(&failed).unwrap());
    ingress.close(&failed).unwrap();
    assert!(!ingress.retire(&retry).unwrap());
    // Gone evidence retires the closed, idle entry; the retry now registers.
    assert!(ingress.retire(&failed).unwrap());
    assert!(!ingress.retire(&failed).unwrap(), "retiring is idempotent");
    ingress
        .register(retry.clone(), target, "model".into(), [5; 32], [6; 32])
        .unwrap();
    // The retired launch cannot come back.
    assert!(ingress.open(&failed).is_err());
    // Nor can it re-register over the retry.
    assert!(ingress
        .register(failed, target, "model".into(), [1; 32], [7; 32])
        .is_err());
}

/// A native endpoint that answers every chat with its own name, so a test can
/// tell which instance a request reached.
async fn named_native(name: &'static str) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    serve(Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(format!("{{\"instance\":\"{name}\"}}")))
                .unwrap()
        }),
    ))
    .await
}

// T24 T34 T38 (ADR 0013 §5, ADR 0015 §2): two instances of one deployment on
// one host hold separate gates. The later instance registers at a newer
// generation without displacing its Ready sibling; each gate forwards only to
// its own engine; closing or retiring one leaves the other serving; and a
// stale generation of either instance is still refused.
#[tokio::test]
async fn two_instances_of_one_deployment_hold_separate_gates_on_one_host() {
    let (first_native, first_task) = named_native("zero").await;
    let (second_native, second_task) = named_native("one").await;
    let ingress = Ingress::new().unwrap();
    let zero = scope(1);
    let one = IngressScope {
        binding_id: "binding-one".into(),
        incarnation: "incarnation-one".into(),
        generation: 2,
        instance_index: 1,
        ..scope(1)
    };
    ingress
        .register(zero.clone(), first_native, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&zero).unwrap();
    // The sibling's newer generation registers beside, not over, instance 0.
    ingress
        .register(one.clone(), second_native, "model".into(), [3; 32], [4; 32])
        .unwrap();
    ingress
        .bind_handle(&zero, "launch-zero", EngineAccess::builtin())
        .unwrap();
    ingress
        .bind_handle(&one, "launch-one", EngineAccess::builtin())
        .unwrap();
    ingress.open(&one).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let client = reqwest::Client::new();
    let ask = |gate: [u8; 32]| {
        client
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode(gate))
            .json(&serde_json::json!({"model":"model","messages":[]}))
            .send()
    };
    let answered = |response: reqwest::Response| async move {
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.unwrap()
    };
    assert_eq!(
        answered(ask([1; 32]).await.unwrap()).await,
        "{\"instance\":\"zero\"}"
    );
    assert_eq!(
        answered(ask([3; 32]).await.unwrap()).await,
        "{\"instance\":\"one\"}"
    );
    // W8: both Ready gates report load under their own launch.
    let mut handles: Vec<_> = ingress
        .load_targets()
        .unwrap()
        .into_iter()
        .map(|t| (t.scope.instance_index, t.owned_handle))
        .collect();
    handles.sort();
    assert_eq!(
        handles,
        vec![(0, "launch-zero".to_owned()), (1, "launch-one".to_owned())]
    );
    // T34: an older generation of instance 1 is refused as stale; so is a
    // replay of instance 0 at its own generation with another gate.
    let stale = IngressScope {
        binding_id: "binding-stale".into(),
        incarnation: "incarnation-stale".into(),
        generation: 1,
        ..one.clone()
    };
    ingress.close(&one).unwrap();
    assert!(ingress
        .register(stale, second_native, "model".into(), [5; 32], [6; 32])
        .is_err());
    let replay = IngressScope {
        binding_id: "binding-replay".into(),
        ..zero.clone()
    };
    assert!(ingress
        .register(replay, first_native, "model".into(), [7; 32], [8; 32])
        .is_err());
    // T38: instance 1's closed gate fails honestly; instance 0 still serves.
    assert_eq!(ask([3; 32]).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(
        answered(ask([1; 32]).await.unwrap()).await,
        "{\"instance\":\"zero\"}"
    );
    // Retiring instance 1's exact entry never touches instance 0's.
    assert!(ingress.retire(&one).unwrap());
    assert!(
        !ingress.retire(&zero).unwrap(),
        "an open gate is never retired"
    );
    assert_eq!(ingress.current_requests(&zero).unwrap(), 0);
    assert!(ingress.current_requests(&one).is_err());
    assert_eq!(
        answered(ask([1; 32]).await.unwrap()).await,
        "{\"instance\":\"zero\"}"
    );
    task.abort();
    first_task.abort();
    second_task.abort();
}

// T18 T21: SPEC §§6, 13.3. A spent gate key is never accepted for another
// scope while it is remembered, but the memory of retired launches is bounded:
// a long-lived host keeps registering new launches after thousands of retired
// ones instead of refusing every launch once the spent set fills.
#[test]
fn retired_gate_keys_do_not_exhaust_registration() {
    let ingress = Ingress::new().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
    let gate = |n: u32| {
        let mut key = [7u8; 32];
        key[..4].copy_from_slice(&n.to_be_bytes());
        key
    };
    for n in 1..=5000u32 {
        let scope = scope(i64::from(n));
        ingress
            .register(scope.clone(), target, "model".into(), gate(n), [2; 32])
            .unwrap_or_else(|_| panic!("registration {n} refused"));
        assert!(ingress.retire(&scope).unwrap());
    }
    // The live entry's key and the most recent spent keys stay refused for any
    // other scope.
    let live = scope(6000);
    ingress
        .register(live.clone(), target, "model".into(), gate(6000), [2; 32])
        .unwrap();
    let mut other = scope(6001);
    other.deployment_id = "other".into();
    assert!(ingress
        .register(other.clone(), target, "model".into(), gate(6000), [2; 32])
        .is_err());
    assert!(ingress
        .register(other, target, "model".into(), gate(5000), [2; 32])
        .is_err());
}

// T19 T21: SPEC §10. Host ingress forwards the supported chat payload and
// refuses engine-internal request fields before anything reaches the engine.
#[tokio::test]
async fn engine_internal_request_fields_never_reach_the_engine() {
    let hits = Arc::new(Mutex::new(0usize));
    let counted = hits.clone();
    let native = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hits = counted.clone();
            async move {
                *hits.lock().unwrap() += 1;
                Response::builder()
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap()
            }
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let post = |body: serde_json::Value| async move {
        reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
    };
    for field in [
        "rid",
        "lora_path",
        "return_hidden_states",
        "custom_logit_processor",
        "bootstrap_room",
        "kv_transfer_params",
        "vllm_xargs",
        "priority",
    ] {
        let mut body = serde_json::json!({"model":"model","messages":[]});
        body[field] = serde_json::json!(1);
        assert_eq!(
            post(body).await,
            reqwest::StatusCode::BAD_REQUEST,
            "{field}"
        );
    }
    assert_eq!(*hits.lock().unwrap(), 0);
    let supported = serde_json::json!({"model":"model","messages":[],"tools":[],
        "tool_choice":"auto","response_format":{"type":"json_object"},
        "chat_template_kwargs":{"enable_thinking":false}});
    assert_eq!(post(supported).await, reqwest::StatusCode::OK);
    assert_eq!(*hits.lock().unwrap(), 1);
    task.abort();
    native_task.abort();
}

/// A native endpoint that answers every chat with one fixed status and body.
async fn answering_native(
    status: u16,
    content_type: &'static str,
    body: &'static str,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    serve(Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(Body::from(body))
                .unwrap()
        }),
    ))
    .await
}

// T19 T17 (SPEC §10, found live 2026-09-24): an engine that rejects a request
// as invalid (a prompt over its context, a tool choice it was not launched
// for) has answered it completely; nothing runs on its behalf. The ingress
// relays that rejection as `engine_rejected` with the engine's own message,
// instead of flattening it into a 502 the router must treat as uncertain.
// SPEC §10 (amended 2026-10-17, found live): an engine's complete error
// answer (a 5xx but 503 with a JSON object body, llama.cpp's 500 for an input
// over its batch size) is relayed the same way as `engine_error`. Any other
// engine status, or an answer whose body cannot be read as a JSON object,
// stays a 502 of the ingress's own.
#[tokio::test]
async fn engine_answers_are_relayed_and_other_engine_errors_stay_bad_gateway() {
    let cases = [
        (
            400,
            "application/json",
            r#"{"error":{"message":"This model's maximum context length is 16384 tokens.","type":"BadRequestError","code":400}}"#,
            400,
            "engine_rejected",
            "maximum context length",
        ),
        (
            422,
            "application/json",
            r#"{"object":"error","message":"tool_choice requires a parser","code":422}"#,
            422,
            "engine_rejected",
            "tool_choice",
        ),
        (400, "text/plain", "bad", 502, "inference_unavailable", ""),
        (
            500,
            "application/json",
            r#"{"error":{"code":500,"message":"input (8195 tokens) is too large to process. increase the physical batch size","type":"server_error"}}"#,
            500,
            "engine_error",
            "too large to process",
        ),
        (
            504,
            "application/json",
            r#"{"message":"upstream timed out"}"#,
            504,
            "engine_error",
            "upstream timed out",
        ),
        (500, "text/plain", "boom", 502, "inference_unavailable", ""),
        (
            503,
            "application/json",
            r#"{"error":{"message":"loading model"}}"#,
            502,
            "inference_unavailable",
            "",
        ),
        (
            401,
            "application/json",
            r#"{"error":{"message":"Unauthorized"}}"#,
            502,
            "inference_unavailable",
            "",
        ),
    ];
    for (engine_status, content_type, body, want, code, needle) in cases {
        let (native, native_task) = answering_native(engine_status, content_type, body).await;
        let ingress = Ingress::new().unwrap();
        let first = scope(1);
        ingress
            .register(first.clone(), native, "model".into(), [1; 32], [2; 32])
            .unwrap();
        ingress.open(&first).unwrap();
        let (address, task) = serve(ingress.clone().router()).await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&serde_json::json!({"model":"model","messages":[],"stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            want,
            "engine {engine_status} {body}"
        );
        let answer: serde_json::Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["code"], code, "{answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains(needle), "{answer}");
        task.abort();
        native_task.abort();
    }
}

// T43 T21 (ADR 0030 §2, SPEC §10): the ingress forwards exactly
// `POST /v1/systemone` besides chat completions, each with its own body
// contract and fixed upstream path, for the registered served name only. A
// decision body on the chat path, a chat body on the decision path, another
// model, or any other path never reaches the engine; an engine's invalid
// decision is relayed as `engine_rejected`.
#[tokio::test]
async fn decision_requests_pass_only_on_their_own_path_and_contract() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = seen.clone();
    let native = Router::new().fallback(move |request: Request<Body>| {
        let seen = recorded.clone();
        async move {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 1 << 20)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().push(path);
            let (status, answer) = if value["state"] == "reject me" {
                (400, r#"{"error":{"code":400,"message":"questions.q: \"instructions\" must be provided","type":"invalid_request_error"}}"#)
            } else {
                (200, r#"{"model":"model","answers":{"q":{"type":"noul","noul":0.6}},"usage":{"input_tokens":9,"output_tokens":0}}"#)
            };
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Body::from(answer))
                .unwrap()
        }
    });
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress
        .bind_handle(
            &live,
            "launch-decision",
            EngineAccess::builtin().with_api(DeploymentApi::Decisions),
        )
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let post = |path: &'static str, body: serde_json::Value| async move {
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let decision = |model: &str, state: &str| {
        serde_json::json!({"model": model, "state": state,
            "questions": {"q": {"type": "noul", "instructions": "Angry?"}}})
    };
    let response = post("/v1/systemone", decision("model", "hi")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["answers"]["q"]["noul"], 0.6);
    assert_eq!(seen.lock().unwrap().as_slice(), ["/v1/systemone"]);

    let chat = serde_json::json!({"model": "model", "messages": []});
    let mut extended = decision("model", "hi");
    extended["chat_template_kwargs"] = serde_json::json!({});
    // T50: ADR 0041 §3: extraction fields never select a different contract.
    let fields = serde_json::json!({
        "model": "model", "state": "hi", "fields": {"value": {"type": "text"}}
    });
    let mut both = decision("model", "hi");
    both["fields"] = serde_json::Value::Null;
    for (path, body) in [
        ("/v1/systemone", decision("other", "hi")),
        ("/v1/systemone", chat.clone()),
        ("/v1/systemone", extended),
        ("/v1/systemone", fields),
        ("/v1/systemone", both),
        ("/v1/chat/completions", decision("model", "hi")),
    ] {
        assert_eq!(
            post(path, body.clone()).await.status(),
            StatusCode::BAD_REQUEST,
            "{path} {body}"
        );
    }
    for path in [
        "/v1/systemone/",
        "/v1/systemone?stream=true",
        "/v1/completions",
    ] {
        assert!(
            !post(path, decision("model", "hi"))
                .await
                .status()
                .is_success(),
            "{path}"
        );
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "nothing else reached the engine"
    );

    let response = post("/v1/systemone", decision("model", "reject me")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "engine_rejected", "{answer}");
    assert!(answer["error"]["message"]
        .as_str()
        .unwrap()
        .contains("must be provided"));
    task.abort();
    native_task.abort();
}

// T19 T47 T50: ADR 0041 §3 chooses System One's contract from the frozen
// launch after the shared transport bound, including its stricter input caps.
#[tokio::test]
async fn extraction_launch_accepts_only_fields_of_its_declared_types() {
    use keystone_config::custom::{CustomManifest, CustomProfile};
    let custom = CustomProfile::new(
        CustomManifest::parse(&KEYED_MANIFEST.replace(
            "api: chat",
            "api: extractions\nfield_types: [text]\ninputs: [text]",
        ))
        .unwrap(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let native = Router::new().fallback(move |request: Request<Body>| {
        let seen = recorded.clone();
        async move {
            let path = request.uri().path().to_owned();
            let headers = request.headers().clone();
            let body = axum::body::to_bytes(request.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().push((path, headers, value));
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"model","answers":{"order":{"type":"text","value":"A-88412"}}}"#,
                ))
                .unwrap()
        }
    });
    let (native_addr, native_task) = serve(native).await;
    let (tracing, capture) = keystone_trace::testing::capture(
        1.0,
        keystone_trace::CallerMode::Parent,
        keystone_trace::Service::Host,
    );
    let ingress = Ingress::traced(tracing).unwrap();
    ingress.set_body_limit(12 << 20).unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress
        .bind_handle(&live, "launch-extraction", EngineAccess::custom(&custom))
        .unwrap();
    // Re-registering without the frozen profile cannot replace its contract.
    ingress
        .bind_handle(&live, "launch-extraction", EngineAccess::unknown())
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let post = |path: &'static str, body: serde_json::Value| async move {
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let extraction = serde_json::json!({
        "model": "model", "state": "Order A-88412",
        "fields": {"order": {"type": "text", "instructions": "Order number"}}
    });
    let response = post("/v1/systemone", extraction.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["answers"]["order"]["value"], "A-88412");
    let spans = ingress_spans(&capture, 1).await;
    assert_eq!(spans[0].attr("http.route"), Some("/v1/systemone"));
    assert_eq!(spans[0].attr("keystone.endpoint"), Some("extractions"));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/v1/systemone");
        assert_eq!(seen[0].2, extraction);
        assert_eq!(
            seen[0].1["authorization"],
            format!("Bearer {}", hex::encode([2; 32]))
        );
    }
    let mut large = extraction.clone();
    large["state"] = "x".repeat(9 << 20).into();
    let response = post("/v1/systemone", large.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();
    let mut both = extraction.clone();
    both["questions"] = serde_json::Value::Null;
    let mut undeclared = extraction.clone();
    undeclared["fields"]["order"]["type"] = "number".into();
    let mut other_model = extraction.clone();
    other_model["model"] = "other".into();
    let mut oversized = extraction.clone();
    oversized["state"] = "x".repeat(12 * 1024 * 1024).into();
    let mut image = extraction.clone();
    image["images"] = serde_json::json!(["data:image/png;base64,AAAA"]);
    // This input is within the negotiated transport bound, but the frozen
    // manifest still refuses images, even on a body larger than 8 MiB.
    image["state"] = large["state"].clone();
    let pdf = serde_json::json!({
        "model": "model", "state": "invoice",
        "assets": {"invoice":{"format":"pdf","data_base64":"JVBERi0="}},
        "fields": {"order":{"type":"text"}}
    });
    let response = post("/v1/systemone", oversized).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let refusal = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(refusal["error"]["code"], "request_too_large");
    assert_eq!(refusal["error"]["limit_bytes"], 12 << 20);
    for (path, body) in [
        (
            "/v1/systemone",
            serde_json::json!({
                "model": "model", "state": "Order A-88412",
                "questions": {"q": {"type": "noul", "instructions": "Order?"}}
            }),
        ),
        ("/v1/systemone", both),
        ("/v1/systemone", undeclared),
        ("/v1/systemone", other_model),
        ("/v1/systemone", image),
        ("/v1/systemone", pdf),
        (
            "/v1/chat/completions",
            serde_json::json!({"model":"model","messages":[]}),
        ),
        (
            "/v1/embeddings",
            serde_json::json!({"model":"model","input":"Order"}),
        ),
    ] {
        assert_eq!(post(path, body).await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(ingress.current_requests(&live).unwrap(), 0);
    task.abort();
    native_task.abort();
}

// T47 T21 (ADR 0036 §3, §10, SPEC §10): the ingress forwards exactly
// `POST /v1/embeddings` besides chat completions and decisions, with its own
// closed contract and fixed upstream path, for the registered served name
// only. An embeddings body on another path, a chat or decision body on the
// embeddings path, another model, a field outside OpenAI's contract
// (`stream`, `cache_salt`, an engine extension) or any other path never
// reaches the engine; an engine's 400 is relayed as `engine_rejected`.
#[tokio::test]
async fn embedding_requests_pass_only_on_their_own_path_and_contract() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = seen.clone();
    let native = Router::new().fallback(move |request: Request<Body>| {
        let seen = recorded.clone();
        async move {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 1 << 20)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().push(path);
            let (status, answer) = if value["input"] == "reject me" {
                (400, r#"{"error":{"code":400,"message":"input is longer than the model's context","type":"invalid_request_error"}}"#)
            } else {
                (200, r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.6,0.8]}],"model":"model","usage":{"prompt_tokens":3,"total_tokens":3}}"#)
            };
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Body::from(answer))
                .unwrap()
        }
    });
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let post = |path: &'static str, body: serde_json::Value| async move {
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let embedding = |model: &str, input: serde_json::Value| serde_json::json!({"model": model, "input": input, "encoding_format": "float"});
    let response = post("/v1/embeddings", embedding("model", "hi".into())).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        answer["data"][0]["embedding"],
        serde_json::json!([0.6, 0.8])
    );
    let batch = embedding("model", serde_json::json!(["a", "b"]));
    assert_eq!(post("/v1/embeddings", batch).await.status(), StatusCode::OK);
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["/v1/embeddings", "/v1/embeddings"]
    );

    let chat = serde_json::json!({"model": "model", "messages": []});
    let decision = serde_json::json!({"model": "model", "state": "hi",
        "questions": {"q": {"type": "noul", "instructions": "Angry?"}}});
    let with = |field: &str, value: serde_json::Value| {
        let mut body = embedding("model", "hi".into());
        body[field] = value;
        body
    };
    for (path, body) in [
        ("/v1/embeddings", embedding("other", "hi".into())),
        ("/v1/embeddings", embedding("model", "".into())),
        ("/v1/embeddings", embedding("model", serde_json::json!([]))),
        ("/v1/embeddings", chat.clone()),
        ("/v1/embeddings", decision),
        ("/v1/embeddings", with("stream", true.into())),
        ("/v1/embeddings", with("cache_salt", "s".into())),
        (
            "/v1/embeddings",
            with("rid", "01JAAAAAAAAAAAAAAAAAAAAAAA".into()),
        ),
        ("/v1/embeddings", with("truncate_prompt_tokens", 8.into())),
        ("/v1/embeddings", with("embd_normalize", 2.into())),
        ("/v1/chat/completions", embedding("model", "hi".into())),
        ("/v1/systemone", embedding("model", "hi".into())),
    ] {
        assert_eq!(
            post(path, body.clone()).await.status(),
            StatusCode::BAD_REQUEST,
            "{path} {body}"
        );
    }
    for path in [
        "/v1/embeddings/",
        "/v1/embeddings?stream=true",
        "/embeddings",
        "/v2/embeddings",
    ] {
        assert!(
            !post(path, embedding("model", "hi".into()))
                .await
                .status()
                .is_success(),
            "{path}"
        );
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "nothing else reached the engine"
    );

    let response = post("/v1/embeddings", embedding("model", "reject me".into())).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "engine_rejected", "{answer}");
    assert!(answer["error"]["message"]
        .as_str()
        .unwrap()
        .contains("longer than the model's context"));
    task.abort();
    native_task.abort();
}

// Issue #350: host ingress remaps llama.cpp's oversized-input embedding HTTP
// 500 refusal to HTTP 400 `engine_rejected` while preserving unrelated 500
// `server_error` as 500 `engine_error` and malformed 500 as 502.
#[tokio::test]
async fn embedding_ingress_remaps_llamacpp_oversized_500_to_400_engine_rejected() {
    use axum::response::IntoResponse;

    let native = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
            match body["input"].as_str().unwrap_or("") {
                "oversized-e5" => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "error": {
                            "code": 500,
                            "message": "input (513 tokens) is too large to process. increase the physical batch size (current batch size: 512)",
                            "type": "server_error",
                        }
                    })),
                )
                    .into_response(),
                "oversized-bge" => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "error": {
                            "code": 500,
                            "message": "input (8193 tokens) is too large to process. increase the physical batch size (current batch size: 8192)",
                            "type": "server_error",
                        }
                    })),
                )
                    .into_response(),
                "unrelated-500" => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "error": {
                            "code": 500,
                            "message": "backend crash",
                            "type": "server_error",
                        }
                    })),
                )
                    .into_response(),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, "not json").into_response(),
            }
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let post = |input: &str| {
        let body =
            serde_json::json!({"model": "model", "input": input, "encoding_format": "float"});
        async move {
            reqwest::Client::new()
                .post(format!("http://{address}/v1/embeddings"))
                .bearer_auth(hex::encode([1; 32]))
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };

    for (input, expected_fragment) in [
        ("oversized-e5", "513 tokens"),
        ("oversized-bge", "8193 tokens"),
    ] {
        let response = post(input).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let answer: serde_json::Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["code"], "engine_rejected", "{answer}");
        assert!(answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains(expected_fragment));
    }

    let response = post("unrelated-500").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let answer: serde_json::Value = response.json().await.unwrap();
    assert_eq!(answer["error"]["code"], "engine_error", "{answer}");
    assert_eq!(answer["error"]["message"], "backend crash");

    let response = post("malformed-500").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    task.abort();
    native_task.abort();
}

// T47 (ADR 0036 §4, §10): an embeddings answer is relayed unchanged as its
// bytes arrive, never read whole and never capped. The engine sends the
// answer's opening and then holds the rest; the caller reads that opening
// before the engine sends another byte. The rest, an answer larger than the
// request bound, the bound on a read engine error answer and a decision's
// answer bound together, then arrives byte for byte. The engine connection
// stays open while the caller keeps reading, and closes once the answer ends.
#[tokio::test]
async fn an_embedding_answer_is_relayed_as_it_arrives_without_a_cap() {
    use futures::StreamExt;
    const OPENING: &str =
        r#"{"object":"list","model":"model","data":[{"object":"embedding","index":0,"embedding":["#;
    const CLOSING: &str = r#"0.5]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#;
    let piece = "0.125,".repeat(1 << 17);
    let pieces = 2 * keystone_adapters::forward::DECISION_RESPONSE_LIMIT / piece.len() + 2;
    let expected_len = OPENING.len() + piece.len() * pieces + CLOSING.len();
    assert!(expected_len > 2 * keystone_adapters::forward::DECISION_RESPONSE_LIMIT);
    let release = Arc::new(tokio::sync::Notify::new());
    let held = release.clone();
    let native = Router::new().route(
        "/v1/embeddings",
        post(move || {
            let release = held.clone();
            let piece = piece.clone();
            async move {
                let opening = futures::stream::once(async {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                        OPENING.as_bytes(),
                    ))
                });
                let rest = futures::stream::once(async move {
                    release.notified().await;
                })
                .flat_map(move |()| {
                    futures::stream::iter((0..pieces).map({
                        let piece = axum::body::Bytes::from(piece.clone());
                        move |_| Ok(piece.clone())
                    }))
                })
                .chain(futures::stream::once(async {
                    Ok(axum::body::Bytes::from_static(CLOSING.as_bytes()))
                }));
                Response::builder()
                    .header("content-type", "application/json")
                    .body(Body::from_stream(opening.chain(rest)))
                    .unwrap()
            }
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let live = scope(1);
    ingress
        .register(live.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&live).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let mut response = reqwest::Client::new()
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(hex::encode([1; 32]))
        .json(&serde_json::json!({"model": "model", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bound = std::time::Duration::from_secs(10);
    let mut received = Vec::new();
    tokio::time::timeout(bound, async {
        while received.len() < OPENING.len() {
            received.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
    })
    .await
    .expect("the answer's opening arrives before the engine sends the rest");
    assert_eq!(received, OPENING.as_bytes());
    assert_eq!(ingress.current_requests(&live).unwrap(), 1);
    release.notify_one();
    tokio::time::timeout(bound, async {
        while let Some(chunk) = response.chunk().await.unwrap() {
            received.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("the rest of the answer arrives");
    assert_eq!(received.len(), expected_len);
    assert!(received.starts_with(OPENING.as_bytes()));
    assert!(received.ends_with(CLOSING.as_bytes()));
    let answer: serde_json::Value = serde_json::from_slice(&received).unwrap();
    assert_eq!(answer["data"][0]["index"], 0);
    tokio::time::timeout(bound, async {
        while ingress.current_requests(&live).unwrap() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the forwarding slot is freed at the answer's end");
    task.abort();
    native_task.abort();
}

/// What a recording engine saw: each request's path and its
/// `Authorization` header, if any.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A fake engine that answers a chat completion as a stream and any other
/// read with an idle gauge, recording every request's path and header.
async fn recording_engine() -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::default();
    let captured = seen.clone();
    let engine = Router::new().fallback(move |request: Request<Body>| {
        let seen = captured.clone();
        async move {
            let path = request.uri().path().to_owned();
            let authorization = request
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            seen.lock().unwrap().push((path.clone(), authorization));
            if path == "/v1/chat/completions" {
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from("data: [DONE]\n\n"))
                    .unwrap()
            } else {
                Response::builder()
                    .body(Body::from("requests_running 0\n"))
                    .unwrap()
            }
        }
    });
    let (address, task) = serve(engine).await;
    (address, seen, task)
}

const KEYED_MANIFEST: &str = "kind: custom_engine\nschema_version: 1\napi: chat\n\
    args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n\
    env: {SERVE_AUTH: \"{api_key}\"}\n\
    idle: {url: /idle, gauges: [requests_running]}\n";
const UNKEYED_MANIFEST: &str = "kind: custom_engine\nschema_version: 1\napi: chat\n\
    args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n\
    idle: {url: /idle, gauges: [requests_running]}\n";

// T44 T13 T14 (ADR 0031 §7, amendment A1): the launch's native key is sent
// only to an engine that takes it. A built-in engine and a custom engine
// whose manifest uses `{api_key}` receive `Bearer <key>` on forwarded
// requests and on the load reporter's loopback reads; a custom engine whose
// manifest does not receives no `Authorization` header on either. No
// assertion message carries a key.
#[tokio::test]
async fn the_native_key_reaches_only_an_engine_that_takes_it() {
    use keystone_config::custom::{CustomManifest, CustomProfile};
    let custom = |manifest: &str| CustomProfile::new(CustomManifest::parse(manifest).unwrap());
    let ingress = Ingress::new().unwrap();
    let mut engines = Vec::new();
    for (name, gate, native, access, read_path) in [
        ("builtin", 11u8, 21u8, EngineAccess::builtin(), "/metrics"),
        (
            "keyed",
            12,
            22,
            EngineAccess::custom(&custom(KEYED_MANIFEST)),
            "/idle",
        ),
        (
            "unkeyed",
            13,
            23,
            EngineAccess::custom(&custom(UNKEYED_MANIFEST)),
            "/idle",
        ),
    ] {
        let (target, seen, engine_task) = recording_engine().await;
        let launch = IngressScope {
            deployment_id: name.into(),
            ..scope(1)
        };
        ingress
            .register(
                launch.clone(),
                target,
                "model".into(),
                [gate; 32],
                [native; 32],
            )
            .unwrap();
        ingress
            .bind_handle(&launch, &format!("launch-{name}"), access)
            .unwrap();
        ingress.open(&launch).unwrap();
        engines.push((name, gate, native, read_path, seen, engine_task));
    }
    let (address, task) = serve(ingress.clone().router()).await;
    let client = reqwest::Client::new();
    for (name, gate, ..) in &engines {
        let response = client
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode([*gate; 32]))
            .json(&serde_json::json!({"model":"model","messages":[],"stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert!(response.text().await.unwrap().ends_with("data: [DONE]\n\n"));
    }
    let reporter = keystone_agent::load::LoadReporter::new(ingress.clone(), "host".into()).unwrap();
    assert!(!reporter.reports().await.is_empty());
    for (name, _, native, read_path, seen, engine_task) in engines {
        let expected = format!("Bearer {}", hex::encode([native; 32]));
        let seen = seen.lock().unwrap().clone();
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["/v1/chat/completions", read_path], "{name}");
        for (path, authorization) in &seen {
            if name == "unkeyed" {
                assert!(
                    authorization.is_none(),
                    "{name}: {path} carried an Authorization header"
                );
            } else {
                assert!(
                    authorization.as_deref() == Some(expected.as_str()),
                    "{name}: {path} did not carry the launch's own key"
                );
            }
        }
        engine_task.abort();
    }
    task.abort();
}

// T17 T38 T43 (SPEC §10, amended 2026-10-21, owner decision for 0.1.7): when
// the router's connection to the ingress goes away in the middle of a
// forwarded request (the router cancelled it: its client hung up or its
// deadline cut it), the ingress drops its engine connection within a bound
// and the request's forwarding slot is freed. A chat request before the
// engine's response head and after a head and an opening chunk, a
// decision, whose answer comes whole, and an embeddings request (T47: the
// router's own going away closes it; a cut embeddings request keeps its
// router connection, ADR 0036 §4).
#[tokio::test]
async fn the_engine_connection_closes_when_the_upstream_goes_away() {
    let chat = serde_json::json!({"model":"model","messages":[],"stream":true});
    let decision = serde_json::json!({"model": "model", "state": "hi",
        "questions": {"q": {"type": "noul", "instructions": "Angry?"}}});
    for (path, body, opening) in [
        ("/v1/chat/completions", chat.clone(), false),
        ("/v1/chat/completions", chat, true),
        ("/v1/systemone", decision, false),
        (
            "/v1/embeddings",
            serde_json::json!({"model": "model", "input": "hi"}),
            false,
        ),
    ] {
        let engine = if opening {
            keystone_testkit::HeldEngine::opening().await
        } else {
            keystone_testkit::HeldEngine::start().await
        };
        let ingress = Ingress::new().unwrap();
        let live = scope(1);
        ingress
            .register(
                live.clone(),
                engine.address(),
                "model".into(),
                [1; 32],
                [2; 32],
            )
            .unwrap();
        let api = match path {
            "/v1/systemone" => DeploymentApi::Decisions,
            "/v1/embeddings" => DeploymentApi::Embeddings,
            _ => DeploymentApi::Chat,
        };
        ingress
            .bind_handle(&live, "launch", EngineAccess::builtin().with_api(api))
            .unwrap();
        ingress.open(&live).unwrap();
        let (address, task) = serve(ingress.clone().router()).await;
        let mut upstream = reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(hex::encode([1; 32]))
            .json(&body)
            .send();
        let bound = std::time::Duration::from_secs(5);
        // Drive the upstream request until the engine has it.
        let response = tokio::select! {
            response = &mut upstream => Some(response.unwrap()),
            arrived = engine.arrived_within(1, bound) => {
                assert!(arrived, "{path}: never reached the engine");
                None
            }
        };
        let mut body = match response {
            Some(response) => {
                assert!(opening, "{path}: answered without an engine answer");
                assert_eq!(response.status(), StatusCode::OK);
                Some(response)
            }
            None if opening => {
                let mut response = (&mut upstream).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert!(response.chunk().await.unwrap().is_some());
                Some(response)
            }
            None => None,
        };
        assert_eq!(engine.closed(), 0, "{path} (opening: {opening})");
        assert_eq!(ingress.current_requests(&live).unwrap(), 1);
        // The router goes away with its connection.
        drop(body.take());
        drop(upstream);
        assert!(
            engine.closed_within(1, bound).await,
            "{path} (opening: {opening}): the engine connection stayed open"
        );
        tokio::time::timeout(bound, async {
            while ingress.current_requests(&live).unwrap() != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the forwarding slot is freed");
        task.abort();
    }
}

// T17 T47 (ADR 0032 §1, §2, ADR 0036 §4): the router's Keystone request ID is
// consumed by the ingress. On a launch whose engine takes it, a chat request
// reaches the engine with it as `rid` in the body; a launch without the
// capability, a decision, an embeddings request and a request without the
// header get none. Neither ID ever reaches the engine as a header. A
// malformed or repeated ID is refused (400) before the engine is reached,
// and a caller's own `rid` stays refused on a capable launch.
#[tokio::test]
async fn the_keystone_request_id_becomes_rid_only_on_a_capable_chat_launch() {
    type Seen = Arc<Mutex<Vec<(String, axum::http::HeaderMap, serde_json::Value)>>>;
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let raw: Arc<Mutex<Vec<String>>> = Arc::default();
    let kept = raw.clone();
    let native = Router::new().fallback(move |request: Request<Body>| {
        let seen = recorded.clone();
        let kept = kept.clone();
        async move {
            let path = request.uri().path().to_owned();
            let headers = request.headers().clone();
            let body = axum::body::to_bytes(request.into_body(), 1 << 20)
                .await
                .unwrap();
            kept.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into_owned());
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().push((path.clone(), headers, value));
            let answer = if path == "/v1/systemone" {
                r#"{"model":"model","answers":{"q":{"type":"noul","noul":0.6}}}"#
            } else if path == "/v1/embeddings" {
                r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[1.0]}],"model":"model"}"#
            } else {
                "{}"
            };
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(answer))
                .unwrap()
        }
    });
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let capable = IngressScope {
        deployment_id: "capable".into(),
        ..scope(1)
    };
    let plain = IngressScope {
        deployment_id: "plain".into(),
        ..scope(1)
    };
    ingress
        .register(
            capable.clone(),
            native_addr,
            "model".into(),
            [1; 32],
            [2; 32],
        )
        .unwrap();
    ingress
        .bind_handle(
            &capable,
            "launch-capable",
            EngineAccess::builtin().with_request_abort(true),
        )
        .unwrap();
    ingress.open(&capable).unwrap();
    ingress
        .register(plain.clone(), native_addr, "model".into(), [3; 32], [4; 32])
        .unwrap();
    ingress
        .bind_handle(&plain, "launch-plain", EngineAccess::builtin())
        .unwrap();
    ingress.open(&plain).unwrap();
    for (deployment, api, gate) in [
        ("decisions", DeploymentApi::Decisions, 5),
        ("embeddings", DeploymentApi::Embeddings, 7),
    ] {
        let launch = IngressScope {
            deployment_id: deployment.into(),
            ..scope(1)
        };
        ingress
            .register(
                launch.clone(),
                native_addr,
                "model".into(),
                [gate; 32],
                [gate + 1; 32],
            )
            .unwrap();
        ingress
            .bind_handle(
                &launch,
                deployment,
                EngineAccess::builtin()
                    .with_api(api)
                    .with_request_abort(true),
            )
            .unwrap();
        ingress.open(&launch).unwrap();
    }
    let (address, task) = serve(ingress.clone().router()).await;
    const ID: &str = "01JAAAAAAAAAAAAAAAAAAAAAAA";
    let post = |gate: u8, path: &'static str, ids: Vec<&'static str>, body: serde_json::Value| async move {
        let mut request = reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(hex::encode([gate; 32]))
            .header("x-request-id", "caller-1");
        for id in ids {
            request = request.header("x-keystone-request-id", id);
        }
        request.json(&body).send().await.unwrap().status()
    };
    let chat = serde_json::json!({"model":"model","messages":[],"stream":true});
    let decision = serde_json::json!({"model": "model", "state": "hi",
        "questions": {"q": {"type": "noul", "instructions": "Angry?"}}});
    let take = || std::mem::take(&mut *seen.lock().unwrap());
    let no_id_headers = |headers: &axum::http::HeaderMap| {
        !headers.contains_key("x-request-id") && !headers.contains_key("x-keystone-request-id")
    };

    // A capable launch: the ID becomes `rid`, the rest of the body unchanged.
    assert_eq!(
        post(1, "/v1/chat/completions", vec![ID], chat.clone()).await,
        StatusCode::OK
    );
    let forwarded = take();
    assert_eq!(forwarded.len(), 1);
    let (path, headers, body) = &forwarded[0];
    assert_eq!(path, "/v1/chat/completions");
    assert!(no_id_headers(headers), "{headers:?}");
    let mut expected = chat.clone();
    expected["rid"] = serde_json::json!(ID);
    assert_eq!(*body, expected);

    // No header: nothing is set.
    assert_eq!(
        post(1, "/v1/chat/completions", vec![], chat.clone()).await,
        StatusCode::OK
    );
    let (_, headers, body) = take().remove(0);
    assert!(no_id_headers(&headers));
    assert_eq!(body, chat);

    // A launch without the capability: dropped.
    assert_eq!(
        post(3, "/v1/chat/completions", vec![ID], chat.clone()).await,
        StatusCode::OK
    );
    let (_, headers, body) = take().remove(0);
    assert!(no_id_headers(&headers));
    assert_eq!(body, chat);

    // A decision, even on a capable launch: dropped.
    assert_eq!(
        post(5, "/v1/systemone", vec![ID], decision.clone()).await,
        StatusCode::OK
    );
    let (path, headers, body) = take().remove(0);
    assert_eq!(path, "/v1/systemone");
    assert!(no_id_headers(&headers));
    assert_eq!(body, decision);

    // An embeddings request, even on a capable launch: dropped (ADR 0036 §4).
    let embedding = serde_json::json!({"model": "model", "input": ["a", "b"]});
    assert_eq!(
        post(7, "/v1/embeddings", vec![ID], embedding.clone()).await,
        StatusCode::OK
    );
    let (path, headers, body) = take().remove(0);
    assert_eq!(path, "/v1/embeddings");
    assert!(no_id_headers(&headers));
    assert_eq!(body, embedding);

    // A malformed or repeated ID is refused before the engine, on either
    // launch and either path.
    for (gate, path, ids, body) in [
        (1, "/v1/chat/completions", vec!["caller-1"], chat.clone()),
        (
            1,
            "/v1/chat/completions",
            vec!["01jaaaaaaaaaaaaaaaaaaaaaaa"],
            chat.clone(),
        ),
        (
            1,
            "/v1/chat/completions",
            vec!["01JAAAAAAAAAAAAAAAAAAAAAA"],
            chat.clone(),
        ),
        (1, "/v1/chat/completions", vec![ID, ID], chat.clone()),
        (3, "/v1/chat/completions", vec!["not-a-ulid"], chat.clone()),
        (5, "/v1/systemone", vec!["not-a-ulid"], decision.clone()),
        (7, "/v1/embeddings", vec!["not-a-ulid"], embedding.clone()),
    ] {
        assert_eq!(
            post(gate, path, ids.clone(), body).await,
            StatusCode::BAD_REQUEST,
            "{gate} {path} {ids:?}"
        );
    }
    // A caller's own `rid` is still refused on a capable launch, with or
    // without Keystone's ID.
    let mut with_rid = chat.clone();
    with_rid["rid"] = serde_json::json!(ID);
    for ids in [vec![ID], vec![]] {
        assert_eq!(
            post(1, "/v1/chat/completions", ids, with_rid.clone()).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert!(take().is_empty());
    // Issue #220: the router's bytes reach the engine as sent, nested key
    // order included, with `rid` added after them; a duplicated key is
    // refused before the engine is reached.
    raw.lock().unwrap().clear();
    let sent = r#"{"model":"model","stream":true,"messages":[],"response_format":{"type":"json_schema","json_schema":{"name":"t","schema":{"properties":{"zeta":{},"alpha":{}}}}}}"#;
    let send_raw = |text: &'static str| async move {
        reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(hex::encode([1u8; 32]))
            .header("x-keystone-request-id", ID)
            .header("content-type", "application/json")
            .body(text)
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(send_raw(sent).await, StatusCode::OK);
    assert_eq!(
        *raw.lock().unwrap(),
        [format!(r#"{},"rid":"{ID}"}}"#, &sent[..sent.len() - 1])]
    );
    assert_eq!(
        send_raw(r#"{"model":"model","messages":[],"messages":[]}"#).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(raw.lock().unwrap().len(), 1, "nothing more was sent");
    task.abort();
    native_task.abort();
}

/// ADR 0037 §6 fixture: a native engine that records each request's trace
/// headers, and an ingress with two open launches of one deployment:
/// `traced` (gate 1, engine tracing on) and `plain` (gate 3, off).
type TraceSeen = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;
async fn trace_fixture(
    tracing: keystone_trace::Tracing,
) -> (
    std::net::SocketAddr,
    TraceSeen,
    Vec<tokio::task::JoinHandle<()>>,
) {
    let seen: TraceSeen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let native = Router::new().fallback(move |request: Request<Body>| {
        let seen = recorded.clone();
        async move {
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .map(|v| v.to_str().unwrap().to_owned())
            };
            seen.lock()
                .unwrap()
                .push((header("traceparent"), header("tracestate")));
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap()
        }
    });
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::traced(tracing).unwrap();
    let traced = IngressScope {
        deployment_id: "traced".into(),
        ..scope(1)
    };
    let plain = IngressScope {
        deployment_id: "plain".into(),
        ..scope(1)
    };
    for (scope, gate, native, engine_trace) in
        [(&traced, 1u8, 2u8, true), (&plain, 3u8, 4u8, false)]
    {
        ingress
            .register(
                scope.clone(),
                native_addr,
                "model".into(),
                [gate; 32],
                [native; 32],
            )
            .unwrap();
        ingress
            .bind_handle(
                scope,
                &format!("launch-{gate}"),
                EngineAccess::builtin().with_engine_trace(engine_trace),
            )
            .unwrap();
        ingress.open(scope).unwrap();
    }
    let (address, task) = serve(ingress.clone().router()).await;
    (address, seen, vec![task, native_task])
}

/// The router's forward span as its `traceparent` carries it.
const ROUTER_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const ROUTER_SPAN: &str = "b7ad6b7169203331";
fn router_parent() -> String {
    format!("00-{ROUTER_TRACE}-{ROUTER_SPAN}-01")
}

/// Post a chat request through the ingress and read its whole answer.
async fn post_traced(
    address: std::net::SocketAddr,
    gate: u8,
    headers: &[(&str, &str)],
) -> StatusCode {
    let mut request = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(hex::encode([gate; 32]))
        .header("x-keystone-request-id", "01JAAAAAAAAAAAAAAAAAAAAAAA");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .json(&serde_json::json!({"model":"model","messages":[]}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    response.bytes().await.unwrap();
    status
}

/// The ingress spans recorded so far, once `count` have ended (a relayed
/// body's span ends when the server polls its end).
async fn ingress_spans(
    capture: &keystone_trace::testing::Capture,
    count: usize,
) -> Vec<keystone_trace::testing::Recorded> {
    for _ in 0..200 {
        let spans = capture.named("keystone.ingress");
        if spans.len() >= count {
            return spans;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    capture.named("keystone.ingress")
}

fn hex_bytes<const N: usize>(text: &str) -> [u8; N] {
    hex::decode(text).unwrap().try_into().unwrap()
}

// T48, T19 (ADR 0037 §6): a request that fails the ingress's authentication
// creates no span and its trace headers are never read or forwarded.
#[tokio::test]
async fn an_unauthenticated_request_ignores_trace_headers_and_makes_no_span() {
    let (tracing, capture) = keystone_trace::testing::capture(
        1.0,
        keystone_trace::CallerMode::Parent,
        keystone_trace::Service::Host,
    );
    let (address, seen, tasks) = trace_fixture(tracing).await;
    let parent = router_parent();
    let status = post_traced(
        address,
        9,
        &[("traceparent", &parent), ("tracestate", "vendor=1")],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(capture.spans().is_empty(), "{:?}", capture.spans());
    assert!(seen.lock().unwrap().is_empty());
    tasks.iter().for_each(|t| t.abort());
}

// T48 (ADR 0037 §§3, 5, 6): with host tracing on, `keystone.ingress` (server
// kind) is the child of the router's forward span; a launch with engine
// tracing is sent a rebuilt `traceparent` naming the ingress span as parent
// (sampled flag kept) with the router's `tracestate`; a launch without it
// is sent neither header. A malformed context is ignored: a new trace.
#[tokio::test]
async fn the_ingress_span_parents_to_the_router_and_only_a_traced_engine_gets_context() {
    let (tracing, capture) = keystone_trace::testing::capture(
        1.0,
        keystone_trace::CallerMode::Parent,
        keystone_trace::Service::Host,
    );
    let (address, seen, tasks) = trace_fixture(tracing).await;
    let parent = router_parent();
    let context = [("traceparent", parent.as_str()), ("tracestate", "vendor=1")];

    // Engine tracing on: the ingress span is the engine's parent.
    assert_eq!(post_traced(address, 1, &context).await, StatusCode::OK);
    let spans = ingress_spans(&capture, 1).await;
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.kind, keystone_trace::Kind::Server);
    assert_eq!(span.cx.trace_id, hex_bytes::<16>(ROUTER_TRACE));
    assert_eq!(span.parent, Some(hex_bytes::<8>(ROUTER_SPAN)));
    assert_eq!(span.attr("keystone.deployment"), Some("traced"));
    assert_eq!(span.attr("keystone.outcome"), Some("completed"));
    assert_eq!(span.attr("http.route"), Some("/v1/chat/completions"));
    assert_eq!(
        span.attr("keystone.request_id"),
        Some("01JAAAAAAAAAAAAAAAAAAAAAAA")
    );
    let sent = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(
        sent,
        [(
            Some(format!(
                "00-{ROUTER_TRACE}-{}-01",
                hex::encode(span.cx.span_id)
            )),
            Some("vendor=1".to_owned()),
        )]
    );

    // An unsampled router context: still propagated, flag clear.
    let unsampled = format!("00-{ROUTER_TRACE}-{ROUTER_SPAN}-00");
    assert_eq!(
        post_traced(address, 1, &[("traceparent", &unsampled)]).await,
        StatusCode::OK
    );
    let (header, state) = seen.lock().unwrap().remove(0);
    let header = header.unwrap();
    assert!(header.starts_with(&format!("00-{ROUTER_TRACE}-")) && header.ends_with("-00"));
    assert_ne!(header, unsampled, "the ingress span is the parent");
    assert_eq!(state, None);

    // Engine tracing off: the span is recorded, the engine gets nothing.
    capture.clear();
    assert_eq!(post_traced(address, 3, &context).await, StatusCode::OK);
    let spans = ingress_spans(&capture, 1).await;
    assert_eq!(spans[0].parent, Some(hex_bytes::<8>(ROUTER_SPAN)));
    assert_eq!(spans[0].attr("keystone.deployment"), Some("plain"));
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), [(None, None)]);

    // Malformed (uppercase hex): ignored, never refused; a new trace.
    capture.clear();
    let malformed = router_parent().to_uppercase();
    assert_eq!(
        post_traced(
            address,
            1,
            &[("traceparent", &malformed), ("tracestate", "vendor=1")]
        )
        .await,
        StatusCode::OK
    );
    let spans = ingress_spans(&capture, 1).await;
    assert_eq!(spans[0].parent, None);
    assert_ne!(spans[0].cx.trace_id, hex_bytes::<16>(ROUTER_TRACE));
    let (header, state) = seen.lock().unwrap().remove(0);
    assert_eq!(header, Some(spans[0].cx.traceparent()));
    assert_eq!(state, None);
    assert!(capture.disallowed_keys().is_empty());
    tasks.iter().for_each(|t| t.abort());
}

// T48 (ADR 0037 §6): a host without an endpoint records nothing and passes
// the router's context on unchanged, and only to a launch with engine
// tracing.
#[tokio::test]
async fn a_host_without_an_endpoint_passes_the_router_context_on_unchanged() {
    let (address, seen, tasks) = trace_fixture(keystone_trace::Tracing::off()).await;
    let parent = router_parent();
    let context = [("traceparent", parent.as_str()), ("tracestate", "vendor=1")];
    assert_eq!(post_traced(address, 1, &context).await, StatusCode::OK);
    assert_eq!(post_traced(address, 3, &context).await, StatusCode::OK);
    assert_eq!(
        std::mem::take(&mut *seen.lock().unwrap()),
        [
            (Some(parent.clone()), Some("vendor=1".to_owned())),
            (None, None)
        ]
    );
    tasks.iter().for_each(|t| t.abort());
}

fn sized_embedding(bytes: usize) -> String {
    let empty = r#"{"model":"model","input":""}"#;
    format!(
        r#"{{"model":"model","input":"{}"}}"#,
        "a".repeat(bytes - empty.len())
    )
}

// T19 T47: default and configured bounds have the same inclusive boundary;
// absent negotiation keeps the old-server pairing at 8 MiB. Both declared
// and streamed uploads refuse size as 413, never as an engine's answer.
#[tokio::test]
async fn host_body_limits_follow_the_negotiated_bound_and_keep_legacy_default() {
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let captured = seen.clone();
    let native = Router::new().route(
        "/v1/embeddings",
        post(move |request: Request<Body>| {
            let seen = captured.clone();
            async move {
                assert!(!request
                    .headers()
                    .contains_key(keystone_adapters::forward::BODY_BYTES_HEADER));
                let body = axum::body::to_bytes(request.into_body(), 65 << 20)
                    .await
                    .unwrap();
                seen.fetch_add(body.len(), std::sync::atomic::Ordering::SeqCst);
                ([("content-type", "application/json")], "{}")
            }
        }),
    );
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    let first = scope(1);
    ingress
        .register(first.clone(), native_addr, "model".into(), [1; 32], [2; 32])
        .unwrap();
    ingress.open(&first).unwrap();
    let (address, task) = serve(ingress.clone().router()).await;
    let client = reqwest::Client::new();
    for bound in [8 << 20, 64 << 20, 12 << 20] {
        if bound != 8 << 20 {
            ingress.set_body_limit(bound as u64).unwrap();
        }
        for size in [bound - 1, bound, bound + 1] {
            let response = client
                .post(format!("http://{address}/v1/embeddings"))
                .bearer_auth(hex::encode([1; 32]))
                .header("content-type", "application/json")
                .body(sized_embedding(size))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let answer = response.json::<serde_json::Value>().await.unwrap();
            if size <= bound {
                assert_eq!(status, StatusCode::OK, "{answer}");
            } else {
                assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
                assert_eq!(answer["error"]["code"], "request_too_large");
                assert_eq!(answer["error"]["limit_bytes"], bound);
                assert!(answer["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{bound} bytes")));
            }
        }
        let oversized = sized_embedding(bound + 1);
        let stream = futures::stream::iter([Ok::<_, std::io::Error>(oversized)]);
        let response = client
            .post(format!("http://{address}/v1/embeddings"))
            .bearer_auth(hex::encode([1; 32]))
            .header("content-type", "application/json")
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            "request_too_large"
        );
    }
    assert_eq!(
        seen.load(std::sync::atomic::Ordering::SeqCst),
        [8 << 20, 64 << 20, 12 << 20]
            .into_iter()
            .map(|b| 2 * b - 1)
            .sum::<usize>()
    );
    assert!(ingress.set_body_limit(0).is_err());
    assert!(ingress
        .set_body_limit(keystone_config::inference_limits::MAX_BODY_BYTES + 1)
        .is_err());
    task.abort();
    native_task.abort();
}

// T19 T47: concurrent large requests share one byte reservation, across
// deployments as well as within one. A configuration shrink cannot erase
// an existing charge; capacity returns only when the forward ends.
#[tokio::test]
async fn concurrent_large_bodies_share_one_host_budget_and_survive_a_shrink() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let native = {
        let (entered, release) = (entered.clone(), release.clone());
        Router::new().route(
            "/v1/embeddings",
            post(move |request: Request<Body>| {
                let (entered, release) = (entered.clone(), release.clone());
                async move {
                    axum::body::to_bytes(request.into_body(), 16 << 20)
                        .await
                        .unwrap();
                    entered.notify_one();
                    release.notified().await;
                    ([("content-type", "application/json")], "{}")
                }
            }),
        )
    };
    let (native_addr, native_task) = serve(native).await;
    let ingress = Ingress::new().unwrap();
    ingress.set_body_limit(16 << 20).unwrap();
    for (id, gate) in [("first", 1), ("second", 3)] {
        let scope = IngressScope {
            deployment_id: id.into(),
            ..scope(1)
        };
        ingress
            .register(
                scope.clone(),
                native_addr,
                "model".into(),
                [gate; 32],
                [gate + 1; 32],
            )
            .unwrap();
        ingress.open(&scope).unwrap();
    }
    let (address, task) = serve(ingress.clone().router()).await;
    let send = move |gate: u8, size: usize| async move {
        reqwest::Client::new()
            .post(format!("http://{address}/v1/embeddings"))
            .bearer_auth(hex::encode([gate; 32]))
            .header("content-type", "application/json")
            .body(sized_embedding(size))
            .send()
            .await
            .unwrap()
    };
    let first = tokio::spawn(send(1, 10 << 20));
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    assert_eq!(
        send(3, 10 << 20).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    ingress.set_body_limit(8 << 20).unwrap();
    assert_eq!(
        send(3, 7 << 20).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    release.notify_one();
    let first = first.await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    first.bytes().await.unwrap();
    // Polling the response's end releases the ingress's conservative charge.
    let second = tokio::spawn(send(3, 7 << 20));
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    release.notify_one();
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);
    task.abort();
    native_task.abort();
}
