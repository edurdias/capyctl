//! ADR 0040 §§2–4: one composition point authorizes every management route.
//!
//! [`compose`] merges a role's management routers under one outer layer. The
//! layer resolves the principal, the admin token or a browser session, and
//! stores it in the request's extensions, where every router's own
//! `authenticate` layer reads it. It refuses unauthenticated requests, except
//! the session exchange. [`standalone`] and [`server`] are the two roles'
//! compositions, so tests build exactly what the roles serve.
use crate::{
    actions::OwnedActionSource,
    drain::HostPresence,
    engine_log::EngineLogSource,
    error,
    hosts::StandaloneHost,
    inference_listener::InferenceListenerView,
    metrics::{LatencySource, LoadSource},
    ui_sessions::{self, Principal, SessionVerifier, SESSION_COOKIE},
};
use axum::{
    extract::{
        connect_info::{Connected, MockConnectInfo},
        ConnectInfo, Request, State,
    },
    http::{header, HeaderMap, Method},
    middleware::{self, Next},
    response::Response,
    serve::{IncomingStream, Listener},
    Router,
};
use keystone_controller::{
    agent_sessions::AgentSessions, enrollment::EnrollmentAuthority,
    installation_gate::EmbeddedInstallations, ownership::SharedCoordinatorState,
};
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpListener;

/// ADR 0040 §3: the two ends of a management connection, known for each
/// request when the composed router is served on a [`RoleListener`] with
/// `into_make_service_with_connect_info::<ManagementPeer>()`.
#[derive(Clone, Copy, Debug)]
pub struct ManagementPeer {
    /// The client's address.
    pub peer: SocketAddr,
    /// The address the connection reached on this machine.
    pub local: Option<SocketAddr>,
}

impl Connected<IncomingStream<'_, RoleListener>> for ManagementPeer {
    fn connect_info(stream: IncomingStream<'_, RoleListener>) -> Self {
        Self {
            peer: *stream.remote_addr(),
            local: stream.io().local_addr().ok(),
        }
    }
}

/// A role listener's socket. SPEC §17: every accepted connection has
/// Nagle's algorithm off, so a small write never waits for a delayed ACK
/// (axum 0.8 no longer sets `TCP_NODELAY` itself); a socket that refuses the
/// option is served as it is.
pub struct RoleListener(TcpListener);

impl RoleListener {
    pub fn new(listener: TcpListener) -> Self {
        Self(listener)
    }
}

impl Listener for RoleListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.0).await;
        let _ = stream.set_nodelay(true);
        (stream, address)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

struct Access {
    verifier: Arc<SessionVerifier>,
    /// ADR 0040 §1: the configured `public_address` origin, accepted as an
    /// `Origin` besides `http://` plus the request's authority (§4).
    public_origin: Option<String>,
}

/// ADR 0040 §2: merge `routers` and the session routes under the layer that
/// resolves the principal. `public_address` is the role's configured origin.
pub fn compose(
    verifier: Arc<SessionVerifier>,
    public_address: Option<&str>,
    routers: impl IntoIterator<Item = Router>,
) -> Router {
    let access = Arc::new(Access {
        verifier: verifier.clone(),
        public_origin: public_address.map(|origin| origin.trim_end_matches('/').to_owned()),
    });
    routers
        .into_iter()
        .fold(
            ui_sessions::router(verifier.clone()).merge(crate::inference_keys::router(verifier)),
            Router::merge,
        )
        .layer(middleware::from_fn_with_state(access, resolve))
}

