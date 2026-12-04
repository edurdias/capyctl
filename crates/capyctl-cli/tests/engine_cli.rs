//! ADR 0018: `capyctl engine` against fake environments and a scripted role
//! socket. CPU tests only; they are not qualification.
mod support;

use capyctl_agent::control_socket::{ControlHandler, ControlRequest, ControlServer};
use capyctl_cli::engine::{execute, execute_with, resolve_target};
use capyctl_cli::grammar::{Command, DeepParkChoice, DriftChoice};
use capyctl_config::registration::EnginesFile;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    capyctl_config::test_support::write_executable(path, format!("#!/bin/sh\n{body}\n"), 0o755)
        .unwrap();
}

/// A vLLM venv: `vllm --version` prints `reported`; the interpreter answers
/// the capability probe with `deep_park_missing` labels.
fn vllm_env(root: &Path, version: &str, reported: &str, deep_park_missing: &[&str]) -> PathBuf {
    let site = root.join("lib/python3.12/site-packages");
    std::fs::create_dir_all(site.join("vllm")).unwrap();
    std::fs::create_dir_all(site.join(format!("vllm-{version}.dist-info"))).unwrap();
    std::fs::write(
        site.join(format!("vllm-{version}.dist-info/METADATA")),
        format!("Name: vllm\nVersion: {version}\n"),
    )
    .unwrap();
    std::fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    script(&root.join("bin/vllm"), &format!("echo {reported}"));
    let report = json!({"schema": "capyctl/engine-capabilities/v1", "engine": "vllm",
        "capabilities": {"core": [], "deep_park": deep_park_missing, "metrics": []}});
    script(&root.join("bin/python3"), &format!("echo '{report}'"));
    root.to_path_buf()
}

/// A host document whose state directory is private and short.
fn host_doc(dir: &Path) -> PathBuf {
    let state = dir.join("s");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("host.yaml");
    std::fs::write(
        &path,
        capyctl_config::remote_roles::HostConfig::template(&state),
    )
    .unwrap();
    path
}

fn engines_of(document: &Path) -> EnginesFile {
    EnginesFile::load(&capyctl_config::test_support::host_engines_path(document)).unwrap()
}

struct Role(Mutex<Vec<ControlRequest>>, Value);
#[async_trait::async_trait]
impl ControlHandler for Role {
    async fn handle(&self, request: ControlRequest) -> Value {
        self.0.lock().unwrap().push(request);
        self.1.clone()
    }
}

async fn role(document: &Path, reply: Value) -> (Arc<Role>, tokio::sync::watch::Sender<bool>) {
    let target = resolve_target(Some(document), Path::new("/nonexistent"), &|k| {
        (k == "HOME").then(|| "/home/u".into())
    })
    .unwrap();
    let server = ControlServer::bind(&target.socket).unwrap();
    let handler = Arc::new(Role(Mutex::new(vec![]), reply));
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    tokio::spawn(server.serve(handler.clone(), unsafe { libc::geteuid() }, shutdown));
    (handler, stop)
}

/// Waits until the stopped role has removed its socket, which it does as it
/// stops; a slow runner gets there later.
async fn until_role_stopped(document: &Path) {
    let target = resolve_target(Some(document), Path::new("/nonexistent"), &|k| {
        (k == "HOME").then(|| "/home/u".into())
    })
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while target.socket.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped role removed its socket");
}

fn add(path: &Path) -> Command {
    Command::EngineAdd {
        path: Some(path.into()),
        name: None,
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    }
}

/// [`add`] with `--allow-remote-code` and, when given, `--name`.
fn add_allowing_remote_code(path: &Path, profile: Option<&str>) -> Command {
    let mut command = add(path);
    if let Command::EngineAdd {
        name,
        allow_remote_code,
        ..
    } = &mut command
    {
        *name = profile.map(Into::into);
        *allow_remote_code = true;
    }
    command
}

// T07 (ADR 0018 §1–§3): add writes the profile into engines.yaml beside the
// host document, which is never touched, and asks the role to publish it.
#[tokio::test]
async fn add_writes_the_profile_and_publishes() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let host_before = std::fs::read(&document).unwrap();
    let (role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let out = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["published"], "published");
    assert_eq!(out["custom"], false);
    let engines = engines_of(&document);
    assert_eq!(engines.revision, 1);
    let profile = &engines.profiles["vllm"];
    assert_eq!(
        profile["executable"],
        env.join("bin/vllm").to_string_lossy().as_ref()
    );
    assert_eq!(profile["build_fingerprint"], "0.29.0");
    assert_eq!(profile["security"]["deep_park"], "enabled");
    assert_eq!(
        std::fs::read(&document).unwrap(),
        host_before,
        "host.yaml is never rewritten"
    );
    assert_eq!(*role.0.lock().unwrap(), vec![ControlRequest::Add]);
}

// T37 (ADR 0014 §8): `--approve-option` and `--approve-path` are written into
// the profile's security block; an invalid one writes nothing.
#[tokio::test]
async fn add_records_approved_options_and_paths() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let approving = Command::EngineAdd {
        path: Some(env.clone()),
        name: None,
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec!["--speculative-config".into()],
        approved_paths: vec!["/srv/drafters".into()],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    execute(&approving, Some(&document), dir.path())
        .await
        .unwrap();
    let security = &engines_of(&document).profiles["vllm"]["security"];
    assert_eq!(
        security["approved_options"],
        json!(["--speculative-config"])
    );
    assert_eq!(security["approved_paths"], json!(["/srv/drafters"]));

    let relative = Command::EngineAdd {
        path: Some(env.clone()),
        name: Some("relative".into()),
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec!["--speculative-config".into()],
        approved_paths: vec!["drafters".into()],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    let error = execute(&relative, Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_config");
    assert!(
        error.message.contains("approved_paths"),
        "{}",
        error.message
    );
    assert!(!engines_of(&document).profiles.contains_key("relative"));
}

/// Validates `deployment` against the golden host document with the
/// engines.yaml registered in the golden host's state directory.
fn validate_on_registered(document: &Path, deployment: &Value) -> (i32, Value, String) {
    let dir = private_dir();
    let golden: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut host = golden["input"]["host"].clone();
    host["state_dir"] = json!(dir.path().join("s"));
    host["identity_dir"] = json!(dir.path().join("s/identity"));
    let host_file = dir.path().join("host.yaml");
    std::fs::write(&host_file, host.to_string()).unwrap();
    std::fs::create_dir_all(dir.path().join("s")).unwrap();
    std::fs::copy(
        capyctl_config::test_support::host_engines_path(document),
        capyctl_config::test_support::host_engines_path(&host_file),
    )
    .unwrap();
    let deployment_file = dir.path().join("deployment.yaml");
    std::fs::write(&deployment_file, deployment.to_string()).unwrap();
    let out = support::capyctl()
        .args(["validate", "config", "--file"])
        .arg(&deployment_file)
        .arg("--host")
        .arg(&host_file)
        .args(["--format", "json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let value = serde_json::from_str(stdout.trim())
        .or_else(|_| serde_json::from_str(stderr.trim()))
        .unwrap_or(Value::Null);
    (
        out.status.code().unwrap(),
        value,
        format!("{stdout}{stderr}"),
    )
}

// T37 (Spec §3, ADR 0014 §8): `--allow-remote-code` writes
// `security.trust_remote_code: true`, so a deployment on that profile with
// `engine_config.trust_remote_code: true` resolves; a profile added without it
// refuses the deployment, and the refusal names the option.
#[tokio::test]
async fn add_allows_checkpoint_code_only_when_asked() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let allowing = add_allowing_remote_code(&env, Some("trusted"));
    let out = execute(&allowing, Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["trust_remote_code"], true);
    execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    let engines = engines_of(&document);
    assert_eq!(
        engines.profiles["trusted"]["security"]["trust_remote_code"],
        true
    );
    assert_eq!(
        engines.profiles["vllm"]["security"]["trust_remote_code"],
        false
    );

    let golden: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut deployment = golden["input"]["deployment"].clone();
    deployment["engine_config"]["trust_remote_code"] = json!(true);
    deployment["runtime_profile"] = json!("trusted");
    // Both profiles were just registered, at their first revision.
    deployment["runtime_profile_revision"] = json!(1);
    let (code, value, raw) = validate_on_registered(&document, &deployment);
    assert_eq!(code, 0, "{raw}");
    assert_eq!(value["valid"], true, "{raw}");

    deployment["runtime_profile"] = json!("vllm");
    let (code, value, raw) = validate_on_registered(&document, &deployment);
    assert_eq!(code, 2, "{raw}");
    assert_eq!(value["code"], "invalid_config", "{raw}");
    let message = value["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("engine_config.trust_remote_code")
            && message.contains("--allow-remote-code"),
        "{raw}"
    );
}

// T03 (owner decision 2026-09-25): a name registered already, or declared in
// the host document, is refused and nothing is written.
#[tokio::test]
async fn add_refuses_an_existing_name() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    let before = std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap();
    let error = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "profile_exists");
    assert_eq!(
        std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap(),
        before
    );
    let mut host: Value =
        serde_json::from_str(&std::fs::read_to_string(&document).unwrap()).unwrap();
    host["runtime_profiles"]["sg"] = engines_of(&document).profiles["vllm"].clone();
    std::fs::write(&document, host.to_string()).unwrap();
    let named = Command::EngineAdd {
        path: Some(env.clone()),
        name: Some("sg".into()),
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    assert_eq!(
        execute(&named, Some(&document), dir.path())
            .await
            .unwrap_err()
            .code,
        "profile_exists"
    );
}

// ADR 0018 §3: a refused publication is reported; the profile stays written.
#[tokio::test]
async fn add_reports_a_rejected_publication() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(
        &document,
        json!({"ok": false, "code": "publish_rejected", "message": "no"}),
    )
    .await;
    let error = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "publish_rejected");
    assert!(engines_of(&document).profiles.contains_key("vllm"));
}

