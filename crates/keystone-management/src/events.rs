//! Bounded durable replay; event notifications are not required for continuity.
use crate::{error, AppState, StoreSnapshotSource};
use axum::{
    extract::{Request, State},
    http::StatusCode,
    response::{sse::Event, IntoResponse, Response, Sse},
};
use keystone_store::events::{EventPage, EventReadError, ManagementEvent};
use serde_json::{Map, Value};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// Providers perform bounded durable reads only. Store replay may prune event
/// retention transactionally, but must not modify lifecycle state.
pub trait EventSource: Send + Sync + 'static {
    fn events_after(&self, after: Option<&str>, limit: usize) -> Result<EventPage, EventReadError>;
}
impl EventSource for StoreSnapshotSource {
    fn events_after(&self, after: Option<&str>, limit: usize) -> Result<EventPage, EventReadError> {
        self.store
            .lock()
            .map_err(|_| EventReadError::InvalidLimit)?
            .events_after(after, limit)
    }
}

/// Upper bounds are enforced at router construction. A finite lifetime forces
/// fresh authentication on reconnect, and a revoked session's stream ends at
/// once (ADR 0040 §6).
#[derive(Clone)]
pub struct EventStreamOptions {
    pub max_streams: usize,
    pub page_size: usize,
    pub page_bytes: usize,
    pub channel_capacity: usize,
    pub poll_interval: Duration,
    pub heartbeat_interval: Duration,
    pub send_timeout: Duration,
    pub lifetime: Duration,
}
impl Default for EventStreamOptions {
    fn default() -> Self {
        Self {
            max_streams: 16,
            page_size: 64,
            page_bytes: 256 * 1024,
            channel_capacity: 8,
            poll_interval: Duration::from_millis(250),
            heartbeat_interval: Duration::from_secs(15),
            send_timeout: Duration::from_secs(5),
            lifetime: Duration::from_secs(300),
        }
    }
}
impl EventStreamOptions {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.max_streams == 0
            || self.max_streams > 16
            || self.page_size == 0
            || self.page_size > 64
            || self.page_bytes == 0
            || self.page_bytes > 256 * 1024
            || self.channel_capacity == 0
            || self.channel_capacity > 8
            || self.poll_interval.is_zero()
            || self.poll_interval > Duration::from_secs(15)
            || self.heartbeat_interval.is_zero()
            || self.heartbeat_interval > Duration::from_secs(60)
            || self.send_timeout.is_zero()
            || self.send_timeout > Duration::from_secs(5)
            || self.lifetime.is_zero()
            || self.lifetime > Duration::from_secs(300)
        {
            return Err("invalid event stream limits");
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Invalid,
    InvalidRequest,
    ScopeRefused,
    Expired,
    Internal,
    Busy,
}
impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::Invalid => "invalid_cursor",
            Self::InvalidRequest => "invalid_request",
            Self::ScopeRefused => "desktop_scope_refused",
            Self::Expired => "cursor_expired",
            Self::Internal => "internal",
            Self::Busy => "queue_full",
        }
    }
    fn response(self) -> Response {
        error(
            match self {
                Self::Invalid | Self::InvalidRequest => StatusCode::BAD_REQUEST,
                Self::ScopeRefused => StatusCode::FORBIDDEN,
                Self::Expired => StatusCode::GONE,
                Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                Self::Busy => StatusCode::TOO_MANY_REQUESTS,
            },
            self.code(),
            matches!(self, Self::Busy),
        )
    }
    fn terminal(self) -> Event {
        Event::default().event("management_stream_error").data(serde_json::json!({"api_version":"1","error":{"code":self.code(),"resnapshot_required":matches!(self, Self::Expired),"retryable":matches!(self, Self::Busy)}}).to_string())
    }
}
impl From<EventReadError> for Failure {
    fn from(value: EventReadError) -> Self {
        match value {
            EventReadError::MalformedCursor | EventReadError::FutureCursor => Self::Invalid,
            EventReadError::ExpiredCursor | EventReadError::WrongIncarnation => Self::Expired,
            _ => Self::Internal,
        }
    }
}

fn cursor(value: &str) -> Result<(String, i64), Failure> {
    if value.len() > 46 {
        return Err(Failure::Invalid);
    }
    let (incarnation, sequence) = value.split_once(':').ok_or(Failure::Invalid)?;
    if incarnation.len() != 26
        || incarnation.parse::<ulid::Ulid>().is_err()
        || sequence.is_empty()
        || !sequence.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Failure::Invalid);
    }
    let sequence = sequence.parse::<i64>().map_err(|_| Failure::Invalid)?;
    Ok((incarnation.to_owned(), sequence))
}

