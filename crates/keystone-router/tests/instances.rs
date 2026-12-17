//! ADR 0013 §10 (unit I3, owner decision D9): the router balances one
//! deployment's requests across its READY instances on two fake hosts, and
//! fails over only before an engine accepted a request.
//!
//! The authority and the engines are in-process doubles: each instance is a
//! fake engine behind its own forwarder, each on its own "host". CPU and fake
//! engines only; passing here never qualifies a native engine (SPEC §18).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use keystone_adapters::traits::{
    AdapterError, ChatForward, ChatSink, EmbeddingAnswered, EmbeddingSink, StreamEnded,
};
use keystone_config::effective::DeploymentApi;
use keystone_controller::load_table::{EngineGauges, LoadView};
use keystone_controller::{LeaseEnd, LeaseRefused, LifecycleFault, RequestLease, ServingInstance};
use keystone_router::forwarders::{ForwarderError, ForwarderSource, Lane};
use keystone_router::{QueueLimits, RouterDeps};
use serde_json::{json, Value};
use tower::ServiceExt;

const DEPLOYMENT: &str = "01J0000000000000000000000D";
const ROUTE: &str = "toy";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Answer after the engine's delay.
    Serve,
    /// Refuse before anything is sent (a refused connection).
    Refuse,
    /// Accept, then lose the host mid-request.
    Lose,
}

/// One fake engine: counts what it served and how many it ran at once.
struct Engine {
    host: String,
    delay: Duration,
    mode: Mutex<Mode>,
    served: AtomicUsize,
    accepted: AtomicUsize,
    active: AtomicUsize,
}

impl Engine {
    fn new(host: &str, delay_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            host: host.into(),
            delay: Duration::from_millis(delay_ms),
            mode: Mutex::new(Mode::Serve),
            served: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
        })
    }
    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
    async fn run(&self) -> Result<String, AdapterError> {
        let mode = *self.mode.lock().unwrap();
        if mode == Mode::Refuse {
            return Err(AdapterError::NotAccepted(
                "the connection to the serving host was refused".into(),
            ));
        }
        self.accepted.fetch_add(1, Ordering::SeqCst);
        self.active.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if mode == Mode::Lose {
            return Err(AdapterError::Uncertain(
                "the host session ended mid-request".into(),
            ));
        }
        self.served.fetch_add(1, Ordering::SeqCst);
        Ok(format!("answer from {}", self.host))
    }
}

