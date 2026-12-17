//! Transitional F1 stream safety; this is not durable F2 request settlement.
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::IntoResponse;
use futures::{FutureExt, StreamExt};
use keystone_adapters::answer::EngineAnswer;
use keystone_adapters::traits::StreamEnded;
use keystone_adapters::{AdapterError, ChatForward};
use keystone_router::{admission::InFlight, stream::stream_response};
use serde_json::{json, Value};
use tokio::sync::Notify;

struct Forward {
    chunks: usize,
    chunk_bytes: usize,
    finish: Result<StreamEnded, AdapterError>,
    finish_gate: Option<Arc<Notify>>,
    /// Return `Cancelled` at the first failed send, as the real forwarder does.
    cancel_on_failure: bool,
}

#[async_trait]
impl ChatForward for Forward {
    async fn forward_chat(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
    ) -> Result<EngineAnswer, AdapterError> {
        if let Some(gate) = &self.finish_gate {
            gate.notified().await;
        }
        Err(AdapterError::Uncertain("private-backend-detail".into()))
    }

    async fn forward_chat_stream_async(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
        sink: &mut dyn keystone_adapters::traits::ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        for index in 0..self.chunks {
            if sink
                .send(format!("{index}:{}", "x".repeat(self.chunk_bytes)))
                .await
                .is_err()
            {
                if self.cancel_on_failure {
                    return Ok(StreamEnded::Cancelled);
                }
                break;
            }
        }
        if let Some(gate) = &self.finish_gate {
            gate.notified().await;
        }
        match self.finish {
            Ok(end) => Ok(end),
            Err(_) => Err(AdapterError::Uncertain("unverified terminal".into())),
        }
    }
}

fn response(forward: Forward, counts: &Arc<InFlight>) -> axum::response::Response {
    stream_response(
        Arc::new(forward),
        json!({"model":"m"}).into(),
        counts.guard_arc("d"),
        None,
    )
    .into_response()
}

#[tokio::test]
async fn unverified_backend_end_never_sends_done_or_releases_accounting() {
    for finish in [
        Ok(StreamEnded::BackendClosed),
        Err(AdapterError::Uncertain("lost".into())),
    ] {
        let counts = Arc::new(InFlight::default());
        let response = response(
            Forward {
                chunks: 1,
                chunk_bytes: 4,
                finish,
                finish_gate: None,
                cancel_on_failure: false,
            },
            &counts,
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("[DONE]"));
        assert_eq!(
            counts.current("d"),
            1,
            "transport end is not completion proof"
        );
    }
}

#[tokio::test]
async fn slow_consumer_receives_all_chunks_before_success() {
    let counts = Arc::new(InFlight::default());
    let gate = Arc::new(Notify::new());
    let response = response(
        Forward {
            chunks: 20,
            chunk_bytes: 4,
            finish: Ok(StreamEnded::Completed),
            finish_gate: Some(gate.clone()),
            cancel_on_failure: false,
        },
        &counts,
    );
    let mut body = response.into_body().into_data_stream();
    let mut text = String::new();
    // A burst larger than the bounded queue must wait, not drop chunks.
    for _ in 0..16 {
        text.push_str(&String::from_utf8_lossy(
            &body.next().await.unwrap().unwrap(),
        ));
    }
    gate.notify_one();
    while let Some(bytes) = body.next().await {
        text.push_str(&String::from_utf8_lossy(&bytes.unwrap()));
    }
    // The request's metrics comment (none measured: no chunk is JSON) comes
    // after every chunk and before the terminal.
    let expected = (0..20)
        .map(|index| format!("data: {index}:xxxx\n\n"))
        .collect::<String>()
        + ": x-keystone-metrics {}\n\ndata: [DONE]\n\n";
    assert_eq!(text, expected);
    assert_eq!(
        counts.current("d"),
        0,
        "verified backend completion is independent of delivery"
    );
}

