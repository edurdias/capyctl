//! T10/T13: the shipped CLI uses the authenticated application-owned API.
mod support;

/// The binary under test (`support::keystone`), told the management address this
/// test serves on, which the test sets as `KEYSTONE_MANAGEMENT_ADDR` in its own
/// environment (the isolation drops the developer's `KEYSTONE_*` variables).
fn keystone() -> std::process::Command {
    let mut command = support::keystone();
    if let Ok(address) = std::env::var(keystone_cli::roles::MANAGEMENT_ADDR_ENV) {
        command.env(keystone_cli::roles::MANAGEMENT_ADDR_ENV, address);
    }
    command
}

use keystone_config::effective::ModelSource;
use serde_json::Value;

fn cli(state: &std::path::Path, args: &[&str]) -> Value {
    let mut command = keystone();
    command.env("KEYSTONE_STATE_DIR", state).args(args);
    // `--format` and `--json` conflict; a caller that names a format keeps it.
    if !args.contains(&"--format") {
        command.arg("--json");
    }
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn stdout(state: &std::path::Path, args: &[&str]) -> String {
    let result = keystone()
        .env("KEYSTONE_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

/// T10, owner decision 2026-09-25: record views print an aligned table by
/// default, terminal or not; `--format json` (and `--json`) print the JSON
/// result byte for byte as `--output json` does, and as the plain command
/// printed before tables existed. Fake engine; not qualification.
fn record_views_print_tables_and_json_on_request(state: &std::path::Path, id: &str) {
    let table = stdout(state, &["list", "deployments"]);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 2, "{table}");
    assert!(
        lines[0].starts_with("NAME        STATE")
            && lines[0].contains("   READY   REVISION   HOSTS"),
        "{table}"
    );
    assert!(lines[1].starts_with("cli-model   "), "{table}");
    assert!(lines[1].contains("   ready   1/1   "), "{table}");
    assert!(serde_json::from_str::<Value>(&table).is_err());
    for args in [
        &["list", "deployments"][..],
        &["status", "deployment", id][..],
    ] {
        let legacy = stdout(state, &[args, &["--output", "json"]].concat());
        let json = stdout(state, &[args, &["--format", "json"]].concat());
        assert_eq!(json, legacy, "--format json prints the unchanged JSON");
        assert_eq!(stdout(state, &[args, &["--json"]].concat()), legacy);
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json, format!("{value}\n"), "one compact JSON line");
        assert_eq!(
            stdout(state, &[args, &["--format", "table"]].concat()),
            stdout(state, args),
            "--format table is the default"
        );
    }
    let status = stdout(state, &["status", "deployment", id]);
    let lines: Vec<&str> = status.lines().collect();
    assert!(lines[0].starts_with("NAME        STATE"), "{status}");
    assert!(lines[1].starts_with("cli-model   "), "{status}");
    assert_eq!(lines[2], "", "{status}");
    assert!(lines[3].starts_with("INSTANCE   HOST"), "{status}");
    assert!(lines[4].starts_with("0          "), "{status}");
}

// T10/T13: acceptance is durable, status is read-only, and inference keys cannot manage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_deploys_starts_observes_and_stops_through_management() {
    let dir = support::safe_state_dir();
    let app = support::boot(dir.path()).await;
    // An ephemeral loopback port the CLI children are pointed at, so a live
    // standalone or server holding the 7443 default does not collide.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    std::env::set_var(
        keystone_cli::roles::MANAGEMENT_ADDR_ENV,
        address.to_string(),
    );
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
    let denied = reqwest::Client::new()
        .get(format!("http://{address}/management/v1/snapshot"))
        .bearer_auth(support::default_key(dir.path()))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    let config = keystone_cli::standalone_config::deployment_document(
        "cli-model",
        "cli-model",
        &ModelSource::Local {
            path: "/models/cli-model".into(),
        },
        // The capacity the app was booted with (`support::test_memory`), not
        // this machine's: the deployment must be sized against the same host.
        &keystone_cli::standalone_config::TemplateMemory::Unified {
            capacity_bytes: support::TEST_CAPACITY_BYTES,
        },
        keystone_cli::standalone_config::DEFAULT_REQUEST_DEADLINE,
        // ADR 0012: the Fake host opts out of deep parking, so its
        // generated deployment is restart_only.
        false,
        "local",
    )
    .expect("the unified template");
    let path = dir.path().join("deployment.json");
    std::fs::write(&path, config.to_string()).unwrap();
    let result = cli(
        dir.path(),
        &[
            "deploy",
            "model",
            "--file",
            path.to_str().unwrap(),
            "--activate",
            "--wait",
        ],
    );
    assert_eq!(result["deployment"]["observed_state"], "ready");
    let id = result["deployment"]["id"].as_str().unwrap();
    let status = cli(
        dir.path(),
        &["status", "deployment", id, "--format", "json"],
    );
    assert_eq!(status["observed_state"], "ready");
    record_views_print_tables_and_json_on_request(dir.path(), id);
    // T32, SPEC §6.3: a plain delete is refused while the engine runs, and
    // changes nothing.
    let refused = keystone()
        .env("KEYSTONE_STATE_DIR", dir.path())
        .args(["delete", "deployment", id])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("stop the deployment"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        cli(
            dir.path(),
            &["status", "deployment", id, "--format", "json"]
        )["observed_state"],
        "ready"
    );
    let request = ulid::Ulid::new().to_string();
    let receipt = cli(
        dir.path(),
        &["stop", "deployment", id, "--request-id", &request],
    );
    assert!(receipt["operation_id"].is_string());
    let replay = cli(
        dir.path(),
        &["stop", "deployment", id, "--request-id", &request],
    );
    assert_eq!(replay["operation_id"], receipt["operation_id"]);
    assert_eq!(replay["generation"], receipt["generation"]);
    for _ in 0..100 {
        let status = cli(
            dir.path(),
            &["status", "deployment", id, "--format", "json"],
        );
        if status["observed_state"] == "stopped" {
            let fresh = delete_by_name_replays_and_frees_the_name(dir.path(), id, &path);
            delete_with_stop_stops_waits_and_deletes(dir.path(), &fresh);
            server.abort();
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("stop did not settle");
}

/// T09 T10, SPEC §6.3 (W6): `delete deployment <name>` after verified cleanup
/// removes the deployment, an exact retry by request id returns the same
/// receipt, and deploying the same name again creates a new deployment id.
/// The new deployment is left running; its id is returned.
fn delete_by_name_replays_and_frees_the_name(
    state: &std::path::Path,
    id: &str,
    file: &std::path::Path,
) -> String {
    let request = ulid::Ulid::new().to_string();
    let receipt = cli(
        state,
        &[
            "delete",
            "deployment",
            "cli-model",
            "--request-id",
            &request,
        ],
    );
    assert_eq!(receipt["deployment_id"], id);
    assert!(receipt["operation_id"].is_string());
    let replay = cli(
        state,
        &[
            "delete",
            "deployment",
            "cli-model",
            "--request-id",
            &request,
        ],
    );
    assert_eq!(replay, receipt);
    let gone = keystone()
        .env("KEYSTONE_STATE_DIR", state)
        .args(["status", "deployment", "cli-model"])
        .output()
        .unwrap();
    assert!(!gone.status.success());
    let created = cli(
        state,
        &[
            "deploy",
            "model",
            "--file",
            file.to_str().unwrap(),
            "--activate",
            "--wait",
        ],
    );
    assert_eq!(created["deployment"]["observed_state"], "ready");
    let fresh = created["deployment"]["id"].as_str().unwrap().to_owned();
    assert_ne!(fresh, id);
    assert_eq!(
        cli(
            state,
            &["status", "deployment", "cli-model", "--format", "json"]
        )["id"],
        fresh.as_str()
    );
    fresh
}

/// T09 T10, owner decision 2026-09-23: `delete deployment <name> --stop` on a
/// running deployment stops every instance, waits for verified cleanup and
/// deletes, in one command. An exact rerun by request id replays the delete's
/// receipt. Fake engine; not qualification of any native engine recipe.
fn delete_with_stop_stops_waits_and_deletes(state: &std::path::Path, id: &str) {
    let request = ulid::Ulid::new().to_string();
    let args = [
        "delete",
        "deployment",
        "cli-model",
        "--stop",
        "--request-id",
        &request,
    ];
    let report = cli(state, &args);
    assert_eq!(report["deleted"], true, "{report}");
    assert_eq!(report["deployment_id"], id, "{report}");
    assert!(report["operation_id"].is_string(), "{report}");
    assert_eq!(cli(state, &args), report, "a rerun replays the receipt");
    let gone = keystone()
        .env("KEYSTONE_STATE_DIR", state)
        .args(["status", "deployment", "cli-model"])
        .output()
        .unwrap();
    assert!(!gone.status.success());
}

// T08 (final review M10, then owner decision 2026-10-01 "show what actually
// runs"): status shows the installation the deployment's pinned effective
// profile names, never another installation. A pinned executable that is no
// longer registered is shown as pinned, with a note.
#[test]
fn status_shows_the_engine_the_deployment_actually_runs() {
    let view = serde_json::json!({
        "installation": {"profile": "local", "executable": "/opt/vllm/bin/vllm"},
        "installations": [
            {"profile": "local", "executable": "/opt/vllm/bin/vllm", "version": "0.29"},
            {"profile": "tensorfold", "executable": "/opt/tf061/bin/tensorfold", "version": "0.6.1"}
        ]
    });
    let registered = serde_json::json!({
        "engine": "vllm", "executable": "/opt/vllm/bin/vllm", "build_fingerprint": "0.29"
    });
    let (installation, note) = keystone_cli::client::pinned_installation(&view, &registered);
    assert_eq!(installation["profile"], "local");
    assert_eq!(note, None);

    let stale = serde_json::json!({
        "engine": "tensorfold", "executable": "/opt/tf060/bin/tensorfold",
        "build_fingerprint": "0.6.0"
    });
    let (installation, note) = keystone_cli::client::pinned_installation(&view, &stale);
    assert_eq!(installation["executable"], "/opt/tf060/bin/tensorfold");
    assert_eq!(installation["version"], "0.6.0");
    assert_eq!(installation["profile"], "tensorfold");
    assert_eq!(installation["state"], "unregistered");
    assert_eq!(
        note.as_deref(),
        Some("pinned to an engine no longer registered as tensorfold; redeploy to use 0.6.1")
    );
}