// Decode percent escapes strictly; '+' is not part of the cursor grammar.
fn decode(value: &str) -> Result<String, Failure> {
    if value.len() > 138 {
        return Err(Failure::Invalid);
    }
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = input
                .next()
                .and_then(|v| (v as char).to_digit(16))
                .ok_or(Failure::Invalid)?;
            let low = input
                .next()
                .and_then(|v| (v as char).to_digit(16))
                .ok_or(Failure::Invalid)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).map_err(|_| Failure::Invalid)
}
#[derive(Clone, Copy)]
enum View {
    Raw,
    Desktop,
}

fn view_permitted(scoped: bool, view: View) -> Result<(), Failure> {
    if scoped && matches!(view, View::Raw) {
        Err(Failure::ScopeRefused)
    } else {
        Ok(())
    }
}

fn requested_cursor(request: &Request) -> Result<(Option<String>, View), Failure> {
    let mut query_cursor = None;
    let mut query_view = None;
    if let Some(query) = request.uri().query() {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').ok_or(Failure::Invalid)?;
            match decode(key)?.as_str() {
                "after" if query_cursor.is_none() => query_cursor = Some(decode(value)?),
                "view" if query_view.is_none() => query_view = Some(decode(value)?),
                _ => return Err(Failure::Invalid),
            }
        }
    }
    let view = match query_view.as_deref() {
        None => View::Raw,
        Some("desktop") => View::Desktop,
        Some(_) => return Err(Failure::InvalidRequest),
    };
    let mut headers = request.headers().get_all("last-event-id").iter();
    let header = headers
        .next()
        .map(|h| h.to_str().map(str::to_owned).map_err(|_| Failure::Invalid))
        .transpose()?;
    if headers.next().is_some() {
        return Err(Failure::Invalid);
    }
    if let (Some(query), Some(header)) = (&query_cursor, &header) {
        if query != header {
            return Err(Failure::Invalid);
        }
    }
    let result = query_cursor.or(header);
    if let Some(value) = &result {
        cursor(value)?;
    }
    Ok((result, view))
}

struct Page {
    events: Vec<(String, Event)>,
    empty_cursor: String,
}
async fn read(
    state: &Arc<AppState>,
    reads: &Arc<tokio::sync::Semaphore>,
    after: Option<String>,
    view: View,
) -> Result<Page, Failure> {
    let permit = reads
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::Busy)?;
    let source = state.events.clone().ok_or(Failure::Internal)?;
    let options = state.event_options.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let page = source
            .events_after(after.as_deref(), options.page_size)
            .map_err(Failure::from)?;
        project_page(page, after.as_deref(), &options, view)
    })
    .await
    .map_err(|_| Failure::Internal)?
}

pub(crate) async fn subscribe(State(state): State<Arc<AppState>>, request: Request) -> Response {
    // ADR 0040 §6: the composition resolved the principal; a session's
    // stream ends when the session is revoked.
    let Some(principal) = request
        .extensions()
        .get::<crate::ui_sessions::Principal>()
        .cloned()
    else {
        return error(StatusCode::UNAUTHORIZED, "unauthenticated", false);
    };
    let (after, view) = match requested_cursor(&request) {
        Ok(v) => v,
        Err(e) => return e.response(),
    };
    if let Err(error) = view_permitted(principal.desktop_scope().is_some(), view) {
        return error.response();
    }
    // ADR 0046 M2: a grant holds at most two streams and draws on its own
    // stream and read budgets, never the admin and session ones.
    let desktop = principal.desktop_scope().is_some();
    let reads = state.reads_for(desktop);
    let grant_permit = match &principal {
        crate::ui_sessions::Principal::Desktop(grant) => {
            if let Err(limit) = grant.attempt(crate::desktop_grants::Attempt::Stream) {
                return limit.response();
            }
            let Some(permit) = grant.stream_permit() else {
                return Failure::Busy.response();
            };
            Some(permit)
        }
        _ => None,
    };
    let stream_permit = match state.streams_for(desktop).try_acquire_owned() {
        Ok(v) => (v, grant_permit),
        Err(_) => return Failure::Busy.response(),
    };
    let options = state.event_options.clone();
    let deadline = tokio::time::Instant::now() + options.lifetime;
    let first = tokio::select! {
        biased;
        _ = principal.revoked() => return error(StatusCode::UNAUTHORIZED, "unauthenticated", false),
        result = tokio::time::timeout_at(deadline, read(&state, &reads, after, view)) => match result {
            Ok(Ok(page)) => page,
            Ok(Err(e)) => return e.response(),
            Err(_) => return Failure::Busy.response(),
        },
    };
    let (tx, rx) = mpsc::channel(options.channel_capacity);
    tokio::spawn(async move {
        // Client drop wakes closed(); expiry/slow sends also free stream capacity.
        // Blocking workers independently retain read capacity until completion.
        let _stream_permit = stream_permit;
        let work = follow(state, reads, first, &tx, view);
        tokio::select! {
            _ = tx.closed() => {},
            _ = tokio::time::sleep_until(deadline) => {},
            _ = principal.revoked() => {},
            _ = work => {},
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|event| (Ok::<_, Infallible>(event), rx))
    });
    Sse::new(stream).into_response()
}