#[async_trait::async_trait]
impl ChatForward for Engine {
    async fn forward_chat(
        &self,
        _body: &keystone_adapters::request::InferenceRequest,
    ) -> Result<keystone_adapters::answer::EngineAnswer, AdapterError> {
        let content = self.run().await?;
        Ok(json!({"object": "chat.completion", "choices": [{"index": 0,
            "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]})
        .into())
    }
    async fn forward_chat_stream_async(
        &self,
        _body: &keystone_adapters::request::InferenceRequest,
        sink: &mut dyn ChatSink,
    ) -> Result<StreamEnded, AdapterError> {
        let content = self.run().await?;
        let _ = sink
            .send(json!({"choices": [{"index": 0, "delta": {"content": content}}]}).to_string())
            .await;
        Ok(StreamEnded::Completed)
    }
    /// ADR 0036 §4: a valid answer streamed to the sink, without the closing
    /// brace the router writes after `keystone.metrics`.
    async fn forward_embedding(
        &self,
        _body: &keystone_adapters::request::InferenceRequest,
        sink: &mut dyn EmbeddingSink,
    ) -> Result<EmbeddingAnswered, AdapterError> {
        let content = self.run().await?;
        sink.progressed();
        let client_gone = sink
            .send(
                format!(
                    r#"{{"object":"list","data":[{{"object":"embedding","index":0,"embedding":[0.5,-0.25]}}],"model":"{ROUTE}","usage":{{"prompt_tokens":2,"total_tokens":2}},"served_by":"{content}""#
                )
                .into_bytes(),
            )
            .await
            .is_err();
        Ok(EmbeddingAnswered {
            inputs: 1,
            prompt_tokens: Some(2),
            client_gone,
        })
    }
}

/// The lifecycle authority's view of two instances, one per host.
struct Authority {
    /// The API the deployment serves (chat unless a test says otherwise).
    api: Mutex<DeploymentApi>,
    instances: Mutex<Vec<ServingInstance>>,
    /// Every lease granted: (lease id, generation, how it ended).
    leases: Mutex<Vec<(String, i64, Option<LeaseEnd>)>>,
    /// Generations whose lease grant is refused as closed.
    closed: Mutex<HashSet<i64>>,
    /// Generations that no longer hold a runtime when the forwarder is resolved.
    moved: Mutex<HashSet<i64>>,
    body_limit: AtomicUsize,
    host_body_limits: Mutex<HashMap<String, u64>>,
    ready: std::sync::atomic::AtomicBool,
    activations: AtomicUsize,
}

impl Authority {
    fn new() -> Arc<Self> {
        let instance = |index: u32, generation: i64, host: &str| ServingInstance {
            instance_index: index,
            generation,
            host_id: Some(host.into()),
            remote_host: Some(host.into()),
            launch_command_id: Some(format!("launch-{generation}")),
            dispatch_open: true,
            host_live: true,
            host_unresponsive: false,
            engine_exited: false,
            load: None,
            group: false,
            local_tensor_parallel: 1,
        };
        Arc::new(Self {
            api: Mutex::new(DeploymentApi::Chat),
            instances: Mutex::new(vec![instance(0, 5, "host-a"), instance(1, 6, "host-b")]),
            leases: Mutex::new(Vec::new()),
            closed: Mutex::new(HashSet::new()),
            moved: Mutex::new(HashSet::new()),
            body_limit: AtomicUsize::new(0),
            host_body_limits: Mutex::new(HashMap::new()),
            ready: std::sync::atomic::AtomicBool::new(true),
            activations: AtomicUsize::new(0),
        })
    }

    fn with<R>(&self, generation: i64, change: impl FnOnce(&mut ServingInstance) -> R) -> R {
        let mut instances = self.instances.lock().unwrap();
        change(
            instances
                .iter_mut()
                .find(|i| i.generation == generation)
                .unwrap(),
        )
    }

    /// A fresh W8 sample for one instance, as the server's load table serves it.
    fn report(&self, generation: i64, running: u32, fresh: bool) {
        self.with(generation, |i| {
            i.load = Some(LoadView {
                deployment_id: DEPLOYMENT.into(),
                generation,
                host_id: i.remote_host.clone().unwrap(),
                owned_handle: i.launch_command_id.clone().unwrap(),
                sampled_at_ms: 0,
                age_ms: if fresh { 500 } else { 4_000 },
                fresh,
                ingress_in_flight: 0,
                engine: Some(EngineGauges {
                    running,
                    waiting: 0,
                    kv_usage_ppm: 0,
                }),
                max_running: None,
            })
        });
    }

    fn ends(&self, generation: i64) -> Vec<Option<LeaseEnd>> {
        self.leases
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, g, _)| *g == generation)
            .map(|(_, _, end)| *end)
            .collect()
    }

    fn row(&self) -> keystone_store::deployments::DeploymentRow {
        keystone_store::deployments::DeploymentRow {
            id: DEPLOYMENT.into(),
            name: "toy".into(),
            kind: "vllm".into(),
            route_model_id: Some(ROUTE.into()),
            desired_state: keystone_domain::LifecycleState::Ready,
            observed_state: if self.ready.load(Ordering::SeqCst) {
                keystone_domain::LifecycleState::Ready
            } else {
                keystone_domain::LifecycleState::Parked
            },
            schema_version: 1,
            current_generation: 6,
        }
    }
}

fn refuse(what: &str) -> LifecycleFault {
    LifecycleFault::Blocked(format!("the test authority cannot {what}"))
}

#[async_trait::async_trait]
impl keystone_controller::LifecyclePort for Authority {
    fn inference_body_limit(&self) -> Result<Option<usize>, LifecycleFault> {
        let limit = self.body_limit.load(Ordering::SeqCst);
        Ok((limit != 0).then_some(limit))
    }
    fn host_inference_body_limit(&self, host: &str) -> u64 {
        self.host_body_limits
            .lock()
            .unwrap()
            .get(host)
            .copied()
            .unwrap_or(keystone_config::inference_limits::LEGACY_BODY_BYTES)
    }
    fn deployment_inference_body_limit(
        &self,
        _deployment: &str,
    ) -> Result<Option<u64>, LifecycleFault> {
        Ok(self
            .instances
            .lock()
            .unwrap()
            .iter()
            .filter_map(|instance| instance.remote_host.as_deref())
            .map(|host| self.host_inference_body_limit(host))
            .max())
    }
    async fn activate_for_request(&self, _deployment: &str) -> Result<(), LifecycleFault> {
        self.activations.fetch_add(1, Ordering::SeqCst);
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn deployment_inputs(
        &self,
        _: &str,
    ) -> Result<Vec<keystone_config::extractions::InputKind>, LifecycleFault> {
        Ok(Vec::new())
    }
    fn deployment_field_types(
        &self,
        _: &str,
    ) -> Result<Vec<keystone_config::extractions::FieldType>, LifecycleFault> {
        Ok(Vec::new())
    }
    fn find_deployment_by_route(
        &self,
        route: &str,
    ) -> Result<Option<keystone_store::deployments::DeploymentRow>, LifecycleFault> {
        Ok((route == ROUTE).then(|| self.row()))
    }
    fn list_enabled_routes(
        &self,
    ) -> Result<Vec<keystone_store::deployments::PublicRoute>, LifecycleFault> {
        Ok(vec![keystone_store::deployments::PublicRoute {
            id: ROUTE.into(),
            api: *self.api.lock().unwrap(),
            field_types: Vec::new(),
            inputs: Vec::new(),
            video_inputs: Vec::new(),
        }])
    }
    fn deployment_api(&self, _deployment: &str) -> Result<DeploymentApi, LifecycleFault> {
        Ok(*self.api.lock().unwrap())
    }
    fn get_deployment(
        &self,
        id: &str,
    ) -> Result<Option<keystone_store::deployments::DeploymentRow>, LifecycleFault> {
        Ok((id == DEPLOYMENT).then(|| self.row()))
    }
    fn latest_operation(
        &self,
        _deployment_id: &str,
    ) -> Result<Option<keystone_store::deployments::OperationRow>, LifecycleFault> {
        Ok(None)
    }
    fn ready_deployments_excluding(&self, _d: &str) -> Result<Vec<String>, LifecycleFault> {
        Ok(Vec::new())
    }
    fn runtime_endpoint(
        &self,
        _deployment: &str,
    ) -> Result<Option<keystone_controller::RuntimeEndpoint>, LifecycleFault> {
        panic!("an authority with an instance view is never asked for the whole deployment")
    }
    async fn open_request_lease(
        &self,
        _deployment: &str,
        _max: usize,
    ) -> Result<Option<RequestLease>, LeaseRefused> {
        panic!("an authority with an instance view grants instance leases only")
    }
    async fn close_request_lease(
        &self,
        lease: RequestLease,
        end: LeaseEnd,
    ) -> Result<(), LeaseRefused> {
        let mut leases = self.leases.lock().unwrap();
        let entry = leases
            .iter_mut()
            .find(|(id, _, _)| id == lease.id())
            .expect("a lease this authority granted");
        assert!(entry.2.is_none(), "a lease is closed once");
        entry.2 = Some(end);
        Ok(())
    }
    fn serving_instances(
        &self,
        deployment: &str,
    ) -> Result<Option<Vec<ServingInstance>>, LifecycleFault> {
        assert_eq!(deployment, DEPLOYMENT);
        Ok(Some(self.instances.lock().unwrap().clone()))
    }
    async fn open_instance_lease(
        &self,
        deployment: &str,
        generation: i64,
        _max: usize,
    ) -> Result<Option<RequestLease>, LeaseRefused> {
        assert_eq!(deployment, DEPLOYMENT);
        if self.closed.lock().unwrap().contains(&generation) {
            return Err(LeaseRefused::Closed);
        }
        let mut leases = self.leases.lock().unwrap();
        let id = format!("lease-{}", leases.len());
        leases.push((id.clone(), generation, None));
        Ok(Some(RequestLease::unrecorded(&id)))
    }
    fn clear_suspension(&self, _d: &str) -> Result<(), LifecycleFault> {
        Err(refuse("clear a suspension"))
    }
    fn journal(
        &self,
        _h: Option<&str>,
        _o: Option<&str>,
        _s: Option<&str>,
        _e: &str,
    ) -> Result<(), LifecycleFault> {
        Err(refuse("journal"))
    }
    async fn observe_adapter(
        &self,
        _d: &str,
    ) -> Result<keystone_adapters::traits::WorkObservation, LifecycleFault> {
        Err(refuse("observe engine work"))
    }
    async fn idle_stop(
        &self,
        _d: &str,
    ) -> Result<keystone_controller::OperationHandle, LifecycleFault> {
        Err(refuse("stop"))
    }
    async fn wait_terminal(
        &self,
        _h: &keystone_controller::OperationHandle,
    ) -> Result<keystone_domain::LifecycleState, LifecycleFault> {
        Err(refuse("wait"))
    }
    async fn auto_activate(
        &self,
        _d: &str,
    ) -> Result<keystone_controller::OperationHandle, LifecycleFault> {
        Err(refuse("activate"))
    }
    async fn request_transition(
        &self,
        _d: &str,
        _a: keystone_domain::LifecycleAction,
    ) -> Result<keystone_controller::OperationHandle, LifecycleFault> {
        Err(refuse("transition"))
    }
}

/// Forwarders per instance generation, as `LiveForwarders::forwarder_for`
/// resolves them from the authority.
struct Engines {
    authority: Arc<Authority>,
    by_generation: HashMap<i64, Arc<Engine>>,
    /// Every generation a forwarder was resolved for, in order.
    resolved: Mutex<Vec<i64>>,
    /// Generations served by a real HTTP forwarder instead of a fake engine.
    real: Mutex<HashMap<i64, Arc<dyn ChatForward>>>,
}

impl ForwarderSource for Engines {
    fn forwarder(&self, _deployment: &str) -> Result<Arc<dyn ChatForward>, ForwarderError> {
        panic!("an instance-routed request resolves its forwarder by generation")
    }
    fn forwarder_for(
        &self,
        deployment: &str,
        generation: i64,
        _ingress: bool,
    ) -> Result<Lane, ForwarderError> {
        self.resolved.lock().unwrap().push(generation);
        if self.authority.moved.lock().unwrap().contains(&generation) {
            return Err(ForwarderError::NoRuntime(deployment.into()));
        }
        let real = self.real.lock().unwrap().get(&generation).cloned();
        let fake = || self.by_generation[&generation].clone() as Arc<dyn ChatForward>;
        Ok(Lane {
            forward: real.unwrap_or_else(fake),
            request_abort: false,
            engine_trace: false,
            trace_context: false,
        })
    }
}

struct Fixture {
    deps: RouterDeps,
    authority: Arc<Authority>,
    engines: Arc<Engines>,
    a: Arc<Engine>,
    b: Arc<Engine>,
}

fn fixture(delay_ms: u64) -> Fixture {
    let authority = Authority::new();
    let (a, b) = (
        Engine::new("host-a", delay_ms),
        Engine::new("host-b", delay_ms),
    );
    let engines = Arc::new(Engines {
        authority: authority.clone(),
        by_generation: HashMap::from([(5, a.clone()), (6, b.clone())]),
        resolved: Mutex::new(Vec::new()),
        real: Mutex::new(HashMap::new()),
    });
    let deps = RouterDeps {
        controller: authority.clone(),
        forwards: engines.clone(),
        limits: QueueLimits {
            max_requests_per_deployment: 256,
            max_buffered_bytes_total: 64 * 1024,
        },
        inference_keys: None,
        inflight: Arc::new(keystone_router::admission::InFlight::default()),
        activation_join: Arc::new(keystone_router::WakeJoin::new()),
        tracing: keystone_trace::Tracing::off(),
    };
    Fixture {
        deps,
        authority,
        engines,
        a,
        b,
    }
}

async fn chat(f: &Fixture) -> Result<Value, (StatusCode, Value)> {
    keystone_router::chat::dispatch(&f.deps, ROUTE, &json!({"model": ROUTE, "messages": []}))
        .await
        .map_err(|(status, body)| (status, body.0))
}

async fn concurrently(f: &Fixture, n: usize) -> Vec<Result<Value, (StatusCode, Value)>> {
    futures::future::join_all((0..n).map(|_| chat(f))).await
}

// T17 (D9): concurrent load across two instances on two hosts is balanced by
// the router's own in-flight counts; every request is answered once, and each
// lease names the instance that served it.
#[tokio::test]
async fn concurrent_requests_balance_across_two_instances() {
    let f = fixture(60);
    let results = concurrently(&f, 40).await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    let (a, b) = (f.a.served(), f.b.served());
    assert_eq!(a + b, 40);
    assert!((18..=22).contains(&a), "a {a}, b {b}");
    // Every lease was charged to the instance whose engine served it.
    assert_eq!(f.authority.ends(5).len(), a);
    assert_eq!(f.authority.ends(6).len(), b);
    assert!(f
        .authority
        .leases
        .lock()
        .unwrap()
        .iter()
        .all(|(_, _, end)| *end == Some(LeaseEnd::Completed)));
    let resolved = f.engines.resolved.lock().unwrap().clone();
    assert_eq!(resolved.len(), 40, "one forwarder per lease, none extra");
    // Router counts return to zero; per-deployment accounting too.
    assert_eq!(f.deps.inflight.instance_in_flight(DEPLOYMENT, 5), 0);
    assert_eq!(f.deps.inflight.instance_in_flight(DEPLOYMENT, 6), 0);
    assert_eq!(f.deps.inflight.current(DEPLOYMENT), 0);
}

// T17 (long-prompt skew, D9): an instance whose engine reports a queue built
// by long prompts receives new work only once the other catches up.
#[tokio::test]
async fn reported_engine_load_shifts_new_requests_to_the_lighter_instance() {
    let f = fixture(60);
    f.authority.report(5, 8, true);
    // One at a time: the lighter instance takes all of them.
    for _ in 0..4 {
        chat(&f).await.unwrap();
    }
    assert_eq!((f.a.served(), f.b.served()), (0, 4));
    // A burst: host b takes work until its own in-flight matches the queue
    // host a reports; only then do ties share.
    let results = concurrently(&f, 12).await;
    assert!(results.iter().all(Result::is_ok));
    let (a, b) = (f.a.served(), f.b.served() - 4);
    assert_eq!(a + b, 12);
    assert!(b >= 9 && a <= 3, "a {a}, b {b}");
}

// T18 T29 (ADR 0013 §10): a stale sample is unknown load, never evidence of
// either capacity or pressure; the choice falls back to router in-flight.
#[tokio::test]
async fn a_stale_sample_falls_back_to_router_in_flight() {
    let f = fixture(60);
    f.authority.report(5, 50, false);
    let results = concurrently(&f, 20).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!((f.a.served(), f.b.served()), (10, 10));
}

// T38 T33 (SPEC §10, §13.2): host loss. A request refused before anything was
// sent fails over; once the host's session is gone the instance is not a
// candidate; after the host re-joins and re-proves readiness it serves again.
#[tokio::test]
async fn host_loss_fails_over_new_requests_and_rejoin_restores_the_instance() {
    let f = fixture(10);
    // The connection to host a is refused before the server has noticed.
    f.a.set(Mode::Refuse);
    for _ in 0..6 {
        let answer = chat(&f).await.unwrap();
        assert_eq!(
            answer["choices"][0]["message"]["content"],
            "answer from host-b"
        );
    }
    assert_eq!(f.b.served(), 6);
    assert_eq!(f.a.accepted.load(Ordering::SeqCst), 0);
    // Each refused offer's lease was closed as not accepted; none uncertain.
    let a_ends = f.authority.ends(5);
    assert!(!a_ends.is_empty());
    assert!(a_ends.iter().all(|end| *end == Some(LeaseEnd::NotAccepted)));
    assert!(f
        .authority
        .ends(6)
        .iter()
        .all(|end| *end == Some(LeaseEnd::Completed)));
    // The session is gone: host a is no longer offered at all.
    f.authority.with(5, |i| i.host_live = false);
    let before = f.authority.ends(5).len();
    for _ in 0..4 {
        chat(&f).await.unwrap();
    }
    assert_eq!(
        f.authority.ends(5).len(),
        before,
        "no lease for a lost host"
    );
    // Rejoin: a new session re-proved readiness; host a serves again.
    f.a.set(Mode::Serve);
    f.authority.with(5, |i| i.host_live = true);
    let results = concurrently(&f, 10).await;
    assert!(results.iter().all(Result::is_ok));
    assert!(f.a.served() >= 4, "a {} after rejoin", f.a.served());
    // Both instances lost: a retryable 503, never a 500.
    f.authority.with(5, |i| i.host_live = false);
    f.authority.with(6, |i| i.dispatch_open = false);
    let (status, body) = chat(&f).await.unwrap_err();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["retryable"], true);
}

// T38 T17 (SPEC §10): a request the engine accepted is never replayed. The
// host is lost mid-request: the client gets an honest failure and the durable
// lease stays charged as uncertain. The per-process in-flight slot is released:
// the ledger, not the router's memory, keeps the conservative charge.
#[tokio::test]
async fn an_accepted_request_is_not_replayed_when_its_host_is_lost() {
    let f = fixture(20);
    f.a.set(Mode::Lose);
    f.b.set(Mode::Lose);
    let (status, body) = chat(&f).await.unwrap_err();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "engine_error");
    let accepted = f.a.accepted.load(Ordering::SeqCst) + f.b.accepted.load(Ordering::SeqCst);
    assert_eq!(accepted, 1, "offered to exactly one engine");
    let leases = f.authority.leases.lock().unwrap().clone();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].2, Some(LeaseEnd::Uncertain));
    assert_eq!(
        f.deps.inflight.current(DEPLOYMENT),
        0,
        "the ledger keeps the charge; the in-memory slot is released"
    );
    // The routing hint is not accounting: it does not pin the instance forever.
    assert_eq!(
        f.deps.inflight.instance_in_flight(DEPLOYMENT, leases[0].1),
        0
    );
}

