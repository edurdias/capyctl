//! ADR 0052 T73–T75: drive the binary in a private temporary home. The HTTP
//! fixture exercises wire contracts, not a live engine or harness.
mod support;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Output},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
const ID: &str = "ik_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const KEY: &str = "inference_fixture_only";
const STORE: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
// ADR 0052 requires the real executable to reject UID 0. Do not silently
// turn temporary-home tests into root-authorized credential operations.
macro_rules! user_fixture {
    ($change:expr,$old:expr) => {{
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipped: harness configuration requires an unprivileged user");
            return;
        }
        Fixture::new($change, $old).await
    }};
}
#[derive(Clone)]
struct Wire {
    other_store: Arc<AtomicBool>,
    bind: String,
    keys: Arc<Mutex<Vec<String>>>,
    change: Option<PathBuf>,
    extra: Arc<AtomicBool>,
    auth_off: Arc<AtomicBool>,
    revoke_blocked: Arc<AtomicBool>,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    discovery: Arc<Mutex<Option<Value>>>,
    home: PathBuf,
    reported_bind: Arc<Mutex<Option<String>>>,
    lose_reply: Arc<AtomicBool>,
    refuse_create: Arc<AtomicBool>,
    revoked: Arc<std::sync::atomic::AtomicU64>,
}
async fn create(
    State(w): State<Wire>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert!(headers[header::AUTHORIZATION] == "Bearer fixture-admin");
    let name = body["name"].as_str().unwrap();
    let harness = name.split_once('-').unwrap().0;
    let intent: Value = serde_json::from_slice(
        &fs::read(
            w.home
                .join(".config/keystone/harnesses")
                .join(harness)
                .join("owner.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(intent["store_id"], STORE);
    assert!(intent["key_id"].is_null());
    if w.refuse_create.load(Ordering::Relaxed) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"code":"rate_limited"}})),
        );
    }
    w.keys
        .lock()
        .unwrap()
        .push(body["name"].as_str().unwrap().into());
    if w.lose_reply.load(Ordering::Relaxed) {
        return (StatusCode::CREATED, Json(json!({})));
    }
    (
        StatusCode::CREATED,
        Json(json!({"key":{"id":ID,"name":body["name"]},"secret":KEY})),
    )
}
async fn revoke(State(w): State<Wire>) -> (StatusCode, Json<Value>) {
    if w.revoke_blocked.load(Ordering::Relaxed) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":{"code":"unauthorized"}})),
        );
    }
    w.keys.lock().unwrap().clear();
    w.revoked.fetch_add(1, Ordering::Relaxed);
    (
        StatusCode::OK,
        Json(json!({"key":{"id":ID}, "revoked":true})),
    )
}
async fn listener(State(w): State<Wire>) -> Json<Value> {
    Json(
        json!({"inference_listener":{"bind":w.reported_bind.lock().unwrap().as_ref().unwrap_or(&w.bind),"authenticated":!w.auth_off.load(Ordering::Relaxed)}}),
    )
}
async fn snapshot(State(w): State<Wire>) -> Json<Value> {
    Json(json!({
        "ledger_epoch":w.epoch.load(Ordering::Relaxed).to_string(),
        "cursor":format!("{}:{}",if w.other_store.load(Ordering::Relaxed){"01ARZ3NDEKTSV4RRFFQ69G5FAB"}else{STORE},w.epoch.load(Ordering::Relaxed)),
        "deployments":[{"id":"d","context":{"tokens":8192},"observed_state":"parked","activation":"explicit"}],
        "routes":[{"route":"parked","deployment_id":"d"}]
    }))
}
async fn models(State(w): State<Wire>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if !w.auth_off.load(Ordering::Relaxed)
        && headers
            .get(header::AUTHORIZATION)
            .is_none_or(|v| v.as_bytes() != format!("Bearer {KEY}").as_bytes())
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    if w.auth_off.load(Ordering::Relaxed) {
        assert!(headers.get(header::AUTHORIZATION).is_none());
    }
    if let Some(path) = w.change {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "concurrent editor").unwrap();
    }
    if let Some(data) = w.discovery.lock().unwrap().as_ref() {
        return (StatusCode::OK, Json(data.clone()));
    }
    let mut data = vec![
        json!({"id":"parked","keystone":{"api":"chat"}}),
        json!({"id":"older"}),
        json!({"id":"embed","keystone":{"api":"embeddings"}}),
    ];
    if w.extra.load(Ordering::Relaxed) {
        data.push(json!({"id":"new-route"}));
    }
    (StatusCode::OK, Json(json!({"data":data})))
}
struct Fixture {
    home: tempfile::TempDir,
    wire: Wire,
}
impl Fixture {
    async fn new(change: bool, old: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let role = home.path().join("role");
        fs::create_dir_all(role.join("identity")).unwrap();
        fs::write(
            role.join("identity/credentials"),
            "admin_token: fixture-admin\n",
        )
        .unwrap();
        fs::write(role.join("role.yaml"), "kind: standalone\n").unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let wire = Wire {
            bind: listener.local_addr().unwrap().to_string(),
            keys: Default::default(),
            extra: Default::default(),
            auth_off: Default::default(),
            revoke_blocked: Default::default(),
            epoch: Default::default(),
            other_store: Default::default(),
            home: home.path().into(),
            reported_bind: Default::default(),
            lose_reply: Default::default(),
            refuse_create: Default::default(),
            revoked: Default::default(),
            discovery: Default::default(),
            change: change.then(|| home.path().join(".pi/agent/models.json")),
        };
        let router = if old {
            Router::new()
        } else {
            Router::new()
                .route(
                    "/management/v1/inference/keys",
                    get(|State(w):State<Wire>|async move { Json(json!({"keys":w.keys.lock().unwrap().iter().map(|n|json!({"id":ID,"name":n})).collect::<Vec<_>>()})) }).post(create),
                )
                .route(
                    &format!("/management/v1/inference/keys/{ID}/revoke"),
                    post(revoke),
                )
                .route("/management/v1/inference-listener", get(self::listener))
                .route("/management/v1/snapshot", get(snapshot))
                .route("/v1/models", get(models))
                .with_state(wire.clone())
        };
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { home, wire }
    }
    fn command(&self, args: &[&str]) -> Command {
        let home = self.home.path();
        let role = home.join("role");
        let mut command = support::keystone();
        command
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CONFIG_DIR")
            .env_remove("PI_PROFILE")
            .env_remove("OMP_PROFILE")
            .env_remove("OPENCODE_CONFIG_DIR")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("KEYSTONE_MANAGEMENT_ADDR", &self.wire.bind)
            .arg("--state-dir")
            .arg(&role)
            .arg("--config")
            .arg(role.join("role.yaml"))
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        let o = self.command(args).output().unwrap();
        assert!(!o
            .stdout
            .windows(KEY.len())
            .chain(o.stderr.windows(KEY.len()))
            .any(|s| s == KEY.as_bytes()));
        o
    }
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn fail(&self, args: &[&str], exit: i32, code: &str) {
        let o = self.run(args);
        assert_eq!(
            o.status.code(),
            Some(exit),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(String::from_utf8_lossy(&o.stderr).contains(code));
    }
}
// T73: short forms, no network on status, managed key and filtered chat
// routes, explicit defaults, byte-for-byte inverse, text and JSON redaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configure_both_harnesses_and_remove() {
    let f = user_fixture!(false, false);
    for (h, file, settings) in [
        ("pi", "models.json", "settings.json"),
        ("omp", "models.yml", "config.yml"),
    ] {
        let dir = f.home.path().join(format!(".{h}/agent"));
        assert_eq!(f.ok(&[h, "--status", "--json"])["configured"], false);
        f.fail(&[h], 23, "not_interactive");
        let preview = f.ok(&[h, "--dry-run", "--json"]);
        assert_eq!(preview["key_action"], "create");
        assert!(!dir.exists());
        let report = f.ok(&[h, "--yes", "--make-default", "parked", "--json"]);
        let joined = report["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "parked")
            .unwrap();
        assert_eq!(joined["deployment_id"], "d");
        let key_name = report["key_name"].as_str().unwrap();
        assert_eq!(key_name.len(), h.len() + 7);
        assert!(key_name
            .strip_prefix(&format!("{h}-"))
            .unwrap()
            .bytes()
            .all(|c| c.is_ascii_hexdigit()));
        assert_eq!(&*f.wire.keys.lock().unwrap(), &[key_name]);
        let path = dir.join(file);
        let bytes = fs::read_to_string(&path).unwrap();
        assert!(!bytes.contains(KEY));
        let config = keystone_config::parse_document(&bytes).unwrap();
        let p = &config["providers"]["keystone"];
        assert!(p["apiKey"].as_str().unwrap().starts_with("!cat -- '"));
        assert_eq!(p["compat"]["supportsStore"], false);
        if h == "omp" {
            assert_eq!(p["compat"]["thinkingFormat"], "openai");
        } else {
            assert!(p["compat"].get("thinkingFormat").is_none());
        }
        let models = p["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0], json!({"id":"older"}));
        assert_eq!(
            models[1],
            json!({"id":"parked","contextWindow":8192,"maxTokens":4096})
        );
        assert!(dir.join(settings).exists());
        let key = PathBuf::from(
            p["apiKey"]
                .as_str()
                .unwrap()
                .strip_prefix("!cat -- '")
                .unwrap()
                .strip_suffix('\'')
                .unwrap(),
        );
        assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&key).unwrap().trim() == KEY);
        f.wire.epoch.fetch_add(1, Ordering::Relaxed);
        f.ok(&[h, "--refresh", "--yes", "--json"]);
        f.wire.epoch.fetch_add(1, Ordering::Relaxed);
        let text = f.run(&[h, "--refresh", "--dry-run"]);
        assert!(text.status.success());
        assert_eq!(
            String::from_utf8_lossy(&text.stderr)
                .lines()
                .filter(|l| *l == "connection is not encrypted")
                .count(),
            1
        );
        f.ok(&[h, "--remove", "--yes", "--json"]);
        assert!(!path.exists() && !key.exists() && !dir.join(settings).exists());
        assert!(f.wire.keys.lock().unwrap().is_empty());
    }
}