async fn send(tx: &mpsc::Sender<Event>, event: Event, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, tx.send(event)).await,
        Ok(Ok(()))
    )
}
async fn follow(
    state: Arc<AppState>,
    reads: Arc<tokio::sync::Semaphore>,
    mut page: Page,
    tx: &mpsc::Sender<Event>,
    view: View,
) {
    let options = &state.event_options;
    let mut heartbeat = tokio::time::Instant::now() + options.heartbeat_interval;
    loop {
        let was_empty = page.events.is_empty();
        let mut after = page.empty_cursor;
        for (id, event) in page.events {
            if !send(tx, event, options.send_timeout).await {
                return;
            }
            after = id;
        }
        if was_empty {
            tokio::time::sleep(options.poll_interval).await;
            if tokio::time::Instant::now() >= heartbeat {
                if !send(
                    tx,
                    Event::default().comment("heartbeat"),
                    options.send_timeout,
                )
                .await
                {
                    return;
                }
                heartbeat = tokio::time::Instant::now() + options.heartbeat_interval;
            }
        }
        match read(&state, &reads, Some(after), view).await {
            Ok(next) => page = next,
            Err(error) => {
                send(tx, error.terminal(), options.send_timeout).await;
                return;
            }
        }
    }
}

fn project_page(
    page: EventPage,
    after: Option<&str>,
    options: &EventStreamOptions,
    view: View,
) -> Result<Page, Failure> {
    if page.events.len() > options.page_size {
        return Err(Failure::Internal);
    }
    let high = page.high_water.to_string();
    cursor(&high).map_err(|_| Failure::Internal)?;
    let mut previous = match after {
        Some(after) => {
            let (incarnation, sequence) = cursor(after)?;
            if incarnation != page.high_water.incarnation || sequence > page.high_water.sequence {
                return Err(Failure::Internal);
            }
            sequence
        }
        None => 0,
    };
    let mut bytes = 0usize;
    let mut events = Vec::with_capacity(page.events.len());
    for event in page.events {
        if event.cursor.incarnation != page.high_water.incarnation
            || event.cursor.sequence <= previous
            || event.cursor.sequence > page.high_water.sequence
        {
            return Err(Failure::Internal);
        }
        previous = event.cursor.sequence;
        let id = event.cursor.to_string();
        // P4: never inspect raw payloads for desktop credentials. Even an
        // unknown future kind carries only the cursor already in status.
        let (kind, data) = match view {
            View::Raw => (event.kind.as_str(), project(&event)?),
            View::Desktop => (
                "desktop_changed",
                serde_json::json!({"api_version":"1","cursor":id}).to_string(),
            ),
        };
        bytes = bytes
            .checked_add(data.len() + id.len() + kind.len() + 32)
            .ok_or(Failure::Internal)?;
        if bytes > options.page_bytes {
            return Err(Failure::Internal);
        }
        events.push((id.clone(), Event::default().id(id).event(kind).data(data)));
    }
    Ok(Page {
        events,
        empty_cursor: high,
    })
}

