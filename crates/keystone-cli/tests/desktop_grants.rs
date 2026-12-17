//! T61 / ADR 0046 P4: public grammar, private output and HTTP grant workflows.
//! CPU/Fake-engine coverage is not native engine qualification.
mod support;
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use keystone_cli::grammar::{self, Command, DesktopScope, DesktopTokenSource};
use serde_json::{json, Value};
use std::{
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    sync::{Arc, Mutex},
};

// T61: no bearer value is accepted as argv; credential source/address are
// paired, scoped to desktop reads and mutually exclusive.
#[test]
fn grant_grammar_and_private_sources() {
    assert_eq!(
        grammar::parse(["keystone", "desktop", "authorize", "--scope", "read"]).unwrap(),
        Command::DesktopAuthorize {
            name: None,
            scope: DesktopScope::Read,
            token_file: None,
            print_token: false
        }
    );
    assert_eq!(
        grammar::parse([
            "keystone",
            "desktop",
            "authorize",
            "--scope",
            "operate",
            "--name",
            "panel",
            "--token-file",
            "private/grant"
        ])
        .unwrap(),
        Command::DesktopAuthorize {
            name: Some("panel".into()),
            scope: DesktopScope::Operate,
            token_file: Some("private/grant".into()),
            print_token: false
        }
    );
    assert!(matches!(
        grammar::parse([
            "keystone",
            "desktop",
            "authorize",
            "--scope",
            "read",
            "--print-token"
        ]),
        Ok(Command::DesktopAuthorize {
            print_token: true,
            token_file: None,
            ..
        })
    ));
    // The two deliveries are exclusive, and the flag takes no value.
    for args in [
        vec!["--print-token", "--token-file", "private/grant"],
        vec!["--print-token", "yes"],
    ] {
        assert!(grammar::parse(
            [
                vec!["keystone", "desktop", "authorize", "--scope", "read"],
                args
            ]
            .concat()
        )
        .is_err());
    }
    assert_eq!(
        grammar::parse(["keystone", "desktop", "grants"]).unwrap(),
        Command::DesktopGrants
    );
    assert_eq!(
        grammar::parse(["keystone", "desktop", "revoke", "panel"]).unwrap(),
        Command::DesktopRevoke {
            name_or_id: Some("panel".into())
        }
    );
    assert_eq!(
        grammar::parse(["keystone", "desktop", "revoke", "--all"]).unwrap(),
        Command::DesktopRevoke { name_or_id: None }
    );
    assert!(matches!(
        grammar::parse([
            "keystone",
            "desktop",
            "status",
            "--address",
            "127.0.0.1:7443",
            "--token-fd",
            "3",
            "--watch"
        ]),
        Ok(Command::DesktopRead {
            source: DesktopTokenSource::Fd(3),
            watch: true,
            ..
        })
    ));
    for args in [
        vec!["desktop", "authorize"],
        vec!["desktop", "authorize", "--scope", "admin"],
        vec!["desktop", "revoke"],
        vec!["desktop", "revoke", "panel", "--all"],
        vec!["desktop", "status", "--token", "never-a-token-argument"],
        vec!["desktop", "status", "--token-file", "private/grant"],
        vec!["desktop", "status", "--address", "127.0.0.1:7443"],
        vec![
            "desktop",
            "status",
            "--address",
            "127.0.0.1:7443",
            "--token-fd",
            "-1",
        ],
        vec![
            "desktop",
            "status",
            "--address",
            "127.0.0.1:7443",
            "--token-fd",
            "3",
            "--token-file",
            "private/grant",
        ],
        vec![
            "desktop",
            "status",
            "--address",
            "192.0.2.1:7443",
            "--token-fd",
            "3",
        ],
        vec![
            "desktop",
            "status",
            "--address",
            "127.0.0.1:0",
            "--token-fd",
            "3",
        ],
        vec![
            "desktop",
            "status",
            "--address",
            "127.0.0.1:7443",
            "--token-fd",
            "3",
            "--after",
            "cursor",
        ],
    ] {
        assert!(
            grammar::parse([vec!["keystone"], args.clone()].concat()).is_err(),
            "{args:?}"
        );
    }
}

