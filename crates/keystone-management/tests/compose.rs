//! ADR 0040 §§2–6: both roles' composed management routers, built through
//! `compose::standalone` and `compose::server` as the roles build them.
use axum::{
    body::{to_bytes, Body},
    extract::connect_info::MockConnectInfo,
    http::Request,
    Router,
};
use futures::StreamExt;
use keystone_adapters::traits::{OwnedProcessLaunch, RenderedCommand, RuntimeError};
use keystone_controller::{
    agent_sessions::AgentSessions,
    coordinator::{CoordinatorError, CoordinatorOptions, OwnedCoordinator},
    enrollment::EnrollmentAuthority,
    installation_gate::EmbeddedInstallations,
    OwnedCoordinatorState,
};
use keystone_domain::completion::{Presence, ProcessIdentity};
use keystone_management::{
    actions::OwnedActionSource,
    compose::{self, ManagementPeer, ServerRoutes, StandaloneRoutes},
    configuration::SharedConfigurationSource,
    engine_log::{RemoteEngineLogs, StandaloneEngineLogs},
    host_admin::UnavailableHostAdmin,
    hosts::StandaloneHost,
    inference_listener::InferenceListenerView,
    metrics::{LatencySource, LoadRead, LoadSource},
    ui_sessions::SessionVerifier,
    ManagementCredentials,
};
use keystone_store::Store;
use keystone_testkit::fixture;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

const ADMIN: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";
const HOST: &str = "box.lan:7443";

struct Observations(Vec<keystone_domain::resources::MemoryObservation>);
impl keystone_controller::coordinator::ServiceObservation for Observations {
    fn observe(&self, _: String) -> keystone_controller::coordinator::ObservationFuture {
        let mut values = self.0.clone();
        for value in &mut values {
            value.sampled_at_ms = keystone_protocol::now_unix_ms();
        }
        Box::pin(async move { Ok(values) })
    }
}

// T61: match the ownership-capable Fake fixture in snapshot_actions. These
// stand-ins are owned by the test; the adapter starts no engine processes.
struct LiveMembers(Vec<std::process::Child>);
impl Drop for LiveMembers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// T61: unlike ScriptedTool, this fixture's membership is real. Stop therefore
// terminates and reaps only its owned stand-ins before the production gone
// verifier reads /proc; a fake acknowledgement cannot release their accounting.
struct MemberTools {
    scripted: Arc<keystone_testkit::ScriptedTool>,
    members: Arc<Mutex<LiveMembers>>,
}
impl OwnedProcessLaunch for MemberTools {
    fn spawn_durable(
        &self,
        incarnation: &str,
        command: &RenderedCommand,
    ) -> Result<ProcessIdentity, RuntimeError> {
        self.scripted.spawn_durable(incarnation, command)
    }
    fn present(&self, identity: &ProcessIdentity) -> Presence {
        self.scripted.present(identity)
    }
    fn observe_group(&self, api: &ProcessIdentity) -> Result<Vec<ProcessIdentity>, RuntimeError> {
        self.scripted.observe_group(api)
    }
    fn terminate_owned(
        &self,
        identities: &[ProcessIdentity],
        grace: Duration,
    ) -> Result<(), RuntimeError> {
        self.scripted.terminate_owned(identities, grace)?;
        let mut members = self.members.lock().unwrap();
        if identities
            .iter()
            .any(|identity| !members.0.iter().any(|child| child.id() == identity.pid))
        {
            return Err(RuntimeError::Unsupported);
        }
        for child in &mut members.0 {
            if child
                .try_wait()
                .map_err(|error| RuntimeError::Uncertain(error.to_string()))?
                .is_none()
            {
                child
                    .kill()
                    .map_err(|error| RuntimeError::Uncertain(error.to_string()))?;
                child
                    .wait()
                    .map_err(|error| RuntimeError::Uncertain(error.to_string()))?;
            }
        }
        Ok(())
    }
}

struct Roles {
    _dir: tempfile::TempDir,
    _worker: OwnedCoordinator,
    _members: Arc<Mutex<LiveMembers>>,
    id: String,
    standalone: Router,
    server: Router,
    _inspections: keystone_management::engine_install_dispatch::InspectionTasks,
}

fn verifier(dir: &std::path::Path, name: &str) -> Arc<SessionVerifier> {
    SessionVerifier::open(
        ManagementCredentials::from_trusted_resolver(ADMIN, INFERENCE).unwrap(),
        Store::open(&dir.join(name)).unwrap(),
    )
    .unwrap()
}

/// Both roles' composed routers over one owned coordinator.
async fn roles() -> Roles {
    roles_with_sources(Arc::new(keystone_management::check::UnavailableSources)).await
}

async fn roles_with_sources(
    check_sources: Arc<dyn keystone_management::check::SourceProvider>,
) -> Roles {
    roles_with_sources_and_members(check_sources, false).await
}

async fn roles_with_sources_and_members(
    check_sources: Arc<dyn keystone_management::check::SourceProvider>,
    live_members: bool,
) -> Roles {
    let source = fixture::owned_source().await;
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    std::fs::copy(source.dir.path().join("srv.sqlite3"), &path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let members = Arc::new(Mutex::new(LiveMembers(if live_members {
        (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("600")
                    .spawn()
                    .unwrap()
            })
            .collect()
    } else {
        Vec::new()
    })));
    let clock: keystone_controller::coordinator::ServiceClock =
        Arc::new(|| Ok::<_, CoordinatorError>(keystone_protocol::now_unix_ms()));
    let runtime = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
    let bindings = if live_members {
        let members = members.lock().unwrap();
        keystone_testkit::fake_bindings_with_members(
            clock.clone(),
            dir.path().join("logs"),
            runtime,
            vec![
                keystone_testkit::live_identity("api", members.0[0].id()),
                keystone_testkit::live_identity("worker-0", members.0[1].id()),
            ],
        )
    } else {
        keystone_testkit::fake_bindings(clock.clone(), dir.path().join("logs"), runtime)
    };
    let tools: keystone_controller::coordinator::ToolsFactory = if live_members {
        let members = members.clone();
        Arc::new(move |_, _| {
            Arc::new(MemberTools {
                scripted: keystone_testkit::ScriptedTool::in_process(),
                members: members.clone(),
            })
        })
    } else {
        keystone_testkit::fake_tools_factory()
    };
    let worker = OwnedCoordinator::spawn_resolved(
        owner.clone(),
        Arc::new(Observations(source.observations.clone())),
        clock,
        CoordinatorOptions {
            poll_interval: Duration::from_millis(10),
            ..Default::default()
        },
        bindings,
        tools,
    )
    .unwrap();
    let document: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let host = document["input"]["host"].clone();
    let configuration =
        Arc::new(SharedConfigurationSource::new(owner.clone(), host.clone(), "owner").unwrap());
    {
        let owned = owner.lock().unwrap();
        owned
            .store()
            .create_stopped_managed_configuration(
                owned.session(),
                "owner",
                "compose-source",
                &json!({"config":{"name":"source-model","engine":"vllm","model":"/weights"}})
                    .to_string(),
                &host,
                1900,
            )
            .unwrap();
        owned.store().create_stopped_managed_configuration(
            owned.session(), "owner", "compose-secret-source",
            &json!({"config":{"name":"secret-source","engine":"vllm","model":{"source":{
                "type":"huggingface","repo":"org/model","revision":"0123456789abcdef0123456789abcdef01234567","token_ref":"secret://private-hub"
            }}}}).to_string(), &host, 1900,
        ).unwrap();
    }
    let actions = Arc::new(OwnedActionSource::new(configuration, worker.commands()).unwrap());
    let latency: Arc<dyn LatencySource> = Arc::new(|_: Option<&str>| json!({"api_version": "1"}));
    let load: Arc<dyn LoadSource> =
        Arc::new(|_: Option<&str>| LoadRead::Report(json!({"api_version": "1"})));
    let installations = EmbeddedInstallations::new();
    let standalone = compose::standalone(
        verifier(dir.path(), "standalone-sessions.sqlite3"),
        Some("https://box.tail1234.ts.net"),
        StandaloneRoutes {
            ui: Router::new().route("/ui/", axum::routing::get(|| async { "sign in" })),
            playground: keystone_management::playground::router(Router::new()),
            actions: actions.clone(),
            check_sources,
            host_admin: Arc::new(UnavailableHostAdmin),
            host_names: vec!["lab".into(), "standalone".into()],
            installations: installations.clone(),
            engine_logs: StandaloneEngineLogs::new(owner.clone(), dir.path().join("logs")),
            owner: owner.clone(),
            host: StandaloneHost {
                host_id: "lab".into(),
                document: Arc::new(move || host.clone()),
                installations,
                domains: Arc::new(|| Box::pin(async { Vec::new() })),
                memory_warnings: Arc::new(std::sync::OnceLock::from(Vec::new())),
            },
            latency: latency.clone(),
            load: load.clone(),
            inference_listener: Arc::new(InferenceListenerView::default()),
        },
    );
    let authority = Arc::new(EnrollmentAuthority::new(
        owner.clone(),
        keystone_agent::identity::CertificateAuthority::generate(100).unwrap(),
    ));
    let sessions = AgentSessions::new(authority.clone());
    let inspections = keystone_management::engine_install_dispatch::InspectionTasks::new();
    let host_admin = keystone_management::host_admin_remote::RemoteHostAdmin::new(
        owner.clone(),
        sessions.clone(),
        inspections.spawner(),
    );
    let server = compose::server(
        verifier(dir.path(), "server-sessions.sqlite3"),
        None,
        ServerRoutes {
            ui: Router::new().route("/ui/", axum::routing::get(|| async { "sign in" })),
            playground: keystone_management::playground::router(Router::new()),
            actions,
            check_sources: host_admin.clone(),
            host_admin,
            presence: Arc::new(|_: &str| true),
            enrollment: authority,
            bootstrap_address: "https://controller.example:7444".into(),
            control_address: "https://controller.example:7445".into(),
            engine_logs: RemoteEngineLogs::new(owner.clone(), sessions.clone(), "srv".into()),
            owner,
            sessions,
            latency,
            load,
            inference_listener: Arc::new(InferenceListenerView::default()),
        },
    )
    .unwrap();
    Roles {
        _members: members,
        id: source.fence.deployment_id.clone(),
        _dir: dir,
        _worker: worker,
        standalone,
        server,
        _inspections: inspections,
    }
}

