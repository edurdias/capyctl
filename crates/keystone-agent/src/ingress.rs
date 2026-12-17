//! SPEC §§10,13.3: a generation-bound, inference-only forwarding boundary.
//! Credentials and request bodies never enter the host command journal.
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt;
use keystone_domain::latency::Histogram;
use keystone_trace::{Attr, Incoming, Name, Outbound, Outcome, Parent, Span, Tracing};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressScope {
    pub host_id: String,
    pub deployment_id: String,
    pub binding_id: String,
    pub incarnation: String,
    pub member_id: String,
    pub generation: i64,
    pub revision: i64,
    /// ADR 0013 §5: the instance this launch realizes. Two instances of one
    /// deployment on one host hold separate gates, so a later instance never
    /// displaces a Ready sibling's entry. Absent (instance 0) in a credential
    /// bundle written before instances were keyed.
    #[serde(default)]
    pub instance_index: u32,
}
/// ADR 0013 §5: an entry is keyed by deployment, instance and member.
type EntryKey = (String, u32, String);
fn key(scope: &IngressScope) -> EntryKey {
    (
        scope.deployment_id.clone(),
        scope.instance_index,
        scope.member_id.clone(),
    )
}
#[derive(Debug, thiserror::Error)]
#[error("inference ingress authorization failed")]
pub struct IngressError;
/// ADR 0031 §6, §7: how the engine behind an entry is read and keyed, frozen
/// with the launch bound to it: from the profile in the document that launch
/// was approved under, never from the host's current profile set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineAccess {
    /// How the load reporter samples the engine.
    pub signal: crate::load::LaunchSignal,
    /// Whether forwarding and loopback reads present the launch's native key
    /// as a bearer token. ADR 0031 §7 / amendment A1: a custom engine is
    /// keyed only when its manifest uses `{api_key}`.
    pub keyed: bool,
    /// ADR 0032 §2: whether the launch's engine takes Keystone's request ID
    /// as `rid` (SGLang 0.5.22 with one tokenizer worker, ADR 0017), from the
    /// version and settings it was approved with. Only then does a chat
    /// request carry the router's ID to the engine; otherwise it is dropped.
    pub request_abort: bool,
    /// ADR 0037 §§6, 7: whether the launch's engine was started with engine
    /// tracing (its launch-time decision was on). Only then may the ingress
    /// send the engine a trace context; every other launch gets none.
    pub engine_trace: bool,
    /// ADR 0041 §3: the retained launch chooses the System One contract.
    pub api: keystone_config::effective::DeploymentApi,
    /// ADR 0041 §2, §3: declared types from that launch's frozen manifest.
    pub field_types: Option<Arc<[keystone_config::extractions::FieldType]>>,
    pub inputs: Option<Arc<[keystone_config::extractions::InputKind]>>,
    /// ADR 0053 §3: declared video input modalities from that launch's frozen manifest.
    pub video_inputs: Option<Arc<[keystone_config::videos::VideoInputKind]>>,
}
impl EngineAccess {
    /// A built-in engine: read by its family's `/metrics`, always keyed.
    /// It takes no request ID unless [`Self::with_request_abort`] says so.
    pub fn builtin() -> Self {
        Self {
            signal: crate::load::LaunchSignal::Builtin,
            keyed: true,
            request_abort: false,
            engine_trace: false,
            api: keystone_config::effective::DeploymentApi::Chat,
            field_types: None,
            inputs: None,
            video_inputs: None,
        }
    }
    /// ADR 0031 §6, §7: a custom engine, read by its manifest's idle signal
    /// (never at all without one) and keyed only when the manifest uses
    /// `{api_key}`.
    pub fn custom(custom: &keystone_config::custom::CustomProfile) -> Self {
        Self {
            signal: crate::load::LaunchSignal::Custom(custom.manifest.idle.clone()),
            keyed: custom.manifest.uses_api_key(),
            request_abort: false,
            engine_trace: false,
            api: custom.manifest.api,
            field_types: custom.manifest.field_types.as_deref().map(Arc::from),
            inputs: custom
                .manifest
                .field_types
                .as_ref()
                .map(|_| Arc::from(custom.manifest.extraction_inputs())),
            video_inputs: (custom.manifest.api
                == keystone_config::effective::DeploymentApi::Videos)
                .then(|| Arc::from(custom.manifest.video_inputs())),
        }
    }
    /// ADR 0031 §6, AGENTS.md (uncertainty must retain accounting): a launch
    /// whose frozen profile is no longer held. Its idleness is unknown, so it
    /// is never read; and with no manifest to show that the engine takes the
    /// key (amendment A1), the key is never sent.
    pub fn unknown() -> Self {
        Self {
            signal: crate::load::LaunchSignal::Unknown,
            keyed: false,
            request_abort: false,
            engine_trace: false,
            api: keystone_config::effective::DeploymentApi::Chat,
            field_types: None,
            inputs: None,
            video_inputs: None,
        }
    }
    /// ADR 0032 §2: the same access, with whether the launch's engine takes
    /// Keystone's request ID as `rid`.
    pub fn with_request_abort(self, request_abort: bool) -> Self {
        Self {
            request_abort,
            ..self
        }
    }
    /// ADR 0037 §7: the same access, with whether the launch's engine traces.
    pub fn with_engine_trace(self, engine_trace: bool) -> Self {
        Self {
            engine_trace,
            ..self
        }
    }
    /// ADR 0041 §3: bind the API resolved from the retained launch document.
    pub fn with_api(self, api: keystone_config::effective::DeploymentApi) -> Self {
        Self { api, ..self }
    }
}
struct Entry {
    scope: IngressScope,
    target: SocketAddr,
    model: String,
    gate: [u8; 32],
    native: [u8; 32],
    open: AtomicBool,
    current: AtomicUsize,
    /// The launch this entry forwards to (its launch command id), bound by the
    /// launch path so load samples name the owned handle the controller holds,
    /// with its engine's access (ADR 0031 §6, §7).
    handle: Mutex<Option<(String, EngineAccess)>>,
    /// SPEC §17 (M80): what this entry's forwards took since the load reporter
    /// last drained them. Bounded by the keystone bucket layout.
    timings: Mutex<IngressTimings>,
}
/// SPEC §17 (M80): the host ingress's own clock for one entry, measured from
/// the moment the request reached the ingress handler. Durations only; no
/// request or response content.
struct IngressTimings {
    headers: Histogram,
    first_byte: Histogram,
    last_byte: Histogram,
}
impl Default for IngressTimings {
    fn default() -> Self {
        Self {
            headers: Histogram::keystone(),
            first_byte: Histogram::keystone(),
            last_byte: Histogram::keystone(),
        }
    }
}
#[derive(Clone, Copy)]
enum Mark {
    Headers,
    FirstByte,
    LastByte,
}
impl Entry {
    fn record(&self, mark: Mark, received: Instant) {
        let seconds = received.elapsed().as_secs_f64();
        let mut timings = self.timings.lock().unwrap_or_else(|p| p.into_inner());
        match mark {
            Mark::Headers => timings.headers.observe(seconds),
            Mark::FirstByte => timings.first_byte.observe(seconds),
            Mark::LastByte => timings.last_byte.observe(seconds),
        }
    }
}
/// SPEC §10, D9: one open scope the host load reporter scrapes on loopback.
/// The native key authenticates the scrape only; it never leaves the host.
/// `None` is a launch that takes no key (an embedded llama.cpp launch, ADR
/// 0029 §4; a custom engine whose manifest does not use `{api_key}`, ADR 0031
/// §7); its scrapes carry no `Authorization` header. ADR 0031 §6: `signal` is
/// how the launch's engine is sampled, frozen with the launch.
#[derive(Clone)]
pub struct LoadTarget {
    pub scope: IngressScope,
    pub owned_handle: String,
    pub target: SocketAddr,
    pub native: Option<[u8; 32]>,
    pub signal: crate::load::LaunchSignal,
    pub in_flight: usize,
}
#[derive(Default)]
struct Registry {
    entries: BTreeMap<EntryKey, Arc<Entry>>,
    /// Gate keys spent by any registration: never accepted for another scope
    /// while remembered.
    used: BTreeSet<[u8; 32]>,
    /// SPEC §§6, 13.3: spent keys of retired or replaced entries, oldest first.
    /// Only these are forgotten, and only to make room, so the spent set stays
    /// bounded without ever forgetting a key a live entry holds.
    retired: std::collections::VecDeque<[u8; 32]>,
}