// T61 / ADR 0046: lifecycle credentials use the same exclusive private sources.
#[test]
fn lifecycle_grant_source_grammar() {
    for verb in ["start", "park", "stop", "delete"] {
        for source in [
            vec!["--token-file", "private/grant"],
            vec!["--token-fd", "0"],
        ] {
            let args = [
                vec![
                    "keystone",
                    verb,
                    "deployment",
                    "id",
                    "--address",
                    "127.0.0.1:7443",
                ],
                source,
            ]
            .concat();
            assert!(grammar::parse_invocation(args)
                .unwrap()
                .desktop_action
                .is_some());
        }
        for flags in [
            vec!["--token-file", "private/grant"],
            vec!["--address", "127.0.0.1:7443"],
            vec![
                "--address",
                "127.0.0.1:7443",
                "--token-file",
                "private/grant",
                "--token-fd",
                "0",
            ],
            vec!["--address", "192.0.2.1:7443", "--token-fd", "0"],
            vec!["--address", "127.0.0.1:7443", "--token", "secret"],
        ] {
            assert!(grammar::parse_invocation(
                [vec!["keystone", verb, "deployment", "id"], flags].concat()
            )
            .is_err());
        }
    }
    assert!(matches!(
        grammar::parse(["keystone", "desktop", "authorize", "--scope", "manage"]),
        Ok(Command::DesktopAuthorize {
            scope: DesktopScope::Manage,
            ..
        })
    ));
}

// T61 / ADR 0046: all verbs/scopes traverse the real grant verifier, with no role reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_scope_preflight_and_revocation_without_role_state() {
    let state = support::safe_state_dir();
    let app = support::boot(state.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let impossible = private.path().join("not-state");
    std::fs::write(&impossible, "not a directory").unwrap();
    for scope in ["read", "operate", "manage"] {
        let path = private.path().join(scope);
        let issued = admin_command(
            state.path(),
            address,
            &[
                "desktop",
                "authorize",
                "--name",
                scope,
                "--scope",
                scope,
                "--token-file",
                path.to_str().unwrap(),
                "--json",
            ],
        );
        success(&issued);
        if scope == "manage" {
            let warning = String::from_utf8_lossy(&issued.stderr);
            assert!(
                warning.contains("can delete deployments")
                    && warning.contains("create or revoke inference keys")
            );
        }
        for revoked in [false, true] {
            if revoked {
                success(&admin_command(
                    state.path(),
                    address,
                    &["desktop", "revoke", scope, "--json"],
                ));
            }
            for verb in ["start", "park", "stop", "delete"] {
                let mut command = support::keystone();
                command
                    .env("KEYSTONE_STATE_DIR", &impossible)
                    .env("KEYSTONE_CONFIG", &impossible)
                    .args([
                        verb,
                        "deployment",
                        "01M5E0MPXN61STKHGZ6BTEFVM3",
                        "--address",
                        &address.to_string(),
                        "--token-file",
                        path.to_str().unwrap(),
                        "--json",
                    ]);
                if verb == "delete" {
                    command.arg("--stop");
                }
                let result = command.output().unwrap();
                assert!(!result.status.success());
                let refusal: Value = serde_json::from_slice(&result.stderr).unwrap();
                let permitted = scope == "manage" || (scope == "operate" && verb != "delete");
                assert_eq!(
                    refusal["code"],
                    if revoked {
                        "unauthenticated"
                    } else if !permitted {
                        "desktop_scope_refused"
                    } else {
                        "not_found"
                    }
                );
                // ADR 0046: the exit class follows the closed code. A missing
                // deployment is exit 2; a grant the role no longer accepts
                // is exit 3 and says so in grant words, not browser words.
                match refusal["code"].as_str().unwrap() {
                    "not_found" => assert_eq!(result.status.code(), Some(2)),
                    "unauthenticated" => {
                        assert_eq!(result.status.code(), Some(3));
                        let (_, reason, action) =
                            keystone_management::desktop::public_grant_refusal("unauthenticated")
                                .unwrap();
                        assert_eq!(refusal["message"], format!("{reason} {action}"));
                        let message = refusal["message"].as_str().unwrap();
                        assert!(!message.contains("browser") && !message.contains("open ui"));
                    }
                    _ => {}
                }
            }
        }
    }
    server.abort();
}

