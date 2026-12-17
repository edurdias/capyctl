//! T61 / ADR 0046 P4: transport restrictions and credential lifetime.
use axum::{
    body::{to_bytes, Body},
    extract::connect_info::MockConnectInfo,
    http::Request,
    Router,
};
use keystone_management::{
    compose::{self, ManagementPeer, RoleListener},
    ui_sessions::SessionVerifier,
    ManagementCredentials,
};
use keystone_store::Store;
use serde_json::{json, Value};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tower::ServiceExt;
const ADMIN: &str = "management-credential-012345678901234567890";
const ROTATED: &str = "management-credential-rotated-01234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";
fn role(path: &Path, admin: &str) -> Router {
    compose::compose(
        SessionVerifier::open(
            ManagementCredentials::from_trusted_resolver(admin, INFERENCE).unwrap(),
            Store::open(path).unwrap(),
        )
        .unwrap(),
        None,
        [Router::new().route(
            "/management/v1/desktop/status",
            axum::routing::get(|| async { "status" }),
        )],
    )
}
fn dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}
fn from(router: &Router, peer: &str) -> Router {
    router.clone().layer(MockConnectInfo(ManagementPeer {
        peer: peer.parse().unwrap(),
        local: Some("192.0.2.1:7443".parse().unwrap()),
    }))
}
fn request(method: &str, path: &str, token: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}
async fn issue(router: &Router, scope: &str) -> Value {
    let response = from(router, "127.0.0.1:50000")
        .oneshot(request(
            "POST",
            "/management/v1/desktop/grants",
            ADMIN,
            &json!({"scope":scope,"name":"desktop"}).to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}
async fn status(router: &Router, token: &str) -> u16 {
    from(router, "127.0.0.1:50000")
        .oneshot(request("GET", "/management/v1/desktop/status", token, ""))
        .await
        .unwrap()
        .status()
        .as_u16()
}

// T61 / ADR 0046 manage amendment: every advertised scope can be issued,
// stored and used through the actual management boundary.
#[tokio::test]
async fn the_administrator_can_issue_each_scope_over_http() {
    for scope in ["read", "operate", "manage"] {
        let dir = dir();
        let router = role(&dir.path().join("state.sqlite3"), ADMIN);
        let issued = issue(&router, scope).await;
        assert_eq!(issued["grant"]["scope"], scope);
        assert_eq!(
            status(&router, issued["token"].as_str().unwrap()).await,
            200
        );
    }
}
// T61: grant transport is stricter than admin's local-bind-address exception;
// the exact shared forwarding predicate refuses even empty header values.
#[tokio::test]
async fn grants_require_loopback_without_any_proxy_header() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    let issued = issue(&router, "read").await;
    let token = issued["token"].as_str().unwrap();
    assert_eq!(status(&router, token).await, 200);
    for peer in ["198.51.100.7:50000", "192.0.2.1:50000"] {
        let response = from(&router, peer)
            .oneshot(request("GET", "/management/v1/desktop/status", token, ""))
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
    }
    for header in [
        "Forwarded",
        "X-Forwarded-For",
        "X-Forwarded-Host",
        "X-Forwarded-Proto",
        "X-Forwarded-Anything",
        "X-Real-IP",
        "Via",
        "CF-Connecting-IP",
        "True-Client-IP",
        "Tailscale-User-Login",
        "Tailscale-Anything",
        "X-Client-IP",
        "X-Cluster-Client-IP",
        "Fastly-Client-IP",
        "X-Original-Forwarded-For",
        "Client-IP",
        "X-Envoy-External-Address",
    ] {
        for value in ["", "127.0.0.1"] {
            let mut req = request("GET", "/management/v1/desktop/status", token, "");
            req.headers_mut().insert(
                axum::http::HeaderName::from_bytes(header.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
            let response = from(&router, "127.0.0.1:50000").oneshot(req).await.unwrap();
            assert_eq!(response.status(), 401, "{header}");
            let value: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(value["error"]["code"], "unauthenticated");
        }
    }
    // A real IPv4 and IPv6 loopback socket use the same connect-info path as roles.
    for bind in ["127.0.0.1:0", "[::1]:0"] {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                RoleListener::new(listener),
                app.into_make_service_with_connect_info::<ManagementPeer>(),
            )
            .await
            .unwrap();
        });
        let response = reqwest::Client::new()
            .get(format!("http://{address}/management/v1/desktop/status"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        server.abort();
    }
}
// T61: persisted grants survive ordinary restart, not admin rotation or a
// reinitialized role store. A valid grant never manages grants or links.
#[tokio::test]
async fn restart_rotation_reinitialization_and_grant_management_refusal() {
    let dir = dir();
    let path = dir.path().join("state.sqlite3");
    let router = role(&path, ADMIN);
    let issued = issue(&router, "read").await;
    let token = issued["token"].as_str().unwrap();
    for (method, uri) in [
        ("GET", "/management/v1/desktop/grants"),
        ("POST", "/management/v1/desktop/grants"),
        ("POST", "/management/v1/desktop/grants/desktop/revoke"),
        ("POST", "/management/v1/desktop/grants/revoke-all"),
        ("POST", "/management/v1/ui/sign-in-links"),
    ] {
        let response = from(&router, "127.0.0.1:50000")
            .oneshot(request(method, uri, token, ""))
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
    }
    drop(router);
    let restarted = role(&path, ADMIN);
    assert_eq!(status(&restarted, token).await, 200);
    drop(restarted);
    let rotated = role(&path, ROTATED);
    assert_eq!(status(&rotated, token).await, 401);
    drop(rotated);
    // Same admin, new role state: an old bearer cannot cross the new incarnation.
    let reinitialized = role(&dir.path().join("fresh-state.sqlite3"), ADMIN);
    assert_eq!(status(&reinitialized, token).await, 401);
}
// T61 / ADR 0046 M1: failures are throttled, never a lockout. Failing requests
// wait a short delay a few at a time and the rest get 429 with Retry-After,
// but a valid grant and the admin token are served at once meanwhile, and one
// stale token that keeps failing is limited on its own.
#[tokio::test]
async fn failing_grant_tokens_are_throttled_while_a_valid_grant_always_works() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    let issued = issue(&router, "read").await;
    let valid = issued["token"].as_str().unwrap().to_owned();
    let attempts = |tokens: Vec<String>| {
        tokens
            .into_iter()
            .map(|token| {
                let router = router.clone();
                tokio::spawn(async move {
                    let response = from(&router, "127.0.0.1:50000")
                        .oneshot(request("GET", "/management/v1/desktop/status", &token, ""))
                        .await
                        .unwrap();
                    (
                        response.status().as_u16(),
                        response
                            .headers()
                            .get("retry-after")
                            .map(|v| v.to_str().unwrap().to_owned()),
                    )
                })
            })
            .collect::<Vec<_>>()
    };
    // Eight distinct failing tokens at once.
    let failing = attempts((0..8).map(|n| format!("desktop_{n:064x}")).collect());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(status(&router, &valid).await, 200);
    assert_eq!(status(&router, ADMIN).await, 200);
    assert!(
        failing.iter().any(|attempt| !attempt.is_finished()),
        "failing requests are still waiting out their delay"
    );
    let mut results = Vec::new();
    for attempt in failing {
        results.push(attempt.await.unwrap());
    }
    assert_eq!(results.iter().filter(|(s, _)| *s == 401).count(), 4);
    let refused: Vec<_> = results.iter().filter(|(s, _)| *s == 429).collect();
    assert_eq!(refused.len(), 4);
    assert!(refused
        .iter()
        .all(|(_, after)| after.as_deref() == Some("1")));
    // One stale token fails past its own limit: it alone gets a long Retry-After.
    let stale = format!("desktop_{}", "f".repeat(64));
    for attempt in attempts(vec![stale.clone(); 8]) {
        attempt.await.unwrap();
    }
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(request("GET", "/management/v1/desktop/status", &stale, ""))
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let after: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((2..=60).contains(&after), "{after}");
    assert_eq!(
        status(&router, &format!("desktop_{}", "e".repeat(64))).await,
        401
    );
    assert_eq!(status(&router, &valid).await, 200);
    assert_eq!(status(&router, ADMIN).await, 200);
}

// ADR 0046 L4: the admin token is refused behind any forwarding header too, by
// the same single list the grants use.
#[tokio::test]
async fn admin_and_grants_share_one_forwarding_header_list() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    for header in [
        "Forwarded",
        "X-Forwarded-For",
        "X-Real-IP",
        "Via",
        "CF-Connecting-IP",
        "True-Client-IP",
        "Tailscale-User-Login",
        "X-Client-IP",
        "X-Cluster-Client-IP",
        "Fastly-Client-IP",
        "X-Original-Forwarded-For",
        "Client-IP",
        "X-Envoy-External-Address",
    ] {
        let mut req = request("GET", "/management/v1/desktop/status", ADMIN, "");
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(header.as_bytes()).unwrap(),
            "203.0.113.9".parse().unwrap(),
        );
        let response = from(&router, "127.0.0.1:50000").oneshot(req).await.unwrap();
        assert_eq!(response.status(), 401, "{header}");
    }
    assert_eq!(status(&router, ADMIN).await, 200);
}