/// The most spent gate keys remembered.
const MAX_SPENT_GATES: usize = 4096;

impl Registry {
    /// Remember `gate` as spent, forgetting the oldest retired keys to make
    /// room. Refused when it was already spent or nothing retired can go.
    fn spend(&mut self, gate: [u8; 32]) -> bool {
        if self.used.contains(&gate) {
            return false;
        }
        while self.used.len() >= MAX_SPENT_GATES {
            let Some(oldest) = self.retired.pop_front() else {
                return false;
            };
            if !self.entries.values().any(|entry| entry.gate == oldest) {
                self.used.remove(&oldest);
            }
        }
        self.used.insert(gate)
    }
}
/// ADR 0036 §10: one body-byte budget across all entries, not one budget
/// per concurrent request. A lowered setting retains existing charges.
struct BodyBudget {
    limit: u64,
    used: u64,
}
struct BodyPermit {
    budget: Arc<Mutex<BodyBudget>>,
    bytes: u64,
    limit: u64,
}
impl Drop for BodyPermit {
    fn drop(&mut self) {
        let mut budget = self.budget.lock().unwrap_or_else(|p| p.into_inner());
        budget.used -= self.bytes;
    }
}
pub struct Ingress {
    registry: Mutex<Registry>,
    client: reqwest::Client,
    capacity: Arc<Semaphore>,
    body_budget: Arc<Mutex<BodyBudget>>,
    /// ADR 0037 §6: the tracing this ingress records with; `None` reads the
    /// host role's installed tracing ([`crate::host_tracing::get`]).
    tracing: Option<Tracing>,
}
impl Ingress {
    pub fn new() -> Result<Arc<Self>, IngressError> {
        Self::build(None)
    }
    /// An ingress that records its spans with `tracing` instead of the host
    /// role's installed tracing (a test's capture, or tracing off).
    pub fn traced(tracing: Tracing) -> Result<Arc<Self>, IngressError> {
        Self::build(Some(tracing))
    }
    fn build(tracing: Option<Tracing>) -> Result<Arc<Self>, IngressError> {
        // SPEC §10, ADR 0036 §10: as on the router's hop, each inference
        // request uses a fresh connection. Uncertain work is never replayed.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(5));
        // SPEC §10, ADR 0036 §10: keep the response-head and router bounds,
        // without a hidden TCP deadline while a busy engine stops reading.
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        let client = client.tcp_user_timeout(None);
        Ok(Arc::new(Self {
            registry: Mutex::new(Registry::default()),
            client: client.build().map_err(|_| IngressError)?,
            capacity: Arc::new(Semaphore::new(64)),
            body_budget: Arc::new(Mutex::new(BodyBudget {
                limit: keystone_config::inference_limits::LEGACY_BODY_BYTES,
                used: 0,
            })),
            tracing,
        }))
    }
    /// ADR 0036 §10 / ADR 0041 §3: only the authenticated control session
    /// changes this budget. An older server never calls it, preserving 8 MiB.
    pub fn set_body_limit(&self, limit: u64) -> Result<(), IngressError> {
        if !(1..=keystone_config::inference_limits::MAX_BODY_BYTES).contains(&limit) {
            return Err(IngressError);
        }
        self.body_budget.lock().map_err(|_| IngressError)?.limit = limit;
        Ok(())
    }