// T73: OpenCode single-file JSON set-up, `{file:...}` secret reference,
// model context limits, refresh and byte-for-byte inverse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configure_opencode_and_remove() {
    let f = user_fixture!(false, false);
    let dir = f.home.path().join(".config/opencode");
    assert_eq!(
        f.ok(&["opencode", "--status", "--json"])["configured"],
        false
    );
    f.fail(&["opencode"], 23, "not_interactive");
    let preview = f.ok(&["opencode", "--dry-run", "--json"]);
    assert_eq!(preview["key_action"], "create");
    assert!(!dir.exists());
    let report = f.ok(&["opencode", "--yes", "--make-default", "parked", "--json"]);
    let key_name = report["key_name"].as_str().unwrap();
    assert_eq!(key_name.len(), "opencode".len() + 7);
    assert!(key_name
        .strip_prefix("opencode-")
        .unwrap()
        .bytes()
        .all(|c| c.is_ascii_hexdigit()));
    assert_eq!(&*f.wire.keys.lock().unwrap(), &[key_name]);
    let path = dir.join("opencode.json");
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(!bytes.contains(KEY));
    let config: Value = serde_json::from_str(&bytes).unwrap();
    let p = &config["provider"]["keystone"];
    assert_eq!(p["npm"], "@ai-sdk/openai-compatible");
    assert_eq!(p["name"], "Keystone");
    assert_eq!(
        p["options"]["baseURL"],
        format!("http://{}/v1", f.wire.bind)
    );
    let api_key = p["options"]["apiKey"].as_str().unwrap();
    let key = PathBuf::from(
        api_key
            .strip_prefix("{file:")
            .unwrap()
            .strip_suffix('}')
            .unwrap(),
    );
    assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&key).unwrap().trim(), KEY);
    assert_eq!(p["models"]["older"], json!({"name": "older"}));
    assert_eq!(
        p["models"]["parked"],
        json!({"name": "parked", "limit": {"context": 8192, "output": 4096}})
    );
    assert_eq!(config["model"], "keystone/parked");
    f.wire.extra.store(true, Ordering::Relaxed);
    let refreshed = f.ok(&["opencode", "--refresh", "--yes", "--json"]);
    assert_eq!(refreshed["added"], json!(["new-route"]));
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        after["provider"]["keystone"]["models"]["new-route"],
        json!({"name": "new-route"})
    );
    assert_eq!(after["model"], "keystone/parked");
    f.ok(&["opencode", "--remove", "--yes", "--json"]);
    assert!(!path.exists() && !key.exists());
    assert!(f.wire.keys.lock().unwrap().is_empty());
}
// T74: refuse a foreign provider or managed edit. Force saves private,
// exclusive copies; unrelated settings, model fields, comments and order survive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_force_backups_and_user_edits() {
    let f = user_fixture!(false, false);
    for (h, file, original) in [
        (
            "pi",
            "models.json",
            "{\"z\":1, \"providers\":{\"other\":{}, \"keystone\":{\"models\":[]}}, \"a\":2}\n",
        ),
        (
            "omp",
            "models.yaml",
            "# user note\nproviders:\n  other: {}\n  keystone: {\"models\":[]}\n",
        ),
    ] {
        let dir = f.home.path().join(format!(".{h}/agent"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file);
        fs::write(&path, original).unwrap();
        f.fail(&[h, "--yes", "--json"], 2, "harness_config_conflict");
        assert!(
            fs::read_to_string(&path).unwrap() == original
                && f.wire.keys.lock().unwrap().is_empty()
        );
        let receipt = f.ok(&[h, "--force", "--yes", "--json"]);
        let backup = PathBuf::from(receipt["backups"][0].as_str().unwrap());
        assert!(fs::read_to_string(&backup).unwrap() == original);
        assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o600);
        let rendered = fs::read_to_string(&path).unwrap();
        fs::write(&path, rendered.replace("openai-completions", "edited")).unwrap();
        f.fail(
            &[h, "--refresh", "--yes", "--json"],
            2,
            "harness_config_conflict",
        );
        let fixed = f.ok(&[h, "--force", "--yes", "--json"]);
        assert_eq!(fixed["backups"].as_array().unwrap().len(), 2);
        assert!(fs::read_to_string(&backup).unwrap() == original);
        f.ok(&[h, "--remove", "--yes", "--json"]);
        assert!(fs::read_to_string(&path).unwrap() == original);
    }
}
// T75: discovery-to-write race after key creation; do not follow an unsafe
// file even with --force, and never fall back to a pre-named-keys credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_delivery_revokes_and_old_role_refuses() {
    let f = user_fixture!(true, false);
    f.fail(&["pi", "--yes", "--json"], 2, "harness_config_conflict");
    assert!(f.wire.keys.lock().unwrap().is_empty());
    let path = f.home.path().join(".pi/agent/models.json");
    assert!(fs::read_to_string(&path).unwrap() == "concurrent editor");
    fs::remove_file(&path).unwrap();
    symlink(f.home.path().join("other"), &path).unwrap();
    f.fail(&["pi", "--yes", "--force"], 2, "harness_storage_unsafe");
    let old = Fixture::new(false, true).await;
    old.fail(&["omp", "--yes", "--json"], 5, "unsupported");
    assert!(!old.home.path().join(".omp").exists());
}