// ADR 0018 §3 (owner decision 2026-09-25): without a running role
// engines.yaml is written and the command succeeds, saying the profile takes
// effect when the role starts.
#[tokio::test]
async fn add_without_a_running_role_saves_and_succeeds() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let out = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["published"], "role_not_running");
    let notice = out["notice"].as_str().unwrap();
    assert!(
        notice.contains("revision 1") && notice.contains("capyctl start host"),
        "{notice}"
    );
    // Release live check 0.1.1: a role running with another state directory
    // is not found here; the notice names the socket it looked for and how to
    // point at the running role.
    assert!(
        notice.contains(&format!("{}", dir.path().join("s/control.sock").display()))
            && notice.contains("--state-dir")
            && notice.contains("restart it"),
        "{notice}"
    );
    assert!(engines_of(&document).profiles.contains_key("vllm"));
}

// T02 T07 (review decision 2026-09-25): `engine add` before any role has
// ever started is the first run. On a fresh HOME with no state directory and
// no role document it creates the state root owner-only, writes engines.yaml
// where `start standalone` reads it, and succeeds with a notice.
#[tokio::test]
async fn add_on_a_fresh_home_is_the_first_run() {
    use std::os::unix::fs::MetadataExt;
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let state = home.join(".local/state/capyctl");
    assert!(!state.exists());
    let home_text = home.to_string_lossy().into_owned();
    let fresh = move |key: &str| (key == "HOME").then(|| home_text.clone());
    let out = capyctl_cli::engine::execute_in(&add(&env), None, &state, &fresh)
        .await
        .unwrap();
    assert_eq!(out["published"], "role_not_running", "{out}");
    let meta = std::fs::metadata(&state).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.mode() & 0o777, 0o700, "the state root is owner-only");
    // Only registration state remains; the probe's scratch directory is gone.
    assert_eq!(std::fs::read_dir(&state).unwrap().count(), 2);
    let engines = EnginesFile::load(&state.join("engines.yaml")).unwrap();
    assert_eq!(engines.revision, 1);
    assert!(engines.profiles.contains_key("vllm"));
    // The same command lists it, as not yet seen by a role.
    let listed = capyctl_cli::engine::execute_in(&Command::EngineList, None, &state, &fresh)
        .await
        .unwrap();
    assert_eq!(listed["agent"], "unreachable");
    assert_eq!(listed["engines"][0]["profile"], "vllm");
}

// T34 (ADR 0017 fallback): a peer without live_profile_update means restart.
#[tokio::test]
async fn add_restart_required_is_success_with_notice() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(
        &document,
        json!({"ok": true, "published": "restart_required"}),
    )
    .await;
    let out = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["published"], "restart_required");
}

// T37: a version check that disagrees with the metadata writes nothing.
#[tokio::test]
async fn add_version_mismatch_writes_nothing() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.28.0", &[]);
    let document = host_doc(dir.path());
    let error = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "engine_version_failed");
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

// T21 T37 / ADR 0018: registration probes with the toolkit it records,
// without inheriting Python or loader hooks from the ambient environment.
#[tokio::test]
async fn add_sglang_probes_with_the_cuda_home_it_records() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let cuda = dir.path().join("cuda");
    script(&cuda.join("bin/nvcc"), "exit 0");
    let search = capyctl_config::toolchain::ToolchainSearch {
        default_cuda_home: cuda.clone(),
        ..Default::default()
    };
    for version in ["0.5.22", "0.5.23"] {
        let env = dir.path().join(format!("sglang-{version}"));
        let site = env.join("lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("sglang")).unwrap();
        let metadata = site.join(format!("sglang-{version}.dist-info"));
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(
            metadata.join("METADATA"),
            format!("Name: sglang\nVersion: {version}\n"),
        )
        .unwrap();
        std::fs::write(env.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let available = json!({"schema": "capyctl/engine-capabilities/v1", "engine": "sglang",
            "capabilities": {"core": [], "deep_park": [], "metrics": [], "observation": []}});
        let missing = json!({"schema": "capyctl/engine-capabilities/v1", "engine": "sglang",
            "capabilities": {"core": ["http_server.launch_server"],
                "deep_park": ["route:/release_memory_occupation"], "metrics": [], "observation": []}});
        script(
            &env.join("bin/python3"),
            &format!(
                "if [ \"$2\" != '-S' ]; then echo '{version}'; exit 0; fi\n\
                 [ \"$1\" = '-I' ] && [ \"$3\" = '-B' ] || exit 18\n\
                 [ -z \"${{HOME+x}}${{PYTHONPATH+x}}${{LD_PRELOAD+x}}\" ] || exit 19\n\
                 if [ \"${{CUDA_HOME-unset}}\" = '{}' ]; then\n\
                 echo '{available}'\nelse\necho '{missing}'\nfi",
                cuda.display()
            ),
        );
        let command = named(add(&env), &format!("sglang-{}", version.replace('.', "-")));
        let process_env = |key: &str| match key {
            "CUDA_HOME" => Some(cuda.to_string_lossy().into_owned()),
            _ => std::env::var(key).ok().filter(|v| !v.is_empty()),
        };
        let out = execute_with(&command, Some(&document), dir.path(), &process_env, &search)
            .await
            .unwrap();
        assert_eq!(out["cuda_home"], cuda.to_string_lossy().as_ref());
        assert_eq!(out["deep_park_probe"], "available", "{out}");
        assert_eq!(out["deep_park"], "enabled");
        assert_eq!(
            engines_of(&document).profiles[&format!("sglang-{}", version.replace('.', "-"))]
                ["cuda_home"],
            cuda.to_string_lossy().as_ref()
        );
    }
}

// T21 (owner decision 2026-09-25): a probe that reports deep park missing
// writes it disabled, unless the operator asked for enabled.
#[tokio::test]
async fn add_disables_deep_park_when_the_probe_reports_it_missing() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &["sleep_mode"]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let out = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["deep_park_probe"], "capability_missing");
    assert_eq!(
        engines_of(&document).profiles["vllm"]["security"]["deep_park"],
        "disabled"
    );
    let asked = Command::EngineAdd {
        path: Some(env.clone()),
        name: Some("vllm-deep".into()),
        deep_park: Some(DeepParkChoice::Enabled),
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    execute(&asked, Some(&document), dir.path()).await.unwrap();
    assert_eq!(
        engines_of(&document).profiles["vllm-deep"]["security"]["deep_park"],
        "enabled"
    );
}

// T01: add without a path needs a terminal (tests run without one).
#[tokio::test]
async fn add_without_a_path_needs_a_terminal() {
    // A developer's `cargo test` may inherit a terminal; take it away so the
    // command never waits on a prompt.
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: replaces this test process's stdin with /dev/null; no test reads it.
    assert!(unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), 0) } == 0);
    let dir = private_dir();
    let document = host_doc(dir.path());
    let command = Command::EngineAdd {
        path: None,
        name: None,
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    assert_eq!(
        execute(&command, Some(&document), dir.path())
            .await
            .unwrap_err()
            .code,
        "not_interactive"
    );
}

// T37 T49: detect lists available environments, omits TRT, and runs nothing.
#[tokio::test]
async fn detect_lists_candidates_and_runs_nothing() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("envs/v"), "0.29.0", "0.29.0", &[]);
    let marker = dir.path().join("ran");
    script(
        &env.join("bin/vllm"),
        &format!("touch {}", marker.display()),
    );
    let trt = trtllm_env(&dir.path().join("envs/trt"), "1.4.0rc3", &marker);
    let out = execute(
        &Command::EngineDetect {
            paths: vec![dir.path().join("envs")],
        },
        None,
        dir.path(),
    )
    .await
    .unwrap();
    let found = out["candidates"].as_array().unwrap();
    assert!(
        found
            .iter()
            .any(|c| c["env"] == env.to_string_lossy().as_ref() && c["engine"] == "vllm"),
        "{out}"
    );
    assert!(
        found
            .iter()
            .all(|c| c["engine"] != "tensorrt-llm" && c["env"] != trt.to_string_lossy().as_ref()),
        "{out}"
    );
    assert!(!marker.exists());
}

// T04, ADR 0018 amendment A4: CLI and role resolve the same state-local file.
#[test]
fn target_resolution_follows_the_documented_order() {
    let dir = private_dir();
    let explicit = host_doc(dir.path());
    let config_home = dir.path().join("cfg");
    std::fs::create_dir_all(config_home.join("capyctl")).unwrap();
    std::fs::copy(&explicit, config_home.join("capyctl/host.yaml")).unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(state.join("config")).unwrap();
    std::fs::write(
        state.join("config/standalone.yaml"),
        "schema_version: 1\nkind: standalone\nname: local\n",
    )
    .unwrap();
    let cfg = config_home.to_string_lossy().into_owned();
    let env = |key: &str| (key == "XDG_CONFIG_HOME").then(|| cfg.clone());
    // A named host uses its document's state directory.
    let t = resolve_target(Some(&explicit), &state, &env).unwrap();
    assert_eq!(
        (t.role_document.clone(), t.engines.clone()),
        (explicit.clone(), dir.path().join("s/engines.yaml"))
    );
    // Both implicit documents: ambiguous.
    assert_eq!(
        resolve_target(None, &state, &env).unwrap_err().code,
        "invalid_config"
    );
    // An implicit standalone uses the selected state root.
    std::fs::remove_file(config_home.join("capyctl/host.yaml")).unwrap();
    let t = resolve_target(None, &state, &env).unwrap();
    assert_eq!(t.kind, capyctl_cli::engine::RoleKind::Standalone);
    assert_eq!(t.engines, state.join("engines.yaml"));
    // An implicit host uses its own document's state directory.
    std::fs::remove_file(state.join("config/standalone.yaml")).unwrap();
    std::fs::copy(&explicit, config_home.join("capyctl/host.yaml")).unwrap();
    let t = resolve_target(None, &state, &env).unwrap();
    assert_eq!(
        (t.kind, t.engines),
        (
            capyctl_cli::engine::RoleKind::Host,
            dir.path().join("s/engines.yaml")
        )
    );
    // $CAPYCTL_CONFIG counts as naming the document.
    let path = explicit.to_string_lossy().into_owned();
    let named = |key: &str| match key {
        "CAPYCTL_CONFIG" => Some(path.clone()),
        "XDG_CONFIG_HOME" => Some(cfg.clone()),
        _ => None,
    };
    assert_eq!(
        resolve_target(None, &state, &named).unwrap().engines,
        dir.path().join("s/engines.yaml")
    );
    let from_role =
        capyctl_cli::engine::role_engines(&dir.path().join("s"), Some(&explicit), &env).unwrap();
    assert_eq!(
        resolve_target(Some(&explicit), &state, &env)
            .unwrap()
            .engines,
        from_role
    );
    let overridden = |key: &str| {
        if key == "CAPYCTL_STATE_DIR" {
            Some(state.to_string_lossy().into_owned())
        } else {
            env(key)
        }
    };
    let target = resolve_target(Some(&explicit), &state, &overridden).unwrap();
    assert_eq!(target.engines, state.join("engines.yaml"));
    assert_eq!(target.socket, state.join("control.sock"));
}