// T18 (ADR 0013 §10, the lease-then-forwarder fence): the lease names a
// generation; if that incarnation holds no runtime by the time its forwarder
// is resolved, nothing is sent under that lease, it closes as not accepted and
// the request goes to the other instance under a lease of its own. A lease the
// store refuses because the gate closed fails over the same way.
#[tokio::test]
async fn a_lease_is_forwarded_only_to_the_generation_it_names() {
    let f = fixture(5);
    f.authority.moved.lock().unwrap().insert(5);
    for _ in 0..4 {
        let answer = chat(&f).await.unwrap();
        assert_eq!(
            answer["choices"][0]["message"]["content"],
            "answer from host-b"
        );
    }
    assert_eq!(f.a.accepted.load(Ordering::SeqCst), 0);
    assert!(f
        .authority
        .ends(5)
        .iter()
        .all(|end| *end == Some(LeaseEnd::NotAccepted)));
    f.authority.moved.lock().unwrap().clear();
    f.authority.closed.lock().unwrap().insert(6);
    let before = f.authority.ends(6).len();
    for _ in 0..4 {
        let answer = chat(&f).await.unwrap();
        assert_eq!(
            answer["choices"][0]["message"]["content"],
            "answer from host-a"
        );
    }
    assert_eq!(
        f.authority.ends(6).len(),
        before,
        "a refused grant leaves nothing"
    );
    // Resolution follows the lease: every forwarder resolved for generation 6
    // after this point would be a bug; only 5 was resolved.
    let resolved = f.engines.resolved.lock().unwrap().clone();
    assert!(resolved[resolved.len() - 4..].iter().all(|g| *g == 5));
}