    fn reserve_body(&self, request: &Request) -> Result<(BodyPermit, usize), BodyRefusal> {
        let mut budget = self
            .body_budget
            .lock()
            .map_err(|_| BodyRefusal::Failure(StatusCode::SERVICE_UNAVAILABLE))?;
        let limit = budget.limit;
        let declared = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or(BodyRefusal::Failure(StatusCode::BAD_REQUEST))
            })
            .transpose()?;
        let mut values = request
            .headers()
            .get_all(keystone_adapters::forward::BODY_BYTES_HEADER)
            .iter();
        let charge = match values.next() {
            Some(value) => {
                let original = value
                    .to_str()
                    .ok()
                    .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|text| text.parse::<u64>().ok())
                    .filter(|_| values.next().is_none())
                    .ok_or(BodyRefusal::Failure(StatusCode::BAD_REQUEST))?;
                if original > limit {
                    return Err(BodyRefusal::TooLarge(limit));
                }
                (
                    original,
                    original
                        .saturating_add(keystone_config::inference_limits::MAX_WIRE_OVERHEAD_BYTES),
                )
            }
            None => (declared.unwrap_or(limit), declared.unwrap_or(limit)),
        };
        if charge.0 > limit || declared.is_some_and(|length| length > charge.1) {
            return Err(BodyRefusal::TooLarge(limit));
        }
        if budget.used.saturating_add(charge.0) > limit {
            return Err(BodyRefusal::Failure(StatusCode::TOO_MANY_REQUESTS));
        }
        budget.used += charge.0;
        Ok((
            BodyPermit {
                budget: self.body_budget.clone(),
                bytes: charge.0,
                limit,
            },
            charge.1 as usize,
        ))
    }
    fn tracing(&self) -> Tracing {
        self.tracing
            .clone()
            .unwrap_or_else(crate::host_tracing::get)
    }
    pub fn register(
        &self,
        scope: IngressScope,
        target: SocketAddr,
        served_model: String,
        gate: [u8; 32],
        native: [u8; 32],
    ) -> Result<(), IngressError> {
        // Trusted local composition supplies the native loopback destination;
        // neither an inference request nor a redirect can choose a destination.
        if !target.ip().is_loopback()
            || target.port() == 0
            || gate == [0; 32]
            || native == [0; 32]
            || gate == native
            || scope.generation <= 0
            || scope.revision <= 0
            || [
                &scope.host_id,
                &scope.deployment_id,
                &scope.binding_id,
                &scope.incarnation,
                &scope.member_id,
                &served_model,
            ]
            .iter()
            .any(|s| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control))
        {
            return Err(IngressError);
        }
        let key = key(&scope);
        let mut registry = self.registry.lock().map_err(|_| IngressError)?;
        if registry
            .entries
            .values()
            .any(|entry| entry.scope.host_id != scope.host_id)
        {
            return Err(IngressError);
        }
        if let Some(old) = registry.entries.get(&key) {
            if old.scope == scope
                && old.target == target
                && old.model == served_model
                && old.gate == gate
                && old.native == native
            {
                return Ok(());
            }
            if old.scope.host_id != scope.host_id
                || old.scope.generation >= scope.generation
                || old.scope.revision > scope.revision
                || old.current.load(Ordering::SeqCst) != 0
            {
                return Err(IngressError);
            }
        } else if registry.entries.len() >= 128 {
            return Err(IngressError);
        }
        if !registry.spend(gate) {
            return Err(IngressError);
        }
        if let Some(old) = registry.entries.get(&key) {
            old.open.store(false, Ordering::SeqCst);
            let replaced = old.gate;
            registry.retired.push_back(replaced);
        }
        registry.entries.insert(
            key,
            Arc::new(Entry {
                scope,
                target,
                model: served_model,
                gate,
                native,
                open: AtomicBool::new(false),
                current: AtomicUsize::new(0),
                handle: Mutex::new(None),
                timings: Mutex::new(IngressTimings::default()),
            }),
        );
        Ok(())
    }
    fn entry(&self, scope: &IngressScope) -> Result<Arc<Entry>, IngressError> {
        self.registry
            .lock()
            .map_err(|_| IngressError)?
            .entries
            .get(&key(scope))
            .filter(|entry| entry.scope == *scope)
            .cloned()
            .ok_or(IngressError)
    }
    pub fn open(&self, scope: &IngressScope) -> Result<(), IngressError> {
        self.set_open(scope, true)
    }
    pub fn close(&self, scope: &IngressScope) -> Result<(), IngressError> {
        self.set_open(scope, false)
    }
    fn set_open(&self, scope: &IngressScope, open: bool) -> Result<(), IngressError> {
        // Registration and gate changes share the same lock: an old open call
        // cannot reopen a retired entry after a new generation replaces it.
        let registry = self.registry.lock().map_err(|_| IngressError)?;
        let entry = registry
            .entries
            .get(&key(scope))
            .filter(|entry| entry.scope == *scope)
            .ok_or(IngressError)?;
        entry.open.store(open, Ordering::SeqCst);
        Ok(())
    }
    /// SPEC §§6, 13.3: a launch whose owned processes are proven gone has no
    /// native destination left. Retire its exact, closed, idle entry so the next
    /// launch of the same deployment member can register; a failed launch keeps
    /// its generation, so without this the retry is refused as stale. A
    /// different scope, an open gate or a request in flight keeps the entry.
    /// Its gate key stays spent. Returns whether the entry was retired.
    pub fn retire(&self, scope: &IngressScope) -> Result<bool, IngressError> {
        let mut registry = self.registry.lock().map_err(|_| IngressError)?;
        let key = key(scope);
        let retirable = registry.entries.get(&key).is_some_and(|entry| {
            entry.scope == *scope
                && !entry.open.load(Ordering::SeqCst)
                && entry.current.load(Ordering::SeqCst) == 0
        });
        if retirable {
            if let Some(entry) = registry.entries.remove(&key) {
                registry.retired.push_back(entry.gate);
            }
        }
        Ok(retirable)
    }
    /// SPEC §13: loss of controller session authority closes forwarding without
    /// claiming native quiescence or releasing any in-flight accounting.
    pub fn close_all(&self) -> Result<(), IngressError> {
        let registry = self.registry.lock().map_err(|_| IngressError)?;
        for entry in registry.entries.values() {
            entry.open.store(false, Ordering::SeqCst);
        }
        Ok(())
    }
    /// Bind the owned handle (launch command id) of the launch behind this
    /// exact scope, with its engine's access. Load samples are reported only
    /// for bound, open entries.
    pub fn bind_handle(
        &self,
        scope: &IngressScope,
        owned_handle: &str,
        engine: EngineAccess,
    ) -> Result<(), IngressError> {
        if owned_handle.trim().is_empty() || owned_handle.len() > 4096 {
            return Err(IngressError);
        }
        let entry = self.entry(scope)?;
        let mut bound = entry.handle.lock().map_err(|_| IngressError)?;
        // ADR 0031 §6: the access is frozen with the launch. A later bind of
        // the same launch (a re-registration after its document was no longer
        // held) never replaces a known access with an unknown one.
        let keep = bound.as_ref().is_some_and(|(handle, kept)| {
            handle == owned_handle
                && kept.signal != crate::load::LaunchSignal::Unknown
                && engine.signal == crate::load::LaunchSignal::Unknown
        });
        if !keep {
            *bound = Some((owned_handle.to_owned(), engine));
        }
        Ok(())
    }
    /// SPEC §10, D9: every open, handle-bound scope with its loopback target
    /// and current forwarding count. A closed gate is not Ready and reports nothing.
    pub fn load_targets(&self) -> Result<Vec<LoadTarget>, IngressError> {
        let registry = self.registry.lock().map_err(|_| IngressError)?;
        let mut targets = Vec::new();
        for entry in registry.entries.values() {
            if !entry.open.load(Ordering::SeqCst) {
                continue;
            }
            let Some((owned_handle, engine)) =
                entry.handle.lock().map_err(|_| IngressError)?.clone()
            else {
                continue;
            };
            targets.push(LoadTarget {
                scope: entry.scope.clone(),
                owned_handle,
                target: entry.target,
                // ADR 0031 §7: only an engine that takes the key gets it.
                native: engine.keyed.then_some(entry.native),
                signal: engine.signal,
                in_flight: entry.current.load(Ordering::SeqCst),
            });
        }
        Ok(targets)
    }
    /// SPEC §17 (M80): take the timings this exact scope's forwards recorded
    /// since the last call, as `(series, histogram)` deltas with at least one
    /// observation each. Series names are from
    /// `keystone_protocol::reports::HOST_LATENCY_SERIES`.
    pub fn drain_latency(
        &self,
        scope: &IngressScope,
    ) -> Result<Vec<(String, Histogram)>, IngressError> {
        let entry = self.entry(scope)?;
        let taken = std::mem::take(&mut *entry.timings.lock().map_err(|_| IngressError)?);
        Ok([
            ("ingress_time_to_headers", taken.headers),
            ("ingress_time_to_first_byte", taken.first_byte),
            ("ingress_time_to_last_byte", taken.last_byte),
        ]
        .into_iter()
        .filter(|(_, h)| !h.is_empty())
        .map(|(name, h)| (name.to_owned(), h))
        .collect())
    }
    /// Forwarding count only: cancellation is not native quiescence evidence.
    pub fn current_requests(&self, scope: &IngressScope) -> Result<usize, IngressError> {
        Ok(self.entry(scope)?.current.load(Ordering::SeqCst))
    }
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route(Kind::Chat.path(), post(forward_chat))
            // ADR 0041 §3: the launch chooses decisions or extractions here.
            .route(Kind::Decision.path(), post(forward_decision))
            // ADR 0036 §10: embeddings requests, exactly this path besides
            // chat and decisions.
            .route(Kind::Embedding.path(), post(forward_embedding))
            // ADR 0053 §6: asynchronous video generation endpoints for
            // `api: videos` custom engines only.
            .route("/v1/videos", post(forward_video_create))
            .route(
                "/v1/videos/{id}",
                get(forward_video_status).delete(forward_video_delete),
            )
            .route("/v1/videos/{id}/content", get(forward_video_content))
            .fallback(|| async { failure(StatusCode::NOT_FOUND) })
            .method_not_allowed_fallback(|| async { failure(StatusCode::METHOD_NOT_ALLOWED) })
            .with_state(self)
    }
    fn authorize(&self, request: &Request, kind: Kind) -> Result<Arc<Entry>, IngressError> {
        if request.uri().path() != kind.path() {
            return Err(IngressError);
        }
        self.authorize_bearer(request)
    }
    fn authorize_bearer(&self, request: &Request) -> Result<Arc<Entry>, IngressError> {
        if request.uri().query().is_some()
            || request.headers().contains_key(header::CONTENT_ENCODING)
        {
            return Err(IngressError);
        }
        let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
        let value = values
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or(IngressError)?;
        if values.next().is_some() || value.len() != 64 {
            return Err(IngressError);
        }
        let bytes: [u8; 32] = hex::decode(value)
            .map_err(|_| IngressError)?
            .try_into()
            .map_err(|_| IngressError)?;
        let registry = self.registry.lock().map_err(|_| IngressError)?;
        let mut found = None;
        for entry in registry.entries.values() {
            if bool::from(entry.gate.ct_eq(&bytes)) && entry.open.load(Ordering::SeqCst) {
                found = Some(entry.clone());
            }
        }
        let entry = found.ok_or(IngressError)?;
        entry.current.fetch_add(1, Ordering::SeqCst);
        Ok(entry)
    }
}
/// SPEC §10, ADR 0041 §3: only fixed inference paths cross this boundary.
/// System One's two closed contracts are chosen by the retained launch API.
#[derive(Clone, Copy)]
enum Kind {
    /// `POST /v1/chat/completions`.
    Chat,
    /// `POST /v1/systemone`, selected as decisions until a launch is read.
    Decision,
    /// ADR 0041 §3: `POST /v1/systemone` for an extraction launch.
    Extraction,
    /// `POST /v1/embeddings`, an embeddings request (ADR 0036 §10).
    Embedding,
}
impl Kind {
    /// The one path this kind is accepted on and forwarded to.
    const fn path(self) -> &'static str {
        match self {
            Self::Chat => "/v1/chat/completions",
            Self::Decision | Self::Extraction => "/v1/systemone",
            Self::Embedding => keystone_adapters::embedding_probe::PATH,
        }
    }
    /// SPEC §10 / T19 T21: the supported payload only; an engine-internal
    /// field (request id, adapter path, hidden states, custom logit
    /// processor, disaggregation bootstrap, KV transfer, engine extras,
    /// priority) is refused before anything reaches the engine. ADR 0030 §2:
    /// a decision request has its own contract, never the chat one. ADR 0036
    /// §3, §10: an embeddings request has OpenAI's closed contract, never
    /// either of the others.
    fn allowed(
        self,
        body: &serde_json::Value,
        declared: Option<&[keystone_config::extractions::FieldType]>,
        inputs: Option<&[keystone_config::extractions::InputKind]>,
    ) -> bool {
        match self {
            Self::Chat => keystone_adapters::forward::chat_request_allowed(body),
            Self::Decision => keystone_adapters::forward::decision_request_allowed(body),
            Self::Extraction => declared.is_some_and(|declared| {
                inputs.is_some_and(|inputs| {
                    keystone_adapters::extraction_request::validate_extraction_request(
                        body, declared, inputs,
                    )
                    .is_ok()
                })
            }),
            Self::Embedding => {
                keystone_adapters::embedding_request::embedding_request_allowed(body)
            }
        }
    }
    /// ADR 0041 §3: choose by the retained launch, never by a body member.
    fn for_launch(self, api: Option<keystone_config::effective::DeploymentApi>) -> Option<Self> {
        use keystone_config::effective::DeploymentApi;
        match (self, api) {
            (Self::Decision, Some(DeploymentApi::Decisions)) => Some(Self::Decision),
            (Self::Decision, Some(DeploymentApi::Extractions)) => Some(Self::Extraction),
            (Self::Decision, _) => None,
            (Self::Chat, None | Some(DeploymentApi::Chat)) => Some(Self::Chat),
            (Self::Embedding, None | Some(DeploymentApi::Embeddings)) => Some(Self::Embedding),
            _ => None,
        }
    }
    /// A chat completion is JSON or a stream; decisions, extractions and
    /// embeddings answer JSON.
    fn relays(self, content: &str) -> bool {
        content.starts_with("application/json")
            || (matches!(self, Self::Chat) && content.starts_with("text/event-stream"))
    }
}
struct InFlight {
    entry: Arc<Entry>,
    _capacity: OwnedSemaphorePermit,
    _body: Option<BodyPermit>,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        self.entry.current.fetch_sub(1, Ordering::SeqCst);
    }
}
/// ADR 0037 §5: the Keystone code of an answer the ingress made itself, for
/// its `keystone.ingress` span. A response extension: never sent.
#[derive(Clone, Copy)]
struct AnswerCode(&'static str);
/// The ingress's own failure. Its code tells the router's forwarder that the
/// answer is not the engine's (SPEC §10, amended 2026-10-17).
fn failure(status: StatusCode) -> Response {
    let mut response = (status,[(header::CACHE_CONTROL,"no-store")],Json(serde_json::json!({"error":{"code":keystone_adapters::forward::INGRESS_FAILURE_CODE,"message":"Inference request is not authorized or could not complete"}}))).into_response();
    response
        .extensions_mut()
        .insert(AnswerCode(keystone_adapters::forward::INGRESS_FAILURE_CODE));
    response
}
/// ADR 0036 §10: a host body refusal is never an engine rejection.
fn body_too_large(limit: u64) -> Response {
    let mut response = (
        StatusCode::PAYLOAD_TOO_LARGE,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"error":{
            "code":"request_too_large",
            "message":format!("inference request exceeds host body limit of {limit} bytes"),
            "limit_bytes":limit
        }})),
    )
        .into_response();
    response
        .extensions_mut()
        .insert(AnswerCode("request_too_large"));
    response
}