#[tokio::test]
async fn oversized_chunk_fails_delivery_without_fake_terminal() {
    let counts = Arc::new(InFlight::default());
    let response = response(
        Forward {
            chunks: 1,
            chunk_bytes: 65536,
            finish: Ok(StreamEnded::Completed),
            finish_gate: None,
            cancel_on_failure: false,
        },
        &counts,
    );
    let bytes = axum::body::to_bytes(response.into_body(), 131072)
        .await
        .unwrap();
    assert!(bytes.is_empty());
    assert_eq!(counts.current("d"), 0);
}

#[tokio::test]
async fn successful_bounded_delivery_is_ordered_and_releases_once() {
    let counts = Arc::new(InFlight::default());
    let response = response(
        Forward {
            chunks: 3,
            chunk_bytes: 1,
            finish: Ok(StreamEnded::Completed),
            finish_gate: None,
            cancel_on_failure: false,
        },
        &counts,
    );
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(
        text,
        "data: 0:x\n\ndata: 1:x\n\ndata: 2:x\n\n: x-keystone-metrics {}\n\ndata: [DONE]\n\n"
    );
    assert_eq!(counts.current("d"), 0);
}

async fn ready_deps(pending: bool) -> (keystone_router::RouterDeps, String) {
    let store = Arc::new(std::sync::Mutex::new(
        keystone_store::Store::open_in_memory().unwrap(),
    ));
    let fake = Arc::new(keystone_testkit::FakeEngine::new());
    let controller = Arc::new(keystone_controller::Controller::new(
        store.clone(),
        fake,
        Arc::new(keystone_testkit::FakeLauncher::new()),
    ));
    let id = controller
        .submit_deploy(keystone_controller::DeployRequest {
            name: "m".into(),
            kind: "fake".into(),
            manifest: b"name: m\nkind: fake\n".to_vec(),
            route_model_id: Some("m".into()),
        })
        .await
        .unwrap();
    let op = controller
        .request_transition(&id, keystone_domain::LifecycleAction::Start)
        .await
        .unwrap();
    controller.wait_terminal(&op).await.unwrap();
    let forward: Arc<dyn ChatForward> = Arc::new(Forward {
        chunks: 0,
        chunk_bytes: 0,
        finish: Ok(StreamEnded::Completed),
        finish_gate: pending.then(|| Arc::new(Notify::new())),
        cancel_on_failure: false,
    });
    (
        keystone_router::RouterDeps {
            controller,
            forwards: Arc::new(keystone_router::forwarders::StaticForwarders(
                std::collections::HashMap::from([("fake".into(), forward)]),
            )),
            limits: keystone_router::QueueLimits {
                max_requests_per_deployment: 8,
                max_buffered_bytes_total: 65536,
            },
            inference_keys: None,
            inflight: Arc::new(InFlight::default()),
            activation_join: Arc::new(keystone_router::WakeJoin::new()),
            tracing: keystone_trace::Tracing::off(),
        },
        id.to_string(),
    )
}

#[tokio::test]
async fn nonstream_failure_retains_accounting_and_redacts_backend_details() {
    let (deps, id) = ready_deps(false).await;
    let error = keystone_router::chat::dispatch(&deps, "m", &json!({"model":"m"}))
        .await
        .unwrap_err();
    assert_eq!(deps.inflight.current(&id), 1);
    assert!(!error.1 .0.to_string().contains("private-backend-detail"));
}

#[tokio::test]
async fn dropping_nonstream_forward_keeps_uncertain_accounting() {
    let (deps, id) = ready_deps(true).await;
    assert!(
        keystone_router::chat::dispatch(&deps, "m", &json!({"model":"m"}))
            .now_or_never()
            .is_none()
    );
    assert_eq!(deps.inflight.current(&id), 1);
}