// T38 (SPEC §10): a stream refused before its first byte fails over; the
// client sees one engine's output and one terminator.
#[tokio::test]
async fn a_stream_refused_before_forwarding_fails_over() {
    let f = fixture(5);
    f.a.set(Mode::Refuse);
    // Make host a the first choice so the refusal is exercised.
    f.authority.report(6, 3, true);
    let router = keystone_router::serve_router(f.deps.clone());
    let response = router
        .oneshot(
            axum::http::Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"model": ROUTE, "stream": true, "messages": []}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("answer from host-b"), "{text}");
    assert!(!text.contains("host-a"), "{text}");
    assert_eq!(text.matches("[DONE]").count(), 1, "{text}");
    assert_eq!(f.authority.ends(5), vec![Some(LeaseEnd::NotAccepted)]);
    assert_eq!(f.authority.ends(6), vec![Some(LeaseEnd::Completed)]);
}

/// ADR 0036 §§3-4: one embeddings request through the router: its status and
/// body.
async fn embed(f: &Fixture) -> (StatusCode, Value) {
    let response = keystone_router::serve_router(f.deps.clone())
        .oneshot(
            axum::http::Request::post("/v1/embeddings")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"model": ROUTE, "input": ["first text"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = serde_json::from_slice(&body)
        .unwrap_or_else(|_| panic!("one whole JSON document: {body:?}"));
    (status, body)
}

/// Poll `ready` until it holds, within 5 s.
async fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// T47 T38 (ADR 0036 §4, SPEC §10): an embeddings request refused before it
// was sent fails over: the client gets one whole answer, from the other
// engine, closed with `keystone.metrics`; the refused lease closes as not
// accepted, the other completed, and the in-flight slot is released.
#[tokio::test]
async fn an_embedding_refused_before_forwarding_fails_over() {
    let f = fixture(5);
    *f.authority.api.lock().unwrap() = DeploymentApi::Embeddings;
    f.a.set(Mode::Refuse);
    // Make host a the first choice so the refusal is exercised.
    f.authority.report(6, 3, true);
    let (status, answer) = embed(&f).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["served_by"], "answer from host-b");
    assert_eq!(answer["data"][0]["embedding"], json!([0.5, -0.25]));
    assert!(answer["keystone"]["metrics"].is_object(), "{answer}");
    assert_eq!(f.a.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(f.b.served(), 1);
    until("both leases close", || {
        f.authority.ends(5) == vec![Some(LeaseEnd::NotAccepted)]
            && f.authority.ends(6) == vec![Some(LeaseEnd::Completed)]
    })
    .await;
    until("the in-flight slot is released", || {
        f.deps.inflight.current(DEPLOYMENT) == 0
    })
    .await;
}

// T47 T38 (ADR 0036 §4, SPEC §10): an embeddings request every instance
// refuses before it was sent is answered 503 `unavailable` with no answer
// byte; every lease closes as not accepted and the in-flight slot is
// released.
#[tokio::test]
async fn an_embedding_every_instance_refuses_is_unavailable() {
    let f = fixture(5);
    *f.authority.api.lock().unwrap() = DeploymentApi::Embeddings;
    f.a.set(Mode::Refuse);
    f.b.set(Mode::Refuse);
    let (status, answer) = embed(&f).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
    assert_eq!(answer["code"], "unavailable", "{answer}");
    assert!(answer.get("data").is_none(), "{answer}");
    assert!(answer.get("keystone").is_none(), "{answer}");
    assert_eq!(
        f.a.accepted.load(Ordering::SeqCst) + f.b.accepted.load(Ordering::SeqCst),
        0
    );
    assert_eq!(f.authority.ends(5), vec![Some(LeaseEnd::NotAccepted)]);
    assert_eq!(f.authority.ends(6), vec![Some(LeaseEnd::NotAccepted)]);
    until("the in-flight slot is released", || {
        f.deps.inflight.current(DEPLOYMENT) == 0
    })
    .await;
}

// T38 #213 (SPEC §10): a host ingress at its forward limit answers 429 with
// its own code before anything reaches the engine. Streamed and collected
// requests fail over, closing the refused lease as not accepted.
#[tokio::test]
async fn an_ingress_at_capacity_fails_over_to_another_instance() {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("content-type", "application/json")],
                json!({"error": {"code": keystone_adapters::forward::INGRESS_FAILURE_CODE,
                    "message": "Inference request is not authorized or could not complete"}})
                .to_string(),
            )
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let f = fixture(5);
    f.engines.real.lock().unwrap().insert(
        5,
        keystone_adapters::forward::engine_forwarder(
            base.parse().unwrap(),
            "served".into(),
            None,
            keystone_adapters::forward::CacheSalt::for_launch(Some("vllm"), DEPLOYMENT, 1),
        ),
    );
    // Make host a the first choice so its ingress's refusal is exercised.
    f.authority.report(6, 3, true);
    let router = keystone_router::serve_router(f.deps.clone());
    let response = router
        .oneshot(
            axum::http::Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"model": ROUTE, "stream": true, "messages": []}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("answer from host-b"), "{text}");
    assert_eq!(text.matches("[DONE]").count(), 1, "{text}");
    assert_eq!(f.authority.ends(5), vec![Some(LeaseEnd::NotAccepted)]);
    assert_eq!(f.authority.ends(6), vec![Some(LeaseEnd::Completed)]);
    let answer = chat(&f).await.unwrap();
    assert_eq!(
        answer["choices"][0]["message"]["content"],
        "answer from host-b"
    );
    assert_eq!(f.authority.ends(5), vec![Some(LeaseEnd::NotAccepted); 2]);
    assert_eq!(f.authority.ends(6), vec![Some(LeaseEnd::Completed); 2]);
}