// ADR 0046: the two retryable desktop limits surface the server's Retry-After
// as an optional `retry_after_ms`; no other error gains the field and no raw
// header text crosses the boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_after_is_a_bounded_optional_field_on_the_two_desktop_limits() {
    #[derive(Clone)]
    struct Reply {
        status: StatusCode,
        code: &'static str,
        retry_after: Option<&'static str>,
    }
    async fn handle(State(reply): State<Arc<Mutex<Reply>>>) -> Response {
        let reply = reply.lock().unwrap().clone();
        let mut response = (
            reply.status,
            Json(json!({"api_version":"1","error":{
                "code":reply.code,"message":"private diagnostic canary","retryable":true}})),
        )
            .into_response();
        if let Some(value) = reply.retry_after {
            response
                .headers_mut()
                .insert("retry-after", value.parse().unwrap());
        }
        response
    }
    let reply = Arc::new(Mutex::new(Reply {
        status: StatusCode::OK,
        code: "",
        retry_after: None,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(handle).with_state(reply.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.path().join("grant");
    std::fs::write(&path, token()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = |args: &[&str]| {
        let mut command = support::keystone();
        command
            .env_remove("KEYSTONE_STATE_DIR")
            .args(args)
            .args(["--address", &address.to_string(), "--token-file"])
            .arg(&path)
            .arg("--json");
        command.output().unwrap()
    };
    let date = "Fri, 31 Dec 2100 23:59:59 GMT";
    let cases: [(StatusCode, &str, Option<&str>, Option<u64>); 8] = [
        (
            StatusCode::TOO_MANY_REQUESTS,
            "queue_full",
            Some("7"),
            Some(7000),
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "queue_full",
            Some("0"),
            Some(0),
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "desktop_action_limit",
            Some("604801"),
            Some(604_801_000),
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "desktop_action_limit",
            Some("18446744073709551615"),
            Some(u64::MAX),
        ),
        (StatusCode::TOO_MANY_REQUESTS, "queue_full", None, None),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "queue_full",
            Some("soon, private canary"),
            None,
        ),
        (StatusCode::CONFLICT, "lifecycle_conflict", Some("5"), None),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "queue_full",
            Some(date),
            None,
        ),
    ];
    for (index, (status, code, retry_after, expected)) in cases.into_iter().enumerate() {
        *reply.lock().unwrap() = Reply {
            status,
            code,
            retry_after,
        };
        for args in [
            vec!["desktop", "status"],
            vec!["stop", "deployment", "deployment-id"],
        ] {
            let output = run(args.as_slice());
            assert!(!output.status.success());
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!stderr.contains("canary"), "{stderr}");
            let refusal: Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(refusal["code"], code, "{index}: {stderr}");
            let (_, reason, action) = keystone_management::desktop::public_refusal(code).unwrap();
            assert_eq!(refusal["message"], format!("{reason} {action}"));
            if retry_after == Some(date) {
                // An HTTP date is a delay from now: far in the future, bounded.
                let delay = refusal["retry_after_ms"].as_u64().unwrap();
                assert!(delay > 365 * 24 * 60 * 60 * 1000, "{stderr}");
                continue;
            }
            match expected {
                Some(ms) => assert_eq!(refusal["retry_after_ms"], ms, "{index}: {stderr}"),
                None => assert!(refusal.get("retry_after_ms").is_none(), "{index}: {stderr}"),
            }
        }
    }
    server.abort();
}

// ADR 0046: an unsafe or missing credential is `desktop_storage_unsafe`; only
// a source that cannot name a credential at all is a bad request.
#[test]
fn credential_failures_are_classified_before_any_request() {
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let readable = private.path().join("readable");
    std::fs::write(&readable, token()).unwrap();
    std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o644)).unwrap();
    let missing = private.path().join("missing");
    for (args, code) in [
        (vec!["desktop", "status"], "desktop_storage_unsafe"),
        (
            vec!["stop", "deployment", "deployment-id"],
            "desktop_storage_unsafe",
        ),
    ] {
        for file in [&missing, &readable] {
            let output = support::keystone()
                .env_remove("KEYSTONE_STATE_DIR")
                .args(&args)
                // Nothing listens here: a classification made after a
                // request would be management_unavailable instead.
                .args(["--address", "127.0.0.1:9", "--token-file"])
                .arg(file)
                .arg("--json")
                .output()
                .unwrap();
            assert!(!output.status.success());
            let refusal: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(
                refusal["code"],
                code,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let message = refusal["message"].as_str().unwrap();
            assert!(
                message.starts_with("The desktop credential cannot be stored or read safely here.")
            );
            assert!(!message.contains(private.path().to_str().unwrap()));
        }
    }
    // A closed descriptor number is a bad flag value, not an unsafe credential.
    let output = support::keystone()
        .env_remove("KEYSTONE_STATE_DIR")
        .args([
            "desktop",
            "status",
            "--address",
            "127.0.0.1:9",
            "--token-fd",
            "200",
            "--json",
        ])
        .output()
        .unwrap();
    let refusal: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(refusal["code"], "invalid_request");
}