#[tokio::test]
async fn full_final_queue_waits_for_delivery_of_done() {
    let counts = Arc::new(InFlight::default());
    let response = response(
        Forward {
            chunks: 16,
            chunk_bytes: 1,
            finish: Ok(StreamEnded::Completed),
            finish_gate: None,
            cancel_on_failure: false,
        },
        &counts,
    );
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("data:"))
            .count(),
        17
    );
    assert!(text.ends_with("data: [DONE]\n\n"));
    assert_eq!(counts.current("d"), 0);
}

/// A backend that has not produced its first token, and never will; its
/// forward marks `dropped` when the router drops it, which closes the engine
/// connection.
struct BeforeFirstToken {
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

struct MarkDropped(Arc<std::sync::atomic::AtomicBool>);

impl Drop for MarkDropped {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl ChatForward for BeforeFirstToken {
    async fn forward_chat(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
    ) -> Result<EngineAnswer, AdapterError> {
        std::future::pending().await
    }

    async fn forward_chat_stream_async(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
        _: &mut dyn keystone_adapters::traits::ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        let _mark = MarkDropped(self.dropped.clone());
        std::future::pending().await
    }
}

// T17 T38 (SPEC §10, found live 2026-10-22): a client that hangs up before
// the backend's first token cancels the forward at once, with no chunk to
// fail delivery; without a durable ledger the slot stays charged, as for any
// hang-up.
#[tokio::test]
async fn a_hang_up_before_the_first_token_drops_the_forward() {
    let counts = Arc::new(InFlight::default());
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response = stream_response(
        Arc::new(BeforeFirstToken {
            dropped: dropped.clone(),
        }),
        json!({"model":"m"}).into(),
        counts.guard_arc("d"),
        None,
    )
    .into_response();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
    drop(response);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the forward outlived its client");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(counts.current("d"), 1);
}

#[tokio::test]
async fn stalled_delivery_times_out_without_done_but_settles_verified_backend() {
    let counts = Arc::new(InFlight::default());
    let response = response(
        Forward {
            chunks: 20,
            chunk_bytes: 1,
            finish: Ok(StreamEnded::Completed),
            finish_gate: None,
            cancel_on_failure: false,
        },
        &counts,
    );
    // Do not poll the body until the bounded sink's wait expires.
    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while counts.current("d") != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("data:"))
            .count(),
        16
    );
    assert!(!text.contains("[DONE]"));
}

struct PanicForward;
#[async_trait]
impl ChatForward for PanicForward {
    async fn forward_chat(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
    ) -> Result<EngineAnswer, AdapterError> {
        unreachable!()
    }
    async fn forward_chat_stream_async(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
        _: &mut dyn keystone_adapters::traits::ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        panic!("backend task lost");
    }
}