// T19 T47 (SPEC §10, ADR 0036 §§3-4): standalone and enrolled paths obey
// default and live configured body bounds. Whitespace exercises raw byte
// accounting without making parsed JSON or an engine context limit the subject.
#[tokio::test]
async fn standalone_and_enrolled_requests_follow_the_live_body_bound() {
    use keystone_config::inference_limits::DEFAULT_BODY_BYTES;
    for remote in [false, true] {
        for api in [DeploymentApi::Chat, DeploymentApi::Embeddings] {
            let f = fixture(0);
            *f.authority.api.lock().unwrap() = api;
            f.authority.instances.lock().unwrap().truncate(1);
            if !remote {
                f.authority.with(5, |instance| instance.remote_host = None);
            }
            let router = keystone_router::serve_router(f.deps.clone());
            for limit in [DEFAULT_BODY_BYTES as usize, 12 << 20] {
                f.authority.body_limit.store(limit, Ordering::SeqCst);
                if remote {
                    f.authority
                        .host_body_limits
                        .lock()
                        .unwrap()
                        .insert("host-a".into(), limit as u64);
                }
                let (path, payload) = match api {
                    DeploymentApi::Chat => (
                        "/v1/chat/completions",
                        json!({"model": ROUTE, "messages": []}),
                    ),
                    DeploymentApi::Embeddings => {
                        ("/v1/embeddings", json!({"model": ROUTE, "input": "hello"}))
                    }
                    _ => unreachable!(),
                };
                for (size, expected) in [(limit - 1, 200), (limit + 1, 413)] {
                    let before = f.a.served();
                    let mut bytes = payload.to_string().into_bytes();
                    bytes.resize(size, b' ');
                    let response = router
                        .clone()
                        .oneshot(
                            axum::http::Request::post(path)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(bytes))
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        response.status(),
                        expected,
                        "remote={remote}, api={api:?}, size={size}"
                    );
                    let bytes = axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap();
                    let answer: Value = serde_json::from_slice(&bytes).unwrap();
                    if expected == 413 {
                        assert_eq!(answer["code"], "request_too_large");
                        assert!(
                            answer["message"]
                                .as_str()
                                .unwrap()
                                .contains(&limit.to_string()),
                            "{answer}"
                        );
                        assert_eq!(f.a.served(), before, "oversized request never ran");
                    } else {
                        assert_eq!(f.a.served(), before + 1);
                    }
                }
            }
        }
    }
}