fn from(router: &Router, peer: &str) -> Router {
    router.clone().layer(MockConnectInfo(ManagementPeer {
        peer: peer.parse().unwrap(),
        local: Some("192.0.2.1:7443".parse().unwrap()),
    }))
}

struct Session {
    id: String,
    token: String,
}

async fn sign_in(router: &Router) -> Session {
    let response = from(router, "127.0.0.1:50000")
        .oneshot(
            Request::post("/management/v1/ui/sign-in-links")
                .header("authorization", format!("Bearer {ADMIN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let link: Value = serde_json::from_slice(&body).unwrap();
    let response = from(router, "198.51.100.7:50000")
        .oneshot(
            Request::post("/management/v1/ui/sessions")
                .header("host", HOST)
                .header("x-keystone-ui", "1")
                .header("origin", format!("http://{HOST}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"token": link["token"]}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    let token = cookie
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("keystone_session=")
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    Session {
        id: value["session"]["id"].as_str().unwrap().to_owned(),
        token,
    }
}

#[derive(Clone, Copy)]
enum As {
    Nobody,
    Admin,
    Session,
}

/// One route's request as `who` sends it: the CLI on the box with the admin
/// token, or the UI page from another machine with its cookie.
fn request(method: &str, uri: &str, body: Option<&Value>, who: As, token: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", HOST);
    match who {
        As::Nobody => {}
        As::Admin => request = request.header("authorization", format!("Bearer {ADMIN}")),
        As::Session => {
            request = request
                .header("x-keystone-ui", "1")
                .header("cookie", format!("keystone_session={token}"));
            if method != "GET" {
                request = request
                    .header("origin", format!("http://{HOST}"))
                    .header("sec-fetch-site", "same-origin");
            }
        }
    }
    match body {
        Some(body) => request
            .header("content-type", "application/json")
            .header("idempotency-key", "compose-table")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => request.body(Body::empty()).unwrap(),
    }
}

async fn value(response: axum::response::Response) -> (axum::http::StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice::<Value>(&bytes).unwrap())
}

// T63 T03 T37: roles share one authorization contract and disclose the
// secret only on creation, regardless of which permitted principal reads next.
#[tokio::test]
async fn named_keys_on_both_roles() {
    const URI: &str = "/management/v1/inference/keys";
    let roles = roles().await;
    for router in [&roles.server, &roles.standalone] {
        let session = sign_in(router).await;
        let browser = from(router, "198.51.100.7:50000");
        let admin = from(router, "127.0.0.1:50000");
        let args = json!({"name":"notebook"});
        let mut cross_origin = request("POST", URI, Some(&args), As::Session, &session.token);
        cross_origin
            .headers_mut()
            .insert("origin", "https://other.invalid".parse().unwrap());
        assert_eq!(status(router, cross_origin, As::Session).await, 403);
        let created = browser
            .oneshot(request(
                "POST",
                URI,
                Some(&args),
                As::Session,
                &session.token,
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), 201);
        assert_eq!(created.headers()["cache-control"], "no-store");
        let body = to_bytes(created.into_body(), 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let secret = value["secret"].as_str().unwrap();
        assert!(secret
            .strip_prefix("inference_")
            .is_some_and(|s| s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))));
        let key = &value["key"];
        let misuse = Request::get(URI)
            .header("authorization", format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(router, misuse, As::Admin).await, 401);
        let listed = admin
            .clone()
            .oneshot(request("GET", URI, None, As::Admin, ""))
            .await
            .unwrap();
        assert_eq!(listed.status(), 200);
        assert_eq!(listed.headers()["cache-control"], "no-store");
        let listed: Value =
            serde_json::from_slice(&to_bytes(listed.into_body(), 4096).await.unwrap()).unwrap();
        assert!(listed["keys"].as_array().unwrap().contains(key));
        assert!(
            !listed.to_string().contains(secret) && !listed.to_string().contains("fingerprint")
        );
        let uri = format!("{URI}/{}/revoke", key["id"].as_str().unwrap());
        let revoked = admin
            .oneshot(request("POST", &uri, None, As::Admin, ""))
            .await
            .unwrap();
        assert_eq!(revoked.status(), 200);
        assert_eq!(revoked.headers()["cache-control"], "no-store");
        let revoked: Value =
            serde_json::from_slice(&to_bytes(revoked.into_body(), 4096).await.unwrap()).unwrap();
        assert!(revoked == json!({"api_version":"1","key":key,"revoked":true}));
    }
}

async fn status(router: &Router, request: Request<Body>, who: As) -> u16 {
    let must_exist = request.uri().path() != "/management/v1/no-such-route";
    let uri = request.uri().clone();
    let peer = match who {
        As::Admin => "127.0.0.1:50000",
        As::Nobody | As::Session => "198.51.100.7:50000",
    };
    let response = from(router, peer).oneshot(request).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let status = response.status().as_u16();
    if must_exist && status == 404 {
        // T21 / ADR 0040 §2: a matched handler may return 404 (for example
        // the empty inference fixture), but an unsupported method must still
        // find its route. Equal fallback 404s cannot satisfy this table.
        let probe = Request::builder()
            .method("OPTIONS")
            .uri(uri)
            .header("authorization", format!("Bearer {ADMIN}"))
            .body(Body::empty())
            .unwrap();
        let probe = from(router, "127.0.0.1:50000")
            .oneshot(probe)
            .await
            .unwrap();
        assert_eq!(probe.status(), 405, "missing route in authorization table");
    }
    status
}

// ADR 0040 §2: every route of both roles' composed routers refuses a request
// with no credential and answers its usual status to a browser session, the
// same status the admin token gets. Only the session exchange is
// unauthenticated, and only link issuing needs the admin token.
#[tokio::test]
async fn every_route_of_both_roles_needs_a_principal() {
    let roles = roles().await;
    let id = &roles.id;
    // ADR 0040 §13: public assets do not weaken any management route below.
    for router in [&roles.standalone, &roles.server] {
        let response = router
            .clone()
            .oneshot(Request::get("/ui/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let invalid = json!({});
    let invitation = json!({"host_name": "host-a", "lifetime_seconds": 300});
    let common: Vec<(&str, String, Option<&Value>)> = vec![
        // T63 T03 T37: every key route goes through the same principal,
        // origin checks and no-store layer, on both role compositions.
        ("GET", "/management/v1/inference/keys".into(), None),
        (
            "POST",
            "/management/v1/inference/keys".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/inference/keys/default/revoke".into(),
            Some(&invalid),
        ),
        ("GET", "/management/v1/snapshot".into(), None),
        ("GET", "/management/v1/events".into(), None),
        (
            "POST",
            format!("/management/v1/deployments/{id}/actions"),
            Some(&invalid),
        ),
        (
            "POST",
            format!("/management/v1/deployments/{id}/instances/0/actions"),
            Some(&invalid),
        ),
        ("POST", "/management/v1/deployments".into(), Some(&invalid)),
        (
            "POST",
            "/management/v1/deployments/check".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/playground/chat/completions".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/playground/systemone".into(),
            Some(&invalid),
        ),
        (
            "PUT",
            format!("/management/v1/deployments/{id}"),
            Some(&invalid),
        ),
        (
            "GET",
            format!("/management/v1/deployments/{id}/effective-config"),
            None,
        ),
        (
            "GET",
            format!("/management/v1/deployments/{id}/source"),
            None,
        ),
        ("GET", "/management/v1/model-sources".into(), None),
        (
            "POST",
            "/management/v1/hosts/lab/drain".into(),
            Some(&invalid),
        ),
        (
            "GET",
            format!("/management/v1/deployments/{id}/engine-log"),
            None,
        ),
        ("GET", "/management/v1/hosts".into(), None),
        ("GET", "/management/v1/engines".into(), None),
        (
            "GET",
            "/management/v1/hosts/lab/engines/detected?path=%2Fopt%2Fengines".into(),
            None,
        ),
        (
            "POST",
            "/management/v1/hosts/lab/engines".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/hosts/lab/engines/local/remove".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/hosts/lab/custom-engines/preview".into(),
            Some(&invalid),
        ),
        (
            "POST",
            "/management/v1/hosts/lab/custom-engines".into(),
            Some(&invalid),
        ),
        ("GET", "/management/v1/hosts/lab/model-store".into(), None),
        (
            "POST",
            "/management/v1/hosts/lab/model-store/prune".into(),
            Some(&invalid),
        ),
        ("GET", "/management/v1/hosts/lab/config".into(), None),
        ("GET", "/management/v1/metrics/latency".into(), None),
        ("GET", "/management/v1/metrics/load".into(), None),
        ("GET", "/management/v1/inference-listener".into(), None),
        ("GET", "/management/v1/ui/session".into(), None),
        ("GET", "/management/v1/ui/sessions".into(), None),
        (
            "POST",
            "/management/v1/ui/sessions/01J00000000000000000000000/revoke".into(),
            None,
        ),
        ("POST", "/management/v1/ui/sessions/revoke-all".into(), None),
        ("POST", "/management/v1/ui/sign-out".into(), None),
        ("POST", "/management/v1/ui/sign-in-links".into(), None),
        ("GET", "/management/v1/no-such-route".into(), None),
    ];
    let mut standalone = common.clone();
    standalone.push(("GET", "/management/v1/installation".into(), None));
    let mut server = common;
    server.push((
        "POST",
        "/management/v1/host-invitations".into(),
        Some(&invitation),
    ));
    server.push((
        "POST",
        "/management/v1/hosts/no-such-host/revoke".into(),
        None,
    ));

    for (router, routes) in [(&roles.standalone, standalone), (&roles.server, server)] {
        for (method, uri, body) in routes {
            let nobody = status(
                router,
                request(method, &uri, body, As::Nobody, ""),
                As::Nobody,
            )
            .await;
            assert_eq!(nobody, 401, "{method} {uri}");
            let admin = status(
                router,
                request(method, &uri, body, As::Admin, ""),
                As::Admin,
            )
            .await;
            // A fresh session per route: sign-out and revoke-all end theirs.
            let session = sign_in(router).await;
            let browser = status(
                router,
                request(method, &uri, body, As::Session, &session.token),
                As::Session,
            )
            .await;
            if uri.ends_with("/sign-in-links") {
                assert_eq!((admin, browser), (201, 403), "{method} {uri}");
            } else {
                assert!(admin != 401 && admin != 403, "{method} {uri}: {admin}");
                assert_eq!(browser, admin, "{method} {uri}");
            }
        }
        // The exchange runs without a principal, under the request checks.
        let exchange = status(
            router,
            request(
                "POST",
                "/management/v1/ui/sessions",
                Some(&invalid),
                As::Nobody,
                "",
            ),
            As::Nobody,
        )
        .await;
        assert_eq!(exchange, 403);
    }
}

async fn events(router: &Router, session: &Session) -> axum::body::BodyDataStream {
    let response = from(router, "198.51.100.7:50000")
        .oneshot(request(
            "GET",
            "/management/v1/events",
            None,
            As::Session,
            &session.token,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.into_body().into_data_stream()
}

async fn drained(stream: &mut axum::body::BodyDataStream) {
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }
}

// ADR 0040 §6: revoking session S ends S's open event stream within a
// second, on both compositions, while another session's stream continues.
#[tokio::test]
async fn revoking_a_session_ends_its_event_stream() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let revoked = sign_in(router).await;
        let kept = sign_in(router).await;
        let mut revoked_stream = events(router, &revoked).await;
        let mut kept_stream = events(router, &kept).await;
        let response = from(router, "127.0.0.1:50000")
            .oneshot(request(
                "POST",
                &format!("/management/v1/ui/sessions/{}/revoke", revoked.id),
                None,
                As::Admin,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        tokio::time::timeout(Duration::from_secs(1), drained(&mut revoked_stream))
            .await
            .expect("the revoked session's stream ends within a second");
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), drained(&mut kept_stream))
                .await
                .is_err(),
            "the other session's stream continues"
        );
    }
}

// T21 / U7 / ADR 0040 §9: both roles expose accepted, editable source, not effective config.
#[tokio::test]
async fn accepted_source_is_editable_and_uses_a_numeric_revision_on_both_roles() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let response = from(router, "127.0.0.1:50000")
            .oneshot(request(
                "GET",
                "/management/v1/deployments/source-model/source",
                None,
                As::Admin,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert!(body["revision"].is_i64(), "{body}");
        assert_eq!(body["config"]["name"], "source-model");
        assert_eq!(body["config"]["model"]["path"], "/weights");
        assert!(body["config"].get("selected_devices").is_none(), "{body}");
        assert!(body["config"].get("host").is_none(), "{body}");
        assert_eq!(
            keystone_config::parse_strict(
                keystone_config::ConfigKind::Deployment,
                body["yaml"].as_str().unwrap()
            )
            .unwrap(),
            body["config"]
        );
        let response = from(router, "127.0.0.1:50000")
            .oneshot(request(
                "GET",
                "/management/v1/deployments/secret-source/source",
                None,
                As::Admin,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private-hub"));
        let redacted: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            redacted["config"]["model"]["source"]["token_ref"],
            "[redacted]"
        );
        let response = from(router, "127.0.0.1:50000")
            .oneshot(request(
                "GET",
                "/management/v1/deployments/missing/source",
                None,
                As::Admin,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "deployment_not_found");
    }
}

// T21 / U7 / KTD7: revoke ends only the wait, not dispatched host work.
#[tokio::test]
async fn revocation_ends_check_wait_without_cancelling_host_work() {
    use keystone_management::check::PinFuture;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let signals = (entered.clone(), release.clone(), completed.clone());
    let sources = Arc::new(
        move |_: &keystone_store::managed_configuration::HostTarget, _: Vec<String>| -> PinFuture {
            let (entered, release, completed) = signals.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                completed.notify_one();
                Ok(Vec::new())
            })
        },
    );
    let roles = roles_with_sources(sources).await;
    let router = &roles.standalone;
    let session = sign_in(router).await;
    let body = json!({"config":{"name":"check","engine":"vllm","model":"/weights"}});
    let pending = tokio::spawn(from(router, "198.51.100.7:50000").oneshot(request(
        "POST",
        "/management/v1/deployments/check",
        Some(&body),
        As::Session,
        &session.token,
    )));
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .unwrap();
    assert_eq!(
        status(
            router,
            request(
                "POST",
                &format!("/management/v1/ui/sessions/{}/revoke", session.id),
                None,
                As::Admin,
                ""
            ),
            As::Admin
        )
        .await,
        200
    );
    let response = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 401);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), completed.notified())
        .await
        .unwrap();
}

async fn desktop_grant(router: &Router, scope: &str, name: &str) -> Value {
    let response = from(router, "127.0.0.1:50000")
        .oneshot(
            Request::post("/management/v1/desktop/grants")
                .header("authorization", format!("Bearer {ADMIN}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"scope":scope,"name":name}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

fn desktop_request(method: &str, uri: &str, token: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "desktop-test")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

// T61: derive paths from router registrations, not a second hand-maintained
// inventory. Nonliteral registrations fail this test rather than disappearing.
fn registered_management_routes() -> std::collections::BTreeSet<String> {
    fn walk(path: &std::path::Path, paths: &mut std::collections::BTreeSet<String>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, paths);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                for unsupported in [".route_service(", ".nest(", ".nest_service("] {
                    assert!(
                        !source.contains(unsupported),
                        "extend the grant route inventory before using {unsupported} in {}",
                        path.display()
                    );
                }
                for registration in source.split(".route(").skip(1) {
                    let literal = registration.trim_start();
                    assert!(
                        literal.starts_with('"'),
                        "nonliteral route in {}",
                        path.display()
                    );
                    let route = literal[1..].split('"').next().unwrap();
                    if route.starts_with("/management/") {
                        paths.insert(route.to_owned());
                    }
                }
            }
        }
    }
    let mut paths = std::collections::BTreeSet::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut paths,
    );
    assert!(paths.len() >= 30);
    paths
}

// T61: every method on every registered management route, for both roles.
// New routes are denied unless explicitly added to this independently checked
// authority table. UI and missing routes reveal no extra existence.
#[tokio::test]
async fn desktop_scope_table_covers_every_router_registration() {
    let roles = roles().await;
    let routes = registered_management_routes();
    for router in [&roles.standalone, &roles.server] {
        for scope in ["read", "operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            for route in routes.iter().map(String::as_str).chain([
                "/ui/",
                "/management/v1/not-registered",
                "/not-registered",
            ]) {
                let path = route
                    .replace("{id}", &roles.id)
                    .replace("{index}", "0")
                    .replace("{host}", "lab")
                    .replace("{name}", "profile")
                    .replace("{selector}", "absent")
                    .replace("{name_or_id}", "absent");
                for method in [
                    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "CONNECT",
                ] {
                    let allowed = (method == "GET"
                        && matches!(
                            route,
                            "/management/v1/desktop/status" | "/management/v1/events"
                        ))
                        || (matches!(scope, "operate" | "manage")
                            && method == "POST"
                            && matches!(
                                route,
                                "/management/v1/deployments/{id}/actions"
                                    | "/management/v1/deployments/{id}/instances/{index}/actions"
                            ))
                        || (scope == "manage"
                            && matches!(
                                (method, route),
                                ("GET" | "POST", "/management/v1/inference/keys")
                                    | ("POST", "/management/v1/inference/keys/{selector}/revoke")
                            ));
                    let uri = if route == "/management/v1/events" {
                        format!("{path}?view=desktop")
                    } else {
                        path.clone()
                    };
                    let response = from(router, "127.0.0.1:50000")
                        .oneshot(desktop_request(
                            method,
                            &uri,
                            token,
                            if method == "POST" { "{}" } else { "" },
                        ))
                        .await
                        .unwrap();
                    if allowed {
                        assert_ne!(response.status(), 403, "{scope} {method} {uri}");
                        assert_ne!(response.status(), 401, "{scope} {method} {uri}");
                    } else {
                        assert_eq!(response.status(), 403, "{scope} {method} {uri}");
                        if method != "HEAD" {
                            let body: Value = serde_json::from_slice(
                                &to_bytes(response.into_body(), 4096).await.unwrap(),
                            )
                            .unwrap();
                            assert_eq!(body["error"]["code"], "desktop_scope_refused");
                        }
                    }
                }
            }
        }
    }
}