enum BodyRefusal {
    Failure(StatusCode),
    TooLarge(u64),
}
impl IntoResponse for BodyRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Failure(status) => failure(status),
            Self::TooLarge(limit) => body_too_large(limit),
        }
    }
}

enum BodyReadError {
    TooLarge,
    Unavailable,
}
/// Buffer once under the reserved wire bound. Read errors remain distinct
/// from length errors, so an interrupted upload is not called oversized.
async fn read_body(body: Body, limit: usize) -> Result<Bytes, BodyReadError> {
    let mut stream = body.into_data_stream();
    // Reserving the full charged capacity avoids Vec's geometric growth
    // retaining almost twice the negotiated body-byte budget.
    let mut out = Vec::with_capacity(limit);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::Unavailable)?;
        if chunk.len() > limit.saturating_sub(out.len()) {
            return Err(BodyReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}
/// Relay an engine's complete answer, read in full within bounds, as `code`
/// with the engine's status and its message as `message_of` reads it: an
/// invalid-request answer as `engine_rejected`, an error answer as
/// `engine_error`. When `remap_oversized_embedding` is true and the engine
/// returned llama.cpp's oversized-input embedding HTTP 500 refusal (issue
/// #350), relay it as HTTP 400 `engine_rejected` instead. Any body that cannot
/// be read or is not a JSON object stays a 502.
async fn engine_answer(
    response: reqwest::Response,
    code: &'static str,
    message_of: fn(&[u8]) -> Option<String>,
    remap_oversized_embedding: bool,
) -> Response {
    let status = response.status();
    let limit = keystone_adapters::forward::REJECTION_BODY_LIMIT;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return failure(StatusCode::BAD_GATEWAY);
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| ())?;
            if body.len() + chunk.len() > limit {
                return Err(());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(())
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        return failure(StatusCode::BAD_GATEWAY);
    }
    let (status, code, message) = if remap_oversized_embedding {
        if let Some(message) =
            keystone_adapters::forward::oversized_embedding_rejection(status.as_u16(), &body)
        {
            (StatusCode::BAD_REQUEST, "engine_rejected", Some(message))
        } else {
            let Ok(status) = StatusCode::from_u16(status.as_u16()) else {
                return failure(StatusCode::BAD_GATEWAY);
            };
            (status, code, message_of(&body))
        }
    } else {
        let Ok(status) = StatusCode::from_u16(status.as_u16()) else {
            return failure(StatusCode::BAD_GATEWAY);
        };
        (status, code, message_of(&body))
    };
    let Some(message) = message else {
        return failure(StatusCode::BAD_GATEWAY);
    };
    let mut response = (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"error":{"code":code,"message":message}})),
    )
        .into_response();
    response.extensions_mut().insert(AnswerCode(code));
    response
}
async fn forward_chat(State(ingress): State<Arc<Ingress>>, request: Request) -> Response {
    forward(ingress, request, Kind::Chat).await
}
async fn forward_decision(State(ingress): State<Arc<Ingress>>, request: Request) -> Response {
    forward(ingress, request, Kind::Decision).await
}
async fn forward_embedding(State(ingress): State<Arc<Ingress>>, request: Request) -> Response {
    forward(ingress, request, Kind::Embedding).await
}
async fn forward(ingress: Arc<Ingress>, request: Request, kind: Kind) -> Response {
    // SPEC §17 (M80): the ingress clock starts when the request reaches it.
    let received = Instant::now();
    let Ok(capacity) = ingress.capacity.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS);
    };
    let Ok(entry) = ingress.authorize(&request, kind) else {
        return failure(StatusCode::FORBIDDEN);
    };
    let guard = InFlight {
        entry: entry.clone(),
        _capacity: capacity,
        _body: None,
    };
    // ADR 0031 §7 / amendment A1: the native key is sent only to an engine
    // that takes it; a custom engine whose manifest does not use `{api_key}`
    // gets no `Authorization` header. An entry no launch is bound to yet
    // keeps the key it was registered with, takes no request ID and is sent
    // no trace context.
    let access = entry
        .handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or((true, false, false, None, None, None), |(_, engine)| {
            (
                engine.keyed,
                engine.request_abort,
                engine.engine_trace,
                Some(engine.api),
                engine.field_types.clone(),
                engine.inputs.clone(),
            )
        });
    let Some(kind) = kind.for_launch(access.3) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    // ADR 0037 §6: the trace headers are read only now, on a request that
    // authenticated as the router's; a request that did not has no span.
    let mut trace = IngressTrace::start(
        &ingress.tracing(),
        request.headers(),
        &entry.scope,
        kind,
        access.2,
    );
    let response = relay(
        &ingress,
        request,
        kind,
        guard,
        (access.0, access.1, access.4.as_deref(), access.5.as_deref()),
        received,
        &mut trace,
    )
    .await;
    trace.answered(&response);
    response
}
/// ADR 0037 §§3, 6: one forwarded request's trace at the ingress: its
/// `keystone.ingress` span (empty when the host's tracing is off) and the
/// trace headers its engine is sent, if any.
struct IngressTrace {
    span: Span,
    engine: Option<Outbound>,
}
impl IngressTrace {
    fn start(
        tracing: &Tracing,
        headers: &axum::http::HeaderMap,
        scope: &IngressScope,
        kind: Kind,
        engine_trace: bool,
    ) -> Self {
        // ADR 0037 §1: with the host's tracing off and a launch without
        // engine tracing, no trace header is read at all.
        if !tracing.is_on() && !engine_trace {
            return Self {
                span: Span::none(),
                engine: None,
            };
        }
        // ADR 0037 §2: a malformed context is ignored (`None`), never refused.
        let incoming = Incoming::read(headers);
        // ADR 0037 §3: server kind, the router's `keystone.forward` its parent.
        let mut span = tracing.span(
            Name::Ingress,
            incoming.as_ref().map_or(Parent::Root, Parent::Remote),
            &[],
        );
        if span.is_recording() {
            // ADR 0037 §5: Keystone's own names and the fixed route only.
            span.set(Attr::HttpMethod("POST"));
            span.set(Attr::HttpRoute(kind.path()));
            span.set(Attr::Endpoint(match kind {
                Kind::Chat => keystone_trace::Endpoint::Chat,
                Kind::Decision => keystone_trace::Endpoint::Decisions,
                Kind::Extraction => keystone_trace::Endpoint::Extractions,
                Kind::Embedding => keystone_trace::Endpoint::Embeddings,
            }));
            span.set(Attr::Deployment(scope.deployment_id.clone()));
            span.set(Attr::Instance(scope.instance_index.to_string()));
            span.set(Attr::Host(scope.host_id.clone()));
            span.set(Attr::Generation(scope.generation));
            span.set(Attr::Revision(scope.revision.to_string()));
        }
        // ADR 0037 §6: an engine is sent a context only on a launch with
        // engine tracing: the ingress span as its parent when the host traces,
        // otherwise the router's context passed on unchanged (W3C forwarding).
        let engine = if !engine_trace {
            None
        } else if tracing.is_on() {
            span.outbound()
        } else {
            incoming.map(|incoming| Outbound {
                traceparent: incoming.parent.traceparent(),
                tracestate: incoming.tracestate,
            })
        };
        Self { span, engine }
    }
    /// ADR 0037 §§5, 10: Keystone's request ID, as the router sent it.
    fn request_id(&mut self, id: &str) {
        if self.span.is_recording() {
            self.span.set(Attr::RequestId(id.to_owned()));
        }
    }
    /// End the span of an answer that is not a relayed stream (a relayed
    /// stream took the span with it).
    fn answered(&mut self, response: &Response) {
        let mut span = std::mem::take(&mut self.span);
        if !span.is_recording() {
            return;
        }
        let status = response.status();
        let code = response.extensions().get::<AnswerCode>().map(|c| c.0);
        span.set(Attr::HttpStatus(status.as_u16()));
        span.set(Attr::Outcome(answer_outcome(status, code)));
        if !status.is_success() {
            span.fail(code.unwrap_or(keystone_adapters::forward::INGRESS_FAILURE_CODE));
        }
        span.end();
    }
}
/// ADR 0037 §5: how an answer the ingress gave ended: the engine refused an
/// invalid request (nothing ran), the engine answered an error (it may have
/// run), the ingress refused or failed before or after the engine.
fn answer_outcome(status: StatusCode, code: Option<&str>) -> Outcome {
    match code {
        _ if status.is_success() => Outcome::Completed,
        Some("engine_rejected") => Outcome::Refused,
        Some("engine_error") => Outcome::Uncertain,
        _ if status == StatusCode::BAD_GATEWAY => Outcome::Failed,
        _ => Outcome::Refused,
    }
}
/// A relayed stream's `keystone.ingress` span: it ends with the stream, and a
/// stream dropped before its end (the router went away) ends as `cancelling`.
struct StreamSpan(Option<Span>);
impl StreamSpan {
    fn end(&mut self, outcome: Outcome) {
        if let Some(mut span) = self.0.take() {
            span.set(Attr::Outcome(outcome));
            span.end();
        }
    }
}
impl Drop for StreamSpan {
    fn drop(&mut self) {
        self.end(Outcome::Cancelling);
    }
}
async fn relay(
    ingress: &Ingress,
    request: Request,
    kind: Kind,
    mut guard: InFlight,
    (keyed, request_abort, declared, inputs): (
        bool,
        bool,
        Option<&[keystone_config::extractions::FieldType]>,
        Option<&[keystone_config::extractions::InputKind]>,
    ),
    received: Instant,
    trace: &mut IngressTrace,
) -> Response {
    let entry = guard.entry.clone();
    let content = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if !matches!(
        content,
        Some("application/json" | "application/json; charset=utf-8")
    ) {
        return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    // ADR 0032 §2: Keystone's request ID, as the router sends it with the
    // request. It is consumed here and never forwarded as a header. A value
    // that is not one canonical ULID, or more than one value, is malformed
    // input and refused like any other (400) before the engine is reached:
    // stricter than dropping it, and only the router, which always sends a
    // ULID, holds this gate's credential.
    let Ok(request_id) = request_id(request.headers()) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    if let Some(id) = &request_id {
        trace.request_id(id);
    }
    // ADR 0036 §10 / ADR 0041 §3: reserve before reading. The router's
    // authenticated original-byte header leaves only a bounded allowance
    // for its model/stream/salt rewrites; it is never relayed to the engine.
    let (permit, wire_limit) = match ingress.reserve_body(&request) {
        Ok(reservation) => reservation,
        Err(refusal) => return refusal.into_response(),
    };
    let limit = permit.limit;
    guard._body = Some(permit);
    let body = match tokio::time::timeout(
        Duration::from_secs(15),
        read_body(request.into_body(), wire_limit),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(BodyReadError::TooLarge)) => return body_too_large(limit),
        Ok(Err(BodyReadError::Unavailable)) | Err(_) => return failure(StatusCode::BAD_REQUEST),
    };
    // Issue #220: the engine receives the router's bytes, with `rid` set in
    // place when it goes; a duplicated key is refused, so what is checked
    // here is what the engine reads.
    let value = match keystone_adapters::request::InferenceRequest::parse(body.clone()) {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::BAD_REQUEST),
    };
    if value.get("model").and_then(serde_json::Value::as_str) != Some(entry.model.as_str()) {
        return failure(StatusCode::BAD_REQUEST);
    }
    if !kind.allowed(&value, declared, inputs) {
        return failure(StatusCode::BAD_REQUEST);
    }
    if !entry.open.load(Ordering::SeqCst) {
        return failure(StatusCode::FORBIDDEN);
    }
    // Rebuild every upstream header: no end-user credential, routing override,
    // forwarded host, native admin secret or hop-by-hop field crosses this boundary.
    // SPEC §10 (owner decision 2026-10-19): neither request ID crosses it
    // either; `X-Request-Id` is a header Keystone consumes, and the router puts
    // both IDs on the client's answer itself. The engine's own response
    // headers are not relayed, so an engine's ID cannot replace them.
    // SPEC §10: only the engine's response head is bounded here. A request
    // timeout would also cover the body and cut a stream that is still
    // producing at a fixed wall time; the router bounds a relayed stream by
    // its deadline and the idle gap between events, and dropping it closes
    // this body.
    // SPEC §10 (amended 2026-10-21): the engine request runs inside this
    // handler and its relayed body, never on a task of its own, so when the
    // router's connection goes away (its client hung up or its deadline cut
    // the request, streamed, collected or a decision) the server drops them
    // and with them the engine connection, before the engine's head as after.
    // ADR 0032 §1, §2: on a launch whose engine takes it, a chat request
    // carries Keystone's request ID as SGLang's `rid`, set only here, after
    // the allowlist above refused any `rid` of the caller's. ADR 0041 §3:
    // extractions, like decisions, carry none (SGLang 0.5.22's System One
    // request takes no `rid`), nor do embeddings (ADR 0036 §4: SGLang needs
    // one `rid` per batch input, and settlement needs none). A
    // launch without the capability gets none: the ID is dropped. The body is
    // re-encoded only when the ID is set, preserving member order and bytes.
    let body = match request_id.filter(|_| request_abort && matches!(kind, Kind::Chat)) {
        Some(id) => match value.encode(&[("rid", &serde_json::Value::String(id))]) {
            Ok(encoded) => axum::body::Bytes::from(encoded),
            Err(_) => return failure(StatusCode::BAD_REQUEST),
        },
        None => body,
    };
    // The parsed tree and its retained raw reference are no longer needed;
    // release this proportional working memory before waiting for an engine.
    drop(value);
    let upstream = ingress
        .client
        .post(format!("http://{}{}", entry.target, kind.path()));
    let upstream = if keyed {
        upstream.bearer_auth(hex::encode(entry.native))
    } else {
        upstream
    };
    // ADR 0037 §6: the trace context only to an engine that traces.
    let upstream = match &trace.engine {
        Some(outbound) => {
            let upstream = upstream.header(keystone_trace::TRACEPARENT, &outbound.traceparent);
            match &outbound.tracestate {
                Some(state) => upstream.header(keystone_trace::TRACESTATE, state),
                None => upstream,
            }
        }
        None => upstream,
    };
    let response = match tokio::time::timeout(
        Duration::from_secs(900),
        upstream
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send(),
    )
    .await
    {
        Ok(Ok(response)) if response.status().is_success() => response,
        // SPEC §10 (found live 2026-09-24): the engine rejected the request as
        // invalid. Its answer is complete and nothing runs for it, so it is
        // relayed as `engine_rejected` with the engine's bounded message; a 502
        // would leave the router unable to tell it from an unverified failure.
        Ok(Ok(response))
            if keystone_adapters::forward::rejection_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_rejected",
                keystone_adapters::forward::rejection_message,
                false,
            )
            .await;
        }
        // SPEC §10 (amended 2026-10-17, found live): the engine's complete
        // error answer is relayed as `engine_error` with its status and bounded
        // message, so the router can tell it from a failure of this ingress.
        // Issue #350: llama.cpp's oversized-input embedding HTTP 500 refusal is
        // remapped to HTTP 400 `engine_rejected`.
        Ok(Ok(response))
            if keystone_adapters::forward::engine_error_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_error",
                keystone_adapters::forward::engine_error_message,
                matches!(kind, Kind::Embedding),
            )
            .await;
        }
        _ => return failure(StatusCode::BAD_GATEWAY),
    };
    let content = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !kind.relays(content) {
        return failure(StatusCode::BAD_GATEWAY);
    }
    entry.record(Mark::Headers, received);
    let builder = Response::builder()
        .status(response.status())
        .header(header::CONTENT_TYPE, content)
        .header(header::CACHE_CONTROL, "no-store");
    // ADR 0037 §3: the ingress span runs until the relayed body ends.
    let mut span = std::mem::take(&mut trace.span);
    span.set(Attr::HttpStatus(response.status().as_u16()));
    let span = StreamSpan(Some(span));
    // SPEC §17 (M80): first and last engine body byte, on the ingress clock. A
    // stream that fails or is dropped before its end records no last byte.
    // ADR 0036 §4, §10: every answer of 200, an embeddings answer of any size
    // included, is relayed unchanged as its bytes arrive, never read whole
    // and never capped; the router checks it and rewrites `model`. A cut
    // embeddings request stays open here because the router keeps reading
    // this body to its end (ADR 0036 §4): the engine connection closes only
    // when the answer ends or the router's connection goes away.
    let stream = futures::stream::unfold(
        (response.bytes_stream(), guard, false, span),
        move |(mut stream, guard, mut seen, mut span)| async move {
            let item = stream.next().await;
            match &item {
                Some(Ok(_)) if !seen => {
                    seen = true;
                    guard.entry.record(Mark::FirstByte, received);
                }
                Some(Err(_)) => span.end(Outcome::Failed),
                None => {
                    guard.entry.record(Mark::LastByte, received);
                    span.end(Outcome::Completed);
                }
                _ => {}
            }
            item.map(|item| (item, (stream, guard, seen, span)))
        },
    );
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| failure(StatusCode::BAD_GATEWAY))
}