// ADR 0046 L6: grants are bounded in number, with a typed refusal that a
// revocation lifts.
#[tokio::test]
async fn the_number_of_grants_is_bounded_with_a_typed_refusal() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    let issue = |name: String| {
        let router = router.clone();
        async move {
            from(&router, "127.0.0.1:50000")
                .oneshot(request(
                    "POST",
                    "/management/v1/desktop/grants",
                    ADMIN,
                    &json!({"scope":"read","name":name}).to_string(),
                ))
                .await
                .unwrap()
        }
    };
    for index in 0..16 {
        assert_eq!(issue(format!("grant-{index}")).await.status(), 201);
    }
    let refused = issue("one-more".into()).await;
    assert_eq!(refused.status(), 409);
    let value: Value =
        serde_json::from_slice(&to_bytes(refused.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["error"]["code"], "desktop_grant_limit");
    let revoked = from(&router, "127.0.0.1:50000")
        .oneshot(request(
            "POST",
            "/management/v1/desktop/grants/grant-0/revoke",
            ADMIN,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    assert_eq!(issue("one-more".into()).await.status(), 201);
}

// T61: Authorization takes precedence even over a valid admin-authority cookie.
// A browser session cannot issue, inspect or revoke desktop grants either.
#[tokio::test]
async fn grants_never_fall_back_to_cookies_and_sessions_cannot_manage_them() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(request(
            "POST",
            "/management/v1/ui/sign-in-links",
            ADMIN,
            "",
        ))
        .await
        .unwrap();
    let link: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(
            Request::post("/management/v1/ui/sessions")
                .header("host", "localhost:7443")
                .header("origin", "http://localhost:7443")
                .header("x-keystone-ui", "1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"token":link["token"]}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    for (method, uri) in [
        ("GET", "/management/v1/desktop/grants"),
        ("POST", "/management/v1/desktop/grants"),
        ("POST", "/management/v1/desktop/grants/desktop/revoke"),
        ("POST", "/management/v1/desktop/grants/revoke-all"),
    ] {
        let response = from(&router, "127.0.0.1:50000")
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", "localhost:7443")
                    .header("origin", "http://localhost:7443")
                    .header("x-keystone-ui", "1")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["error"]["code"], "admin_required");
    }
    let mut req = request(
        "GET",
        "/management/v1/desktop/status",
        "desktop_invalid",
        "",
    );
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut()
        .insert("x-keystone-ui", "1".parse().unwrap());
    let response = from(&router, "127.0.0.1:50000").oneshot(req).await.unwrap();
    assert_eq!(response.status(), 401);
}

// T61 / ADR 0046: a duplicate name is a conflict, never an internal failure,
// another token, or an implicit replacement/widening of the original grant.
#[tokio::test]
async fn duplicate_grant_name_has_a_specific_refusal_and_preserves_the_original() {
    let dir = dir();
    let router = role(&dir.path().join("state.sqlite3"), ADMIN);
    let original = issue(&router, "read").await;
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(request(
            "POST",
            "/management/v1/desktop/grants",
            ADMIN,
            &json!({"scope":"manage","name":"desktop"}).to_string(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    let refusal: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(refusal["error"]["code"], "desktop_grant_name_taken");
    assert_eq!(
        refusal["error"]["message"],
        "A desktop permission with this name already exists."
    );
    assert!(refusal.get("token").is_none());
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(request("GET", "/management/v1/desktop/grants", ADMIN, ""))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let listed: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(listed["grants"].as_array().unwrap().len(), 1);
    assert_eq!(listed["grants"][0]["id"], original["grant"]["id"]);
    assert_eq!(listed["grants"][0]["scope"], "read");
    assert_eq!(
        status(&router, original["token"].as_str().unwrap()).await,
        200
    );
    let response = from(&router, "127.0.0.1:50000")
        .oneshot(request(
            "POST",
            &format!(
                "/management/v1/desktop/grants/{}/revoke",
                original["grant"]["id"].as_str().unwrap()
            ),
            ADMIN,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let replacement = issue(&router, "read").await;
    assert_ne!(replacement["grant"]["id"], original["grant"]["id"]);
}