// T61 T63: exercise successful and refused key operations through each
// composition. The administrator can identify exactly which desktop acted.
#[tokio::test]
async fn desktop_grant_named_key_authority_and_audit() {
    const KEYS: &str = "/management/v1/inference/keys";
    let roles = roles().await;
    for (router, db) in [
        (&roles.server, "server-sessions.sqlite3"),
        (&roles.standalone, "standalone-sessions.sqlite3"),
    ] {
        let call = |method: &str, uri: &str, token: &str, body: &str| {
            from(router, "127.0.0.1:50000").oneshot(desktop_request(method, uri, token, body))
        };
        for scope in ["read", "operate", "manage"] {
            let name = format!("{scope} panel");
            let grant = desktop_grant(router, scope, &name).await;
            let token = grant["token"].as_str().unwrap();
            let create = call("POST", KEYS, token, r#"{"name":"writer"}"#)
                .await
                .unwrap();
            if scope != "manage" {
                for denied in [
                    create,
                    call("GET", KEYS, token, "").await.unwrap(),
                    call("POST", &format!("{KEYS}/default/revoke"), token, "{}")
                        .await
                        .unwrap(),
                ] {
                    let (status, body) = value(denied).await;
                    assert_eq!(status, 403);
                    assert_eq!(body["error"]["code"], "desktop_scope_refused");
                }
                continue;
            }
            assert_eq!(create.headers()["cache-control"], "no-store");
            let (status, created) = value(create).await;
            assert_eq!(status, 201);
            let secret = created["secret"].as_str().unwrap();
            let key = &created["key"];
            let (status, list) = value(call("GET", KEYS, token, "").await.unwrap()).await;
            assert_eq!(status, 200);
            assert!(list["keys"].as_array().unwrap().contains(key));
            assert!(!list.to_string().contains(secret));
            let revoke = format!("{KEYS}/{}/revoke", key["id"].as_str().unwrap());
            let (status, result) = value(call("POST", &revoke, token, "{}").await.unwrap()).await;
            assert_eq!(status, 200);
            assert_eq!(result["key"], *key);
            assert_eq!(result["revoked"], true);
            let last = call("POST", &format!("{KEYS}/default/revoke"), token, "{}")
                .await
                .unwrap();
            let (status, refusal) = value(last).await;
            assert_eq!(status, 409);
            assert_eq!(refusal["error"]["code"], "inference_key_last");
            let store = Store::open(&roles._dir.path().join(db)).unwrap();
            let mut actions = Vec::new();
            for e in store.events_after(None, 100).unwrap().events {
                let payload: Value = serde_json::from_str(&e.payload_json).unwrap();
                if payload["key_id"] != key["id"] {
                    continue;
                }
                assert_eq!(payload["actor"], "desktop_grant");
                assert_eq!(payload["grant_id"], grant["grant"]["id"]);
                assert_eq!(payload["grant_name"], name);
                assert!(!e.payload_json.contains(secret));
                actions.push(e.kind);
            }
            assert_eq!(actions, ["inference_key_created", "inference_key_revoked"]);
        }
    }
}

// T63: sign-out or grant revocation can complete while a key request waits
// for its body. Neither mutation may then change the keys or append an event.
#[tokio::test]
async fn revocation_during_body_cannot_write_keys() {
    const KEYS: &str = "/management/v1/inference/keys";
    let roles = roles().await;
    let router = &roles.standalone;
    let admin = |method, path: &str, body: &str| {
        from(router, "127.0.0.1:50000").oneshot(desktop_request(method, path, ADMIN, body))
    };
    assert_eq!(
        admin("POST", KEYS, r#"{"name":"keep"}"#)
            .await
            .unwrap()
            .status(),
        201
    );
    let before = value(admin("GET", KEYS, "").await.unwrap()).await;
    let store = Store::open(&roles._dir.path().join("standalone-sessions.sqlite3")).unwrap();
    for (path, body) in [
        (KEYS, r#"{"name":"pending"}"#),
        ("/management/v1/inference/keys/keep/revoke", "{}"),
    ] {
        for browser in [false, true] {
            let (peer, mut mutation, revoke, receipt_field) = if browser {
                let session = sign_in(router).await;
                let mut mutation = request("POST", path, None, As::Session, &session.token);
                mutation
                    .headers_mut()
                    .insert("content-type", "application/json".parse().unwrap());
                let sign_out = request(
                    "POST",
                    "/management/v1/ui/sign-out",
                    None,
                    As::Session,
                    &session.token,
                );
                ("198.51.100.7:50000", mutation, sign_out, "signed_out")
            } else {
                let grant = desktop_grant(router, "manage", "panel").await;
                let revoke = format!(
                    "/management/v1/desktop/grants/{}/revoke",
                    grant["grant"]["id"].as_str().unwrap()
                );
                (
                    "127.0.0.1:50000",
                    desktop_request("POST", path, grant["token"].as_str().unwrap(), ""),
                    desktop_request("POST", &revoke, ADMIN, ""),
                    "revoked",
                )
            };
            let (entered, reading) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            *mutation.body_mut() = Body::from_stream(futures::stream::once(async move {
                entered.send(()).unwrap();
                released.await.unwrap();
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(body.as_bytes()))
            }));
            let client = from(router, peer);
            let pending = tokio::spawn(client.clone().oneshot(mutation));
            reading.await.unwrap();
            let (status, receipt) = value(client.oneshot(revoke).await.unwrap()).await;
            assert_eq!(status, 200);
            assert_eq!(receipt[receipt_field], true);
            let checkpoint = store.events_after(None, 1).unwrap().high_water;
            release.send(()).unwrap();
            let (status, denied) = value(pending.await.unwrap().unwrap()).await;
            assert_eq!(status, 401);
            assert_eq!(denied["error"]["code"], "unauthenticated");
            assert_eq!(before, value(admin("GET", KEYS, "").await.unwrap()).await);
            assert_eq!(store.events_after(None, 1).unwrap().high_water, checkpoint);
        }
    }
}

// T61: capabilities are authority, not merely state hints; operate still uses
// the identical admission handlers and cannot evict or submit another verb.
#[tokio::test]
async fn desktop_capabilities_and_lifecycle_authority() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        for scope in ["read", "operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "GET",
                    "/management/v1/desktop/status",
                    token,
                    "",
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let status: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                    .unwrap();
            assert_eq!(
                status["capabilities"]["actions"],
                match scope {
                    "read" => json!([]),
                    "operate" => json!(["start", "park", "stop"]),
                    _ => json!(["start", "park", "stop", "delete"]),
                }
            );
            if scope == "read" {
                for deployment in status["deployments"].as_array().unwrap() {
                    assert!(deployment["actions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|hint| hint["action"] == "delete"));
                    for instance in deployment["instances"].as_array().unwrap() {
                        assert!(!instance["actions"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|hint| hint["action"] == "delete"));
                    }
                }
                continue;
            }
            for instance in [false, true] {
                let uri = if instance {
                    format!(
                        "/management/v1/deployments/{}/instances/0/actions",
                        roles.id
                    )
                } else {
                    format!("/management/v1/deployments/{}/actions", roles.id)
                };
                for verb in [
                    "start",
                    "park",
                    "stop",
                    "delete",
                    "preinitialize",
                    "suspend",
                    "resume",
                ] {
                    for evict in [false, true] {
                        let body = json!({"expected_revision":999,"action":verb,"evict":evict})
                            .to_string();
                        let grant = from(router, "127.0.0.1:50000")
                            .oneshot(desktop_request("POST", &uri, token, &body))
                            .await
                            .unwrap();
                        let permitted = !evict && matches!(verb, "start" | "stop")
                            || (!instance
                                && !evict
                                && (verb == "park" || (scope == "manage" && verb == "delete")));
                        if permitted {
                            let mut admin_body: Value = serde_json::from_str(&body).unwrap();
                            admin_body["deadline_ms"] =
                                json!(keystone_protocol::now_unix_ms() + 60_000);
                            let admin = from(router, "127.0.0.1:50000")
                                .oneshot(desktop_request(
                                    "POST",
                                    &uri,
                                    ADMIN,
                                    &admin_body.to_string(),
                                ))
                                .await
                                .unwrap();
                            assert_eq!(grant.status(), admin.status(), "{instance} {verb}");
                            assert!(!grant.status().is_success());
                            let grant: Value = serde_json::from_slice(
                                &to_bytes(grant.into_body(), 4096).await.unwrap(),
                            )
                            .unwrap();
                            let admin: Value = serde_json::from_slice(
                                &to_bytes(admin.into_body(), 4096).await.unwrap(),
                            )
                            .unwrap();
                            assert_eq!(grant["error"]["code"], admin["error"]["code"]);
                        } else {
                            assert_eq!(grant.status(), 403, "{instance} {verb} evict={evict}");
                            let value: Value = serde_json::from_slice(
                                &to_bytes(grant.into_body(), 4096).await.unwrap(),
                            )
                            .unwrap();
                            assert_eq!(value["error"]["code"], "desktop_scope_refused");
                        }
                    }
                }
            }
        }
    }
}

// T61: revoke by name/id/all immediately closes grant-owned event streams,
// while listing returns only safe metadata and includes the bounded last use.
#[tokio::test]
async fn desktop_grants_list_and_immediate_stream_revocation() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        for scope in ["read", "operate", "manage"] {
            for mode in ["name", "id", "all"] {
                let issued = desktop_grant(router, scope, mode).await;
                let token = issued["token"].as_str().unwrap();
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request(
                        "GET",
                        "/management/v1/events?view=desktop",
                        token,
                        "",
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let mut stream = response.into_body().into_data_stream();
                let listed = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request(
                        "GET",
                        "/management/v1/desktop/grants",
                        ADMIN,
                        "",
                    ))
                    .await
                    .unwrap();
                let bytes = to_bytes(listed.into_body(), 4096).await.unwrap();
                let text = std::str::from_utf8(&bytes).unwrap();
                assert!(
                    !text.contains(token)
                        && !text.contains("digest")
                        && !text.contains("fingerprint")
                );
                let listed: Value = serde_json::from_slice(&bytes).unwrap();
                assert!(listed["grants"][0]["last_used_at_ms"].is_i64());
                let uri = match mode {
                    "name" => format!("/management/v1/desktop/grants/{mode}/revoke"),
                    "id" => format!(
                        "/management/v1/desktop/grants/{}/revoke",
                        issued["grant"]["id"].as_str().unwrap()
                    ),
                    _ => "/management/v1/desktop/grants/revoke-all".into(),
                };
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request("POST", &uri, ADMIN, ""))
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                tokio::time::timeout(Duration::from_secs(1), async {
                    while stream.next().await.is_some() {}
                })
                .await
                .unwrap();
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request(
                        "GET",
                        "/management/v1/desktop/status",
                        token,
                        "",
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), 401);
            }
        }
    }
}