// T19 T47 (SPEC §10, ADR 0017): refuse an oversized legacy placement before
// activation, leases or forwarding; a capable placement remains eligible.
#[tokio::test]
async fn legacy_host_bounds_refuse_upfront_and_do_not_hide_capable_placements() {
    use keystone_config::inference_limits::LEGACY_BODY_BYTES;
    for api in [DeploymentApi::Chat, DeploymentApi::Embeddings] {
        let f = fixture(0);
        *f.authority.api.lock().unwrap() = api;
        f.authority.ready.store(false, Ordering::SeqCst);
        f.authority.body_limit.store(12 << 20, Ordering::SeqCst);
        let (path, payload) = match api {
            DeploymentApi::Chat => (
                "/v1/chat/completions",
                json!({"model": ROUTE, "messages": []}),
            ),
            DeploymentApi::Embeddings => {
                ("/v1/embeddings", json!({"model": ROUTE, "input": "hello"}))
            }
            _ => unreachable!(),
        };
        let mut bytes = payload.to_string().into_bytes();
        bytes.resize(LEGACY_BODY_BYTES as usize + 1, b' ');
        let request = || {
            axum::http::Request::post(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(bytes.clone()))
                .unwrap()
        };
        let router = keystone_router::serve_router(f.deps.clone());
        let response = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let answer: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["code"], "request_too_large");
        assert!(
            answer["message"].as_str().unwrap().contains("8388608"),
            "{answer}"
        );
        assert!(
            answer["message"].as_str().unwrap().contains("host"),
            "{answer}"
        );
        assert_eq!(f.authority.activations.load(Ordering::SeqCst), 0);
        assert!(f.authority.leases.lock().unwrap().is_empty());
        assert!(f.engines.resolved.lock().unwrap().is_empty());
        assert_eq!((f.a.served(), f.b.served()), (0, 0));
        // Host a has the best score but remains ineligible for this body.
        f.authority
            .host_body_limits
            .lock()
            .unwrap()
            .insert("host-b".into(), 12 << 20);
        f.authority.report(6, 10, true);
        let response = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!((f.a.served(), f.b.served()), (0, 1));
        assert!(f.authority.ends(5).is_empty());
        assert_eq!(f.authority.ends(6), vec![Some(LeaseEnd::Completed)]);
        // A standalone placement has no implicit 8 MiB host fallback.
        f.authority.with(5, |instance| instance.remote_host = None);
        let response = router.oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!((f.a.served(), f.b.served()), (1, 1));
    }
}