/// ADR 0032 §2: the router's `X-Keystone-Request-Id`, if it sent one: `None`
/// without it, an error for a repeated or non-ULID value.
fn request_id(headers: &axum::http::HeaderMap) -> Result<Option<String>, ()> {
    let mut values = headers
        .get_all(keystone_adapters::forward::KEYSTONE_REQUEST_ID_HEADER)
        .iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ())?;
    if values.next().is_some() || !keystone_protocol::execution::is_request_id(value) {
        return Err(());
    }
    Ok(Some(value.to_owned()))
}

fn is_safe_video_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn video_launch_access(entry: &Entry) -> Option<bool> {
    entry
        .handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|(_, engine)| {
            (engine.api == keystone_config::effective::DeploymentApi::Videos)
                .then_some(engine.keyed)
        })
}

async fn forward_video_create(State(ingress): State<Arc<Ingress>>, request: Request) -> Response {
    let Ok(capacity) = ingress.capacity.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS);
    };
    let Ok(entry) = ingress.authorize_bearer(&request) else {
        return failure(StatusCode::FORBIDDEN);
    };
    let mut guard = InFlight {
        entry: entry.clone(),
        _capacity: capacity,
        _body: None,
    };
    let Some(keyed) = video_launch_access(&entry) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    let content_type = match request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        Some(ct)
            if ct.to_ascii_lowercase().starts_with("application/json")
                || ct.to_ascii_lowercase().starts_with("multipart/form-data") =>
        {
            ct.to_owned()
        }
        _ => return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    let (permit, wire_limit) = match ingress.reserve_body(&request) {
        Ok(reservation) => reservation,
        Err(refusal) => return refusal.into_response(),
    };
    let limit = permit.limit;
    guard._body = Some(permit);
    let body = match tokio::time::timeout(
        Duration::from_secs(30),
        read_body(request.into_body(), wire_limit),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(BodyReadError::TooLarge)) => return body_too_large(limit),
        Ok(Err(BodyReadError::Unavailable)) | Err(_) => return failure(StatusCode::BAD_REQUEST),
    };
    if !entry.open.load(Ordering::SeqCst) {
        return failure(StatusCode::FORBIDDEN);
    }
    let upstream = ingress
        .client
        .post(format!("http://{}/v1/videos", entry.target));
    let upstream = if keyed {
        upstream.bearer_auth(hex::encode(entry.native))
    } else {
        upstream
    };
    let response = match tokio::time::timeout(
        Duration::from_secs(60),
        upstream
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            .send(),
    )
    .await
    {
        Ok(Ok(response)) if response.status().is_success() => response,
        Ok(Ok(response))
            if keystone_adapters::forward::rejection_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_rejected",
                keystone_adapters::forward::rejection_message,
                false,
            )
            .await;
        }
        Ok(Ok(response))
            if keystone_adapters::forward::engine_error_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_error",
                keystone_adapters::forward::engine_error_message,
                false,
            )
            .await;
        }
        _ => return failure(StatusCode::BAD_GATEWAY),
    };
    relay_video_json(response, guard).await
}