/// What a standalone role's management listener serves.
pub struct StandaloneRoutes {
    /// ADR 0040 §13: public static routes, including the sign-in page.
    pub ui: Router,
    /// ADR 0040 §12: routes over the role's admission-gated keyless router.
    pub playground: Router,
    pub actions: Arc<OwnedActionSource>,
    pub check_sources: Arc<dyn crate::check::SourceProvider>,
    /// ADR 0040 §10: the embedded host's in-process administration.
    pub host_admin: Arc<dyn crate::host_admin::HostAdminSource>,
    /// The names the embedded host answers to for a drain.
    pub host_names: Vec<String>,
    pub installations: Arc<EmbeddedInstallations>,
    pub engine_logs: Arc<dyn EngineLogSource>,
    pub owner: SharedCoordinatorState,
    pub host: StandaloneHost,
    pub latency: Arc<dyn LatencySource>,
    pub load: Arc<dyn LoadSource>,
    pub inference_listener: Arc<InferenceListenerView>,
}

/// The standalone role's composed management router.
pub fn standalone(
    verifier: Arc<SessionVerifier>,
    public_address: Option<&str>,
    routes: StandaloneRoutes,
) -> Router {
    compose(
        verifier,
        public_address,
        [
            routes.ui,
            routes.playground,
            crate::desktop::standalone_router(
                routes.owner.clone(),
                routes.actions.clone(),
                routes.host.host_id.clone(),
            ),
            crate::lifecycle_router(routes.actions.clone()),
            crate::check::router(
                routes.actions.configuration().clone(),
                routes.check_sources,
                Some(routes.actions.commands().clone()),
            ),
            crate::host_admin::router(routes.host_admin),
            // SPEC §4.3: the explicit drain of the embedded host, by its
            // published name or the `standalone` alias the CLI uses.
            crate::drain::drain_router(routes.actions, routes.host_names),
            // ADR 0008: the registered installation, shown by standalone status.
            crate::installation::installation_router(routes.installations),
            // SPEC §4.2: the same host and engine inventory a server serves.
            crate::hosts::standalone_hosts_router(routes.owner, routes.host),
            // SPEC §13.3 / T21: an instance's engine log.
            crate::engine_log::engine_log_router(routes.engine_logs),
            // SPEC §17 (M80) and §§10, 17: latency and live load.
            crate::metrics::latency_router(routes.latency),
            crate::metrics::load_router(routes.load),
            // Design §9: the inference listener's bind and authentication.
            crate::inference_listener::inference_listener_router(routes.inference_listener),
        ],
    )
}

/// What a server's management listener serves.
pub struct ServerRoutes {
    /// ADR 0040 §13: public static routes, including the sign-in page.
    pub ui: Router,
    /// ADR 0040 §12: routes over the role's admission-gated keyless router.
    pub playground: Router,
    pub actions: Arc<OwnedActionSource>,
    pub check_sources: Arc<dyn crate::check::SourceProvider>,
    pub host_admin: Arc<dyn crate::host_admin::HostAdminSource>,
    /// Whether an enrolled host is connected now (drain answers).
    pub presence: HostPresence,
    pub enrollment: Arc<EnrollmentAuthority>,
    pub bootstrap_address: String,
    pub control_address: String,
    pub engine_logs: Arc<dyn EngineLogSource>,
    pub owner: SharedCoordinatorState,
    pub sessions: Arc<AgentSessions>,
    pub latency: Arc<dyn LatencySource>,
    pub load: Arc<dyn LoadSource>,
    pub inference_listener: Arc<InferenceListenerView>,
}