#[tokio::test]
async fn backend_panic_keeps_abandoned_accounting() {
    let counts = Arc::new(InFlight::default());
    let response = stream_response(
        Arc::new(PanicForward),
        json!({"model":"m"}).into(),
        counts.guard_arc("d"),
        None,
    )
    .into_response();
    assert!(axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(counts.current("d"), 1);
}

/// Sends `chunks` events spaced by `gap`, optionally only reporting progress
/// (a stream draining after its client left), then stalls for `stall` before
/// its terminator.
struct Paced {
    chunks: usize,
    gap: std::time::Duration,
    stall: std::time::Duration,
    deliver: bool,
}

#[async_trait]
impl ChatForward for Paced {
    async fn forward_chat(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
    ) -> Result<EngineAnswer, AdapterError> {
        unreachable!()
    }
    async fn forward_chat_stream_async(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
        sink: &mut dyn keystone_adapters::traits::ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        for index in 0..self.chunks {
            tokio::time::sleep(self.gap).await;
            if self.deliver {
                let _ = sink.send(format!("{index}")).await;
            } else {
                sink.progressed();
            }
        }
        tokio::time::sleep(self.stall).await;
        Ok(StreamEnded::Completed)
    }
}

fn paced(
    forward: Paced,
    counts: &Arc<InFlight>,
    first_ms: u64,
    idle_ms: u64,
) -> axum::response::Response {
    let bounds = keystone_router::stream::StreamBounds {
        first_event_by: tokio::time::Instant::now() + std::time::Duration::from_millis(first_ms),
        idle: std::time::Duration::from_millis(idle_ms),
    };
    keystone_router::stream::stream_planned_timed(
        keystone_router::balance::Attempt::direct(Arc::new(forward), None),
        None,
        json!({"model":"m"}).into(),
        counts.guard_arc("d"),
        keystone_router::timing::RequestTiming::untracked(),
        bounds,
    )
    .into_response()
}

/// SPEC §10: found live 2026-09-23 (matrix M30, vLLM), a fixed 300 s cap cut a
/// stream that was still producing and left its lease uncertain. A stream that
/// keeps producing runs past its first-event deadline and completes.
// T17 T19
#[tokio::test]
async fn progressing_stream_is_never_cut_at_a_fixed_wall_time() {
    let counts = Arc::new(InFlight::default());
    let response = paced(
        Paced {
            chunks: 12,
            gap: std::time::Duration::from_millis(100),
            stall: std::time::Duration::ZERO,
            deliver: true,
        },
        &counts,
        // The first event is due well inside the 1.2 s the stream runs, and
        // the idle bound leaves a slow runner room between 100 ms chunks.
        500,
        1_000,
    );
    let started = std::time::Instant::now();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert!(started.elapsed() > std::time::Duration::from_millis(1000));
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("data: 11\n\n"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert_eq!(counts.current("d"), 0, "completion closes the accounting");
}

/// SPEC §10: a stream whose backend stops producing is cut after the idle
/// bound, without a fake terminator; acceptance is unknown, so the charge
/// stays conservative.
// T17 T19
#[tokio::test]
async fn stalled_stream_is_cut_after_the_idle_bound_and_stays_charged() {
    let counts = Arc::new(InFlight::default());
    let response = paced(
        Paced {
            chunks: 1,
            gap: std::time::Duration::ZERO,
            stall: std::time::Duration::from_secs(30),
            deliver: true,
        },
        &counts,
        5_000,
        300,
    );
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(response.into_body(), 4096),
    )
    .await
    .expect("the idle bound ends the stream")
    .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("data: 0\n\n"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert_eq!(counts.current("d"), 1);
}

/// Sends a reply's opening `role` chunk, stays silent for `prefill`, then
/// answers, reporting progress as the real forwarder does.
struct Prefilling {
    prefill: std::time::Duration,
}

#[async_trait]
impl ChatForward for Prefilling {
    async fn forward_chat(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
    ) -> Result<EngineAnswer, AdapterError> {
        unreachable!()
    }
    async fn forward_chat_stream_async(
        &self,
        _: &keystone_adapters::request::InferenceRequest,
        sink: &mut dyn keystone_adapters::traits::ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        let chunk = |delta: Value| {
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}).to_string()
        };
        // `opens_reply_only`: the forwarder reports no progress for it.
        let _ = sink.send(chunk(json!({"role":"assistant"}))).await;
        tokio::time::sleep(self.prefill).await;
        sink.progressed();
        let _ = sink.send(chunk(json!({"content":"hi"}))).await;
        sink.progressed();
        Ok(StreamEnded::Completed)
    }
}

