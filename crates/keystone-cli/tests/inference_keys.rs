//! T62 T63 T02 T03 T37: use the shipped CLI, real management routes and
//! role router; only the provider is fake. Never print the fixture secrets.
mod support;
use keystone_cli::{grammar::KeyAction, output::OutputFormat};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_delivery_and_unchanged_legacy_credentials() {
    let root = support::safe_state_dir();
    let state = root.path();
    keystone_config::generate_default(keystone_config::ConfigKind::Standalone, state).unwrap();
    // v0.2.2 ended at stamp 66. Apply the real migrations, including their
    // Rust-side DDL; a stamped but otherwise empty database is not an upgrade.
    let server_dir = state.join("server");
    fs::create_dir_all(&server_dir).unwrap();
    fs::set_permissions(&server_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let database = server_dir.join("srv.sqlite3");
    let db = rusqlite::Connection::open(&database).unwrap();
    keystone_store::migrations::apply_through(&db, 66).unwrap();
    drop(db);
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
    let path = state.join("identity/credentials");
    let old = "0123456789abcdef".repeat(4);
    let admin = "fedcba9876543210".repeat(4);
    let original = format!("admin_token: {admin}\napi_key: {old}\n");
    fs::write(&path, &original).unwrap();
    let before = fs::metadata(&path).unwrap();
    let ports = support::engine_ports();
    let app = support::try_boot_on(state, ports).await.unwrap();
    let keys = app.deps().inference_keys.clone().unwrap();
    assert!(keys.accepts(&old));
    let inference = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = inference.local_addr().unwrap();
    let router = app.router();
    let serving = tokio::spawn(async move { axum::serve(inference, router).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let models = format!("http://{address}/v1/models");
    assert_eq!(
        http.get(&models)
            .bearer_auth(&old)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    std::env::set_var(keystone_cli::roles::MANAGEMENT_ADDR_ENV, addr.to_string());
    let router = app.management_router();
    let server = tokio::spawn(support::serve_management(listener, router));
    let invoke = |json: bool, args: &[&str]| {
        let mut command = support::keystone();
        command
            .env("KEYSTONE_STATE_DIR", state)
            .env(keystone_cli::roles::MANAGEMENT_ADDR_ENV, addr.to_string());
        if json {
            command.arg("--json");
        }
        command
            .args(["inference", "keys"])
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| invoke(true, args);
    let result = run(&["create", "piped"]);
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    assert_eq!(keys.list().unwrap().len(), 1);
    let dest = state.join("client-key");
    let dest_str = dest.to_str().unwrap();
    let result = run(&["create", "notebook", "--key-file", dest_str]);
    assert!(result.status.success());
    let v: Value = serde_json::from_slice(&result.stdout).unwrap();
    let key = v["key"].clone();
    assert!(v == serde_json::json!({"api_version":"1","key":key}));
    assert_eq!(key.as_object().unwrap().len(), 3);
    assert_eq!(key["name"], "notebook");
    assert!(key["created_at_ms"].is_i64());
    assert!(key["id"].as_str().unwrap().starts_with("ik_"));
    assert_eq!(fs::metadata(&dest).unwrap().mode() & 0o777, 0o600);
    let secret = fs::read_to_string(&dest).unwrap();
    assert!(keys.accepts(secret.trim_end()));
    assert!(result.stderr.is_empty());
    let list = run(&["list"]);
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert!(list["keys"].as_array().unwrap().contains(&key));
    assert!(!list.to_string().contains(secret.trim_end()));
    let listing = invoke(false, &["list"]);
    let listing = std::str::from_utf8(&listing.stdout).unwrap();
    assert!(
        listing.contains("NAME")
            && listing.contains("notebook")
            && listing.contains(key["id"].as_str().unwrap())
    );
    assert!(!listing.contains(secret.trim_end()));
    assert!(listing.contains(" UTC") && !listing.contains(&key["created_at_ms"].to_string()));
    let private = state.join("batch-key");
    let receipt = invoke(
        false,
        &["create", "batch", "--key-file", private.to_str().unwrap()],
    );
    assert!(receipt.status.success());
    let batch_secret = fs::read_to_string(private).unwrap();
    let text = std::str::from_utf8(&receipt.stdout).unwrap();
    assert!(text.contains("batch") && !text.contains(batch_secret.trim_end()));
    let revoked = invoke(false, &["revoke", "batch"]);
    assert!(revoked.status.success() && !keys.accepts(batch_secret.trim_end()));
    for target in [&dest, &{
        let symlink = state.join("link");
        std::os::unix::fs::symlink(&dest, &symlink).unwrap();
        symlink
    }] {
        assert_eq!(
            run(&[
                "create",
                "no-overwrite",
                "--key-file",
                target.to_str().unwrap()
            ])
            .status
            .code(),
            Some(2)
        );
    }
    let public = state.join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        run(&[
            "create",
            "unsafe",
            "--key-file",
            public.join("file").to_str().unwrap()
        ])
        .status
        .code(),
        Some(2)
    );
    let mut sink = fs::OpenOptions::new()
        .write(true)
        .open(Path::new("/dev/full"))
        .unwrap();
    let rollback = state.join("rollback");
    let failure = keystone_cli::inference_keys::execute(
        &KeyAction::Create {
            name: "rollback".into(),
            key_file: Some(rollback.clone()),
        },
        state,
        None,
        OutputFormat::Json,
        false,
        &mut sink,
    )
    .await;
    assert!(failure.is_err());
    assert!(!rollback.exists());
    assert_eq!(keys.list().unwrap().len(), 2);
    let mut terminal = Vec::new();
    keystone_cli::inference_keys::execute(
        &KeyAction::Create {
            name: "terminal".into(),
            key_file: None,
        },
        state,
        None,
        OutputFormat::Json,
        true,
        &mut terminal,
    )
    .await
    .unwrap();
    let created: Value = serde_json::from_slice(&terminal).unwrap();
    assert!(keys.accepts(created["secret"].as_str().unwrap()));
    assert_eq!(run(&["revoke", "terminal"]).status.code(), Some(0));
    let result = run(&["revoke", "default"]);
    let v: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(v["revoked"], true);
    assert_eq!(v["key"]["name"], "default");
    assert!(!keys.accepts(&old));
    assert_eq!(
        http.get(&models)
            .bearer_auth(&old)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.get(&models)
            .bearer_auth(secret.trim_end())
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let refused = run(&["revoke", key["id"].as_str().unwrap()]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("inference_key_last"));
    assert!(fs::read(&path).unwrap() == original.as_bytes());
    let after = fs::metadata(&path).unwrap();
    assert_eq!(
        (before.ino(), before.mtime_nsec(), before.mtime()),
        (after.ino(), after.mtime_nsec(), after.mtime())
    );
    drop(http);
    serving.abort();
    let _ = serving.await;
    server.abort();
    let _ = server.await;
    app.shutdown().await.unwrap();
    let restarted = support::try_boot_on(state, ports).await.unwrap();
    let keys = restarted.deps().inference_keys.as_ref().unwrap();
    assert!(!keys.accepts(&old));
    assert!(keys.accepts(secret.trim_end()));
    assert!(fs::read(&path).unwrap() == original.as_bytes());
    restarted.shutdown().await.unwrap();

    // ADR 0017: an older server has no such route. Never fall back to a
    // credential file or try another endpoint after that refusal.
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let old_server = tokio::spawn(support::serve_management(listener, axum::Router::new()));
    let refused = run(&["list"]);
    assert_eq!(refused.status.code(), Some(5));
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported"));
    old_server.abort();
    let _ = old_server.await;
}