// T61 / ADR 0046 security follow-up: grant streams and bounded body reads
// cannot take admin capacity, and a slow body does not hold the grant command
// slot or prevent a different grant from submitting a complete command.
#[tokio::test]
async fn grants_at_their_maximum_leave_admin_reads_streams_and_commands_free() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let actions = format!("/management/v1/deployments/{}/actions", roles.id);
        let body =
            json!({"expected_revision":999,"deadline_ms":keystone_protocol::now_unix_ms() + 60_000,"action":"start","evict":false})
                .to_string();
        let baseline = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request("POST", &actions, ADMIN, &body))
            .await
            .unwrap();
        let baseline_status = baseline.status();
        let baseline: Value =
            serde_json::from_slice(&to_bytes(baseline.into_body(), 4096).await.unwrap()).unwrap();
        assert_ne!(baseline["error"]["code"], "queue_full");

        let mut grants = Vec::new();
        for name in ["first", "second", "third"] {
            let issued = desktop_grant(router, "operate", name).await;
            grants.push(issued["token"].as_str().unwrap().to_owned());
        }
        let open = |token: String| {
            let router = router.clone();
            async move {
                from(&router, "127.0.0.1:50000")
                    .oneshot(desktop_request(
                        "GET",
                        "/management/v1/events?view=desktop",
                        &token,
                        "",
                    ))
                    .await
                    .unwrap()
            }
        };
        let mut streams = Vec::new();
        for token in [&grants[0], &grants[0], &grants[1], &grants[1]] {
            let response = open(token.clone()).await;
            assert_eq!(response.status(), 200);
            streams.push(response.into_body().into_data_stream());
        }
        // The per-grant cap and then the grants' own pool are exhausted.
        assert_eq!(open(grants[0].clone()).await.status(), 429);
        assert_eq!(open(grants[2].clone()).await.status(), 429);

        // Wait until the slow grant body is actually being read.
        let entered = Arc::new(tokio::sync::Notify::new());
        let slow = {
            let router = router.clone();
            let token = grants[0].clone();
            let uri = actions.clone();
            let entered = entered.clone();
            tokio::spawn(async move {
                from(&router, "127.0.0.1:50000")
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("authorization", format!("Bearer {token}"))
                            .header("content-type", "application/json")
                            .header("idempotency-key", "slow-body")
                            .body(Body::from_stream(futures::stream::once(async move {
                                entered.notify_one();
                                futures::future::pending::<Result<axum::body::Bytes, std::io::Error>>().await
                            })))
                            .unwrap(),
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        let mut grant_body: Value = serde_json::from_str(&body).unwrap();
        grant_body.as_object_mut().unwrap().remove("deadline_ms");
        let same = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request(
                "POST",
                &actions,
                &grants[0],
                &grant_body.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(value(same).await.1["error"]["code"], "queue_full");
        let another = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request(
                "POST",
                &actions,
                &grants[2],
                &grant_body.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(another.status(), baseline_status);
        let another = value(another).await.1;
        assert_eq!(another["error"]["code"], baseline["error"]["code"]);

        // Admin is served as without the load: a read, a stream, a command.
        let snapshot = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request("GET", "/management/v1/snapshot", ADMIN, ""))
            .await
            .unwrap();
        assert_eq!(snapshot.status(), 200);
        let admin_stream = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request("GET", "/management/v1/events", ADMIN, ""))
            .await
            .unwrap();
        assert_eq!(admin_stream.status(), 200);
        let command = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request("POST", &actions, ADMIN, &body))
            .await
            .unwrap();
        assert_eq!(command.status(), baseline_status);
        let command: Value =
            serde_json::from_slice(&to_bytes(command.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(command["error"]["code"], baseline["error"]["code"]);
        slow.abort();
        drop(streams);
    }
}

// T61 / ADR 0046: grant defaults use private deployment windows, cleanup stays
// authoritative, and durable activity identifies the grant rather than owner.
// The normal worker and ownership-capable Fake drive Start -> Ready -> Park ->
// Parked -> Wake -> Ready -> running Stop -> Stopped on both compositions.
// CPU/Fake coverage, not qualification of a real engine.
#[tokio::test]
async fn manage_defaults_cleanup_replay_revocation_and_named_audit() {
    for server in [false, true] {
        let roles = roles_with_sources_and_members(
            Arc::new(keystone_management::check::UnavailableSources),
            true,
        )
        .await;
        let router = if server {
            &roles.server
        } else {
            &roles.standalone
        };
        let issued = desktop_grant(router, "manage", "desktop operator").await;
        let token = issued["token"].as_str().unwrap();
        let grant_id = issued["grant"]["id"].as_str().unwrap();
        let uri = format!("/management/v1/deployments/{}/actions", roles.id);
        let command = |token: &str, action: &str, key: &str| {
            let mut request = desktop_request(
                "POST",
                &uri,
                token,
                &json!({"expected_revision":1,"action":action}).to_string(),
            );
            request
                .headers_mut()
                .insert("idempotency-key", key.parse().unwrap());
            request
        };
        // Missing deadlines remain invalid for both administrative credentials.
        let admin = from(router, "127.0.0.1:50000")
            .oneshot(command(ADMIN, "start", "admin-missing"))
            .await
            .unwrap();
        assert_eq!(value(admin).await.1["error"]["code"], "invalid_request");
        let session = sign_in(router).await;
        let session_response = from(router, "198.51.100.7:50000")
            .oneshot(request(
                "POST",
                &uri,
                Some(&json!({"expected_revision":1,"action":"start"})),
                As::Session,
                &session.token,
            ))
            .await
            .unwrap();
        assert_eq!(
            value(session_response).await.1["error"]["code"],
            "invalid_request"
        );
        for credential in [ADMIN, token] {
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "GET",
                    "/management/v1/desktop/status",
                    credential,
                    "",
                ))
                .await
                .unwrap();
            assert_eq!(
                value(response).await.1["capabilities"]["actions"],
                json!(["start", "park", "stop", "delete"])
            );
        }
        let start_before = keystone_protocol::now_unix_ms();
        let started = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "start", "grant-start"))
            .await
            .unwrap();
        let (status, started) = value(started).await;
        assert_eq!(status, 202, "{started}");
        let wait_for = |state: &'static str| {
            let router = router.clone();
            let id = roles.id.clone();
            async move {
                let mut last = Value::Null;
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let response = from(&router, "127.0.0.1:50000")
                            .oneshot(desktop_request(
                                "GET",
                                "/management/v1/desktop/status",
                                ADMIN,
                                "",
                            ))
                            .await
                            .unwrap();
                        let status: Value = serde_json::from_slice(
                            &to_bytes(response.into_body(), 1 << 20).await.unwrap(),
                        )
                        .unwrap();
                        let deployment = status["deployments"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|deployment| deployment["id"] == id);
                        last = deployment.map_or(Value::Null, |deployment| {
                            json!({
                                "state": deployment["state"],
                                "operation": deployment["operation"],
                                "last_problem": deployment["last_problem"],
                            })
                        });
                        if deployment.is_some_and(|deployment| {
                            deployment["state"] == state && deployment["operation"].is_null()
                        }) {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("server={server}: waiting for {state}, last={last}"));
            }
        };
        wait_for("ready").await;
        let refused = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "delete", "running-delete"))
            .await
            .unwrap();
        let (status, refused) = value(refused).await;
        assert_eq!(status, 409, "{refused}");
        assert_eq!(refused["error"]["code"], "delete_requires_cleanup");
        let response = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request(
                "GET",
                "/management/v1/desktop/status",
                token,
                "",
            ))
            .await
            .unwrap();
        let status = value(response).await.1;
        let deployment = status["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|deployment| deployment["id"] == roles.id)
            .unwrap();
        assert_eq!(deployment["state"], "ready");
        assert_eq!(
            deployment["last_problem"]["code"],
            "delete_requires_cleanup"
        );
        for scope in ["read", "operate"] {
            let grant = desktop_grant(router, scope, scope).await;
            let response = from(router, "127.0.0.1:50000")
                .oneshot(command(
                    grant["token"].as_str().unwrap(),
                    "delete",
                    "refused-delete",
                ))
                .await
                .unwrap();
            let (status, response) = value(response).await;
            assert_eq!(status, 403);
            assert_eq!(response["error"]["code"], "desktop_scope_refused");
        }
        let park_before = keystone_protocol::now_unix_ms();
        let parked = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "park", "grant-park"))
            .await
            .unwrap();
        let (status, parked) = value(parked).await;
        assert_eq!(status, 202, "{parked}");
        wait_for("parked").await;
        let wake_before = keystone_protocol::now_unix_ms();
        let woken = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "start", "grant-wake"))
            .await
            .unwrap();
        let (status, woken) = value(woken).await;
        assert_eq!(status, 202, "{woken}");
        wait_for("ready").await;
        let replay = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "start", "grant-wake"))
            .await
            .unwrap();
        let (status, replay) = value(replay).await;
        assert_eq!(status, 202, "{replay}");
        assert_eq!(replay["operation_id"], woken["operation_id"]);
        let stop_before = keystone_protocol::now_unix_ms();
        let stopped = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "stop", "grant-stop"))
            .await
            .unwrap();
        let (status, stopped) = value(stopped).await;
        assert_eq!(status, 202, "{stopped}");
        wait_for("stopped").await;
        // Stop replay has its own fault fixture, keeping this lifecycle
        // within one grant's eight-attempt burst allowance.
        let deleted = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "delete", "grant-delete"))
            .await
            .unwrap();
        let (status, deleted) = value(deleted).await;
        assert_eq!(status, 202, "{deleted}");
        let replay = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "delete", "grant-delete"))
            .await
            .unwrap();
        let (status, replay) = value(replay).await;
        assert_eq!(status, 202, "{replay}");
        assert_eq!(replay["operation_id"], deleted["operation_id"]);
        let after_actions = keystone_protocol::now_unix_ms();
        let private_store = Store::open(&roles._dir.path().join("srv.sqlite3")).unwrap();
        let windows = private_store.lifecycle_windows(&roles.id).unwrap().unwrap();
        let sql = rusqlite::Connection::open(roles._dir.path().join("srv.sqlite3")).unwrap();
        for (key, receipt) in [
            ("grant-start", &started),
            ("grant-park", &parked),
            ("grant-wake", &woken),
            ("grant-stop", &stopped),
            ("grant-delete", &deleted),
        ] {
            let principal: String = sql
                .query_row(
                    "SELECT principal_id FROM command_receipts WHERE idempotency_key=?1 LIMIT 1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(principal, format!("desktop:{grant_id}"));
            // T61 / ADR 0046: acceptance must durably link the receipt and
            // operation to this grant, including Park, Wake and running Stop.
            let (durable_count, matching_count): (usize, usize) = sql
                .query_row(
                    "SELECT COUNT(*),COALESCE(SUM(operation_id=?3),0)
                     FROM command_receipts WHERE principal_id=?1 AND idempotency_key=?2",
                    rusqlite::params![principal, key, receipt["operation_id"].as_str().unwrap()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert!(durable_count > 0, "{key}");
            assert_eq!(matching_count, durable_count, "{key}");
            let mut identity = sql
                .prepare(
                    "SELECT payload_json FROM management_events
                     WHERE kind='operation_command_accepted'
                     AND json_extract(payload_json,'$.operation_id')=?1",
                )
                .unwrap();
            let identities: Vec<Value> = identity
                .query_map([receipt["operation_id"].as_str().unwrap()], |row| {
                    let payload: String = row.get(0)?;
                    Ok(serde_json::from_str(&payload).unwrap())
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            // Deployment Park can have deployment and instance receipts;
            // every receipt gets its own identity link, not one per HTTP call.
            assert_eq!(identities.len(), durable_count, "{key}");
            let expected = json!({
                "version": "1",
                "principal_id": principal,
                "operation_id": receipt["operation_id"],
                "deployment_id": roles.id,
            });
            for identity in identities {
                assert_eq!(identity, expected, "{key}");
            }
            let deadline: i64 = sql
                .query_row(
                    "SELECT COALESCE(json_extract(response_json,'$.requested_deadline_ms'),
                                 json_extract(response_json,'$.deadline_ms'))
                 FROM command_receipts WHERE principal_id=?1 AND idempotency_key=?2 LIMIT 1",
                    rusqlite::params![principal, key],
                    |row| row.get(0),
                )
                .unwrap();
            let (before, window) = match key {
                "grant-start" => (start_before, windows.initialize_ms),
                "grant-park" => (park_before, windows.stop_ms),
                "grant-wake" => (wake_before, windows.initialize_ms),
                _ => (stop_before, windows.stop_ms),
            };
            assert!(
                deadline >= before + window && deadline <= after_actions + window,
                "{key}: {deadline} not in the configured {window}ms window"
            );
        }
        let mut query = sql.prepare(
            "SELECT kind,payload_json FROM management_events WHERE kind LIKE 'desktop_action_%'",
        ).unwrap();
        let events: Vec<(String, Value)> = query
            .query_map([], |row| {
                let payload: String = row.get(1)?;
                Ok((row.get(0)?, serde_json::from_str(&payload).unwrap()))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for action in ["start", "park", "stop", "delete"] {
            for outcome in ["requested", "accepted"] {
                assert!(events.iter().any(|(kind, payload)| kind
                    == &format!("desktop_action_{outcome}")
                    && payload["grant_id"] == grant_id
                    && payload["grant_name"] == "desktop operator"
                    && payload["action"] == action));
            }
        }
        assert!(events
            .iter()
            .any(|(kind, payload)| kind == "desktop_action_refused"
                && payload["action"] == "delete"
                && payload["idempotency_key"] == "running-delete"));
        let response = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request(
                "POST",
                &format!("/management/v1/desktop/grants/{grant_id}/revoke"),
                ADMIN,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let response = from(router, "127.0.0.1:50000")
            .oneshot(command(token, "delete", "after-revoke"))
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
    }
}

// T61 / ADR 0046 security follow-up M1: invented targets and pre-action
// refusals cannot write activity; only real attempted actions use the budget.
#[tokio::test]
async fn grant_audit_requires_existing_targets_and_limits_real_attempts() {
    let roles = roles().await;
    let sql = rusqlite::Connection::open(roles._dir.path().join("srv.sqlite3")).unwrap();
    let counts = || {
        sql.query_row(
            "SELECT COALESCE((SELECT MAX(sequence) FROM management_events),0),
                (SELECT COUNT(*) FROM management_events WHERE kind LIKE 'desktop_action_%'),
                (SELECT COUNT(*) FROM command_receipts)",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap()
    };
    for router in [&roles.standalone, &roles.server] {
        for scope in ["operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            let absent = ulid::Ulid::new().to_string();
            let before = counts();
            for suffix in [
                format!("{absent}/actions"),
                format!("{}/instances/1/actions", roles.id),
            ] {
                for _ in 0..12 {
                    let response = from(router, "127.0.0.1:50000")
                        .oneshot(desktop_request(
                            "POST",
                            &format!("/management/v1/deployments/{suffix}"),
                            token,
                            r#"{"expected_revision":1,"action":"stop"}"#,
                        ))
                        .await
                        .unwrap();
                    let (status, body) = value(response).await;
                    assert_eq!(status, 404, "{body}");
                    assert_eq!(body["error"]["code"], "not_found");
                }
            }
            let uri = format!("/management/v1/deployments/{}/actions", roles.id);
            for (path, body, expected) in [
                (uri.as_str(), "{}", 400),
                (
                    uri.as_str(),
                    r#"{"expected_revision":1,"action":"preinitialize"}"#,
                    403,
                ),
                ("/management/v1/desktop/grants", "", 403),
            ] {
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request("POST", path, token, body))
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected);
            }
            assert_eq!(counts(), before);
            for index in 0..8 {
                let mut request = desktop_request(
                    "POST",
                    &uri,
                    token,
                    r#"{"expected_revision":999,"action":"stop"}"#,
                );
                request.headers_mut().insert(
                    "idempotency-key",
                    format!("budget-{index}").parse().unwrap(),
                );
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(request)
                    .await
                    .unwrap();
                let (status, body) = value(response).await;
                assert_eq!(status, 409, "{body}");
                assert_eq!(body["error"]["code"], "revision_conflict");
            }
            let exhausted = counts();
            assert_eq!(exhausted.1, before.1 + 16);
            assert_eq!(exhausted.2, before.2);
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "POST",
                    &uri,
                    token,
                    r#"{"expected_revision":1,"action":"stop"}"#,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), 429);
            let body = value(response).await.1;
            assert_eq!(body["error"]["code"], "queue_full");
            assert_eq!(body["error"]["retryable"], true);
            assert_eq!(counts(), exhausted);
            let other = desktop_grant(router, "operate", &format!("other-{scope}")).await;
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "POST",
                    &uri,
                    other["token"].as_str().unwrap(),
                    r#"{"expected_revision":999,"action":"stop"}"#,
                ))
                .await
                .unwrap();
            assert_eq!(
                value(response).await.1["error"]["code"],
                "revision_conflict"
            );
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "POST",
                    &uri,
                    ADMIN,
                    &json!({"expected_revision":999,"action":"stop",
                        "deadline_ms":keystone_protocol::now_unix_ms()+60_000})
                    .to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(
                value(response).await.1["error"]["code"],
                "revision_conflict"
            );
        }
    }
}

// T61 / ADR 0046 security follow-up M2: every explicit deadline spelling is
// refused before audit or lifecycle work, on both grant action routes.
#[tokio::test]
async fn grant_clients_cannot_supply_a_deadline_on_either_action_route() {
    let roles = roles().await;
    let sql = rusqlite::Connection::open(roles._dir.path().join("srv.sqlite3")).unwrap();
    for router in [&roles.standalone, &roles.server] {
        for scope in ["read", "operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            for suffix in ["actions", "instances/0/actions"] {
                for deadline in [
                    json!(1),
                    json!(i64::MAX),
                    json!(0),
                    json!(-1),
                    Value::Null,
                    json!("future"),
                ] {
                    let response = from(router, "127.0.0.1:50000")
                        .oneshot(desktop_request(
                            "POST",
                            &format!("/management/v1/deployments/{}/{suffix}", roles.id),
                            token,
                            &json!({"expected_revision":1,"action":"stop","deadline_ms":deadline})
                                .to_string(),
                        ))
                        .await
                        .unwrap();
                    let (status, body) = value(response).await;
                    assert_eq!(status, if scope == "read" { 403 } else { 400 }, "{body}");
                    assert_eq!(
                        body["error"]["code"],
                        if scope == "read" {
                            "desktop_scope_refused"
                        } else {
                            "invalid_request"
                        }
                    );
                }
            }
        }
    }
    let audits: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM management_events WHERE kind LIKE 'desktop_action_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audits, 0);
}

// T61 T63: a missing target and a key write share a grant's action window.
// Stream disconnect/reconnect has a separate window, not just a slot.
#[tokio::test]
async fn grant_refusal_and_stream_open_rates_are_independent_and_per_permission() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let issued = desktop_grant(router, "manage", "active").await;
        let other = desktop_grant(router, "operate", "independent").await;
        let token = issued["token"].as_str().unwrap();
        let other = other["token"].as_str().unwrap();
        let unknown = format!("/management/v1/deployments/{}/actions", ulid::Ulid::new());
        let stream = "/management/v1/events?view=desktop";
        let body = r#"{"expected_revision":1,"action":"stop"}"#;
        let keys = "/management/v1/inference/keys";
        let first = from(router, "127.0.0.1:50000")
            .oneshot(desktop_request("POST", keys, token, r#"{"name":"budget"}"#))
            .await
            .unwrap();
        assert_eq!(first.status(), 201);
        for (method, path, data, allowed, status) in [
            ("POST", unknown.as_str(), body, 63, 404),
            ("GET", stream, "", 8, 200),
        ] {
            for _ in 0..allowed {
                let response = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request(method, path, token, data))
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
                drop(response);
                tokio::task::yield_now().await;
            }
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(method, path, token, data))
                .await
                .unwrap();
            let retry: u64 = response.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!((1..=60).contains(&retry));
            let (status_code, problem) = value(response).await;
            assert_eq!(status_code, 429);
            assert_eq!(problem["error"]["code"], "queue_full");
            assert_eq!(problem["error"]["retryable"], true);
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(method, path, other, data))
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
        for path in [keys, "/management/v1/inference/keys/budget/revoke"] {
            let request = desktop_request("POST", path, token, "").map(|_| {
                Body::from_stream(futures::stream::poll_fn(
                    |_| -> std::task::Poll<Option<Result<axum::body::Bytes, std::io::Error>>> {
                        panic!("a rate-limited key request must not read its body")
                    },
                ))
            });
            let response = from(router, "127.0.0.1:50000")
                .oneshot(request)
                .await
                .unwrap();
            assert!(response.headers().contains_key("retry-after"));
            let (status, problem) = value(response).await;
            assert_eq!(status, 429);
            assert_eq!(problem["error"]["code"], "queue_full");
        }
    }
}