// T16 T32: removal in use is refused with the list, nothing written.
#[tokio::test]
async fn remove_in_use_is_refused_with_the_list() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    {
        let (_role, stop) = role(&document, json!({"ok": true, "published": "published"})).await;
        execute(&add(&env), Some(&document), dir.path())
            .await
            .unwrap();
        stop.send(true).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (_role, _stop) = role(
        &document,
        json!({"ok": false, "code": "profile_in_use", "deployments": ["q14"], "message": "in use"}),
    )
    .await;
    let error = execute(
        &Command::EngineRemove {
            name: "vllm".into(),
            drain: false,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "profile_in_use");
    assert!(error.message.contains("q14"), "{}", error.message);
}

// ADR 0018 amendment A3: with no role running, remove edits engines.yaml
// under its lock (the role publishes the change when it starts); a profile
// the operator declared in host.yaml is never removed by capyctl.
#[tokio::test]
async fn remove_without_a_role_edits_the_engines_file() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let error = execute(
        &Command::EngineRemove {
            name: "vllm".into(),
            drain: true,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "invalid_config", "no such profile");
    let _ = execute(&add(&env), Some(&document), dir.path()).await;
    let added = engines_of(&document);
    let profile = added.profiles["vllm"].clone();
    let removed = execute(
        &Command::EngineRemove {
            name: "vllm".into(),
            drain: true,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .expect("no role running: the file is edited");
    assert_eq!(removed["removed"], "vllm");
    assert_eq!(removed["published"], "role_not_running");
    assert!(
        removed["notice"]
            .as_str()
            .is_some_and(|n| n.contains("capyctl start host")),
        "{removed}"
    );
    let after = engines_of(&document);
    assert!(!after.profiles.contains_key("vllm"));
    assert_eq!(after.revision, added.revision + 1);
    assert_eq!(removed["revision"], after.revision);
    let mut host: Value =
        serde_json::from_str(&std::fs::read_to_string(&document).unwrap()).unwrap();
    host["runtime_profiles"]["theirs"] = profile;
    std::fs::write(&document, host.to_string()).unwrap();
    let error = execute(
        &Command::EngineRemove {
            name: "theirs".into(),
            drain: false,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "invalid_config");
    assert!(
        error.message.contains("edit that file"),
        "{}",
        error.message
    );
}

// ADR 0018 §1: list shows registered and declared profiles with what the
// role accepted.
#[tokio::test]
async fn list_merges_the_files_and_the_role() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let (_r, stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    stop.send(true).unwrap();
    until_role_stopped(&document).await;
    let offline = execute(&Command::EngineList, Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(offline["agent"], "unreachable");
    assert_eq!(offline["engines"][0]["published"], "unknown");
    assert_eq!(offline["engines"][0]["source"], "engines.yaml");
    let (_r, _stop) = role(
        &document,
        json!({"ok": true, "connected": true, "live_profile_update": true,
        "accepted": {}, "users": {}}),
    )
    .await;
    let listed = execute(&Command::EngineList, Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(listed["engines"][0]["published"], "not published");
}

// T16 (ADR 0018 §5): a standalone role's environment profiles (`local`,
// `local-vllm`, `local-sglang`) are in neither engines.yaml nor the role
// document, but the role publishes them, so `engine list` shows them as
// published (found live 2026-09-25: the list came back empty).
#[tokio::test]
async fn list_shows_the_roles_environment_profiles() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let accepted = |engine: &str, exe: &str, version: &str| {
        json!({"engine": engine, "executable": exe, "build_fingerprint": version,
        "installation": {"version": version, "digest": "sha256:00", "state": "recorded"},
        "deep_park": "enabled", "deep_park_probe": "unknown"})
    };
    let (_r, _stop) = role(
        &document,
        json!({"ok": true, "connected": true, "live_profile_update": true,
        "accepted": {"local-vllm": accepted("vllm", "/v/bin/vllm", "0.29.0"),
                     "local-sglang": accepted("sglang", "/s/bin/python3", "0.5.20")},
        "users": {"local-vllm": ["m"]}}),
    )
    .await;
    let listed = execute(&Command::EngineList, Some(&document), dir.path())
        .await
        .unwrap();
    let rows = listed["engines"].as_array().unwrap();
    let row = |name: &str| rows.iter().find(|r| r["profile"] == name).cloned();
    let v = row("local-vllm").unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(v["source"], "environment");
    assert_eq!(v["published"], "published");
    assert_eq!(v["engine"], "vllm");
    assert_eq!(v["version"], "0.29.0");
    assert_eq!(v["custom"], false);
    assert_eq!(v["executable"], "/v/bin/vllm");
    assert_eq!(v["deep_park"], "enabled");
    assert_eq!(v["deployments"], json!(["m"]));
    let s = row("local-sglang").unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(s["source"], "environment");
    assert_eq!(s["engine"], "sglang");
    assert_eq!(s["published"], "published");
}

// T01: `list engines` is a server command.
#[test]
fn list_engines_goes_to_the_server() {
    assert!(capyctl_cli::remote_roles::supports(&Command::List {
        resource: capyctl_cli::grammar::ListResource::Engines
    }));
}

// T37 (ADR 0018 §4; review decision I4): a remove the role took but never
// answered (it closed the connection, or the bound passed) is reported as an
// unknown outcome that `capyctl engine list` settles, never as "nothing was
// removed"; engines.yaml is not touched.
#[tokio::test]
async fn remove_without_an_answer_reports_an_unknown_outcome() {
    use std::io::BufRead;
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let _ = execute(&add(&env), Some(&document), dir.path()).await;
    let before = std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap();
    let socket = resolve_target(Some(&document), Path::new("/nonexistent"), &|k| {
        (k == "HOME").then(|| "/home/u".into())
    })
    .unwrap()
    .socket;
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let role = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut line)
            .unwrap();
        drop(stream);
    });
    let error = execute(
        &Command::EngineRemove {
            name: "vllm".into(),
            drain: true,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .unwrap_err();
    role.join().unwrap();
    assert_eq!(error.code, "agent_unreachable");
    assert!(
        error.message.contains("outcome is unknown")
            && error.message.contains("capyctl engine list")
            && !error.message.contains("nothing was removed"),
        "{}",
        error.message
    );
    assert_eq!(
        std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap(),
        before
    );
}

/// A role that answers `remove` and `add` each its own way.
struct ByOp {
    seen: Mutex<Vec<ControlRequest>>,
    remove: Value,
    add: Value,
}
#[async_trait::async_trait]
impl ControlHandler for ByOp {
    async fn handle(&self, request: ControlRequest) -> Value {
        self.seen.lock().unwrap().push(request.clone());
        match request {
            ControlRequest::Remove { .. } => self.remove.clone(),
            ControlRequest::Add => self.add.clone(),
            ControlRequest::List => json!({"ok": false, "code": "internal"}),
        }
    }
}

async fn role_by_op(
    document: &Path,
    remove: Value,
    add: Value,
) -> (Arc<ByOp>, tokio::sync::watch::Sender<bool>) {
    let target = resolve_target(Some(document), Path::new("/nonexistent"), &|k| {
        (k == "HOME").then(|| "/home/u".into())
    })
    .unwrap();
    let server = ControlServer::bind(&target.socket).unwrap();
    let handler = Arc::new(ByOp {
        seen: Mutex::new(vec![]),
        remove,
        add,
    });
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    tokio::spawn(server.serve(handler.clone(), unsafe { libc::geteuid() }, shutdown));
    (handler, stop)
}

fn remove_vllm() -> Command {
    Command::EngineRemove {
        name: "vllm".into(),
        drain: false,
        yes: true,
    }
}

// T16 (ADR 0018 §4; review decision C1): the CLI is the only writer of
// engines.yaml. It asks the role to retire the profile, and only after the
// confirmation writes the file (keeping its mode) and asks for the reload.
#[tokio::test]
async fn remove_retires_then_writes_and_reloads() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let _ = execute(&add(&env), Some(&document), dir.path()).await;
    let (role, stop) = role_by_op(
        &document,
        json!({"ok": true, "retired": true}),
        json!({"ok": true, "published": "published"}),
    )
    .await;
    let out = execute(&remove_vllm(), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["removed"], "vllm", "{out}");
    assert_eq!(out["published"], "published", "{out}");
    assert_eq!(out["revision"], 2, "{out}");
    let engines = engines_of(&document);
    assert!(!engines.profiles.contains_key("vllm"));
    assert_eq!(
        std::fs::metadata(capyctl_config::test_support::host_engines_path(&document))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        *role.seen.lock().unwrap(),
        vec![
            ControlRequest::Remove {
                profile: "vllm".into(),
                drain: false
            },
            ControlRequest::Add
        ]
    );
    stop.send(true).unwrap();
}

// T16 T32 (review decisions C1, I1): a remove whose confirmation came but
// whose publication did not (the file is already written) is finished by
// running it again: the role still publishes the profile, the retry resumes
// the retirement, and the reload publishes the removal. A name neither
// registered nor published is refused.
#[tokio::test]
async fn a_rerun_remove_finishes_a_removal_the_file_already_shows() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let (role, stop) = role_by_op(
        &document,
        json!({"ok": true, "retired": true}),
        json!({"ok": true, "published": "published"}),
    )
    .await;
    let out = execute(&remove_vllm(), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["removed"], "vllm", "{out}");
    assert_eq!(out["published"], "published", "{out}");
    assert_eq!(role.seen.lock().unwrap().len(), 2);
    stop.send(true).unwrap();
    until_role_stopped(&document).await;
    let (_role, stop) = role_by_op(
        &document,
        json!({"ok": true, "retired": false}),
        json!({"ok": true, "published": "unchanged"}),
    )
    .await;
    let error = execute(&remove_vllm(), Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_config", "{}", error.message);
    stop.send(true).unwrap();
}

fn capyctl(home: &Path, args: &[&str]) -> String {
    let out = support::capyctl()
        .env("HOME", home)
        .env("PATH", "/nonexistent")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("PIPX_HOME")
        .env_remove("CAPYCTL_CONFIG")
        .env("CAPYCTL_STATE_DIR", home.join("s"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

// T37, owner decision 2026-09-25: `engine detect` and `engine list` print an
// aligned table by default; `--format json` prints the JSON result unchanged
// (the same bytes as `--output json`).
#[test]
fn engine_views_print_tables_and_json_on_request() {
    let dir = private_dir();
    let env = vllm_env(&dir.path().join("envs/v"), "0.29.0", "0.29.0", &[]);
    let envs = dir.path().join("envs");
    let detect = ["engine", "detect", "--path", envs.to_str().unwrap()];
    let table = capyctl(dir.path(), &detect);
    let json = capyctl(dir.path(), &[&detect[..], &["--format", "json"]].concat());
    assert_eq!(
        json,
        capyctl(dir.path(), &[&detect[..], &["--output", "json"]].concat())
    );
    let value: Value = serde_json::from_str(&json).unwrap();
    let rows = value["candidates"].as_array().unwrap().len();
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), rows + 1, "{table}");
    assert!(
        lines[0].starts_with("ENGINE   VERSION   CUSTOM   ENVIRONMENT"),
        "{table}"
    );
    let env = env.to_string_lossy();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("vllm     0.29.0    ") && l.contains(env.as_ref())),
        "{table}"
    );

    let document = host_doc(dir.path());
    let list = ["engine", "list", "--config", document.to_str().unwrap()];
    let table = capyctl(dir.path(), &list);
    assert!(
        table.starts_with(
            "PROFILE   SOURCE   ENGINE   VERSION   CUSTOM   DEEP PARK   LMCACHE   IDLE SIGNAL   ENGINE KEY   PUBLISHED   DEPLOYMENTS\n"
        ),
        "{table}"
    );
    let json = capyctl(dir.path(), &[&list[..], &["--format", "json"]].concat());
    let value: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["agent"], "unreachable", "{json}");
    assert_eq!(
        table.lines().count(),
        value["engines"].as_array().unwrap().len() + 1,
        "{table}"
    );
}

/// A TensorFold venv: `tensorfold --version` prints `tensorfold <version>`,
/// the interpreter answers the probe, and `bin` holds the build tools.
fn tensorfold_env(root: &Path, version: &str, tools: &[&str]) -> PathBuf {
    let site = root.join("lib/python3.12/site-packages");
    std::fs::create_dir_all(site.join("tensorfold")).unwrap();
    std::fs::create_dir_all(site.join(format!("tensorfold-{version}.dist-info"))).unwrap();
    std::fs::write(
        site.join(format!("tensorfold-{version}.dist-info/METADATA")),
        format!("Name: tensorfold\nVersion: {version}\n"),
    )
    .unwrap();
    std::fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    script(
        &root.join("bin/tensorfold"),
        &format!("echo tensorfold {version}"),
    );
    let report = json!({"schema": "capyctl/engine-capabilities/v1", "engine": "tensorfold",
        "capabilities": {"core": [], "deep_park": ["unsupported"], "metrics": []}});
    script(&root.join("bin/python3"), &format!("echo '{report}'"));
    for tool in tools {
        script(&root.join("bin").join(tool), "exit 0");
    }
    root.to_path_buf()
}

// T41 T07 T21: TensorFold registers as `tensorfold`, deep park disabled.
#[tokio::test]
async fn add_registers_tensorfold_with_deep_park_disabled() {
    let dir = private_dir();
    let env = tensorfold_env(&dir.path().join("tf"), "0.6.0", &["ninja", "nvcc", "c++"]);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let out = execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    assert_eq!(out["profile"], "tensorfold");
    assert_eq!(out["engine"], "tensorfold");
    assert_eq!(out["custom"], false);
    let profile = &engines_of(&document).profiles["tensorfold"];
    assert_eq!(
        profile["executable"],
        env.join("bin/tensorfold").to_string_lossy().as_ref()
    );
    assert_eq!(profile["build_fingerprint"], "0.6.0");
    assert_eq!(profile["security"]["deep_park"], "disabled");
    let asked = Command::EngineAdd {
        path: Some(env.clone()),
        name: Some("tf-deep".into()),
        deep_park: Some(DeepParkChoice::Enabled),
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    let error = execute(&asked, Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "capability_missing");
    assert!(!engines_of(&document).profiles.contains_key("tf-deep"));
    // ADR 0023 §4: TensorFold runs no checkpoint code, so allowing it is refused.
    let remote = add_allowing_remote_code(&env, Some("tf-remote"));
    let error = execute(&remote, Some(&document), dir.path())
        .await
        .unwrap_err();
    assert_eq!(error.code, "capability_missing");
    assert!(
        error.message.contains("--allow-remote-code"),
        "{}",
        error.message
    );
    assert!(!engines_of(&document).profiles.contains_key("tf-remote"));
}

// T41 T07: 0.6.1 to 0.6.3, 0.6.5 and 0.6.6 are verified beside 0.6.0; 0.6.4,
// not run live, and an unknown 0.6.7 are custom.
#[tokio::test]
async fn tensorfold_066_is_verified_and_064_and_067_are_custom() {
    for (version, custom) in [
        ("0.6.1", false),
        ("0.6.2", false),
        ("0.6.3", false),
        ("0.6.4", true),
        ("0.6.5", false),
        ("0.6.6", false),
        ("0.6.7", true),
    ] {
        let dir = private_dir();
        let env = tensorfold_env(&dir.path().join("tf"), version, &["ninja", "nvcc", "c++"]);
        let document = host_doc(dir.path());
        let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
        let out = execute(&add(&env), Some(&document), dir.path())
            .await
            .unwrap();
        assert_eq!(out["version"], version, "{out}");
        assert_eq!(out["custom"], custom, "{out}");
    }
}

// T41 T03: a missing toolchain is refused before anything runs or is written.
// The search names no system directory and no CUDA toolkit, so the result does
// not depend on what this machine has installed.
#[tokio::test]
async fn add_refuses_tensorfold_without_its_toolchain() {
    let dir = private_dir();
    let env = tensorfold_env(&dir.path().join("tf"), "0.6.0", &["ninja", "c++"]);
    let document = host_doc(dir.path());
    let search = capyctl_config::toolchain::ToolchainSearch {
        system: String::new(),
        default_cuda_home: dir.path().join("no-cuda"),
        ..Default::default()
    };
    let process_env = |key: &str| {
        (key != "CUDA_HOME")
            .then(|| std::env::var(key).ok())
            .flatten()
            .filter(|v| !v.is_empty())
    };
    let error = execute_with(
        &add(&env),
        Some(&document),
        dir.path(),
        &process_env,
        &search,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "toolchain_missing", "{error:?}");
    assert!(error.message.contains("nvcc"), "{}", error.message);
    assert!(error
        .message
        .contains(&env.join("bin").display().to_string()));
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

/// A llama.cpp build directory: `llama-server --version` runs `body`, and
/// the shared libraries a default build leaves beside it.
fn llamacpp_build(dir: &Path, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    script(&dir.join("llama-server"), body);
    std::fs::write(dir.join("libllama.so.0.6.0"), "elf").unwrap();
    std::fs::write(dir.join("libggml-base.so.0.26.0"), "elf").unwrap();
    dir.join("llama-server")
}

/// What `llama-server --version` writes, to standard error, at the v0.6.0 tag.
const LLAMACPP_VERSION: &str = "echo 'version: 0.6.0 (build 1, commit d812350)' >&2; \
     echo 'built with GNU 15.2.0 for Linux x86_64' >&2";

/// `engine add` with a system root of the test's own (ADR 0029 §2: where
/// `/etc/llama.cpp/config.ini` is looked for), so the machine running the
/// tests decides nothing.
async fn add_llamacpp(
    command: &Command,
    document: &Path,
    root: &Path,
) -> Result<Value, capyctl_cli::output::StructuredError> {
    let search = capyctl_config::toolchain::ToolchainSearch {
        system_root: root.to_path_buf(),
        ..Default::default()
    };
    let process_env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    execute_with(
        command,
        Some(document),
        document.parent().unwrap(),
        &process_env,
        &search,
    )
    .await
}

// T42 T07 T21 (ADR 0029 §2): `engine add` reads the version from standard
// error, drops the build number, writes `<version>+<commit>` with deep park
// disabled, and records no CUDA toolkit; nothing is probed.
#[tokio::test]
async fn add_registers_llamacpp_from_its_standard_error() {
    let dir = private_dir();
    let binary = llamacpp_build(&dir.path().join("llama.cpp/build/bin"), LLAMACPP_VERSION);
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let root = dir.path().join("root");
    let out = add_llamacpp(&add(binary.parent().unwrap()), &document, &root)
        .await
        .unwrap();
    assert_eq!(out["profile"], "llamacpp");
    assert_eq!(out["engine"], "llamacpp");
    assert_eq!(out["version"], "0.6.0");
    assert_eq!(out["build_fingerprint"], "0.6.0+d812350");
    // ADR 0029 §3: custom until the live rows pin 0.6.0.
    assert_eq!(out["custom"], true);
    assert_eq!(out["deep_park"], "disabled");
    assert_eq!(out["deep_park_probe"], "capability_missing");
    assert!(out["fingerprint"]["digest"]
        .as_str()
        .is_some_and(|d| d.starts_with("sha256:")));
    assert_eq!(out["cuda_home"], Value::Null);
    let profile = &engines_of(&document).profiles["llamacpp"];
    assert_eq!(
        profile["executable"],
        binary.to_string_lossy().as_ref(),
        "{profile}"
    );
    assert_eq!(profile["build_fingerprint"], "0.6.0+d812350");
    assert_eq!(profile["security"]["deep_park"], "disabled");
    assert!(profile.get("cuda_home").is_none(), "{profile}");
}

// T42 T07: engine add persists 1.x release/dev fingerprints without qualification.
#[tokio::test]
async fn add_registers_major_llamacpp_releases_without_qualification() {
    for (version, commit) in [("1.0.0", "b1b770d9"), ("1.1.0", "17152752")] {
        for suffix in ["", "-dev"] {
            let version = format!("{version}{suffix}");
            let fingerprint = format!("{version}+{commit}");
            let dir = private_dir();
            let body = format!("echo 'version: {version} (build 1, commit {commit})' >&2");
            let binary = llamacpp_build(&dir.path().join("llama.cpp/build/bin"), &body);
            let document = host_doc(dir.path());
            let (_role, _stop) =
                role(&document, json!({"ok": true, "published": "published"})).await;
            let out = add_llamacpp(&add(&binary), &document, &dir.path().join("root"))
                .await
                .unwrap();
            assert_eq!(out["version"], version);
            assert_eq!(out["build_fingerprint"], fingerprint);
            assert_eq!(out["custom"], true);
            assert_eq!(
                engines_of(&document).profiles["llamacpp"]["build_fingerprint"],
                fingerprint
            );
        }
    }
}

// T42 T21 T37 (ADR 0029 §2): `--deep-park enabled` is refused
// `capability_missing`, a version printed to standard output alone is
// unparsable (`engine_unsupported`), and a reserved host-fixed argument is
// refused (ADR 0029 §6); nothing is written for any of them.
#[tokio::test]
async fn add_refuses_llamacpp_deep_park_an_unparsable_version_and_arguments() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let root = dir.path().join("root");
    let marker = dir.path().join("ran");
    let binary = llamacpp_build(
        &dir.path().join("bin"),
        &format!("touch {}; {LLAMACPP_VERSION}", marker.display()),
    );
    let deep = Command::EngineAdd {
        path: Some(binary.clone()),
        name: None,
        deep_park: Some(DeepParkChoice::Enabled),
        drift: DriftChoice::Warn,
        args: vec![],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    let error = add_llamacpp(&deep, &document, &root).await.unwrap_err();
    assert_eq!(error.code, "capability_missing", "{error:?}");
    assert!(!marker.exists(), "refused before anything runs");
    // ADR 0029 §5: llama.cpp runs no checkpoint code, so allowing it is refused.
    let remote = add_allowing_remote_code(&binary, None);
    let error = add_llamacpp(&remote, &document, &root).await.unwrap_err();
    assert_eq!(error.code, "capability_missing", "{error:?}");
    assert!(!marker.exists(), "refused before anything runs");
    let with_args = Command::EngineAdd {
        path: Some(binary.clone()),
        name: None,
        deep_park: None,
        drift: DriftChoice::Warn,
        args: vec!["--port".into(), "9000".into()],
        approved_options: vec![],
        approved_paths: vec![],
        env: vec![],
        approved_env: vec![],
        allow_remote_code: false,
    };
    let error = add_llamacpp(&with_args, &document, &root)
        .await
        .unwrap_err();
    assert_eq!(error.code, "invalid_config", "{error:?}");
    assert!(error.message.contains("--port"), "{}", error.message);
    script(&binary, "echo 'version: 0.6.0 (build 1, commit d812350)'");
    let error = add_llamacpp(&add(&binary), &document, &root)
        .await
        .unwrap_err();
    assert_eq!(error.code, "engine_unsupported", "{error:?}");
    assert!(
        error.message.contains("standard error"),
        "{}",
        error.message
    );
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

// T42 T37 (ADR 0029 §2): a machine with `/etc/llama.cpp/config.ini` refuses
// `engine add` with `engine_unsupported` naming the file, before the binary
// runs; nothing is written.
#[tokio::test]
async fn add_refuses_llamacpp_beside_a_system_config_file() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let root = dir.path().join("root");
    let config = capyctl_config::llamacpp::system_config_file(&root);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[*]\nctx-size = 4096\n").unwrap();
    let marker = dir.path().join("ran");
    let binary = llamacpp_build(
        &dir.path().join("bin"),
        &format!("touch {}; {LLAMACPP_VERSION}", marker.display()),
    );
    let error = add_llamacpp(&add(&binary), &document, &root)
        .await
        .unwrap_err();
    assert_eq!(error.code, "engine_unsupported", "{error:?}");
    assert!(
        error.message.contains(&config.display().to_string()),
        "{}",
        error.message
    );
    assert!(!marker.exists(), "the binary never ran");
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

#[test]
fn a_missing_config_file_is_named_with_what_to_do() {
    let dir = private_dir();
    let missing = dir.path().join("nope.yaml");
    let error = resolve_target(Some(&missing), Path::new("/nonexistent"), &|k| {
        (k == "HOME").then(|| "/home/u".into())
    })
    .unwrap_err();
    assert_eq!(error.code, "invalid_config");
    assert_eq!(
        error.message,
        format!(
            "config file {} does not exist; create it or leave out --config",
            missing.display()
        )
    );
}

/// Excerpts of the real LMCache 0.5.6, vLLM 0.32.0 and SGLang 0.5.22 files
/// the launch-time check reads (ADR 0033 §1).
const LMCACHE_FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../capyctl-agent/tests/fixtures/lmcache"
);

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// LMCache 0.5.6 installed into a vLLM environment from [`vllm_env`]: its
/// package, its dist-info and its console script (which must never run),
/// and vLLM 0.32.0's KV transfer configuration.
fn install_lmcache(env: &Path) {
    let site = env.join("lib/python3.12/site-packages");
    copy_tree(&Path::new(LMCACHE_FIXTURES).join("lmcache-0.5.6"), &site);
    copy_tree(&Path::new(LMCACHE_FIXTURES).join("vllm-0.32.0"), &site);
    let dist = site.join("lmcache-0.5.6.dist-info");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("METADATA"), "Name: lmcache\nVersion: 0.5.6\n").unwrap();
    std::fs::write(
        dist.join("entry_points.txt"),
        "[console_scripts]\nlmcache = lmcache.cli.main:main\n",
    )
    .unwrap();
    script(&env.join("bin/lmcache"), "exit 97");
}

fn add_named(path: &Path, profile: &str) -> Command {
    let mut command = add(path);
    if let Command::EngineAdd { name, .. } = &mut command {
        *name = Some(profile.into());
    }
    command
}

// T45 (ADR 0033 §1): `engine add` records the environment's LMCache version
// and the digest of its files on the profile, read from the files; a profile
// without LMCache records nothing.
#[tokio::test]
async fn add_records_lmcache_version_and_digest() {
    let dir = private_dir();
    let with = vllm_env(&dir.path().join("w"), "0.32.0", "0.32.0", &[]);
    install_lmcache(&with);
    let without = vllm_env(&dir.path().join("o"), "0.32.0", "0.32.0", &[]);
    let document = host_doc(dir.path());
    let out = execute(&add_named(&with, "with"), Some(&document), dir.path())
        .await
        .unwrap();
    execute(&add_named(&without, "without"), Some(&document), dir.path())
        .await
        .unwrap();
    let engines = engines_of(&document);
    let recorded = &engines.profiles["with"]["lmcache"];
    assert_eq!(recorded["version"], "0.5.6", "{recorded}");
    let digest = recorded["digest"].as_str().unwrap();
    assert!(
        digest.starts_with("sha256:") && digest.len() == 71,
        "{digest}"
    );
    assert_eq!(out["lmcache"], *recorded);
    let measured = capyctl_agent::lmcache_install::measure_lmcache(
        &capyctl_agent::installation::InstallationMeasurer::new(),
        &with.join("bin/vllm"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(measured.digest, digest);
    assert!(engines.profiles["without"].get("lmcache").is_none());
}

// T45 (ADR 0033 §9): `engine list` shows the registered LMCache version, or
// `off (<reason>)`, in the `LMCACHE` column and the `lmcache` JSON field:
// on for vLLM 0.32.0 with LMCache 0.5.6, `engine_version_unsupported` for
// vLLM 0.29.0, `not_installed` without the package, `not_registered` for a
// package installed after `engine add`, `check_failed` naming a missing
// file, and `engine_unsupported` for TensorFold. Nothing in the
// environments runs.
#[test]
fn list_shows_lmcache_on_or_off_with_the_reason() {
    let dir = private_dir();
    let document = host_doc(dir.path());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let register = |env: &Path, name: &str| {
        runtime
            .block_on(execute(&add_named(env, name), Some(&document), dir.path()))
            .unwrap();
    };
    let on = vllm_env(&dir.path().join("on"), "0.32.0", "0.32.0", &[]);
    install_lmcache(&on);
    register(&on, "on");
    let old = vllm_env(&dir.path().join("old"), "0.29.0", "0.29.0", &[]);
    install_lmcache(&old);
    register(&old, "old");
    let bare = vllm_env(&dir.path().join("bare"), "0.32.0", "0.32.0", &[]);
    register(&bare, "bare");
    let late = vllm_env(&dir.path().join("late"), "0.32.0", "0.32.0", &[]);
    register(&late, "late");
    install_lmcache(&late);
    let broken = vllm_env(&dir.path().join("broken"), "0.32.0", "0.32.0", &[]);
    install_lmcache(&broken);
    register(&broken, "broken");
    std::fs::remove_file(
        broken
            .join("lib/python3.12/site-packages/lmcache/integration/vllm/lmcache_mp_connector.py"),
    )
    .unwrap();
    let tf = tensorfold_env(&dir.path().join("tf"), "0.6.6", &["ninja", "nvcc", "c++"]);
    register(&tf, "tf");
    // Every program of every environment now records that it ran.
    let marker = dir.path().join("ran");
    for env in [&on, &old, &bare, &late, &broken] {
        for program in ["vllm", "python3", "lmcache"] {
            script(
                &env.join("bin").join(program),
                &format!("touch {}; exit 97", marker.display()),
            );
        }
    }

    let list = ["engine", "list", "--config", document.to_str().unwrap()];
    let json = capyctl(dir.path(), &[&list[..], &["--format", "json"]].concat());
    let value: Value = serde_json::from_str(&json).unwrap();
    let row = |name: &str| {
        value["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["profile"] == name)
            .unwrap_or_else(|| panic!("{json}"))["lmcache"]
            .clone()
    };
    assert_eq!(
        row("on"),
        json!({"state": "on", "version": "0.5.6", "drift": false})
    );
    for (name, reason) in [
        ("old", "engine_version_unsupported"),
        ("bare", "not_installed"),
        ("late", "not_registered"),
        ("broken", "check_failed"),
        ("tf", "engine_unsupported"),
    ] {
        let view = row(name);
        assert_eq!(view["state"], "off", "{name}: {view}");
        assert_eq!(view["reason"], reason, "{name}: {view}");
    }
    assert_eq!(row("old")["detail"], "LMCache needs vLLM 0.32.0 or newer");
    assert!(
        row("broken")["detail"]
            .as_str()
            .unwrap()
            .contains("lmcache/integration/vllm/lmcache_mp_connector.py is missing"),
        "{json}"
    );

    let table = capyctl(dir.path(), &list);
    let header = table.lines().next().unwrap();
    let column = header.find("LMCACHE").unwrap_or_else(|| panic!("{table}"));
    let cell = |name: &str| {
        let line = table
            .lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{table}"));
        line[column..]
            .split("   ")
            .next()
            .unwrap()
            .trim()
            .to_owned()
    };
    assert_eq!(cell("on"), "0.5.6", "{table}");
    assert_eq!(cell("old"), "off (engine_version_unsupported)", "{table}");
    assert_eq!(cell("bare"), "off (not_installed)", "{table}");
    assert_eq!(cell("late"), "off (not_registered)", "{table}");
    assert_eq!(cell("broken"), "off (check_failed)", "{table}");
    assert_eq!(cell("tf"), "off (engine_unsupported)", "{table}");
    assert!(
        !marker.exists(),
        "engine list ran a program of an environment"
    );
}

// ---- ADR 0039 §2: TensorFold's native release ----

/// The cubin a fake release ships.
const CUBIN: &str = "share/tensorfold/cuda/sm121/kernels.cubin";

/// What `tensorfold-native capabilities --json` writes (`server/cli.zig`).
fn native_caps(version: &str) -> Value {
    let mut flags = serde_json::Map::new();
    for (flag, _) in capyctl_config::tensorfold_native::REQUIRED_FLAGS {
        flags.insert((*flag).into(), json!({}));
    }
    flags.insert("--backend".into(), json!({"values": ["auto", "cuda"]}));
    json!({"schema": 1, "engine": "zig", "version": version, "chip": "nvidia-sm121",
        "backends": ["cuda"], "families": {"nemotron_h": ["mlx-q4g64"]},
        "serve": {"flags": flags}, "env": ["TENSORFOLD_CUDA_MEMORY_LIMIT_GB"]})
}

/// `bin/tensorfold-native` printing `printed` for `--version` and `caps` for
/// `capabilities --json`, touching `marker` whenever it runs.
fn native_binary(root: &Path, printed: &str, caps: &Value, marker: &Path) {
    script(
        &root.join("bin/tensorfold-native"),
        &format!(
            "touch {}; case \"$1\" in --version) echo '{printed}';; \
             capabilities) printf '%s\\n' '{caps}';; *) exit 2;; esac",
            marker.display()
        ),
    );
}

/// `SHA256SUMS` over the files a fake release lists.
fn native_sums(root: &Path) {
    use sha2::Digest as _;
    let text: String = ["bin/tensorfold-native", "VERSION", CUBIN, "NOTICE"]
        .iter()
        .map(|file| {
            let digest = sha2::Sha256::digest(std::fs::read(root.join(file)).unwrap());
            format!("{digest:x}  {file}\n")
        })
        .collect();
    std::fs::write(root.join("SHA256SUMS"), text).unwrap();
}

/// A native release root (`<root>/bin/tensorfold-native`, `VERSION`, a
/// cubin, a notice and `SHA256SUMS`), its binary touching `<root>.ran`.
fn native_release(root: &Path, version: &str) -> PathBuf {
    let marker = root.with_extension("ran");
    native_binary(
        root,
        &format!("tensorfold-native {version}"),
        &native_caps(version),
        &marker,
    );
    std::fs::write(root.join("VERSION"), format!("{version}\n")).unwrap();
    std::fs::create_dir_all(root.join(CUBIN).parent().unwrap()).unwrap();
    std::fs::write(root.join(CUBIN), b"cubin v1").unwrap();
    std::fs::write(root.join("NOTICE"), "TensorFold\n").unwrap();
    native_sums(root);
    root.to_path_buf()
}

/// `engine add` on a machine with no build toolchain: no system directory
/// is searched and no default CUDA toolkit exists, while `CUDA_HOME` names a
/// toolkit (`bin/nvcc`) that the native line must not record.
async fn add_native(
    command: &Command,
    document: &Path,
) -> Result<Value, capyctl_cli::output::StructuredError> {
    let dir = document.parent().unwrap();
    let cuda = dir.join("cuda");
    script(&cuda.join("bin/nvcc"), "exit 0");
    let search = capyctl_config::toolchain::ToolchainSearch {
        system: String::new(),
        default_cuda_home: dir.join("no-cuda"),
        system_root: dir.to_path_buf(),
    };
    let cuda_home = cuda.to_string_lossy().into_owned();
    let env = move |key: &str| match key {
        "CUDA_HOME" => Some(cuda_home.clone()),
        _ => std::env::var(key).ok().filter(|v| !v.is_empty()),
    };
    execute_with(command, Some(document), dir, &env, &search).await
}

fn named(command: Command, profile: &str) -> Command {
    let mut command = command;
    if let Command::EngineAdd { name, .. } = &mut command {
        *name = Some(profile.into());
    }
    command
}

// T41 T17 T07 (ADR 0039 §2): a native release registers from its root as
// `tensorfold`, on a machine with no toolchain, reading its version from
// standard output: `line: native`, its families and checked SHA256SUMS
// recorded, no CUDA toolkit, deep parking disabled, not certified (a note).
#[tokio::test]
async fn add_registers_a_native_release_without_a_toolchain() {
    let dir = private_dir();
    let root = native_release(&dir.path().join("tensorfold-1.0.0"), "1.0.0");
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let out = add_native(&add(&root), &document).await.unwrap();
    assert_eq!(out["profile"], "tensorfold", "{out}");
    assert_eq!(out["engine"], "tensorfold");
    assert_eq!(out["line"], "native");
    assert_eq!(out["version"], "1.0.0");
    assert_eq!(out["build_fingerprint"], "1.0.0");
    assert_eq!(
        out["custom"],
        !capyctl_config::tensorfold_native::is_certified("1.0.0")
    );
    assert_eq!(
        out["note"].as_str().map(str::to_owned),
        capyctl_config::tensorfold_native::version_note("1.0.0")
    );
    assert_eq!(out["checksums_verified"], true);
    assert_eq!(out["families"]["nemotron_h"][0], "mlx-q4g64");
    assert_eq!(out["cuda_home"], Value::Null);
    assert_eq!(out["deep_park"], "disabled");
    assert_eq!(out["deep_park_probe"], "unknown");
    assert!(out["fingerprint"]["digest"]
        .as_str()
        .is_some_and(|d| d.starts_with("sha256:")));
    assert_eq!(out["published"], "published");
    let profile = &engines_of(&document).profiles["tensorfold"];
    assert_eq!(profile["line"], "native");
    assert_eq!(
        profile["executable"],
        root.join("bin/tensorfold-native")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(profile["native"]["checksums_verified"], true);
    assert_eq!(profile["native"]["families"]["nemotron_h"][0], "mlx-q4g64");
    assert!(profile.get("cuda_home").is_none(), "{profile}");
    assert_eq!(profile["security"]["deep_park"], "disabled");
}

// T41 T07 (ADR 0039 §2, owner decision 2026-10-27, question 6): the native
// profile is `tensorfold` only when that name is free; beside the 0.6
// profile `add` asks for --name, naming the checked version, and writes
// nothing; with --name both profiles coexist and both publish.
#[tokio::test]
async fn a_native_release_is_named_tensorfold_only_when_free() {
    let dir = private_dir();
    let env = tensorfold_env(&dir.path().join("tf"), "0.6.6", &["ninja", "nvcc", "c++"]);
    let root = native_release(&dir.path().join("tensorfold-1.1.5"), "1.1.5");
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    execute(&add(&env), Some(&document), dir.path())
        .await
        .unwrap();
    let before = std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap();
    let error = add_native(&add(&root), &document).await.unwrap_err();
    assert_eq!(error.code, "profile_exists", "{error:?}");
    assert!(
        error.message.contains("--name tensorfold-1-1-5"),
        "{}",
        error.message
    );
    assert_eq!(
        std::fs::read(capyctl_config::test_support::host_engines_path(&document)).unwrap(),
        before,
        "nothing was written"
    );
    let out = add_native(&named(add(&root), "tensorfold-1-1-5"), &document)
        .await
        .unwrap();
    assert_eq!(out["published"], "published");
    let engines = engines_of(&document);
    assert!(engines.profiles["tensorfold"].get("line").is_none());
    assert_eq!(engines.profiles["tensorfold"]["build_fingerprint"], "0.6.6");
    assert_eq!(engines.profiles["tensorfold-1-1-5"]["line"], "native");
    // Both publish: the host merges both and each passes the rules.
    let mut host = capyctl_config::parse_strict(
        capyctl_config::ConfigKind::Host,
        &std::fs::read_to_string(&document).unwrap(),
    )
    .unwrap();
    capyctl_config::registration::merge_into_host(&mut host, &engines).unwrap();
    for name in ["tensorfold", "tensorfold-1-1-5"] {
        capyctl_config::registration::check_profile(name, &host["runtime_profiles"][name]).unwrap();
    }
}

// T41 T17 (ADR 0039 §2, §16): `add` refuses what it cannot drive, and
// writes nothing: a VERSION mismatch and an unreadable version line (18), a
// changed or missing file under SHA256SUMS, a capabilities document without
// a rendered flag, the cuda backend or the cap variable, and a stray
// bin/tensorfold outside a Python environment (17).
#[tokio::test]
async fn add_refuses_a_native_release_it_cannot_drive() {
    use capyctl_cli::output::ExitCode;
    /// What breaks the release, what the refusal names, and its exit code.
    type Case = (&'static str, Box<dyn Fn(&Path)>, &'static str, ExitCode);
    let cases: Vec<Case> = vec![
        (
            "version mismatch",
            Box::new(|root| std::fs::write(root.join("VERSION"), "1.0.1\n").unwrap()),
            "VERSION",
            ExitCode::ENGINE_VERSION_FAILED,
        ),
        (
            "unreadable version line",
            Box::new(|root| {
                native_binary(
                    root,
                    "tensorfold 1.0.0",
                    &native_caps("1.0.0"),
                    &root.join("m"),
                )
            }),
            "tensorfold-native <MAJOR.MINOR.PATCH>",
            ExitCode::ENGINE_VERSION_FAILED,
        ),
        (
            "changed cubin",
            Box::new(|root| std::fs::write(root.join(CUBIN), b"cubin v2").unwrap()),
            CUBIN,
            ExitCode::ENGINE_UNSUPPORTED,
        ),
        (
            "missing listed file",
            Box::new(|root| std::fs::remove_file(root.join("NOTICE")).unwrap()),
            "NOTICE",
            ExitCode::ENGINE_UNSUPPORTED,
        ),
        (
            "missing rendered flag",
            Box::new(|root| {
                let mut caps = native_caps("1.0.0");
                caps["serve"]["flags"]
                    .as_object_mut()
                    .unwrap()
                    .remove("--snapshot-dir");
                native_binary(root, "tensorfold-native 1.0.0", &caps, &root.join("m"));
                native_sums(root);
            }),
            "--snapshot-dir",
            ExitCode::ENGINE_UNSUPPORTED,
        ),
        (
            "no cuda backend",
            Box::new(|root| {
                let mut caps = native_caps("1.0.0");
                caps["backends"] = json!(["metal"]);
                native_binary(root, "tensorfold-native 1.0.0", &caps, &root.join("m"));
                native_sums(root);
            }),
            "cuda",
            ExitCode::ENGINE_UNSUPPORTED,
        ),
        (
            "no cap variable",
            Box::new(|root| {
                let mut caps = native_caps("1.0.0");
                caps["env"] = json!([]);
                native_binary(root, "tensorfold-native 1.0.0", &caps, &root.join("m"));
                native_sums(root);
            }),
            "TENSORFOLD_CUDA_MEMORY_LIMIT_GB",
            ExitCode::ENGINE_UNSUPPORTED,
        ),
    ];
    for (case, break_it, named, exit) in cases {
        let dir = private_dir();
        let root = native_release(&dir.path().join("tensorfold-1.0.0"), "1.0.0");
        break_it(&root);
        let document = host_doc(dir.path());
        let error = add_native(&add(&root), &document).await.unwrap_err();
        assert_eq!(error.exit_code(), exit, "{case}: {error:?}");
        assert!(error.message.contains(named), "{case}: {}", error.message);
        assert!(error.message.contains("nothing was written"), "{case}");
        assert!(
            !capyctl_config::test_support::host_engines_path(&document).exists(),
            "{case}: nothing written"
        );
    }
    let dir = private_dir();
    let stray = dir.path().join("stray");
    script(&stray.join("bin/tensorfold"), "echo tensorfold 0.6.6");
    let document = host_doc(dir.path());
    let error = add_native(&add(&stray.join("bin/tensorfold")), &document)
        .await
        .unwrap_err();
    assert_eq!(error.code, "engine_unsupported");
    assert_eq!(error.exit_code(), ExitCode::ENGINE_UNSUPPORTED);
    assert!(
        error.message.contains("tensorfold-native"),
        "{}",
        error.message
    );
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

// T41 (ADR 0039 §2, §5, §12): before anything runs or is written, the
// native line refuses --deep-park enabled and --allow-remote-code
// (`capability_missing`) and an --approve-env name it never carries.
#[tokio::test]
async fn the_native_line_refuses_parking_remote_code_and_refused_env_before_running() {
    let dir = private_dir();
    let root = native_release(&dir.path().join("tensorfold-1.0.0"), "1.0.0");
    let marker = root.with_extension("ran");
    let document = host_doc(dir.path());
    let mut deep = add(&root);
    if let Command::EngineAdd { deep_park, .. } = &mut deep {
        *deep_park = Some(DeepParkChoice::Enabled);
    }
    let error = add_native(&deep, &document).await.unwrap_err();
    assert_eq!(error.code, "capability_missing");
    assert!(error.message.contains("park path"), "{}", error.message);
    let error = add_native(&add_allowing_remote_code(&root, None), &document)
        .await
        .unwrap_err();
    assert_eq!(error.code, "capability_missing");
    let mut approve = add(&root);
    if let Command::EngineAdd { approved_env, .. } = &mut approve {
        *approved_env = vec!["TENSORFOLD_REQUEST_LOG".into()];
    }
    let error = add_native(&approve, &document).await.unwrap_err();
    assert_eq!(error.code, "invalid_config");
    assert!(
        error.message.contains("TENSORFOLD_REQUEST_LOG") && error.message.contains("request body"),
        "{}",
        error.message
    );
    assert!(!marker.exists(), "refused before the binary ran");
    assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
}

// T41 (ADR 0039 §3): a native version outside the certified set registers
// as custom with the note; it is never refused for its version.
#[tokio::test]
async fn uncertified_native_versions_register_as_custom_with_a_note() {
    for version in ["1.0.3", "1.2.0", "1.0.0", "1.1.5"] {
        let dir = private_dir();
        let root = native_release(&dir.path().join("release"), version);
        let document = host_doc(dir.path());
        let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
        let out = add_native(&add(&root), &document).await.unwrap();
        let certified = capyctl_config::tensorfold_native::is_certified(version);
        assert_eq!(out["custom"], !certified, "{version}: {out}");
        if !certified {
            let note = out["note"].as_str().unwrap();
            assert!(note.contains(version), "{note}");
        }
        if matches!(version, "1.0.3" | "1.2.0") {
            assert!(
                out["note"].as_str().unwrap().contains("custom setup"),
                "{out}"
            );
        }
    }
}

// T41 (ADR 0039 §2, §3, §13): a root without SHA256SUMS registers with
// `checksums_verified: false`; `engine list` shows the native line, the
// absent checksum list and the version note, with LMCache off.
#[tokio::test]
async fn a_release_without_sha256sums_registers_and_list_says_so() {
    let dir = private_dir();
    let root = native_release(&dir.path().join("tensorfold-1.0.3"), "1.0.3");
    std::fs::remove_file(root.join("SHA256SUMS")).unwrap();
    let document = host_doc(dir.path());
    let (_role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
    let out = add_native(&add(&root), &document).await.unwrap();
    assert_eq!(out["checksums_verified"], false);
    assert_eq!(
        engines_of(&document).profiles["tensorfold"]["native"]["checksums_verified"],
        false
    );
    let list = execute(&Command::EngineList, Some(&document), dir.path())
        .await
        .unwrap();
    let row = list["engines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["profile"] == "tensorfold")
        .unwrap()
        .clone();
    assert_eq!(row["line"], "native", "{row}");
    assert_eq!(row["version"], "1.0.3");
    assert_eq!(row["custom"], true);
    assert_eq!(row["checksums_verified"], false);
    let notes: Vec<&str> = row["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        notes.iter().any(|n| n.contains("SHA256SUMS) was absent")),
        "{notes:?}"
    );
    assert!(notes.iter().any(|n| n.contains("1.0.3")), "{notes:?}");
    assert_eq!(row["lmcache"]["state"], "off");
    assert_eq!(row["lmcache"]["reason"], "engine_unsupported");
    let table = capyctl_cli::table::render(
        capyctl_cli::table::View::LocalEngines,
        &list,
        &Default::default(),
    );
    assert!(table.contains("tensorfold (native)"), "{table}");
    assert!(
        table.contains("note: tensorfold: the publisher's checksum list"),
        "{table}"
    );
}

// T41 T07 T37 (ADR 0039 §2): `engine detect` lists a native release with
// its line and version note, and runs nothing.
#[tokio::test]
async fn detect_lists_a_native_release_with_its_line() {
    let dir = private_dir();
    let releases = dir.path().join("releases");
    let root = native_release(&releases.join("tensorfold-1.2.0"), "1.2.0");
    let out = execute(
        &Command::EngineDetect {
            paths: vec![releases.clone()],
        },
        None,
        dir.path(),
    )
    .await
    .unwrap();
    let candidate = out["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["env"] == root.to_string_lossy().as_ref())
        .unwrap_or_else(|| panic!("{out}"))
        .clone();
    assert_eq!(candidate["engine"], "tensorfold");
    assert_eq!(candidate["line"], "native");
    assert_eq!(candidate["version"], "1.2.0");
    assert_eq!(candidate["custom"], true);
    assert!(candidate["note"].as_str().unwrap().contains("custom setup"));
    assert!(
        !root.with_extension("ran").exists(),
        "detection runs nothing"
    );
}

/// ADR 0038 §2: a TensorRT-LLM venv: the `tensorrt_llm` dist-info and its
/// import packages, `bin/trtllm-serve` (which leaves `marker` behind if it is
/// ever run) and an interpreter that answers only the metadata-only version
/// query (`-I ... tensorrt_llm <companions>`), anything else leaving
/// `marker` too.
fn trtllm_env(root: &Path, version: &str, marker: &Path) -> PathBuf {
    let site = root.join("lib/python3.12/site-packages");
    for package in ["tensorrt_llm", "triton_kernels"] {
        std::fs::create_dir_all(site.join(package)).unwrap();
        std::fs::write(site.join(package).join("__init__.py"), "").unwrap();
    }
    let dist = site.join(format!("tensorrt_llm-{version}.dist-info"));
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(
        dist.join("METADATA"),
        format!("Name: tensorrt_llm\nVersion: {version}\n"),
    )
    .unwrap();
    std::fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    let ran = format!("touch {}", marker.display());
    script(&root.join("bin/trtllm-serve"), &ran);
    script(
        &root.join("bin/python3"),
        &format!(
            "[ \"$1\" = -I ] && [ \"$5\" = tensorrt_llm ] || {{ {ran}; exit 9; }}\n\
             printf 'tensorrt_llm {version}\\ntorch 2.9.1+cu130\\ntensorrt 10.14.1.48\\n\
             flashinfer-python 0.6.4\\ntransformers 4.57.3\\nmpi4py 4.1.1\\n'"
        ),
    );
    root.to_path_buf()
}

// T49 T07 T37, SPEC R01 / ADR 0038 amendment: all TRT versions, explicitly
// named profiles and --deep-park enabled refuse before any effect.
#[tokio::test]
async fn add_refuses_tensorrt_llm_in_this_release_before_any_writes() {
    for version in ["1.2.1", "1.4.0rc3", "9.9.9"] {
        let dir = private_dir();
        let marker = dir.path().join("ran");
        let env = trtllm_env(&dir.path().join("trt"), version, &marker);
        script(
            &env.join("bin/python3"),
            &format!("touch {}; exit 9", marker.display()),
        );
        let document = host_doc(dir.path());
        let host_before = std::fs::read(&document).unwrap();
        let (role, _stop) = role(&document, json!({"ok": true, "published": "published"})).await;
        let entries_before = std::fs::read_dir(dir.path()).unwrap().count();
        let state_entries_before = std::fs::read_dir(dir.path().join("s")).unwrap().count();
        let executable = env.join("bin/trtllm-serve");
        for path in [&env, &executable] {
            for deep_park in [None, Some(DeepParkChoice::Enabled)] {
                let mut command = add(path);
                if let Command::EngineAdd {
                    name,
                    deep_park: requested,
                    ..
                } = &mut command
                {
                    *name = Some("uncertified-trt".into());
                    *requested = deep_park;
                }
                let error = execute(&command, Some(&document), dir.path())
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.code, "engine_unavailable_in_release:tensorrt_llm",
                    "{version}: {error:?}"
                );
                assert!(error.message.contains("not supported"), "{error:?}");
                assert!(!error.message.contains("returns"), "{error:?}");
                let encoded: Value = serde_json::from_str(&error.to_json()).unwrap();
                assert_eq!(
                    encoded["code"],
                    "engine_unavailable_in_release:tensorrt_llm"
                );
                assert_eq!(
                    error.exit_code(),
                    capyctl_cli::output::ExitCode::UNSUPPORTED
                );
                assert!(!capyctl_config::test_support::host_engines_path(&document).exists());
                assert!(!marker.exists(), "an installation program ran");
                assert_eq!(std::fs::read(&document).unwrap(), host_before);
                assert_eq!(
                    std::fs::read_dir(dir.path()).unwrap().count(),
                    entries_before,
                    "no registration file or lock may be created"
                );
                assert_eq!(
                    std::fs::read_dir(dir.path().join("s")).unwrap().count(),
                    state_entries_before,
                    "no probe directory may be created"
                );
                assert!(role.0.lock().unwrap().is_empty(), "the role was contacted");
            }
        }
    }
}

// T49 T37, SPEC R01 / ADR 0038: historical profiles and companions remain
// readable and listable despite the registration holdout.
#[tokio::test]
async fn list_preserves_historical_tensorrt_llm_companions() {
    let dir = private_dir();
    let marker = dir.path().join("ran");
    let env = trtllm_env(&dir.path().join("trt"), "1.2.1", &marker);
    let document = host_doc(dir.path());
    let profile = json!({
        "engine": "tensorrt-llm",
        "executable": env.join("bin/trtllm-serve"),
        "build_fingerprint": "1.2.1",
        "security": {"deep_park": "disabled", "trust_remote_code": false},
        "companions": {"torch": "2.9.1+cu130", "tensorrt": "10.14.1.48",
            "flashinfer-python": "0.6.4", "transformers": "4.57.3", "mpi4py": "4.1.1"}
    });
    let mut engines = engines_of(&document);
    engines
        .profiles
        .insert("tensorrt-llm".into(), profile.clone());
    std::fs::write(
        capyctl_config::test_support::host_engines_path(&document),
        engines.render(1),
    )
    .unwrap();
    let own = json!({"engine": "tensorrt-llm", "executable": "/t/bin/trtllm-serve",
        "build_fingerprint": "1.4.0rc1",
        "installation": {"version": "1.4.0rc1", "digest": "sha256:00", "state": "recorded"},
        "deep_park": "disabled", "deep_park_probe": "capability_missing",
        "companions": {"torch": "2.10.0+cu134"}});
    let (_role, _stop) = role(
        &document,
        json!({"ok": true, "connected": true, "live_profile_update": true,
        "accepted": {"local-tensorrt-llm": own}, "users": {}}),
    )
    .await;
    let listed = execute(&Command::EngineList, Some(&document), dir.path())
        .await
        .unwrap();
    let rows = listed["engines"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .find(|r| r["profile"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing from {listed}"))
    };
    let registered = row("tensorrt-llm");
    assert_eq!(registered["engine"], "tensorrt-llm");
    assert_eq!(registered["version"], "1.2.1");
    assert_eq!(registered["custom"], true);
    assert_eq!(registered["companions"], profile["companions"]);
    assert_eq!(registered["idle_signal"], "none");
    assert_eq!(registered["engine_key"], "none");
    let environment = row("local-tensorrt-llm");
    assert_eq!(environment["source"], "environment");
    assert_eq!(environment["version"], "1.4.0rc1");
    assert_eq!(environment["custom"], true);
    assert_eq!(environment["companions"]["torch"], "2.10.0+cu134");
    assert_eq!(environment["idle_signal"], "none");
    assert_eq!(environment["engine_key"], "none");
    assert!(
        !marker.exists(),
        "engine list ran a program of an environment"
    );
}

// T49 T02 T07, SPEC R01 / ADR 0038: first-run and --custom refusals create
// neither state nor default config; deep park and a missing manifest cannot
// disguise the recognized held-out installation.
#[tokio::test]
async fn add_tensorrt_llm_on_a_fresh_home_writes_nothing() {
    let dir = private_dir();
    let marker = dir.path().join("ran");
    let installation = trtllm_env(&dir.path().join("trt"), "1.2.1", &marker);
    script(
        &installation.join("bin/python3"),
        &format!("touch {}; exit 9", marker.display()),
    );
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let state = dir.path().join("s");
    let home_text = home.to_string_lossy().into_owned();
    let fresh = move |key: &str| (key == "HOME").then(|| home_text.clone());
    for command in [
        add(&installation),
        Command::EngineAddCustom {
            executable: installation.join("bin/trtllm-serve"),
            name: "custom-trt".into(),
            manifest: dir.path().join("absent-manifest.yaml"),
            deep_park: Some(DeepParkChoice::Enabled),
            drift: DriftChoice::Warn,
            env: vec![],
            approved_env: vec![],
            yes: true,
        },
    ] {
        let error = capyctl_cli::engine::execute_in(&command, None, &state, &fresh)
            .await
            .unwrap_err();
        assert_eq!(error.code, "engine_unavailable_in_release:tensorrt_llm");
        assert!(error.message.contains("not supported"), "{error:?}");
        assert!(!error.message.contains("returns"), "{error:?}");
        assert!(!state.exists(), "the state directory was created");
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        assert!(!marker.exists(), "an installation program ran");
    }
}

// T04, ADR 0018 amendment A4: whichever starts first, the offline CLI or
// the role, copies and writes the same file without resetting revisions; the
// old file is left as it was.
#[tokio::test]
async fn offline_cli_migrates_before_remove_and_role_reads_the_same_state_file() {
    let dir = private_dir();
    let installation = vllm_env(&dir.path().join("v"), "0.29.0", "0.29.0", &[]);
    let document = host_doc(dir.path());
    let added = execute(&add(&installation), Some(&document), dir.path())
        .await
        .unwrap();
    let destination = dir.path().join("s/engines.yaml");
    let legacy = dir.path().join("engines.yaml");
    assert_eq!(added["engines_file"], destination.to_str().unwrap());
    std::fs::rename(&destination, &legacy).unwrap();
    let revision = EnginesFile::load(&legacy).unwrap().revision;
    let legacy_bytes = std::fs::read(&legacy).unwrap();
    let removed = execute(
        &Command::EngineRemove {
            name: "vllm".into(),
            drain: false,
            yes: true,
        },
        Some(&document),
        dir.path(),
    )
    .await
    .unwrap();
    assert_eq!(removed["engines_file"], destination.to_str().unwrap());
    assert_eq!(removed["revision"], revision + 1);
    assert_eq!(std::fs::read(&legacy).unwrap(), legacy_bytes);
    let role_file =
        capyctl_cli::engine::role_engines(&dir.path().join("s"), Some(&document), &|key| {
            (key == "HOME").then(|| dir.path().to_string_lossy().into_owned())
        })
        .unwrap();
    assert_eq!(role_file, destination);
    assert!(EnginesFile::load(&role_file).unwrap().profiles.is_empty());
}