// T74: a refresh that also writes new routes must not claim an intervening
// edit as ours, then revert it from the first backup at removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_keeps_unmanaged_fields_through_removal() {
    let f = user_fixture!(false, false);
    let path = f.home.path().join(".pi/agent/models.json");
    f.ok(&["pi", "--yes", "--json"]);
    let mut edited: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edited["providers"]["other"] = json!({"keep":true});
    edited["providers"]["keystone"]["models"][0]["name"] = json!("My model");
    edited["providers"]["keystone"]["compat"]["maxTokensField"] = json!("max_tokens");
    edited["providers"]["keystone"]["compat"]["supportsStore"] = true.into();
    fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
    f.fail(
        &["pi", "--refresh", "--yes", "--json"],
        2,
        "harness_config_conflict",
    );
    edited["providers"]["keystone"]["compat"]["supportsStore"] = false.into();
    fs::write(&path, serde_json::to_vec_pretty(&edited).unwrap()).unwrap();
    f.wire.extra.store(true, Ordering::Relaxed);
    assert_eq!(
        f.ok(&["pi", "--refresh", "--yes", "--json"])["added"],
        json!(["new-route"])
    );
    let actual: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        actual["providers"]["keystone"]["compat"],
        json!({"supportsStore":false,"maxTokensField":"max_tokens"})
    );
    assert!(actual["providers"]["keystone"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "older" && m["name"] == "My model"));
    f.ok(&["pi", "--remove", "--yes", "--json"]);
    let final_value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(final_value, json!({"providers":{"other":{"keep":true}}}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omp_thinking_format_conflict_and_unmanaged_compat_preservation() {
    let f = user_fixture!(false, false);
    let path = f.home.path().join(".omp/agent/models.yml");
    f.ok(&["omp", "--yes", "--json"]);
    let mut edited = keystone_config::parse_document(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        edited["providers"]["keystone"]["compat"],
        json!({"supportsStore": false, "thinkingFormat": "openai"})
    );
    edited["providers"]["other"] = json!({"keep": true});
    edited["providers"]["keystone"]["compat"]["maxTokensField"] = json!("max_tokens");
    edited["providers"]["keystone"]["compat"]["thinkingFormat"] = json!("qwen");
    fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    f.fail(
        &["omp", "--refresh", "--yes", "--json"],
        2,
        "harness_config_conflict",
    );
    edited["providers"]["keystone"]["compat"]["thinkingFormat"] = json!("openai");
    fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    f.wire.extra.store(true, Ordering::Relaxed);
    assert_eq!(
        f.ok(&["omp", "--refresh", "--yes", "--json"])["added"],
        json!(["new-route"])
    );
    let actual = keystone_config::parse_document(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual["providers"]["keystone"]["compat"],
        json!({
            "supportsStore": false,
            "thinkingFormat": "openai",
            "maxTokensField": "max_tokens"
        })
    );
    f.ok(&["omp", "--remove", "--yes", "--json"]);
    let final_value = keystone_config::parse_document(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(final_value, json!({"providers": {"other": {"keep": true}}}));
}

// T75: remote credentials never grant management access. The receipt says
// pending until the owner explicitly confirms revocation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_key_removal_is_pending_without_administrator_access() {
    let f = user_fixture!(false, false);
    let source = f.home.path().join("delivered");
    fs::set_permissions(f.home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&source, KEY).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_dir_all(f.home.path().join("role")).unwrap();
    f.ok(&[
        "pi",
        "--endpoint",
        &format!("http://{}/v1", f.wire.bind),
        "--key-id",
        ID,
        "--key-file",
        source.to_str().unwrap(),
        "--yes",
        "--json",
    ]);
    let removed = f.run(&["pi", "--remove", "--yes", "--json"]);
    assert_eq!(removed.status.code(), Some(3));
    let error: Value = serde_json::from_slice(&removed.stderr).unwrap();
    assert_eq!(error["revocation"], "pending");
    assert_eq!(error["key_id"], ID);
    assert!(!f.home.path().join(".pi/agent/models.json").exists());
    assert!(source.exists());
    assert_eq!(f.ok(&["pi", "--status", "--json"])["revocation"], "pending");
    f.ok(&[
        "pi",
        "--remove",
        "--revocation-confirmed",
        "--yes",
        "--json",
    ]);
    assert!(f.wire.keys.lock().unwrap().is_empty());
}

// T75: a rollback refusal is not a successful revocation. Keep the ID,
// discard the local secret, and never create another key over the incident.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_refusal_survives_restart() {
    let f = user_fixture!(true, false);
    f.wire.revoke_blocked.store(true, Ordering::Relaxed);
    let response = f.run(&["pi", "--yes", "--json"]);
    assert_eq!(response.status.code(), Some(3));
    let refusal: Value = serde_json::from_slice(&response.stderr).unwrap();
    assert_eq!(refusal["key_id"], ID);
    assert_eq!(refusal["revocation"], "pending");
    let state = f.home.path().join(".config/keystone/harnesses/pi");
    assert!(!fs::read_dir(state).unwrap().any(|f| f
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("key-")));
    assert_eq!(f.ok(&["pi", "--status", "--json"])["key_id"], ID);
    f.fail(&["pi", "--yes", "--json"], 3, "harness_revocation_pending");
}
// T73: no-auth roles provide the harness placeholder, not a named key or
// the administrator credential, even when local management is available.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_auth_creates_no_key() {
    let f = user_fixture!(false, false);
    f.wire.auth_off.store(true, Ordering::Relaxed);
    let receipt = f.ok(&["omp", "--yes", "--json"]);
    assert_eq!(receipt["key_action"], "none");
    assert!(receipt["key_id"].is_null());
    assert!(f.wire.keys.lock().unwrap().is_empty());
    assert_eq!(
        f.ok(&["omp", "--remove", "--yes", "--json"])["revocation"],
        "none"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opencode_conflicts_jsonc_and_single_file_default_undo() {
    let f = user_fixture!(false, false);
    let dir = f.home.path().join(".config/opencode");
    fs::create_dir_all(&dir).unwrap();
    let jsonc = dir.join("opencode.jsonc");
    fs::write(&jsonc, "// comment\n{}\n").unwrap();
    f.fail(&["opencode", "--yes", "--json"], 5, "unsupported");
    assert!(f.wire.keys.lock().unwrap().is_empty());
    fs::remove_file(&jsonc).unwrap();

    let path = dir.join("opencode.json");
    let original = "{\n  \"theme\": \"dark\",\n  \"model\": \"other/default\",\n  \"provider\": {\n    \"other\": {},\n    \"keystone\": {\"models\": {}}\n  }\n}\n";
    fs::write(&path, original).unwrap();
    f.fail(
        &["opencode", "--yes", "--json"],
        2,
        "harness_config_conflict",
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(f.wire.keys.lock().unwrap().is_empty());

    let receipt = f.ok(&[
        "opencode",
        "--force",
        "--make-default",
        "parked",
        "--yes",
        "--json",
    ]);
    let backup = PathBuf::from(receipt["backups"][0].as_str().unwrap());
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o600);
    let configured: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(configured["model"], "keystone/parked");
    assert_eq!(configured["theme"], "dark");

    // Managed edit on options.baseURL is a conflict until --force.
    let rendered = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        rendered.replace(
            &format!("http://{}/v1", f.wire.bind),
            "http://127.0.0.1:1/v1",
        ),
    )
    .unwrap();
    f.fail(
        &["opencode", "--refresh", "--yes", "--json"],
        2,
        "harness_config_conflict",
    );
    f.ok(&["opencode", "--force", "--yes", "--json"]);
    f.ok(&["opencode", "--remove", "--yes", "--json"]);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    // User edits outside registration (including changing default model) survive removal.
    fs::write(
        &path,
        "{\"theme\": \"dark\", \"model\": \"other/default\"}\n",
    )
    .unwrap();
    f.ok(&["opencode", "--make-default", "parked", "--yes", "--json"]);
    let mut user_edited: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    user_edited["theme"] = json!("light");
    user_edited["model"] = json!("other/custom");
    user_edited["provider"]["keystone"]["options"]["timeout"] = json!(60000);
    user_edited["provider"]["keystone"]["models"]["older"]["cost"] = json!({"input": 0});
    fs::write(&path, serde_json::to_vec_pretty(&user_edited).unwrap()).unwrap();
    f.wire.extra.store(true, Ordering::Relaxed);
    f.ok(&["opencode", "--refresh", "--yes", "--json"]);
    let refreshed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        refreshed["provider"]["keystone"]["options"]["timeout"],
        60000
    );
    assert_eq!(
        refreshed["provider"]["keystone"]["models"]["older"]["cost"],
        json!({"input": 0})
    );
    let removed = f.ok(&["opencode", "--remove", "--yes", "--json"]);
    assert!(!removed["backups"].as_array().unwrap().is_empty());
    let final_doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(final_doc["theme"], "light");
    assert_eq!(final_doc["model"], "other/custom");
    assert!(final_doc["provider"].get("keystone").is_none());

    // OPENCODE_CONFIG_DIR with tilde expansion works.
    let custom = f.home.path().join("oc-custom");
    fs::create_dir(&custom).unwrap();
    let out = f
        .command(&["opencode", "--yes", "--json"])
        .env("OPENCODE_CONFIG_DIR", "~/oc-custom")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["file"], custom.join("opencode.json").to_str().unwrap());
    let rm = f
        .command(&["opencode", "--remove", "--yes", "--json"])
        .env("OPENCODE_CONFIG_DIR", "~/oc-custom")
        .output()
        .unwrap();
    assert!(
        rm.status.success(),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(!custom.join("opencode.json").exists());
}

#[path = "harness_setup/cases.rs"]
mod cases;