/// SPEC §10 (found live 2026-10-02, TensorFold): an engine that sends the
/// reply's opening `role` chunk before it prefills is still bounded by the
/// request deadline until its first output, not by the idle bound, so a long
/// prompt is not cut while it prefills.
// T17 T19
#[tokio::test]
async fn a_prefill_after_the_opening_chunk_is_bounded_by_the_deadline_not_the_idle_bound() {
    let counts = Arc::new(InFlight::default());
    let bounds = keystone_router::stream::StreamBounds {
        first_event_by: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        idle: std::time::Duration::from_millis(300),
    };
    let response = keystone_router::stream::stream_planned_timed(
        keystone_router::balance::Attempt::direct(
            Arc::new(Prefilling {
                prefill: std::time::Duration::from_millis(900),
            }),
            None,
        ),
        None,
        json!({"model":"m"}).into(),
        counts.guard_arc("d"),
        keystone_router::timing::RequestTiming::untracked(),
        bounds,
    )
    .into_response();
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(response.into_body(), 4096),
    )
    .await
    .expect("the stream ends")
    .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("\"role\":\"assistant\""), "{text}");
    assert!(text.contains("\"content\":\"hi\""), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert_eq!(counts.current("d"), 0, "completion closes the accounting");
}

/// SPEC §10: a backend that never produces a first event is cut at the
/// request deadline, again without releasing the charge.
// T17 T19
#[tokio::test]
async fn silent_stream_is_cut_at_the_request_deadline() {
    let counts = Arc::new(InFlight::default());
    let response = paced(
        Paced {
            chunks: 0,
            gap: std::time::Duration::ZERO,
            stall: std::time::Duration::from_secs(30),
            deliver: true,
        },
        &counts,
        300,
        60_000,
    );
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(response.into_body(), 4096),
    )
    .await
    .expect("the request deadline ends the stream")
    .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("\"deadline_exceeded\""));
    assert!(String::from_utf8_lossy(&bytes).contains("\"retryable\":false"));
    assert!(!String::from_utf8_lossy(&bytes).contains("[DONE]"));
    assert_eq!(counts.current("d"), 1);
}

/// SPEC §10 (amended 2026-10-01): a hung-up stream is cancelled upstream.
/// Without a durable ledger the in-memory slot is its only record, so it
/// stays charged, as for an uncertain end.
// T17 T38
#[tokio::test]
async fn a_hung_up_stream_without_a_ledger_keeps_its_slot() {
    let counts = Arc::new(InFlight::default());
    let response = response(
        Forward {
            chunks: 100,
            chunk_bytes: 1,
            finish: Ok(StreamEnded::Completed),
            finish_gate: None,
            cancel_on_failure: true,
        },
        &counts,
    );
    let mut body = response.into_body().into_data_stream();
    assert!(body.next().await.unwrap().is_ok());
    drop(body);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(counts.current("d"), 1);
}

// T17 T38, SPEC §10 (amended): the lease of a stream whose client hung up
// is cancelling, never completed. A stream the router cut for missing its
// bounds is cancelled the same way (found live 2026-10-02): dropping the
// forward closed the engine connection, so it is cancelling too. So is one
// the engine answered with an error before it started (amended 2026-10-17);
// a body that proves nothing stays uncertain. Amended 2026-10-21: the
// cancellation carries whether the engine produced output first, and an
// engine's complete error answer counts as its answer.
#[test]
fn a_hung_up_stream_closes_its_lease_as_cancelling() {
    use keystone_controller::LeaseEnd;
    use keystone_router::stream::stream_lease_end;
    for answered in [true, false] {
        assert_eq!(
            stream_lease_end(&Ok(Ok(StreamEnded::Cancelled)), answered),
            LeaseEnd::Cancelling { answered }
        );
        assert_eq!(
            stream_lease_end(&Err(()), answered),
            LeaseEnd::Cancelling { answered }
        );
        assert_eq!(
            stream_lease_end(&Ok(Ok(StreamEnded::Completed)), answered),
            LeaseEnd::Completed
        );
        assert_eq!(
            stream_lease_end(
                &Ok(Err(AdapterError::EngineError {
                    status: 500,
                    message: "input (8195 tokens) is too large to process".into(),
                })),
                answered
            ),
            LeaseEnd::Cancelling { answered: true }
        );
        assert_eq!(
            stream_lease_end(
                &Ok(Err(AdapterError::Uncertain("cut short".into()))),
                answered
            ),
            LeaseEnd::Uncertain
        );
    }
}