// Value alone accepts repeated keys by overwriting earlier values. Reject those
// corrupt records explicitly before applying the closed, scalar field schema.
fn unique_object(input: &str) -> Result<Map<String, Value>, Failure> {
    struct Object;
    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Map<String, Value>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("object with unique fields")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut result = Map::new();
            while let Some((key, value)) = access.next_entry::<String, Value>()? {
                if result.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate field"));
                }
            }
            Ok(result)
        }
    }
    let mut decoder = serde_json::Deserializer::from_str(input);
    let object = serde::Deserializer::deserialize_map(&mut decoder, Object)
        .map_err(|_| Failure::Internal)?;
    decoder.end().map_err(|_| Failure::Internal)?;
    Ok(object)
}
/// How one projected payload field is validated and rendered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    /// A ULID identifier, rendered as is.
    Id,
    /// A ULID or null when a request did not create an operation.
    OptionalId,
    KeyId,
    KeyName,
    KeyActor,
    KeyAction,
    /// A non-negative integer, rendered as a decimal string.
    Number,
    /// A non-negative integer or null for a deployment-wide request.
    OptionalNumber,
    DesktopAction,
    DesktopOutcome,
    DesktopPrincipal,
    /// `committed_epoch`: null or a positive integer, per the transition.
    Epoch,
    /// The step transition, which must match the event kind.
    Transition,
    /// The switch phase, which must match the event kind.
    Phase,
    /// A bounded token (host name, profile name, digest, victim).
    Token,
    /// A bounded token or null.
    OptionalToken,
    /// A bounded list of tokens.
    Tokens,
    /// Bounded free text.
    Text,
    /// ADR 0033 §14: one of the closed reasons LMCache is off.
    LmcacheReason,
    /// ADR 0036 §6: a finite, non-negative distance or tolerance.
    NonNegativeReal,
    /// Different embedding dimensions have no defined relative distance.
    OptionalNonNegativeReal,
    /// ADR 0036 EM4: the closed comparison verdict, pass or fail.
    CanaryVerdict,
}

const STEP_FIELDS: &[(&str, Field)] = &[
    ("transition", Field::Transition),
    ("operation_id", Field::Id),
    ("deployment_id", Field::Id),
    ("step_id", Field::Id),
    ("session_epoch", Field::Number),
    ("committed_epoch", Field::Epoch),
];

/// The transition a step kind carries, and whether it commits an epoch.
fn step_transition(kind: &str) -> Option<(&'static str, bool)> {
    Some(match kind {
        "initialize_accepted" => ("accepted", false),
        "initialize_armed" => ("armed", false),
        "owned_launch_associated" => ("owned_launch_associated", false),
        "ready_committed" => ("ready", true),
        "initialize_uncertain" => ("uncertain", false),
        "initialize_expired_unarmed" => ("expired_unarmed", false),
        // SPEC §6: a failed launch released against gone evidence (G1 remote too).
        "initialize_failed_released" => ("launch_failed", true),
        // SPEC §6.3 / T10: initialization stopped on verified exit, not failed.
        "initialize_stopped_released" => ("launch_stopped", true),
        "ordinary_cleanup_accepted" => ("cleanup_accepted", false),
        "ordinary_cleanup_armed" => ("cleanup_armed", false),
        "ordinary_cleanup_completed" => ("cleanup_completed", true),
        "ordinary_cleanup_expired_unarmed" => ("cleanup_expired_unarmed", false),
        "ordinary_unarmed_stop_accepted" => ("unarmed_stop_accepted", false),
        "ordinary_unarmed_stop_completed" => ("unarmed_stop_completed", false),
        // SPEC §§6.1, 6.3, 9.1 (W5): park and restore steps. A completion or a
        // refusal commits the ledger epoch; every other stage commits nothing.
        "park_accepted" => ("park_accepted", false),
        "park_armed" => ("park_armed", false),
        "parked_committed" => ("parked", true),
        "park_refused" => ("park_refused", true),
        "park_uncertain" => ("park_uncertain", false),
        "restore_accepted" => ("restore_accepted", false),
        "restore_armed" => ("restore_armed", false),
        "restored_committed" => ("restored", true),
        "restore_refused" => ("restore_refused", true),
        "restore_uncertain" => ("restore_uncertain", false),
        "residency_cancelled" => ("cancelled", false),
        _ => return None,
    })
}

fn token(value: &Value) -> Result<Value, Failure> {
    let text = value.as_str().ok_or(Failure::Internal)?;
    if text.is_empty()
        || text.len() > 256
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
    {
        return Err(Failure::Internal);
    }
    Ok(value.clone())
}