// T61 / ADR 0046: exact widget JSON and grant transport; cleanup only polls cached status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_transport_contract() {
    #[derive(Default)]
    struct Transport {
        requests: Mutex<Vec<(String, Value)>>,
        mode: Mutex<String>,
    }
    async fn handle(State(api): State<Arc<Transport>>, request: Request) -> Response {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        assert_eq!(
            request.headers()["authorization"],
            format!("Bearer {}", token())
        );
        if method == Method::POST {
            assert!(request.headers().contains_key("idempotency-key"));
        }
        let bytes = axum::body::to_bytes(request.into_body(), 65536)
            .await
            .unwrap();
        let body = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        api.requests
            .lock()
            .unwrap()
            .push((format!("{method} {path}"), body.clone()));
        let mode = api.mode.lock().unwrap().clone();
        if method == Method::GET {
            let stopped = api
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|(_, b)| b["action"] == "stop");
            if mode == "incompatible" {
                return Json(json!({"api_version":"2"})).into_response();
            }
            let polls = api
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path.starts_with("GET "))
                .count();
            if stopped && (mode == "offline" || (mode == "instance_pending" && polls > 2)) {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":{"code":"management_unavailable"}})),
                )
                    .into_response();
            }
            let instances = if mode == "instance_pending" {
                json!([{"state":"stopping","operation":{"id":"cleanup"}}])
            } else {
                json!([{"state":if stopped {"stopped"} else {"ready"},"operation":null}])
            };
            return Json(json!({"api_version":"1","schema_version":1,
                "capabilities":{"projection_version":1,"cached_only":true,"watch":true,"actions":["start","park","stop","delete"]},
                "hosts":[{"id":"host-id","connectivity":if mode=="host_offline" {"offline"} else {"online"}}],
                "deployments":[{"id":"deployment-id","revision":if stopped {"8"} else {"7"},
                    "hosts":["host-id"],"instances":instances,
                    "state":if stopped {"stopped"} else {"ready"},"operation":null}]})).into_response();
        }
        if mode == "refused" {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":{"code":"lifecycle_conflict","message":"private"}})),
            )
                .into_response();
        }
        Json(
            json!({"api_version":"1","deployment_id":"deployment-id","joined":false,
            "operation_id":"operation-id","revision":"8"}),
        )
        .into_response()
    }
    let api = Arc::new(Transport::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(handle).with_state(api.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.path().join("grant");
    std::fs::write(&path, token()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let impossible = private.path().join("not-state");
    std::fs::write(&impossible, "not a directory").unwrap();
    for (verb, mode) in [
        ("start", ""),
        ("park", ""),
        ("stop", ""),
        ("delete", ""),
        ("delete", "offline"),
        ("delete", "host_offline"),
        ("delete", "instance_pending"),
        ("start", "refused"),
        ("start", "incompatible"),
    ] {
        api.requests.lock().unwrap().clear();
        *api.mode.lock().unwrap() = mode.into();
        let mut command = support::keystone();
        command
            .env("KEYSTONE_STATE_DIR", &impossible)
            .env("KEYSTONE_CONFIG", &impossible)
            .args([
                verb,
                "deployment",
                "deployment-id",
                "--address",
                &address.to_string(),
                "--token-file",
                path.to_str().unwrap(),
                "--json",
            ]);
        if verb == "delete" {
            command.arg("--stop");
        }
        let result = command.output().unwrap();
        if mode == "refused" || mode == "incompatible" {
            assert!(!result.status.success());
            let refusal: Value = serde_json::from_slice(&result.stderr).unwrap();
            assert!(refusal["code"]
                .as_str()
                .unwrap()
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '_'));
        } else {
            success(&result);
            let value: Value = serde_json::from_slice(&result.stdout).unwrap();
            if matches!(mode, "offline" | "host_offline" | "instance_pending") {
                assert_eq!(value, json!({"deleted":false,"cleanup":"pending"}));
            } else if verb == "delete" {
                assert_eq!(
                    value,
                    json!({"api_version":"1","deployment_id":"deployment-id","joined":false,
                "operation_id":"operation-id","revision":"8","deleted":true})
                );
            } else {
                assert_eq!(
                    value,
                    json!({"api_version":"1","deployment_id":"deployment-id","joined":false,
                "operation_id":"operation-id","revision":"8"})
                );
            }
        }
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests[0].0, "GET /management/v1/desktop/status");
        if mode == "incompatible" {
            assert_eq!(requests.len(), 1);
            continue;
        }
        assert_eq!(
            requests[1].0,
            "POST /management/v1/deployments/deployment-id/actions"
        );
        assert_eq!(
            requests[1].1,
            json!({"action":if verb=="delete" {"stop"} else {verb},"expected_revision":7})
        );
        if verb == "delete" && mode.is_empty() {
            // ADR 0046: a completed `delete --stop` is exactly two ordinary
            // action requests, one stop and one delete, each with its own
            // idempotency key (the server fixture requires one per POST).
            let posts: Vec<_> = requests
                .iter()
                .filter(|(path, _)| path.starts_with("POST "))
                .map(|(_, body)| body["action"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(posts, ["stop", "delete"]);
            assert_eq!(requests[2].0, "GET /management/v1/desktop/status");
            assert_eq!(
                requests[3].1,
                json!({"action":"delete","expected_revision":8})
            );
        }
        if matches!(mode, "offline" | "host_offline" | "instance_pending") {
            assert!(!requests.iter().any(|(_, body)| body["action"] == "delete"));
        }
    }
    server.abort();
}

// T61 / ADR 0046: neither explicit grant path may discover/read role configuration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_grants_never_open_a_config_fifo_without_a_state_override() {
    use std::{
        ffi::CString,
        os::unix::ffi::OsStrExt,
        process::Stdio,
        time::{Duration, Instant},
    };
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.path().join("grant");
    std::fs::write(&path, token()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let fifo = private.path().join("config-fifo");
    let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(|| async {
        Json(json!({"api_version":"1","schema_version":1,
            "capabilities":{"projection_version":1,"cached_only":true,"watch":true,"actions":["start"]},
            "hosts":[],"deployments":[]}))
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for args in [
        vec!["desktop", "status"],
        vec!["start", "deployment", "missing-id"],
    ] {
        let mut command = support::keystone();
        command
            .env_remove("KEYSTONE_STATE_DIR")
            .env("KEYSTONE_CONFIG", &fifo)
            .args(&args)
            .args([
                "--address",
                &address.to_string(),
                "--token-file",
                path.to_str().unwrap(),
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= until {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("explicit grant command attempted to read role configuration");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        if args[0] == "desktop" {
            success(&output);
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["api_version"], "1");
        } else {
            assert!(!output.status.success());
            let value: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(value["code"], "not_found");
        }
    }
    server.abort();
}
fn token() -> String {
    format!("desktop_{}", "a".repeat(64))
}
fn metadata() -> Value {
    json!({"id":"01M5E0M1C4VQT1DXDZNMJ75NRN", "name":"panel", "scope":"read", "created_at_ms":1800000000000_i64, "last_used_at_ms":null})
}
#[derive(Default)]
struct Api {
    requests: Mutex<Vec<(Method, String, Value)>>,
    /// A file the next grant issuance removes, so delivering the token to it fails.
    sabotage: Mutex<Option<std::path::PathBuf>>,
}
async fn serve(State(api): State<Arc<Api>>, request: Request) -> Response {
    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer admin-fixture-only"
    );
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    let bytes = axum::body::to_bytes(request.into_body(), 4096)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    api.requests
        .lock()
        .unwrap()
        .push((method.clone(), path.clone(), body));
    match (method, path.as_str()) {
        (Method::POST, "/management/v1/desktop/grants") => {
            if let Some(path) = api.sabotage.lock().unwrap().take() {
                std::fs::remove_file(path).unwrap();
            }
            Json(json!({"api_version":"1","grant":metadata(),"token":token()})).into_response()
        }
        (Method::GET, "/management/v1/desktop/grants") => {
            Json(json!({"api_version":"1","grants":[metadata()]})).into_response()
        }
        (Method::POST, "/management/v1/desktop/grants/revoke-all") => {
            Json(json!({"api_version":"1","revoked":2})).into_response()
        }
        (Method::POST, _) if path.ends_with("/revoke") => {
            Json(json!({"api_version":"1","revoked":true})).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
fn admin_command(
    state: &Path,
    address: std::net::SocketAddr,
    args: &[&str],
) -> std::process::Output {
    let mut command = support::keystone();
    command
        .env("KEYSTONE_STATE_DIR", state)
        .env(
            keystone_cli::roles::MANAGEMENT_ADDR_ENV,
            address.to_string(),
        )
        .args(args);
    // T61: the new file's promised 0600 mode must not depend on shell umask.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o777);
            Ok(())
        });
    }
    command.output().unwrap()
}
fn success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&token()));
}
// T61: exact endpoint methods/payloads; text and JSON reveal a minted token
// once, while file delivery emits metadata only and refuses existing files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_commands_use_grant_endpoints_and_never_echo_file_tokens() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(directory.path().join("identity")).unwrap();
    std::fs::write(
        directory.path().join("identity/credentials"),
        "admin_token: admin-fixture-only\n",
    )
    .unwrap();
    let api = Arc::new(Api::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(serve).with_state(api.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for flags in [vec![], vec!["--json"], vec!["--format", "json"]] {
        let args = [
            vec![
                "desktop",
                "authorize",
                "--scope",
                "read",
                "--name",
                "panel",
                "--print-token",
            ],
            flags.clone(),
        ]
        .concat();
        let output = admin_command(directory.path(), address, &args);
        success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.matches(&token()).count(), 1);
        if flags.is_empty() {
            assert!(text.starts_with("Desktop grant authorized\n"));
        } else {
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["token"],
                token()
            );
        }
    }
    for (index, flags) in [vec![], vec!["--json"]].into_iter().enumerate() {
        let path = directory.path().join(format!("grant-{index}"));
        let args = [
            vec![
                "desktop",
                "authorize",
                "--scope",
                "operate",
                "--token-file",
                path.to_str().unwrap(),
            ],
            flags,
        ]
        .concat();
        let output = admin_command(directory.path(), address, &args);
        success(&output);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("desktop_"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Token"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", token())
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let count = api.requests.lock().unwrap().len();
        let refusal = admin_command(directory.path(), address, &args);
        assert!(!refusal.status.success());
        assert!(!String::from_utf8_lossy(&refusal.stderr).contains(&token()));
        assert_eq!(
            api.requests.lock().unwrap().len(),
            count,
            "no grant minted on file refusal"
        );
    }
    let listed = admin_command(directory.path(), address, &["desktop", "grants"]);
    success(&listed);
    assert!(String::from_utf8_lossy(&listed.stdout).starts_with("ID"));
    assert!(!String::from_utf8_lossy(&listed.stdout).contains(&token()));
    let listed = admin_command(directory.path(), address, &["desktop", "grants", "--json"]);
    success(&listed);
    assert_eq!(
        serde_json::from_slice::<Value>(&listed.stdout).unwrap(),
        json!({"api_version":"1","grants":[metadata()]})
    );
    for label in ["panel", "panel / one"] {
        let revoked = admin_command(
            directory.path(),
            address,
            &["desktop", "revoke", label, "--json"],
        );
        success(&revoked);
        assert_eq!(
            serde_json::from_slice::<Value>(&revoked.stdout).unwrap()["revoked"],
            true
        );
    }
    let revoked = admin_command(
        directory.path(),
        address,
        &["desktop", "revoke", "--all", "--json"],
    );
    success(&revoked);
    assert_eq!(
        serde_json::from_slice::<Value>(&revoked.stdout).unwrap()["revoked"],
        2
    );
    let requests = api.requests.lock().unwrap();
    assert_eq!(
        &requests[..3],
        &vec![
            (
                Method::POST,
                "/management/v1/desktop/grants".to_owned(),
                json!({"scope":"read","name":"panel"})
            );
            3
        ]
    );
    assert_eq!(
        &requests[3..5],
        &vec![
            (
                Method::POST,
                "/management/v1/desktop/grants".to_owned(),
                json!({"scope":"operate"})
            );
            2
        ]
    );
    assert_eq!(
        requests[5],
        (
            Method::GET,
            "/management/v1/desktop/grants".to_owned(),
            Value::Null
        )
    );
    assert_eq!(
        requests[7],
        (
            Method::POST,
            "/management/v1/desktop/grants/panel/revoke".to_owned(),
            Value::Null
        )
    );
    assert_eq!(
        requests[8],
        (
            Method::POST,
            "/management/v1/desktop/grants/panel%20%2F%20one/revoke".to_owned(),
            Value::Null
        )
    );
    assert_eq!(
        requests[9],
        (
            Method::POST,
            "/management/v1/desktop/grants/revoke-all".to_owned(),
            Value::Null
        )
    );
    drop(requests);
    // ADR 0046 L3: stdout is a pipe here, so without --print-token the token
    // has no destination and nothing is minted.
    let before = api.requests.lock().unwrap().len();
    let refused = admin_command(
        directory.path(),
        address,
        &["desktop", "authorize", "--scope", "read"],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--print-token"));
    assert!(!String::from_utf8_lossy(&refused.stdout).contains(&token()));
    assert_eq!(api.requests.lock().unwrap().len(), before, "nothing minted");
    // Printing is the only delivery: one warning line on stderr, token on stdout.
    let printed = admin_command(
        directory.path(),
        address,
        &["desktop", "authorize", "--scope", "read", "--print-token"],
    );
    success(&printed);
    let warning = String::from_utf8(printed.stderr).unwrap();
    assert_eq!(warning.lines().count(), 1, "{warning}");
    assert!(warning.starts_with("warning:"));
    assert!(String::from_utf8_lossy(&printed.stdout).contains(&token()));
    server.abort();
}

// ADR 0046 L3: a token file that cannot take the token leaves no live grant:
// the grant just issued is revoked by its id, and no token is printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_token_file_delivery_revokes_the_grant() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(directory.path().join("identity")).unwrap();
    std::fs::write(
        directory.path().join("identity/credentials"),
        "admin_token: admin-fixture-only\n",
    )
    .unwrap();
    let private = directory.path().join("private");
    std::fs::create_dir(&private).unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.join("grant");
    let api = Arc::new(Api::default());
    *api.sabotage.lock().unwrap() = Some(path.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(serve).with_state(api.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let output = admin_command(
        directory.path(),
        address,
        &[
            "desktop",
            "authorize",
            "--scope",
            "read",
            "--token-file",
            path.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("desktop_"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&token()));
    assert!(!path.exists());
    let requests = api.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        requests[1],
        (
            Method::POST,
            "/management/v1/desktop/grants/01M5E0M1C4VQT1DXDZNMJ75NRN/revoke".to_owned(),
            Value::Null
        )
    );
    server.abort();
}

// T61: the real management composition issues a read grant; the shipped
// binary reads with a private path or inherited FD despite impossible role
// state/config, and cannot substitute that credential for an admin grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_read_grant_status_works_without_admin_state_for_file_and_fd() {
    let state = support::safe_state_dir();
    let app = support::boot(state.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
    let private = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = private.path().join("grant");
    let output = admin_command(
        state.path(),
        address,
        &[
            "desktop",
            "authorize",
            "--name",
            "panel",
            "--scope",
            "read",
            "--token-file",
            path.to_str().unwrap(),
            "--json",
        ],
    );
    success(&output);
    assert!(serde_json::from_slice::<Value>(&output.stdout)
        .unwrap()
        .get("token")
        .is_none());
    let issued = std::fs::read_to_string(&path).unwrap();
    let impossible = private.path().join("not-state");
    std::fs::write(&impossible, "not a directory or a role document").unwrap();
    for source in ["file", "fd"] {
        let mut command = support::keystone();
        command
            .env("KEYSTONE_STATE_DIR", &impossible)
            .env("KEYSTONE_CONFIG", &impossible)
            .args([
                "desktop",
                "status",
                "--address",
                &address.to_string(),
                "--json",
            ]);
        let file = std::fs::File::open(&path).unwrap();
        if source == "file" {
            command.arg("--token-file").arg(&path);
        } else {
            // Child stdin is the existing private descriptor, not token bytes
            // in argv or env. Stdio duplicates it into an inherited FD safely.
            command.args(["--token-fd", "0"]).stdin(file);
        }
        let result = command.output().unwrap();
        success(&result);
        assert!(!String::from_utf8_lossy(&result.stdout).contains(issued.trim()));
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["api_version"], "1");
        assert_eq!(value["capabilities"]["actions"], json!([]));
    }
    // T61: exercise the actual grant verifier, projection, filtered SSE and
    // shipped broker together, still with unreadable role/admin client state.
    use std::os::fd::AsRawFd;
    let mut command = support::keystone();
    command
        .env("KEYSTONE_STATE_DIR", &impossible)
        .env("KEYSTONE_CONFIG", &impossible)
        .args([
            "desktop",
            "status",
            "--watch",
            "--json",
            "--address",
            &address.to_string(),
            "--token-file",
        ])
        .arg(&path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut watch = support::process::Guarded::spawn(&mut command);
    let mut stdout = watch.child().stdout.take().unwrap();
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        assert!(flags >= 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
    }
    let mut buffered = Vec::new();
    let initial = watch_record(&mut stdout, &mut buffered).await;
    assert_eq!(initial["kind"], "snapshot");
    assert_eq!(initial["status"]["capabilities"]["actions"], json!([]));
    // Create through the role's normal deployment path. Unlike an idle host
    // drain marker, configuration acceptance publishes a durable SSE event.
    let deployment = app
        .deploy(
            "desktop-watch-model",
            keystone_config::effective::ModelSource::Local {
                path: "/models/desktop-watch-model".into(),
            },
        )
        .unwrap();
    let changed = watch_record(&mut stdout, &mut buffered).await;
    assert_eq!(changed["kind"], "status");
    assert_ne!(changed["cursor"], initial["cursor"]);
    assert_eq!(changed["status"]["capabilities"]["actions"], json!([]));
    assert!(!changed.to_string().contains(issued.trim()));
    assert!(changed["status"]["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == deployment));
    assert!(!changed.to_string().contains("/models/"));
    watch.signal(libc::SIGTERM);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while watch.child().try_wait().unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let denied = reqwest::Client::new()
        .get(format!("http://{address}/management/v1/desktop/grants"))
        .bearer_auth(issued.trim())
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    let revoke = admin_command(
        state.path(),
        address,
        &["desktop", "revoke", "panel", "--json"],
    );
    success(&revoke);
    let denied = support::keystone()
        .env("KEYSTONE_STATE_DIR", &impossible)
        .args([
            "desktop",
            "status",
            "--address",
            &address.to_string(),
            "--token-file",
            path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(!String::from_utf8_lossy(&denied.stderr).contains(issued.trim()));
    server.abort();
}

async fn watch_record(stdout: &mut std::process::ChildStdout, buffered: &mut Vec<u8>) -> Value {
    use std::io::Read;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(end) = buffered.iter().position(|byte| *byte == b'\n') {
                let record = serde_json::from_slice(&buffered[..end]).unwrap();
                buffered.drain(..=end);
                return record;
            }
            let mut bytes = [0; 8192];
            match stdout.read(&mut bytes) {
                Ok(0) => panic!("grant watch ended before its next record"),
                Ok(count) => buffered.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(error) => panic!("grant watch output: {error}"),
            }
        }
    })
    .await
    .expect("grant watch record arrives within seconds")
}