/// The server role's composed management router. Refuses an invalid
/// bootstrap or control address.
pub fn server(
    verifier: Arc<SessionVerifier>,
    public_address: Option<&str>,
    routes: ServerRoutes,
) -> Result<Router, &'static str> {
    Ok(compose(
        verifier,
        public_address,
        [
            routes.ui,
            routes.playground,
            crate::desktop::server_router(
                routes.owner.clone(),
                routes.actions.clone(),
                routes.sessions.clone(),
            ),
            crate::lifecycle_router(routes.actions.clone()),
            crate::check::router(
                routes.actions.configuration().clone(),
                routes.check_sources,
                Some(routes.actions.commands().clone()),
            ),
            crate::host_admin::router(routes.host_admin),
            // SPEC §4.3: the explicit drain of an enrolled host.
            crate::drain::drain_router_with_presence(routes.actions, Vec::new(), routes.presence),
            crate::enrollment::enrollment_router(
                routes.enrollment,
                routes.bootstrap_address,
                routes.control_address,
            )?
            .reset_fallback(),
            // SPEC §13.3 / T21: an instance's engine log, read on its host.
            crate::engine_log::engine_log_router(routes.engine_logs),
            crate::hosts::hosts_router(routes.owner, routes.sessions),
            // SPEC §17 (M80) and §§10, 17: latency and live load.
            crate::metrics::latency_router(routes.latency),
            crate::metrics::load_router(routes.load),
            // Design §9: the inference listener's bind and authentication.
            crate::inference_listener::inference_listener_router(routes.inference_listener),
        ],
    ))
}

/// ADR 0040 §§2–4: resolve the principal, or refuse.
async fn resolve(State(access): State<Arc<Access>>, mut request: Request, next: Next) -> Response {
    // ADR 0040 §§2, 13: only the explicit UI namespace is public. Unknown
    // non-management paths are 404 here, before an inner authenticated fallback.
    let path = request.uri().path();
    if !desktop_bearer(&request) && (path == "/" || path == "/ui" || path.starts_with("/ui/")) {
        return next.run(request).await;
    }
    if !desktop_bearer(&request) && path != "/management" && !path.starts_with("/management/") {
        return error(axum::http::StatusCode::NOT_FOUND, "not_found", false);
    }
    let mut response = match principal(&access, &request) {
        Outcome::Admin => {
            request.extensions_mut().insert(Principal::Admin);
            next.run(request).await
        }
        Outcome::Desktop(grant) => serve_desktop(grant, request, next).await,
        Outcome::Session { principal, refresh } => {
            request.extensions_mut().insert(principal);
            let mut response = next.run(request).await;
            // ADR 0040 §4: re-issued on use once a day, unless the route
            // already answered with the cookie (sign-out, revocation).
            if let Some(token) = refresh {
                if !response.headers().contains_key(header::SET_COOKIE) {
                    ui_sessions::set_cookie(&mut response, &token);
                }
            }
            response
        }
        Outcome::Exchange => next.run(request).await,
        Outcome::Refused(response) => response,
        // ADR 0046 M1: only a failing token is throttled, after the lookup.
        Outcome::BadGrant(presented) => match access.verifier.grants.reject(presented).await {
            crate::desktop_grants::Rejection::Unauthenticated => error(
                axum::http::StatusCode::UNAUTHORIZED,
                "unauthenticated",
                false,
            ),
            crate::desktop_grants::Rejection::Limited { retry_after_secs } => {
                let mut response = error(
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    "queue_full",
                    true,
                );
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, retry_after_secs.into());
                response
            }
        },
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
}

enum Outcome {
    Admin,
    Desktop(crate::desktop_grants::DesktopPrincipal),
    Session {
        principal: Principal,
        /// The cookie token to re-issue, when due.
        refresh: Option<String>,
    },
    /// ADR 0040 §5: the unauthenticated session exchange, checks passed.
    Exchange,
    Refused(Response),
    /// ADR 0046 M1: a desktop-shaped bearer no grant holds; the digest of what
    /// was presented, for the failure throttle.
    BadGrant(keystone_store::ui_sessions::Digest),
}