// T61 / ADR 0046 security follow-up L5: a status read past the eighth in a
// second cannot reach the snapshot; other grants and admin retain their own
// capacity. Issue #416: nine reads need not land inside one real second on a
// loaded machine, so the grant polls until refused instead of assuming that
// the ninth is. The limiter's own tests fix the exact window on a given clock.
#[tokio::test]
async fn grant_status_read_rate_is_per_grant_and_does_not_throttle_admin() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let issued = desktop_grant(router, "read", "poller").await;
        let token = issued["token"].as_str().unwrap();
        let mut accepted = 0;
        let refused = loop {
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "GET",
                    "/management/v1/desktop/status",
                    token,
                    "",
                ))
                .await
                .unwrap();
            if response.status() != 200 {
                break response;
            }
            accepted += 1;
            assert!(accepted < 400, "a polling grant was never refused");
        };
        assert!(accepted >= 8, "refused after {accepted} reads");
        let (status, body) = value(refused).await;
        assert_eq!(status, 429);
        assert_eq!(body["error"]["code"], "queue_full");
        assert_eq!(body["error"]["retryable"], true);
        let other = desktop_grant(router, "read", "other-poller").await;
        for credential in [ADMIN, other["token"].as_str().unwrap()] {
            let response = from(router, "127.0.0.1:50000")
                .oneshot(desktop_request(
                    "GET",
                    "/management/v1/desktop/status",
                    credential,
                    "",
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
        }
    }
}