// SPEC §16.5 / ADR 0025 §1: expose the observed capacity and revised limits,
// preserving the event API's closed fields and lossless integer strings.
fn policy_memory_changes(value: &Value) -> Result<Value, Failure> {
    let changes = value.as_array().ok_or(Failure::Internal)?;
    if changes.len() > 256 {
        return Err(Failure::Internal);
    }
    let mut projected = Vec::with_capacity(changes.len());
    let mut domains = std::collections::BTreeSet::new();
    for change in changes {
        let change = change.as_object().ok_or(Failure::Internal)?;
        if change.len() != 6 {
            return Err(Failure::Internal);
        }
        // Domain names follow the resource-policy contract, not the event
        // token's 256-byte bound; the whole payload is already capped at 16 KiB.
        let domain = change
            .get("domain")
            .and_then(Value::as_str)
            .filter(|domain| !domain.is_empty())
            .ok_or(Failure::Internal)?;
        if !domains.insert(domain) {
            return Err(Failure::Internal);
        }
        let mut output = Map::new();
        output.insert("domain".into(), Value::String(domain.into()));
        for field in [
            "observed_capacity_bytes",
            "previous_managed_limit_bytes",
            "previous_free_reserve_bytes",
            "managed_limit_bytes",
            "free_reserve_bytes",
        ] {
            let bytes = change
                .get(field)
                .and_then(Value::as_i64)
                .filter(|bytes| *bytes >= 0)
                .ok_or(Failure::Internal)?;
            output.insert(field.into(), Value::String(bytes.to_string()));
        }
        projected.push(Value::Object(output));
    }
    Ok(Value::Array(projected))
}