fn principal(access: &Access, request: &Request) -> Outcome {
    let unauthenticated = || {
        Outcome::Refused(error(
            axum::http::StatusCode::UNAUTHORIZED,
            "unauthenticated",
            false,
        ))
    };
    let refused = || {
        Outcome::Refused(error(
            axum::http::StatusCode::FORBIDDEN,
            "origin_refused",
            false,
        ))
    };
    // ADR 0040 §2: when an `Authorization` header is present it alone decides.
    if request.headers().contains_key(header::AUTHORIZATION) {
        // §3: the admin token only from the box, and never relayed.
        if from_the_box(request)
            && !forwarded(request.headers())
            && access.verifier.accepts_admin(request)
        {
            return Outcome::Admin;
        }
        let Some(token) =
            bearer(request).filter(|token| token.starts_with(crate::desktop_grants::TOKEN_PREFIX))
        else {
            return unauthenticated();
        };
        if !from_loopback(request) || forwarded(request.headers()) {
            return unauthenticated();
        }
        return match access.verifier.grants.resolve(token, ui_sessions::now_ms()) {
            crate::desktop_grants::Resolution::Accepted(grant) => Outcome::Desktop(grant),
            crate::desktop_grants::Resolution::Unknown(presented) => Outcome::BadGrant(presented),
        };
    }
    // §5: the exchange ignores any cookie, under the same request checks.
    if request.method() == Method::POST && request.uri().path() == "/management/v1/ui/sessions" {
        return if browser_checks(request, access.public_origin.as_deref()) {
            Outcome::Exchange
        } else {
            refused()
        };
    }
    let Some(token) = session_cookie(request.headers()) else {
        return unauthenticated();
    };
    if !browser_checks(request, access.public_origin.as_deref()) {
        return refused();
    }
    match access.verifier.resolve(&token, ui_sessions::now_ms()) {
        Some(resolved) => Outcome::Session {
            principal: resolved.principal,
            refresh: resolved.refresh.then_some(token),
        },
        None => unauthenticated(),
    }
}

fn bearer(request: &Request) -> Option<&str> {
    let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    value.strip_prefix("Bearer ")
}
fn desktop_bearer(request: &Request) -> bool {
    request
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .any(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.starts_with("Bearer desktop_"))
        })
}

enum DesktopRoute {
    Read,
    Lifecycle,
    Keys(crate::inference_keys::DesktopKeyManager),
}

async fn serve_desktop(
    grant: crate::desktop_grants::DesktopPrincipal,
    mut request: Request,
    next: Next,
) -> Response {
    use crate::configuration::ConfigurationFailure::QueueFull;
    let Some(route) = desktop_route(&request, &grant) else {
        return error(
            axum::http::StatusCode::FORBIDDEN,
            "desktop_scope_refused",
            false,
        );
    };
    let action = request.method() == Method::POST;
    if action {
        // All authorized POSTs share one attempt window, before any body read.
        if let Err(limit) = grant.attempt(crate::desktop_grants::Attempt::Action) {
            return limit.response();
        }
    }
    let mut _body = None;
    if let DesktopRoute::Keys(manager) = route {
        if action {
            let Some(permit) = grant.body_permit() else {
                return QueueFull.response();
            };
            if let Err(limit) = grant.audit_attempt() {
                return limit.response();
            }
            _body = Some(permit);
        } else if !grant.status_read() {
            return QueueFull.response();
        }
        request.extensions_mut().insert(manager);
    }
    request.extensions_mut().insert(Principal::Desktop(grant));
    let response = next.run(request).await;
    if matches!(route, DesktopRoute::Lifecycle) {
        crate::desktop::grant_action_response(response).await
    } else {
        response
    }
}

// ADR 0046 P4: use the actual matched route, not path-prefix authority.
// An unregistered route (including a public UI path) is refused identically.
fn desktop_route(
    request: &Request,
    grant: &crate::desktop_grants::DesktopPrincipal,
) -> Option<DesktopRoute> {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|path| path.as_str());
    match (request.method(), route) {
        (&Method::GET, Some("/management/v1/desktop/status" | "/management/v1/events")) => {
            Some(DesktopRoute::Read)
        }
        (
            &Method::POST,
            Some(
                "/management/v1/deployments/{id}/actions"
                | "/management/v1/deployments/{id}/instances/{index}/actions",
            ),
        ) => matches!(
            grant.scope(),
            keystone_store::desktop_grants::DesktopScope::Operate
                | keystone_store::desktop_grants::DesktopScope::Manage
        )
        .then_some(DesktopRoute::Lifecycle),
        (&Method::GET | &Method::POST, Some("/management/v1/inference/keys"))
        | (&Method::POST, Some("/management/v1/inference/keys/{selector}/revoke")) => {
            crate::inference_keys::DesktopKeyManager::from_verified_scope(grant)
                .map(DesktopRoute::Keys)
        }
        _ => None,
    }
}