async fn forward_video_status(
    State(ingress): State<Arc<Ingress>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    forward_video_control(ingress, request, Method::GET, &id).await
}

async fn forward_video_delete(
    State(ingress): State<Arc<Ingress>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    forward_video_control(ingress, request, Method::DELETE, &id).await
}

async fn forward_video_control(
    ingress: Arc<Ingress>,
    request: Request,
    method: Method,
    id: &str,
) -> Response {
    if !is_safe_video_id(id) {
        return failure(StatusCode::BAD_REQUEST);
    }
    let Ok(capacity) = ingress.capacity.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS);
    };
    let Ok(entry) = ingress.authorize_bearer(&request) else {
        return failure(StatusCode::FORBIDDEN);
    };
    let guard = InFlight {
        entry: entry.clone(),
        _capacity: capacity,
        _body: None,
    };
    let Some(keyed) = video_launch_access(&entry) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    let url = format!("http://{}/v1/videos/{id}", entry.target);
    let upstream = match method {
        Method::GET => ingress.client.get(url),
        Method::DELETE => ingress.client.delete(url),
        _ => return failure(StatusCode::METHOD_NOT_ALLOWED),
    };
    let upstream = if keyed {
        upstream.bearer_auth(hex::encode(entry.native))
    } else {
        upstream
    };
    let response = match tokio::time::timeout(Duration::from_secs(30), upstream.send()).await {
        Ok(Ok(response)) if response.status() == reqwest::StatusCode::NO_CONTENT => {
            return (
                StatusCode::NO_CONTENT,
                [(header::CACHE_CONTROL, "no-store")],
            )
                .into_response();
        }
        Ok(Ok(response)) if response.status().is_success() => response,
        Ok(Ok(response)) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({"error":{"code":"video_not_found","message":"video job not found on engine"}})),
            )
                .into_response();
        }
        Ok(Ok(response))
            if keystone_adapters::forward::rejection_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_rejected",
                keystone_adapters::forward::rejection_message,
                false,
            )
            .await;
        }
        Ok(Ok(response))
            if keystone_adapters::forward::engine_error_status(response.status().as_u16()) =>
        {
            return engine_answer(
                response,
                "engine_error",
                keystone_adapters::forward::engine_error_message,
                false,
            )
            .await;
        }
        _ => return failure(StatusCode::BAD_GATEWAY),
    };
    relay_video_json(response, guard).await
}