// SPEC §14: events are a required management operation. Every kind the store
// journals (`keystone_store::events::EventMetadata`) has a closed field schema
// here; a kind without one is corruption, and the stream reports it as such.
fn project(event: &ManagementEvent) -> Result<String, Failure> {
    if event.payload_json.len() > 16 * 1024 || event.recorded_at_ms < 0 {
        return Err(Failure::Internal);
    }
    let mut input = unique_object(&event.payload_json)?;
    if input.get("version").and_then(Value::as_str) != Some("1") {
        return Err(Failure::Internal);
    }
    use Field::{
        CanaryVerdict, Id, LmcacheReason, NonNegativeReal, Number, OptionalNonNegativeReal,
        OptionalToken, Phase, Text, Token, Tokens,
    };
    // Absent in historical records and queue-only updates. No other event
    // kind may carry this optional field.
    let memory_changes = if event.kind == "host_resource_policy_updated" {
        input.remove("memory_changes")
    } else {
        None
    };
    let memory_share_total_change = if event.kind == "managed_configuration_accepted" {
        input.remove("memory_share_total_change")
    } else {
        None
    };
    let step = step_transition(event.kind.as_str());
    let switch_phase = event.kind.strip_prefix("switch_").filter(|phase| {
        matches!(
            *phase,
            "planned" | "admission_closed" | "released" | "completed" | "failed"
        )
    });
    let fields: &[(&str, Field)] = match event.kind.as_str() {
        // ADR 0046 / T61: admin activity retains the named grant and honest
        // request outcome. Desktop streams bypass this payload projection.
        "operation_command_accepted" => &[
            ("principal_id", Field::DesktopPrincipal),
            ("operation_id", Id),
            ("deployment_id", Id),
        ],
        "desktop_action_requested" | "desktop_action_accepted" | "desktop_action_refused" => &[
            ("grant_id", Id),
            ("grant_name", Text),
            ("deployment_id", Id),
            ("instance_index", Field::OptionalNumber),
            ("action", Field::DesktopAction),
            ("idempotency_key", Text),
            ("outcome", Field::DesktopOutcome),
            ("operation_id", Field::OptionalId),
        ],
        // SPEC §§10, 13.3, ADR 0040: transport diagnostics are role-log
        // events, not durable management events or part of the web vocabulary.
        // Fail closed if one is ever supplied by an event source.
        "inference_forward_failed" => return Err(Failure::Internal),
        _ if step.is_some() => STEP_FIELDS,
        _ if switch_phase.is_some() => &[
            ("phase", Phase),
            ("switch_id", Token),
            ("target_deployment", Id),
            ("host", OptionalToken),
            ("victims", Tokens),
            ("detail", Text),
        ],
        "coordinator_session_started" => &[("session_epoch", Number)],
        "managed_configuration_accepted" => &[
            ("operation_id", Id),
            ("deployment_id", Id),
            ("revision", Number),
            ("generation", Number),
            ("session_epoch", Number),
        ],
        // SPEC §6.3 (W6): routes and instances removed after verified cleanup.
        "deployment_deleted" => &[
            ("operation_id", Id),
            ("deployment_id", Id),
            ("revision", Number),
            ("session_epoch", Number),
        ],
        "host_resource_policy_bootstrapped" => &[
            ("revision", Number),
            ("ledger_epoch", Number),
            ("session_epoch", Number),
        ],
        "host_resource_policy_updated" => &[
            ("operation_id", Id),
            ("previous_revision", Number),
            ("current_revision", Number),
            ("ledger_epoch", Number),
            ("session_epoch", Number),
        ],
        // ADR 0019: a generated policy replaced for a changed machine shape.
        "host_resource_policy_migrated" => &[
            ("previous_revision", Number),
            ("current_revision", Number),
            ("ledger_epoch", Number),
            ("session_epoch", Number),
        ],
        // ADR 0008: drift evidence a host reported; bounded tokens only.
        "installation_drift_flagged" => &[
            ("host_id", Token),
            ("installation", Token),
            ("registered_digest", Token),
            ("observed_digest", Token),
        ],
        // ADR 0050: publish only the key's public identity and the actor class.
        "inference_key_created" | "inference_key_revoked"
            if input.get("actor").and_then(Value::as_str) == Some("desktop_grant") =>
        {
            &[
                ("key_id", Field::KeyId),
                ("name", Field::KeyName),
                ("actor", Field::KeyActor),
                ("action", Field::KeyAction),
                ("grant_id", Id),
                ("grant_name", Text),
            ]
        }
        "inference_key_created" | "inference_key_revoked" => &[
            ("key_id", Field::KeyId),
            ("name", Field::KeyName),
            ("actor", Field::KeyActor),
            ("action", Field::KeyAction),
        ],
        // SPEC §§4.1, 13.3: an administrator revoked a host identity.
        "host_revoked" => &[("host_id", Token), ("host_name", Token)],
        // ADR 0016: a revoked host was invited to, and did, re-enroll under
        // its same identity.
        "host_recovery_invited" => &[
            ("host_id", Token),
            ("host_name", Token),
            ("expires_unix", Number),
        ],
        "host_recovered" => &[("host_id", Token), ("host_name", Token)],
        // SPEC §4.3: an abandoned drain intent expired after its deadline.
        "host_drain_intent_expired" => &[
            ("host_id", Token),
            ("drain_key", Token),
            ("deadline_ms", Number),
        ],
        // SPEC §10 (amended 2026-10-01): cancelling leases closed on the
        // engine's quiescence after a client hung up.
        "request_cancellation_acknowledged" => &[
            ("deployment_id", Id),
            ("binding_id", Token),
            ("count", Number),
            ("receipt", Text),
        ],
        // ADR 0033 §§8, 9, 14: LMCache off for one launch, once per launch
        // and reason; the detail is bounded and redacted by the store.
        "lmcache_off" => &[
            ("deployment_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("binding_id", Token),
            ("host_id", Token),
            ("reason", LmcacheReason),
            ("detail", Text),
        ],
        // ADR 0033 §3: a launch's LMCache server exited while its engine
        // served.
        "lmcache_server_exited" => &[
            ("deployment_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("binding_id", Token),
            ("host_id", Token),
            ("detail", Text),
        ],
        // ADR 0034 §3a, §6: a `lmcache: required` launch runs LMCache
        // uncertified; §4: a launch's automatic pool is short of one full
        // context or was shrunk to the room left. Once per launch each.
        "lmcache_uncertified" | "lmcache_pool_short" => &[
            ("deployment_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("binding_id", Token),
            ("host_id", Token),
            ("detail", Text),
        ],
        // ADR 0032 §7: an instance restarted because requests held until its
        // next stop alone filled the deployment's limit; its stop settles them.
        "instance_restarted_for_held_requests" => &[
            ("deployment_id", Id),
            ("operation_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("count", Number),
        ],
        // ADR 0036 §6, EM4, SPEC §14: expose the comparison, not the
        // reference vector, input or any launch credential, through the stream.
        "embedding_canary_checked" => &[
            ("deployment_id", Id),
            ("operation_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("incarnation", Token),
            ("reference_generation", Number),
            ("reference_incarnation", Token),
            ("probe_kind", Token),
            ("probe_version", Number),
            ("reference_dimension", Number),
            ("observed_dimension", Number),
            ("relative_distance", OptionalNonNegativeReal),
            ("tolerance", NonNegativeReal),
            ("verdict", CanaryVerdict),
        ],
        // ADR 0035 §1a: a `topology: auto` instance started on another
        // tensor-parallel size than its previous launch, on these GPUs.
        "topology_auto_changed" => &[
            ("deployment_id", Id),
            ("instance_index", Number),
            ("generation", Number),
            ("host_id", Token),
            ("previous_tensor_parallel", Number),
            ("tensor_parallel", Number),
            ("devices", Tokens),
        ],
        _ => return Err(Failure::Internal),
    };
    if input.len() != fields.len() + 1 {
        return Err(Failure::Internal);
    }
    let mut payload = Map::new();
    for &(field, kind) in fields {
        let value = input.get(field).ok_or(Failure::Internal)?;
        let projected = match kind {
            Field::OptionalId if value.is_null() => Value::Null,
            Field::Id | Field::OptionalId => {
                let id = value.as_str().ok_or(Failure::Internal)?;
                if id.len() != 26 || id.parse::<ulid::Ulid>().is_err() {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::KeyId | Field::KeyName | Field::KeyActor | Field::KeyAction => {
                let text = value.as_str().ok_or(Failure::Internal)?;
                let valid = match kind {
                    Field::KeyId => keystone_store::inference_keys::valid_id(text),
                    Field::KeyName => keystone_store::inference_keys::valid_name(text),
                    Field::KeyActor => {
                        matches!(text, "administrator" | "browser_session" | "desktop_grant")
                    }
                    _ => matches!(
                        (event.kind.as_str(), text),
                        ("inference_key_created", "create") | ("inference_key_revoked", "revoke")
                    ),
                };
                if !valid {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::Transition => {
                if value.as_str() != step.map(|(transition, _)| transition) {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::Phase => {
                if value.as_str() != switch_phase {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::Epoch => {
                let committed = step.is_some_and(|(_, committed)| committed);
                if committed == value.is_null() || value.as_u64() == Some(0) {
                    return Err(Failure::Internal);
                }
                if value.is_null() {
                    Value::Null
                } else {
                    Value::String(value.as_u64().ok_or(Failure::Internal)?.to_string())
                }
            }
            Field::OptionalNumber if value.is_null() => Value::Null,
            Field::Number | Field::OptionalNumber => {
                let number = value.as_u64().ok_or(Failure::Internal)?;
                if field != "ledger_epoch" && number > i64::MAX as u64 {
                    return Err(Failure::Internal);
                }
                Value::String(number.to_string())
            }
            Field::OptionalNonNegativeReal if value.is_null() => Value::Null,
            Field::NonNegativeReal | Field::OptionalNonNegativeReal => {
                let number = value.as_f64().ok_or(Failure::Internal)?;
                if !number.is_finite() || number < 0.0 {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::CanaryVerdict => {
                if !matches!(value.as_str(), Some("pass" | "fail")) {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::DesktopAction => {
                if !matches!(value.as_str(), Some("start" | "park" | "stop" | "delete")) {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::DesktopOutcome => {
                if value.as_str() != event.kind.strip_prefix("desktop_action_") {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::DesktopPrincipal => {
                let grant = value
                    .as_str()
                    .and_then(|principal| principal.strip_prefix("desktop:"))
                    .ok_or(Failure::Internal)?;
                if !grant
                    .parse::<ulid::Ulid>()
                    .is_ok_and(|id| id.to_string() == grant)
                {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::Token => token(value)?,
            Field::OptionalToken if value.is_null() => Value::Null,
            Field::OptionalToken => token(value)?,
            Field::Tokens => {
                let items = value.as_array().ok_or(Failure::Internal)?;
                if items.len() > 256 {
                    return Err(Failure::Internal);
                }
                Value::Array(items.iter().map(token).collect::<Result<_, _>>()?)
            }
            Field::Text => {
                let text = value.as_str().ok_or(Failure::Internal)?;
                if text.chars().count() > 512 {
                    return Err(Failure::Internal);
                }
                value.clone()
            }
            Field::LmcacheReason => {
                value
                    .as_str()
                    .and_then(keystone_config::lmcache::LmcacheOffReason::parse)
                    .ok_or(Failure::Internal)?;
                value.clone()
            }
        };
        payload.insert(field.to_owned(), projected);
    }
    if let Some(changes) = memory_changes {
        payload.insert("memory_changes".into(), policy_memory_changes(&changes)?);
    }
    if let Some(change) = memory_share_total_change {
        let change = change
            .as_object()
            .filter(|change| change.len() == 2)
            .ok_or(Failure::Internal)?;
        let mut projected = Map::new();
        for field in ["previous_total_bytes", "total_bytes"] {
            let bytes = change
                .get(field)
                .and_then(Value::as_i64)
                .filter(|bytes| *bytes > 0)
                .ok_or(Failure::Internal)?;
            projected.insert(field.into(), Value::String(bytes.to_string()));
        }
        if projected["previous_total_bytes"] == projected["total_bytes"] {
            return Err(Failure::Internal);
        }
        payload.insert("memory_share_total_change".into(), Value::Object(projected));
    }
    // The indexed columns must agree with the payload they were written from.
    let deployment_field = if switch_phase.is_some() {
        "target_deployment"
    } else {
        "deployment_id"
    };
    for (field, column) in [
        (deployment_field, &event.deployment_id),
        ("operation_id", &event.operation_id),
    ] {
        if input.get(field).and_then(Value::as_str) != column.as_deref() {
            return Err(Failure::Internal);
        }
    }
    Ok(serde_json::json!({"api_version":"1", "recorded_at_ms":event.recorded_at_ms.to_string(), "deployment_id":event.deployment_id, "operation_id":event.operation_id, "payload":payload}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // T61: a grant confined to the desktop vocabulary may open the filtered
    // view only; the admin token and sessions may open either.
    #[test]
    fn t61_scoped_principals_reach_only_the_desktop_view() {
        assert!(view_permitted(true, View::Desktop).is_ok());
        assert!(matches!(
            view_permitted(true, View::Raw),
            Err(Failure::ScopeRefused)
        ));
        assert!(view_permitted(false, View::Raw).is_ok());
        assert!(view_permitted(false, View::Desktop).is_ok());
        assert_eq!(Failure::ScopeRefused.code(), "desktop_scope_refused");
        assert_eq!(
            Failure::ScopeRefused.response().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(Failure::InvalidRequest.code(), "invalid_request");
    }

    // T61 / ADR 0046: the receipt's durable actor link is admin-only, even
    // when there is no separate desktop_action_accepted outcome event.
    #[tokio::test]
    async fn t61_operation_actor_projects_to_admin_and_only_a_desktop_dirty_hint() {
        let id = "01BX5ZZKBKACTAV9WEVGEMMVRZ";
        let operation = "01BX5ZZKBKACTAV9WEVGEMMVS0";
        let principal = format!("desktop:{id}");
        let event = ManagementEvent {
            cursor: keystone_store::events::EventCursor {
                incarnation: id.into(),
                sequence: 1,
            },
            recorded_at_ms: 1,
            kind: "operation_command_accepted".into(),
            deployment_id: Some(id.into()),
            operation_id: Some(operation.into()),
            payload_json: serde_json::json!({
                "version": "1",
                "principal_id": principal,
                "operation_id": operation,
                "deployment_id": id,
            })
            .to_string(),
        };
        let admin: Value = serde_json::from_str(&project(&event).ok().unwrap()).unwrap();
        assert_eq!(admin["payload"]["principal_id"], principal);
        assert_eq!(admin["payload"]["operation_id"], operation);
        assert_eq!(admin["operation_id"], operation);
        assert_eq!(admin["payload"].as_object().unwrap().len(), 3);

        let page = project_page(
            EventPage {
                high_water: event.cursor.clone(),
                events: vec![event.clone()],
            },
            None,
            &EventStreamOptions::default(),
            View::Desktop,
        )
        .ok()
        .unwrap();
        let stream = futures::stream::iter(
            page.events
                .into_iter()
                .map(|(_, frame)| Ok::<_, Infallible>(frame)),
        );
        let response = Sse::new(stream).into_response();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let data = body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(data).unwrap(),
            serde_json::json!({"api_version":"1","cursor":format!("{id}:1")})
        );
        assert!(body.contains("event: desktop_changed"));
        assert!(!body.contains("principal"));
        assert!(!body.contains(operation));

        for invalid in [
            serde_json::json!({"principal_id":"local"}),
            serde_json::json!({"principal_id":"desktop:not-an-id"}),
            serde_json::json!({"grant_name":"Panel"}),
            serde_json::json!({"operation_id":id}),
        ] {
            let mut corrupt = event.clone();
            let mut payload: Value = serde_json::from_str(&corrupt.payload_json).unwrap();
            for (key, value) in invalid.as_object().unwrap() {
                payload[key] = value.clone();
            }
            corrupt.payload_json = payload.to_string();
            assert!(project(&corrupt).is_err());
        }
    }
}