fn from_loopback(request: &Request) -> bool {
    connection(request).is_some_and(|peer| peer.peer.ip().to_canonical().is_loopback())
}
fn connection(request: &Request) -> Option<ManagementPeer> {
    request
        .extensions()
        .get::<ConnectInfo<ManagementPeer>>()
        .map(|info| info.0)
        .or_else(|| {
            request
                .extensions()
                .get::<MockConnectInfo<ManagementPeer>>()
                .map(|info| info.0)
        })
}

/// ADR 0040 §3: a loopback peer, or one whose address is the connection's
/// own local address (the CLI on the box reaching a specific bind).
fn from_the_box(request: &Request) -> bool {
    let Some(connection) = connection(request) else {
        return false;
    };
    let peer = connection.peer.ip().to_canonical();
    peer.is_loopback()
        || connection
            .local
            .is_some_and(|local| local.ip().to_canonical() == peer)
}

/// ADR 0040 §3, ADR 0046 L4: whether the request carries a header a proxy, a
/// tunnel or a CDN adds to relay a remote client. The one list: the admin
/// token and desktop grants are both refused when any of these is present,
/// regardless of case or value.
fn forwarded(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let name = name.as_str();
        name.starts_with("x-forwarded-")
            || name.starts_with("tailscale-")
            || matches!(
                name,
                "forwarded"
                    | "x-real-ip"
                    | "via"
                    | "cf-connecting-ip"
                    | "true-client-ip"
                    | "x-client-ip"
                    | "x-cluster-client-ip"
                    | "fastly-client-ip"
                    | "x-original-forwarded-for"
                    | "client-ip"
                    | "x-envoy-external-address"
            )
    })
}

/// The one `keystone_session` cookie value; `None` without one, or with two.
fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        let value = value.to_str().ok()?;
        for pair in value.split(';') {
            let Some((name, token)) = pair.trim().split_once('=') else {
                continue;
            };
            if name == SESSION_COOKIE {
                if found.is_some() {
                    return None;
                }
                found = Some(token.to_owned());
            }
        }
    }
    found
}

/// ADR 0040 §4: the request checks every cookie-authenticated request, and
/// the exchange, must pass.
fn browser_checks(request: &Request, public_origin: Option<&str>) -> bool {
    let headers = request.headers();
    if !single(headers, "x-keystone-ui").is_some_and(|value| value == "1") {
        return false;
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        let Some(origin) = single(headers, header::ORIGIN.as_str()) else {
            return false;
        };
        let authority = request
            .uri()
            .authority()
            .map(|authority| authority.as_str())
            .or_else(|| single(headers, header::HOST.as_str()));
        let own = authority
            .is_some_and(|authority| origin.eq_ignore_ascii_case(&format!("http://{authority}")));
        let public = public_origin.is_some_and(|public| origin.eq_ignore_ascii_case(public));
        if !own && !public {
            return false;
        }
        if headers.contains_key("sec-fetch-site")
            && single(headers, "sec-fetch-site") != Some("same-origin")
        {
            return false;
        }
    }
    let has_body = headers.contains_key(header::TRANSFER_ENCODING)
        || headers.contains_key(header::CONTENT_TYPE)
        || headers
            .get(header::CONTENT_LENGTH)
            .is_some_and(|length| length != "0");
    if has_body {
        let json = single(headers, header::CONTENT_TYPE.as_str()).is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"))
        });
        if !json {
            return false;
        }
    }
    true
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}