// T61 / ADR 0046 security follow-up: failure to append the outcome cannot
// change the response to an action whose acceptance is already durable.
#[tokio::test]
async fn accepted_grant_action_survives_outcome_audit_storage_failure() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let issued = desktop_grant(router, "operate", "audit-fault").await;
        let sql = rusqlite::Connection::open(roles._dir.path().join("srv.sqlite3")).unwrap();
        sql.execute_batch(
            "CREATE TRIGGER fail_desktop_outcome BEFORE INSERT ON management_events
            WHEN NEW.kind IN ('desktop_action_accepted','desktop_action_refused')
            BEGIN SELECT RAISE(ABORT,'private diagnostic'); END;",
        )
        .unwrap();
        let mut request = desktop_request(
            "POST",
            &format!("/management/v1/deployments/{}/actions", roles.id),
            issued["token"].as_str().unwrap(),
            r#"{"expected_revision":1,"action":"stop"}"#,
        );
        request
            .headers_mut()
            .insert("idempotency-key", "outcome-fault".parse().unwrap());
        let response = from(router, "127.0.0.1:50000")
            .oneshot(request)
            .await
            .unwrap();
        let (status, receipt) = value(response).await;
        assert_eq!(status, 202, "{receipt}");
        assert!(!receipt.to_string().contains("private diagnostic"));
        let mut replay = desktop_request(
            "POST",
            &format!("/management/v1/deployments/{}/actions", roles.id),
            issued["token"].as_str().unwrap(),
            r#"{"expected_revision":1,"action":"stop"}"#,
        );
        replay
            .headers_mut()
            .insert("idempotency-key", "outcome-fault".parse().unwrap());
        let replay = from(router, "127.0.0.1:50000")
            .oneshot(replay)
            .await
            .unwrap();
        let (status, replay) = value(replay).await;
        assert_eq!(status, 202, "{replay}");
        assert_eq!(replay["operation_id"], receipt["operation_id"]);
        let principal: String = sql
            .query_row(
                "SELECT principal_id FROM command_receipts WHERE idempotency_key='outcome-fault'
             AND principal_id=?1",
                [format!(
                    "desktop:{}",
                    issued["grant"]["id"].as_str().unwrap()
                )],
                |row| row.get(0),
            )
            .unwrap();
        assert!(principal.starts_with("desktop:"));
        let linked: i64 = sql
            .query_row(
                "SELECT COUNT(*) FROM management_events WHERE kind='operation_command_accepted'
             AND json_extract(payload_json,'$.principal_id')=?1
             AND json_extract(payload_json,'$.operation_id')=?2",
                rusqlite::params![principal, receipt["operation_id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(linked, 1);
        let requested: i64 = sql
            .query_row(
                "SELECT COUNT(*) FROM management_events WHERE kind='desktop_action_requested'
             AND json_extract(payload_json,'$.idempotency_key')='outcome-fault'
             AND json_extract(payload_json,'$.grant_id')=?1",
                [issued["grant"]["id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(requested, 2);
        let accepted: i64 = sql
            .query_row(
                "SELECT COUNT(*) FROM management_events WHERE kind='desktop_action_accepted'
             AND json_extract(payload_json,'$.grant_id')=?1",
                [issued["grant"]["id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(accepted, 0);
        let mut refused = desktop_request(
            "POST",
            &format!("/management/v1/deployments/{}/actions", roles.id),
            issued["token"].as_str().unwrap(),
            r#"{"expected_revision":999,"action":"stop"}"#,
        );
        refused
            .headers_mut()
            .insert("idempotency-key", "refused-outcome".parse().unwrap());
        let response = from(router, "127.0.0.1:50000")
            .oneshot(refused)
            .await
            .unwrap();
        let (status, refusal) = value(response).await;
        assert_eq!(status, 409, "{refusal}");
        assert_eq!(refusal["error"]["code"], "revision_conflict");
        assert!(!refusal.to_string().contains("private diagnostic"));
        sql.execute_batch("DROP TRIGGER fail_desktop_outcome;")
            .unwrap();
    }
}

// T61 / ADR 0046: grant bodies stop at 4 KiB without lowering the privileged
// 1 MiB ceiling; test JSON whitespace so body size is the only difference.
#[tokio::test]
async fn grant_body_limit_is_four_kib_on_both_action_routes_and_roles() {
    let roles = roles().await;
    let padded = |size| {
        let mut body = r#"{"expected_revision":999,"action":"stop"}"#.to_owned();
        body.extend(std::iter::repeat_n(' ', size - body.len()));
        body
    };
    for router in [&roles.standalone, &roles.server] {
        for scope in ["operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            for suffix in ["actions", "instances/0/actions"] {
                let uri = format!("/management/v1/deployments/{}/{suffix}", roles.id);
                let too_large = from(router, "127.0.0.1:50000")
                    .oneshot(desktop_request("POST", &uri, token, &padded(4097)))
                    .await
                    .unwrap();
                let (status, body) = value(too_large).await;
                assert_eq!(status, 413, "{body}");
                assert_eq!(body["error"]["code"], "body_too_large");
                for credential in [token, ADMIN] {
                    let mut body = if credential == ADMIN {
                        json!({"expected_revision":999,"action":"stop",
                            "deadline_ms":keystone_protocol::now_unix_ms()+60_000})
                        .to_string()
                    } else {
                        padded(4096)
                    };
                    if credential == ADMIN {
                        body.extend(std::iter::repeat_n(' ', 4097 - body.len()));
                    }
                    let response = from(router, "127.0.0.1:50000")
                        .oneshot(desktop_request("POST", &uri, credential, &body))
                        .await
                        .unwrap();
                    let (status, body) = value(response).await;
                    assert_eq!(status, 409, "{body}");
                    assert_eq!(body["error"]["code"], "revision_conflict");
                }
            }
        }
    }
}

const DESKTOP_STATUS: &str = "/management/v1/desktop/status";

async fn desktop_status_of(router: &Router, request: Request<Body>, peer: &str) -> Value {
    let (status, value) = value(from(router, peer).oneshot(request).await.unwrap()).await;
    assert_eq!(status, 200, "{value}");
    value
}

// ADR 0046 P4 / T61: a status read names the credential that made it and, for
// a grant, its scope, on both roles; it is not inferred from the verbs offered
// (a session and a manage grant may send the same four).
#[tokio::test]
async fn desktop_status_names_the_credential_and_scope_that_read_it() {
    let roles = roles().await;
    for router in [&roles.standalone, &roles.server] {
        let session = sign_in(router).await;
        let mut reads = vec![
            (
                "admin",
                json!(null),
                desktop_status_of(
                    router,
                    desktop_request("GET", DESKTOP_STATUS, ADMIN, ""),
                    "127.0.0.1:50000",
                )
                .await,
            ),
            (
                "session",
                json!(null),
                desktop_status_of(
                    router,
                    request("GET", DESKTOP_STATUS, None, As::Session, &session.token),
                    "198.51.100.7:50000",
                )
                .await,
            ),
        ];
        for scope in ["read", "operate", "manage"] {
            let issued = desktop_grant(router, scope, scope).await;
            let token = issued["token"].as_str().unwrap();
            reads.push((
                "desktop_grant",
                json!(scope),
                desktop_status_of(
                    router,
                    desktop_request("GET", DESKTOP_STATUS, token, ""),
                    "127.0.0.1:50000",
                )
                .await,
            ));
        }
        for (kind, scope, status) in reads {
            assert_eq!(status["capabilities"]["desktop_grants"], true);
            assert_eq!(status["capabilities"]["credential_kind"], kind);
            assert_eq!(status["capabilities"]["grant_scope"], scope);
        }
    }
}

// ADR 0046 / T61: a Start for a model that is already running is answered with
// the administrator's own closed code under a grant, in the projection's fixed
// words; it is a refusal of the request, so it is not kept as the model's last
// problem for every other reader of status.
#[tokio::test]
async fn start_of_a_running_model_keeps_its_code_and_is_not_its_last_problem() {
    for server in [false, true] {
        let roles = roles_with_sources_and_members(
            Arc::new(keystone_management::check::UnavailableSources),
            true,
        )
        .await;
        let router = if server {
            &roles.server
        } else {
            &roles.standalone
        };
        let issued = desktop_grant(router, "operate", "operator").await;
        let token = issued["token"].as_str().unwrap();
        let uri = format!("/management/v1/deployments/{}/actions", roles.id);
        let start = |token: &str, key: &str, deadline: Option<i64>| {
            let mut body = json!({"expected_revision":1,"action":"start"});
            if let Some(deadline) = deadline {
                body["deadline_ms"] = json!(deadline);
            }
            let mut request = desktop_request("POST", &uri, token, &body.to_string());
            request
                .headers_mut()
                .insert("idempotency-key", key.parse().unwrap());
            request
        };
        let (accepted, body) = value(
            from(router, "127.0.0.1:50000")
                .oneshot(start(token, "first-start", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(accepted, 202, "server={server}: {body}");
        let mut last = Value::Null;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = desktop_status_of(
                    router,
                    desktop_request("GET", DESKTOP_STATUS, ADMIN, ""),
                    "127.0.0.1:50000",
                )
                .await;
                let deployment = status["deployments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|deployment| deployment["id"] == roles.id)
                    .cloned()
                    .unwrap_or(Value::Null);
                if deployment["state"] == "ready" && deployment["operation"].is_null() {
                    return;
                }
                last = deployment;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("server={server}: waiting for ready, last={last}"));
        let (_, words, _) =
            keystone_management::desktop::public_refusal("deployment_already_running").unwrap();
        let (status, grant) = value(
            from(router, "127.0.0.1:50000")
                .oneshot(start(token, "second-start", None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 409, "server={server}: {grant}");
        assert_eq!(grant["error"]["code"], "deployment_already_running");
        assert_eq!(grant["error"]["message"], words);
        assert_eq!(grant["error"]["retryable"], false);
        let (status, admin) = value(
            from(router, "127.0.0.1:50000")
                .oneshot(start(
                    ADMIN,
                    "admin-second-start",
                    Some(keystone_protocol::now_unix_ms() + 60_000),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 409, "server={server}: {admin}");
        assert_eq!(admin["error"]["code"], grant["error"]["code"]);
        let status = desktop_status_of(
            router,
            desktop_request("GET", DESKTOP_STATUS, token, ""),
            "127.0.0.1:50000",
        )
        .await;
        let deployment = status["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|deployment| deployment["id"] == roles.id)
            .unwrap();
        assert_eq!(deployment["state"], "ready");
        assert!(
            deployment["last_problem"].is_null(),
            "server={server}: {}",
            deployment["last_problem"]
        );
        // The start hint explains itself in fixed words, never a generic text.
        let hint = &deployment["actions"][0];
        assert_eq!(hint["action"], "start");
        assert_eq!(hint["allowed"], false);
        let code = hint["refusal"]["code"].as_str().unwrap();
        let (_, reason, action) = keystone_management::desktop::public_refusal(code).unwrap();
        assert_eq!(hint["refusal"]["reason"], reason, "{code}");
        assert_eq!(hint["refusal"]["action"], action, "{code}");
    }
}