async fn forward_video_content(
    State(ingress): State<Arc<Ingress>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    if !is_safe_video_id(id.as_str()) {
        return failure(StatusCode::BAD_REQUEST);
    }
    let Ok(capacity) = ingress.capacity.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS);
    };
    let Ok(entry) = ingress.authorize_bearer(&request) else {
        return failure(StatusCode::FORBIDDEN);
    };
    let guard = InFlight {
        entry: entry.clone(),
        _capacity: capacity,
        _body: None,
    };
    let Some(keyed) = video_launch_access(&entry) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    let upstream = ingress
        .client
        .get(format!("http://{}/v1/videos/{id}/content", entry.target));
    let upstream = if keyed {
        upstream.bearer_auth(hex::encode(entry.native))
    } else {
        upstream
    };
    let response = match tokio::time::timeout(Duration::from_secs(60), upstream.send()).await {
        Ok(Ok(response)) if response.status().is_success() => response,
        Ok(Ok(response)) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({"error":{"code":"video_not_found","message":"video artifact not found on engine"}})),
            )
                .into_response();
        }
        _ => return failure(StatusCode::BAD_GATEWAY),
    };
    let content = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp4");
    let lower = content.to_ascii_lowercase();
    if !(lower.starts_with("video/") || lower.starts_with("application/octet-stream")) {
        return failure(StatusCode::BAD_GATEWAY);
    }
    let mut builder = Response::builder()
        .status(response.status())
        .header(header::CONTENT_TYPE, content)
        .header(header::CACHE_CONTROL, "no-store");
    if let Some(len) = response.content_length() {
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
    }
    let stream = futures::stream::unfold(
        (response.bytes_stream(), guard),
        move |(mut stream, guard)| async move {
            let item = stream.next().await;
            item.map(|item| (item, (stream, guard)))
        },
    );
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| failure(StatusCode::BAD_GATEWAY))
}

async fn relay_video_json(response: reqwest::Response, guard: InFlight) -> Response {
    let content = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content.to_ascii_lowercase().starts_with("application/json") {
        return failure(StatusCode::BAD_GATEWAY);
    }
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::OK);
    let body = match tokio::time::timeout(Duration::from_secs(15), response.bytes()).await {
        Ok(Ok(bytes)) if bytes.len() <= 1024 * 1024 => bytes,
        _ => return failure(StatusCode::BAD_GATEWAY),
    };
    drop(guard);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap_or_else(|_| failure(StatusCode::BAD_GATEWAY))
}
