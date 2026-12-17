//! T59 / ADR 0046: one-shot desktop CLI, text/JSON and no inventory side read.
mod support;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    response::IntoResponse,
    Json, Router,
};
use keystone_cli::{
    grammar::{self, Command},
    table::HostNames,
    views::{self, Context},
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

fn fixture(name: &str) -> Value {
    serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "../../docs/design/fixtures/desktop-status/{name}.json"
            )),
        )
        .unwrap(),
    )
    .unwrap()
}

// T59: all published cases have a human view, never raw JSON. Unknown or
// absent readings remain unavailable, and Start on parked is labelled Wake.
#[test]
fn text_views_cover_the_projection_contract() {
    assert_eq!(
        grammar::parse(["keystone", "desktop", "status"]).unwrap(),
        Command::DesktopStatus
    );
    for name in [
        "nothing-deployed",
        "serving",
        "loading",
        "parked",
        "refused-start",
        "failed-start",
        "host-offline",
        "unknown-state",
        "observations-missing",
    ] {
        let value = fixture(name);
        let text = views::render(
            &Command::DesktopStatus,
            &value,
            &Context {
                names: &HostNames::default(),
                deployment_name: None,
            },
        );
        assert!(text.starts_with("Keystone "), "{name}: {text}");
        assert!(serde_json::from_str::<Value>(&text).is_err());
        assert!(text.contains("installation 01M5E0M1C4VQT1DXDZNMJ75NRN"));
        assert!(text.contains("outside use"));
        assert!(text.contains("new starts: "));
        if name != "nothing-deployed" {
            assert!(text.contains("Engine: vllm · API: chat"));
        }
        match name {
            "nothing-deployed" => assert!(text.contains("No deployments yet")),
            "parked" => assert!(text.contains("Actions: wake, stop")),
            "refused-start" => {
                assert!(text.contains("capacity_blocked"));
                assert!(text.contains("Park or stop another model"));
            }
            "host-offline" => assert!(text.contains("remote-host: offline")),
            "observations-missing" => assert!(text.contains("observation unavailable")),
            "loading" => {
                assert!(text.contains("Operation: initialize (running)"));
                assert!(text.contains("accepted 1799999998000 ms"));
            }
            _ => {}
        }
    }
    // T60: watch is explicit and continuity cannot be requested on a one-shot.
    assert_eq!(
        grammar::parse(["keystone", "desktop", "status", "--watch"]).unwrap(),
        Command::DesktopWatch { after: None }
    );
    assert_eq!(
        grammar::parse(["keystone", "desktop", "status", "--watch", "--after", "cursor"]).unwrap(),
        Command::DesktopWatch {
            after: Some("cursor".into())
        }
    );
    assert!(grammar::parse(["keystone", "desktop", "status", "--after", "cursor"]).is_err());
    // T61: the separately scoped security unit now supplies authorization.
    assert!(matches!(
        grammar::parse(["keystone", "desktop", "authorize", "--scope", "read"]).unwrap(),
        Command::DesktopAuthorize { .. }
    ));
}

struct FixtureServer {
    value: Mutex<Value>,
    paths: Mutex<Vec<String>>,
}
async fn serve_fixture(
    State(state): State<Arc<FixtureServer>>,
    request: Request,
) -> axum::response::Response {
    let path = request.uri().path().to_owned();
    state.paths.lock().unwrap().push(path.clone());
    if path == "/management/v1/desktop/status" && request.headers().contains_key("authorization") {
        Json(state.value.lock().unwrap().clone()).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

// T59: execute the shipped binary against one management endpoint. The role
// resolver uses its normal protected credential; JSON is exactly the fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_uses_exactly_one_projection_read_for_text_and_json() {
    let dir = support::safe_state_dir();
    let _app = support::boot(dir.path()).await;
    let expected = fixture("serving");
    let state = Arc::new(FixtureServer {
        value: Mutex::new(expected.clone()),
        paths: Mutex::new(Vec::new()),
    });
    let router = Router::new()
        .fallback(serve_fixture)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for flags in [
        vec![],
        vec!["--json"],
        vec!["--format", "json"],
        vec!["--output", "json"],
    ] {
        let output = support::keystone()
            .env("KEYSTONE_STATE_DIR", dir.path())
            .env(
                keystone_cli::roles::MANAGEMENT_ADDR_ENV,
                address.to_string(),
            )
            .args(["desktop", "status"])
            .args(&flags)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if flags.is_empty() {
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("local-model: ready"));
            assert!(text.contains("24.0 GiB free"));
        } else {
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(output.stdout.iter().filter(|b| **b == b'\n').count(), 1);
        }
    }
    assert_eq!(
        *state.paths.lock().unwrap(),
        vec!["/management/v1/desktop/status"; 4]
    );
    // Required capability/version omissions fail closed, without a /hosts
    // fallback. Unknown optional fields remain compatible.
    for key in ["api_version", "schema_version", "capabilities"] {
        let mut incompatible = expected.clone();
        incompatible.as_object_mut().unwrap().remove(key);
        *state.value.lock().unwrap() = incompatible;
        let output = support::keystone()
            .env("KEYSTONE_STATE_DIR", dir.path())
            .env(
                keystone_cli::roles::MANAGEMENT_ADDR_ENV,
                address.to_string(),
            )
            .args(["desktop", "status", "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Upgrade needed"));
    }
    server.abort();
}

// T59: positive zero attribution is a reading; unavailable is not zero.
#[test]
fn text_distinguishes_attribution_and_missing_acceptance_time() {
    let mut value = fixture("loading");
    value["hosts"][0]["domains"][0]["outside_use"] =
        serde_json::json!({"status": "available", "bytes": 0});
    value["deployments"][0]["operation"]["started_at_ms"] = Value::Null;
    let render = |value: &Value| {
        views::render(
            &Command::DesktopStatus,
            value,
            &Context {
                names: &HostNames::default(),
                deployment_name: None,
            },
        )
    };
    let text = render(&value);
    assert!(text.contains("0.0 GiB outside use"));
    assert!(text.contains("accepted unavailable"));
    value["hosts"][0]["domains"][0]["outside_use"] =
        serde_json::json!({"status": "unavailable", "bytes": null});
    value["hosts"][0]["eligible_for_start"] = Value::Bool(false);
    value["hosts"][0]["start_refusal_code"] = serde_json::json!("host_policy_denied");
    let text = render(&value);
    assert!(text.contains("unavailable outside use"));
    assert!(!text.contains("0.0 GiB outside use"));
    assert!(text.contains("new starts: host_policy_denied"));
}

// T61 / ADR 0046: clean controls; retain existing bidi/zero-width semantics.
#[test]
fn text_cleans_instance_host_and_preserves_unplaced() {
    let mut value = fixture("loading");
    value["deployments"][0]["instances"][0]["host"] =
        serde_json::json!("host\n\u{1b}\u{202e}\u{2066}\u{200b}end");
    let render = |value: &Value| {
        views::render(
            &Command::DesktopStatus,
            value,
            &Context {
                names: &HostNames::default(),
                deployment_name: None,
            },
        )
    };
    let text = render(&value);
    assert!(text.contains("host  \u{202e}\u{2066}\u{200b}end"));
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains("host\n"));
    value["deployments"][0]["instances"][0]["host"] = Value::Null;
    assert!(render(&value).contains("Instance 0 · unplaced ·"));
}
