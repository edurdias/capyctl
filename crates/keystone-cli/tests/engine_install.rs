//! T56 / SPEC §15.3, ADR 0044: CPU-only previews execute no upstream code.

mod support;

use keystone_cli::engine::{execute_in, is_engine_command};
use keystone_cli::grammar::Command;
use keystone_cli::table::HostNames;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct Fixture {
    dir: tempfile::TempDir,
    file: PathBuf,
    python: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engine.yaml");
        let python = dir.path().join("python");
        // This executable is a tripwire, not a simulated interpreter. Preview
        // must never invoke it for a version, metadata hook or installation.
        keystone_config::test_support::write_executable(
            &python,
            format!(
                "#!/bin/sh\nprintf invoked > '{}'\nexit 99\n",
                dir.path().join("executed").display()
            ),
            0o755,
        )
        .unwrap();
        std::fs::write(
            &file,
            format!(
                "schema_version: 1\nkind: engine_install\nengine: vllm\n\
                 platform: {{os: {}, arch: {}}}\npython: {{version: '3.12.12'}}\n\
                 package: {{name: vllm, version: '0.1.0', index: primary}}\n\
                 package_indexes:\n  - {{id: primary, url: 'https://example.invalid/simple'}}\n\
                 install: {{mode: standard}}\n\
                 build:\n  backend: python_wheel\n  limits: {{memory: '12GiB', swap: '0GiB', cpus: 2, timeout: '60m', disk: '30GiB'}}\n",
                std::env::consts::OS,
                std::env::consts::ARCH,
            ),
        )
        .unwrap();
        Self { dir, file, python }
    }

    fn command(&self) -> Command {
        Command::EngineInstall {
            file: self.file.clone(),
            preview: true,
            host: None,
            confirm: None,
            yes: false,
            python_version: None,
            python_executable: None,
        }
    }

    fn env(&self, key: &str) -> Option<String> {
        match key {
            "HOME" => Some(self.dir.path().to_string_lossy().into_owned()),
            "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
            "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => {
                Some(self.python.to_string_lossy().into_owned())
            }
            _ => None,
        }
    }

    fn binary(&self) -> std::process::Command {
        let mut command = support::keystone();
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .env("KEYSTONE_INSTALL_PYTHON_VERSION", "3.12.12")
            .env("KEYSTONE_INSTALL_PYTHON_EXECUTABLE", &self.python)
            .arg("--state-dir")
            .arg(self.dir.path().join("state"))
            .args(["engine", "install", "--file"])
            .arg(&self.file);
        command
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if meta.is_dir() {
                files.insert(relative, vec![]);
                visit(root, &path, files);
            } else if meta.is_symlink() {
                files.insert(
                    relative,
                    std::fs::read_link(path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                );
            } else {
                files.insert(relative, std::fs::read(path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

// T58: --yes cannot authorize execution without a reviewed plan digest.
#[tokio::test]
async fn execution_requires_digest_before_reading_any_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let command = Command::EngineInstall {
        file: dir.path().join("missing.yaml"),
        preview: false,
        host: None,
        confirm: None,
        yes: true,
        python_version: None,
        python_executable: None,
    };
    assert!(is_engine_command(&command));
    let err = execute_in(
        &command,
        Some(&dir.path().join("missing-role.yaml")),
        &dir.path().join("state"),
        &|_| panic!("confirmation refusal must not read environment facts"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "confirmation_required");
    assert!(snapshot(dir.path()).is_empty());
}

// T56: real parser/planner, sentinel executable, full tree before/after evidence.
#[tokio::test]
async fn preview_is_read_only_and_text_discloses_every_plan_field() {
    let fixture = Fixture::new();
    let before = snapshot(fixture.dir.path());
    let command = fixture.command();
    assert!(is_engine_command(&command));
    let value = execute_in(
        &command,
        Some(&fixture.dir.path().join("missing-role.yaml")),
        &fixture.dir.path().join("state"),
        &|key| fixture.env(key),
    )
    .await
    .unwrap();
    assert!(!value["digest"].as_str().unwrap().is_empty());
    let operation = value["operation"].as_str().unwrap();
    assert!(value["destination"].as_str().unwrap().ends_with(operation));
    for invocation in value["invocations"].as_array().unwrap() {
        assert_eq!(invocation["env"]["LANG"], "C.UTF-8");
        assert_eq!(
            invocation["env"]["HOME"],
            format!("{}/home", value["destination"].as_str().unwrap())
        );
    }
    let text = keystone_cli::views::render(
        &command,
        &value,
        &keystone_cli::views::Context {
            names: &HostNames::default(),
            deployment_name: None,
        },
    );
    assert!(text.contains("read-only"));
    for (key, field) in value.as_object().unwrap() {
        assert!(text.contains(key), "missing field {key}");
        assert!(text.contains(&field.to_string()), "hidden value for {key}");
    }
    assert_eq!(snapshot(fixture.dir.path()), before);
}

// T03 T56 (owner rule 2026-09-25): a local preview's --python-version and
// --python-executable win over the variables, each on its own.
#[tokio::test]
async fn local_preview_flags_win_over_the_environment() {
    let fixture = Fixture::new();
    let before = snapshot(fixture.dir.path());
    let preview = |version: Option<&str>, executable: Option<&Path>, stale: &'static str| {
        let command = Command::EngineInstall {
            file: fixture.file.clone(),
            preview: true,
            host: None,
            confirm: None,
            yes: false,
            python_version: version.map(str::to_owned),
            python_executable: executable.map(Path::to_path_buf),
        };
        let fixture = &fixture;
        async move {
            execute_in(
                &command,
                None,
                &fixture.dir.path().join("state"),
                &|key| match key {
                    "KEYSTONE_INSTALL_PYTHON_VERSION" if stale == "version" => Some("3.9.9".into()),
                    "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" if stale == "executable" => {
                        Some("/stale/python".into())
                    }
                    "KEYSTONE_INSTALL_PYTHON_VERSION" | "KEYSTONE_INSTALL_PYTHON_EXECUTABLE"
                        if stale == "unset" =>
                    {
                        None
                    }
                    _ => fixture.env(key),
                },
            )
            .await
        }
    };
    let python = fixture.python.to_string_lossy().into_owned();
    // The variables alone: a version other than the file's is refused.
    assert!(preview(None, None, "version").await.is_err());
    let plan = preview(Some("3.12.12"), None, "version").await.unwrap();
    assert!(plan.to_string().contains(&python), "{plan}");
    let plan = preview(None, Some(&fixture.python), "executable")
        .await
        .unwrap();
    assert!(plan.to_string().contains(&python), "{plan}");
    assert!(!plan.to_string().contains("/stale/python"), "{plan}");
    let plan = preview(Some("3.12.12"), Some(&fixture.python), "unset")
        .await
        .unwrap();
    assert!(plan.to_string().contains(&python), "{plan}");
    // One flag alone, or a relative interpreter, is refused as before.
    for (version, executable) in [
        (Some("3.12.12"), None),
        (None, Some(fixture.python.as_path())),
        (Some("3.12.12"), Some(Path::new("python"))),
    ] {
        let error = preview(version, executable, "unset").await.unwrap_err();
        assert_eq!(error.code, "python_unavailable");
    }
    assert_eq!(snapshot(fixture.dir.path()), before);
    assert!(!fixture.dir.path().join("executed").exists());
    // The real binary, with no variable set.
    let output = support::keystone()
        .env_clear()
        .env("HOME", fixture.dir.path())
        .arg("--state-dir")
        .arg(fixture.dir.path().join("state"))
        .args([
            "engine",
            "install",
            "--preview",
            "--format",
            "json",
            "--file",
        ])
        .arg(&fixture.file)
        .args(["--python-version", "3.12.12", "--python-executable"])
        .arg(&fixture.python)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(plan.to_string().contains(&python), "{plan}");
    assert_eq!(snapshot(fixture.dir.path()), before);
}

// T56: missing or incomplete exact interpreter facts refuse without probing.
#[tokio::test]
async fn missing_python_facts_refuse_without_execution_or_state() {
    let fixture = Fixture::new();
    let before = snapshot(fixture.dir.path());
    for omitted in [
        "both",
        "KEYSTONE_INSTALL_PYTHON_VERSION",
        "KEYSTONE_INSTALL_PYTHON_EXECUTABLE",
    ] {
        let err = execute_in(
            &fixture.command(),
            None,
            &fixture.dir.path().join("state"),
            &|key| {
                if key.starts_with("KEYSTONE_INSTALL_PYTHON_")
                    && (omitted == "both" || key == omitted)
                {
                    None
                } else {
                    fixture.env(key)
                }
            },
        )
        .await
        .unwrap_err();
        assert!(err.message.to_lowercase().contains("python"));
    }
    assert_eq!(snapshot(fixture.dir.path()), before);
}

// T56: XDG destinations outside HOME, including symlink escapes, never write.
#[tokio::test]
async fn external_xdg_root_is_refused() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    let link = fixture.dir.path().join("data-link");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    let before = snapshot(fixture.dir.path());
    for data in [outside.path(), link.as_path(), Path::new("relative-data")] {
        let err = execute_in(
            &fixture.command(),
            None,
            &fixture.dir.path().join("state"),
            &|key| {
                if key == "XDG_DATA_HOME" {
                    Some(data.to_string_lossy().into_owned())
                } else {
                    fixture.env(key)
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "install_root_unavailable");
    }
    assert_eq!(snapshot(fixture.dir.path()), before);
    assert!(snapshot(outside.path()).is_empty());
}

// T56: binary dispatch and both output modes stay local, offline and read-only.
#[test]
fn binary_preview_outputs_json_and_text_without_role_state() {
    let fixture = Fixture::new();
    let before = snapshot(fixture.dir.path());
    let output = fixture
        .binary()
        .args(["--preview", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!json["digest"].as_str().unwrap().is_empty());
    let output = fixture.binary().arg("--preview").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("read-only"));
    assert!(text.contains("operation"));
    assert!(text.contains("HOME"));
    assert!(text.contains("LANG"));
    // Separate previews allocate distinct operations and therefore distinct consent.
    assert!(!text.contains(json["digest"].as_str().unwrap()));
    let output = fixture
        .binary()
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let refusal = String::from_utf8(output.stderr).unwrap();
    assert!(refusal.contains("invalid_config"), "{refusal}");
    assert!(refusal.contains("keystone start standalone"), "{refusal}");
    assert_eq!(snapshot(fixture.dir.path()), before);
}

// T56: malformed input is refused before reading any local host facts.
#[tokio::test]
async fn invalid_spec_is_refused_without_host_discovery() {
    let fixture = Fixture::new();
    std::fs::write(
        &fixture.file,
        "schema_version: 1\nkind: engine_install\nexecute: true\n",
    )
    .unwrap();
    let before = snapshot(fixture.dir.path());
    let err = execute_in(
        &fixture.command(),
        None,
        &fixture.dir.path().join("state"),
        &|_| panic!("invalid input must not discover local host facts"),
    )
    .await
    .unwrap_err();
    assert_ne!(err.code, "not_implemented");
    assert_eq!(snapshot(fixture.dir.path()), before);
}

struct ScriptedManagement {
    state: PathBuf,
    config: PathBuf,
    requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ScriptedManagement {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ScriptedManagement {
    async fn new(root: &Path) -> Self {
        use axum::{body, extract::Request, http::StatusCode, Json, Router};
        use serde_json::json;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let snapshot = std::sync::Arc::new(std::sync::Mutex::new(None::<(Value, Value)>));
        let app = Router::new().fallback(move |request: Request| {
            let captured = captured.clone();
            let snapshot = snapshot.clone();
            async move {
                assert_eq!(request.headers()["authorization"], "Bearer install-test-token");
                let method = request.method().to_string();
                let path = request.uri().to_string();
                let bytes = body::to_bytes(request.into_body(), 64 * 1024).await.unwrap();
                let value = if bytes.is_empty() { Value::Null } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                let stale = {
                    let mut snapshot = snapshot.lock().unwrap();
                    if path.ends_with("/engine-installs/preview") {
                        *snapshot = Some((value["spec_digest"].clone(), value["files"].clone()));
                        false
                    } else {
                        method == "POST" && path.ends_with("/engine-installs")
                            && snapshot.as_ref().is_some_and(|(spec, files)| {
                                &value["spec_digest"] != spec || &value["files"] != files
                            })
                    }
                };
                let list = method == "GET" && path.contains("/engine-installs?");
                let after = path.contains("after_operation_id=");
                let oversized = path.contains("/hosts/oversized/");
                let repeating = path.contains("/hosts/repeating/");
                let control_message = path.contains("/hosts/terminal-control/");
                captured.lock().unwrap().push((method, path, value));
                if control_message {
                    return (StatusCode::CONFLICT, Json(json!({"error": {
                        "code": "confirmation_stale",
                        "message": "upstream\u{1b}]0;title\u{7}\rrewritten\tcell\u{9b}31m",
                    }})));
                }
                if stale {
                    return (StatusCode::CONFLICT, Json(json!({"error": {
                        "code": "confirmation_stale", "message": "input snapshot changed; preview again"
                    }})));
                }
                if list {
                    if oversized {
                        return (StatusCode::OK, Json(json!({
                            "installations": vec![json!({"operation_id": "metadata"}); 8193],
                            "next_operation_id": null
                        })));
                    }
                    return (StatusCode::OK, Json(if after && !repeating {
                        json!({"installations": [{"operation_id": "second", "summary": true}], "next_operation_id": null})
                    } else {
                        json!({"installations": [{"operation_id": "first", "summary": true}], "next_operation_id": "first"})
                    }));
                }
                (StatusCode::OK, Json(json!({
                    "operation_id": "retained-operation", "digest": format!("sha256:{}", "a".repeat(64)),
                    "registration": {
                        "command": "keystone engine add /home/me/install/bin/python --name test",
                        "approvals": ["--approve-env BUILD_JOBS"]
                    }
                })))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = root.join("state");
        std::fs::create_dir_all(state.join("identity")).unwrap();
        std::fs::create_dir_all(state.join("run")).unwrap();
        std::fs::write(
            state.join("identity/credentials"),
            "admin_token: install-test-token\n",
        )
        .unwrap();
        std::fs::write(state.join("run/management-address"), format!("{address}\n")).unwrap();
        let config = root.join("standalone.yaml");
        std::fs::write(&config, "schema_version: 1\nkind: standalone\nname: test\n").unwrap();
        Self {
            state,
            config,
            requests,
            task,
        }
    }

    async fn execute(&self, command: &Command) -> Value {
        execute_in(command, Some(&self.config), &self.state, &|_| {
            panic!("management commands must not collect local host facts")
        })
        .await
        .unwrap()
    }
}

// T58 / ADR 0044 §§3–4: default preview uploads bounded immutable data to the
// running role; no subprocess, dependency fetch or registration runs in the CLI.
#[tokio::test]
async fn default_preview_uploads_content_addressed_chunks_to_selected_host() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new();
    let mut spec = std::fs::read(&fixture.file).unwrap();
    spec.extend_from_slice(format!("# {}\n", "padding".repeat(6000)).as_bytes());
    std::fs::write(&fixture.file, &spec).unwrap();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let command = Command::EngineInstall {
        file: fixture.file.clone(),
        preview: false,
        host: Some("worker".into()),
        confirm: None,
        yes: false,
        python_version: None,
        python_executable: None,
    };
    let result = api.execute(&command).await;
    assert_eq!(result["operation_id"], "retained-operation");
    let requests = api.requests.lock().unwrap();
    let mut uploaded = Vec::new();
    let mut digest = None;
    for (method, path, body) in &requests[..requests.len() - 1] {
        assert_eq!(method, "POST");
        assert_eq!(path, "/management/v1/hosts/worker/engine-installs/inputs");
        assert_eq!(body["action"], "upload");
        assert_eq!(body["offset"], uploaded.len());
        let hex = body["hex"].as_str().unwrap();
        assert!(hex.len() <= 32 * 1024);
        let chunk: Vec<_> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        uploaded.extend(chunk);
        assert_eq!(body["complete"], uploaded.len() == spec.len());
        digest = Some(body["digest"].clone());
    }
    assert_eq!(uploaded, spec);
    let expected: String = Sha256::digest(&spec)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(digest.unwrap(), expected);
    let (method, path, body) = requests.last().unwrap();
    assert_eq!(method, "POST");
    assert_eq!(path, "/management/v1/hosts/worker/engine-installs/preview");
    assert_eq!(body["spec_digest"], expected);
    assert_eq!(body["files"], serde_json::json!([]));
    assert!(!fixture.dir.path().join("executed").exists());
}

// T58 / ADR 0044 §3: confirmation uses the retained digest, never re-previews,
// uploads, registers, approves or deploys; reconnect uses the same operation ID.
#[tokio::test]
async fn confirmed_start_and_lifecycle_use_management_without_new_preview() {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let digest = format!("sha256:{}", "a".repeat(64));
    let spec_digest: String = Sha256::digest(std::fs::read(&fixture.file).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    api.execute(&Command::EngineInstall {
        file: fixture.file.clone(),
        preview: false,
        host: None,
        confirm: Some(digest.clone()),
        yes: true,
        python_version: None,
        python_executable: None,
    })
    .await;
    let status = Command::EngineInstallStatus {
        operation: "retained-operation".into(),
        host: None,
    };
    let result = api.execute(&status).await;
    let rendered = keystone_cli::views::render(
        &status,
        &result,
        &keystone_cli::views::Context {
            names: &HostNames::default(),
            deployment_name: None,
        },
    );
    assert!(rendered.contains("keystone engine add"));
    assert!(rendered.contains("--approve-env BUILD_JOBS"));
    api.execute(&Command::EngineInstallCancel {
        operation: "retained-operation".into(),
        host: Some("worker".into()),
    })
    .await;
    api.execute(&Command::EngineInstalls { host: None }).await;
    api.execute(&Command::EngineUninstall {
        installation: "retained-operation".into(),
        host: None,
        confirm: None,
        yes: false,
    })
    .await;
    api.execute(&Command::EngineUninstall {
        installation: "retained-operation".into(),
        host: None,
        confirm: Some(digest.clone()),
        yes: true,
    })
    .await;
    let requests = api.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/management/v1/hosts/standalone/engine-installs".into(),
            json!({"digest": digest, "confirm_name": "vllm", "spec_digest": spec_digest, "files": []})
        )
    );
    assert_eq!(requests[1].0, "GET");
    assert_eq!(
        requests[1].1,
        "/management/v1/operations/retained-operation?host=standalone"
    );
    assert_eq!(requests[2].0, "POST");
    assert_eq!(
        requests[2].1,
        "/management/v1/operations/retained-operation/cancel?host=worker"
    );
    assert_eq!(requests[3].0, "GET");
    assert_eq!(
        requests[3].1,
        "/management/v1/hosts/standalone/engine-installs?limit=128"
    );
    assert_eq!(requests[4].0, "GET");
    assert_eq!(
        requests[4].1,
        "/management/v1/hosts/standalone/engine-installs?after_operation_id=first&limit=128"
    );
    assert_eq!(
        requests[5].1,
        "/management/v1/hosts/standalone/engine-installs/retained-operation/uninstall/preview"
    );
    assert_eq!(
        requests[6].1,
        "/management/v1/hosts/standalone/engine-installs/retained-operation/uninstall"
    );
    assert_eq!(
        requests[6].2,
        json!({
            "operation_id": "retained-operation", "digest": digest, "confirm_name": "retained-operation",
        })
    );
    assert!(!fixture.dir.path().join("executed").exists());
}

// T58: auxiliary bytes are verified locally, transferred under their own hash
// and referenced by safe spec-relative names, not the CLI's absolute paths.
#[tokio::test]
async fn preview_uploads_verified_patch_and_refuses_changed_pin() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new();
    let patch = b"diff --git a/example.txt b/example.txt\n--- a/example.txt\n+++ b/example.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let digest: String = Sha256::digest(patch)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    std::fs::write(fixture.dir.path().join("change.patch"), patch).unwrap();
    let spec = std::fs::read_to_string(&fixture.file).unwrap().replace(
        "package: {name: vllm, version: '0.1.0', index: primary}",
        &format!("source: {{git: 'https://example.invalid/engine.git', commit: '{}'}}\npatches:\n  - {{path: change.patch, sha256: '{digest}', strip: 1}}", "a".repeat(40)),
    ).replace("backend: python_wheel",
        "backend: python_wheel\n  packages:\n    - {name: build, version: '1.2.2', index: primary}");
    std::fs::write(&fixture.file, spec).unwrap();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let command = Command::EngineInstall {
        file: fixture.file.clone(),
        preview: true,
        host: Some("worker".into()),
        confirm: None,
        yes: false,
        python_version: None,
        python_executable: None,
    };
    api.execute(&command).await;
    {
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].2["digest"], digest);
        assert_eq!(requests[1].2["complete"], true);
        assert_eq!(
            requests[2].2["files"],
            serde_json::json!([
                {"path": "change.patch", "digest": digest}
            ])
        );
    }
    std::fs::write(fixture.dir.path().join("change.patch"), b"changed").unwrap();
    let err = execute_in(&command, Some(&api.config), &api.state, &|_| {
        panic!("invalid patch must not collect host facts")
    })
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid_engine_install");
    assert_eq!(api.requests.lock().unwrap().len(), 3);
}

// T58 / ADR 0044 §3: a partial or malformed digest is never execution authority.
#[tokio::test]
async fn malformed_confirmation_is_rejected_before_input_or_role_access() {
    let dir = tempfile::tempdir().unwrap();
    for digest in ["", "short", &"A".repeat(64)] {
        let command = Command::EngineInstall {
            file: dir.path().join("missing.yaml"),
            preview: false,
            host: None,
            confirm: Some(digest.into()),
            yes: true,
            python_version: None,
            python_executable: None,
        };
        let err = execute_in(
            &command,
            Some(&dir.path().join("missing-role.yaml")),
            dir.path(),
            &|_| panic!("invalid confirmation must not read host facts"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "confirmation_required");
    }
    assert!(snapshot(dir.path()).is_empty());
}

// T58 / ADR 0044 §3: the server compares confirmed input hashes with the
// retained preview; the CLI never re-uploads or re-previews stale content.
#[tokio::test]
async fn changed_spec_confirmation_is_refused_through_server_snapshot_contract() {
    let fixture = Fixture::new();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let preview = api
        .execute(&Command::EngineInstall {
            file: fixture.file.clone(),
            preview: false,
            host: None,
            confirm: None,
            yes: false,
            python_version: None,
            python_executable: None,
        })
        .await;
    let mut changed = std::fs::read_to_string(&fixture.file).unwrap();
    changed.push_str("# changed after preview\n");
    std::fs::write(&fixture.file, changed).unwrap();
    let command = Command::EngineInstall {
        file: fixture.file.clone(),
        preview: false,
        host: None,
        confirm: Some(preview["digest"].as_str().unwrap().into()),
        yes: true,
        python_version: None,
        python_executable: None,
    };
    let error = execute_in(&command, Some(&api.config), &api.state, &|_| {
        panic!("confirmation must not collect local host facts")
    })
    .await
    .unwrap_err();
    assert_eq!(error.closed_code(), "confirmation_stale");
    let requests = api.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].1,
        "/management/v1/hosts/standalone/engine-installs/preview"
    );
    assert_eq!(
        requests[2].1,
        "/management/v1/hosts/standalone/engine-installs"
    );
    assert_ne!(requests[1].2["spec_digest"], requests[2].2["spec_digest"]);
    assert_eq!(requests[2].2["files"], serde_json::json!([]));
    assert!(!fixture.dir.path().join("executed").exists());
}

// T58: a complete list follows the server's retained-operation cursor and
// combines all summary pages without expanding the full receipt manifests.
#[tokio::test]
async fn installs_follows_cursors_and_returns_all_summaries() {
    let fixture = Fixture::new();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let command = Command::EngineInstalls {
        host: Some("worker".into()),
    };
    let result = api.execute(&command).await;
    assert_eq!(
        result["installations"],
        serde_json::json!([
            {"operation_id": "first", "summary": true},
            {"operation_id": "second", "summary": true}
        ])
    );
    assert!(result["next_operation_id"].is_null());
    let text = keystone_cli::views::render(
        &command,
        &result,
        &keystone_cli::views::Context {
            names: &HostNames::default(),
            deployment_name: None,
        },
    );
    assert!(text.contains("first") && text.contains("second"));
    let requests = api.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].1,
        "/management/v1/hosts/worker/engine-installs?limit=128"
    );
    assert_eq!(
        requests[1].1,
        "/management/v1/hosts/worker/engine-installs?after_operation_id=first&limit=128"
    );
}

// T58: pagination bounds fail explicitly rather than publishing a partial list.
#[tokio::test]
async fn installs_refuses_overall_entry_limit_and_repeated_cursor() {
    for (host, message, count) in [
        ("oversized", "exceeds 8192", 1),
        ("repeating", "repeated a cursor", 2),
    ] {
        let fixture = Fixture::new();
        let api = ScriptedManagement::new(fixture.dir.path()).await;
        let command = Command::EngineInstalls {
            host: Some(host.into()),
        };
        let error = execute_in(&command, Some(&api.config), &api.state, &|_| {
            panic!("listing must not collect local host facts")
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "internal");
        assert!(error.message.contains(message), "{error}");
        assert_eq!(api.requests.lock().unwrap().len(), count);
    }
}

// T03 T58 (owner rule 2026-09-25): a standalone role resolves each
// installation setting flag > environment > `host:` block, publishes them,
// and its own preview plans with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_preview_uses_the_flag_then_the_environment_then_the_document() {
    use keystone_config::install_settings::InstallOverrides;
    use serde_json::json;
    const CHILD: &str = "KEYSTONE_INSTALL_SETTINGS_CHILD";
    const TEST: &str = "a_role_preview_uses_the_flag_then_the_environment_then_the_document";
    let Ok(home) = std::env::var(CHILD) else {
        // The role reads HOME and its variables; isolate them in a child.
        let root = support::safe_state_dir();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        support::isolate(&mut child);
        let result = child
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, root.path())
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("KEYSTONE_INSTALL_PYTHON_VERSION", "3.11.2")
            .env(
                "KEYSTONE_INSTALL_TOOL_DIRECTORIES",
                "/environment/bin:/usr/bin",
            )
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        return;
    };
    let home = Path::new(&home);
    let state = home.join("state");
    let config = home.join("standalone.yaml");
    std::fs::write(
        &config,
        "schema_version: 1\nkind: standalone\nname: gpu-box\nhost:\n  engine_install:\n    \
         python: {version: \"3.10.1\", executable: /document/python3.12}\n    \
         tool_directories: [/document/bin]\n",
    )
    .unwrap();
    let flags = keystone_cli::roles::ModelOverrides {
        install: InstallOverrides {
            python_version: Some("3.12.12".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut app = support::boot_with_models(&state, Some(&config), None, &flags, None, || None)
        .await
        .unwrap()
        .with_installation_observation(keystone_agent::engine_install::ResourceObservation {
            memory_total: 64 << 30,
            memory_available: 64 << 30,
            disk_available: 64 << 30,
        });
    assert_eq!(
        app.host_document()["engine_install"],
        json!({"python": {"version": "3.12.12", "executable": "/document/python3.12"},
               "tool_directories": ["/environment/bin", "/usr/bin"]})
    );
    let (_inference, listener) = app
        .bind_listeners(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
    let file = Fixture::new();
    let output = support::keystone()
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("KEYSTONE_MANAGEMENT_ADDR", address.to_string())
        .arg("--state-dir")
        .arg(&state)
        .args(["engine", "install", "--json", "--file"])
        .arg(&file.file)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // The file asks for 3.12.12: only the flag's version is accepted.
    let plan = String::from_utf8(output.stdout).unwrap();
    assert!(plan.contains("/document/python3.12"), "{plan}");
    assert!(plan.contains("/environment/bin:/usr/bin"), "{plan}");
    assert!(!plan.contains("/document/bin"), "{plan}");
    server.abort();
    let _ = app.shutdown().await;
}

// T58 / ADR 0044 §§3–5: cross the real binary grammar, rendering, authenticated
// management routes and host service. A failing fixture Git command proves
// admission and safe diagnostics without upstream downloads or qualification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn printed_preview_digest_can_confirm_through_the_real_management_path() {
    use serde_json::json;
    use std::time::{Duration, Instant};
    const CHILD: &str = "KEYSTONE_INSTALL_ROUNDTRIP_CHILD";
    const TEST: &str = "printed_preview_digest_can_confirm_through_the_real_management_path";
    let Ok(home) = std::env::var(CHILD) else {
        // The service reads role-owned HOME/XDG settings. Isolate those settings
        // in a fresh test process rather than mutate the parallel test runner.
        let root = support::safe_state_dir();
        let tools = root.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o700)).unwrap();
        keystone_config::test_support::write_executable(
            &tools.join("git"),
            "#!/bin/sh\ncase \"$*\" in *--version*) printf 'git version 2.40.0\\n'; exit 0;; esac\ni=0\nwhile [ \"$i\" -lt 4000 ]; do\n  printf 'diagnostic output padding 0123456789\\n'\n  i=$((i+1))\ndone\nprintf 'api_key=fixture-only-secret\\n'\nprintf 'https://fixture-user:fixture-pass@example.invalid/private?token=fixture-token\\n'\nprintf '\\033]0;fixture-title\\007\\033[31mcolored\\033[0m\\rrewritten\\tcell\\302\\23331m\\n'\nprintf 'fixture source preparation failed: missing input\\n'\nexit 23\n",
            0o700,
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        support::isolate(&mut child);
        let result = child
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, root.path())
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("KEYSTONE_INSTALL_TOOL_DIRECTORIES", &tools)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        return;
    };
    let home = Path::new(&home);
    let state = home.join("state");
    let mut app = support::boot(&state).await.with_installation_observation(
        keystone_agent::engine_install::ResourceObservation {
            memory_total: 64 << 30,
            memory_available: 64 << 30,
            disk_available: 64 << 30,
        },
    );
    let (_inference, listener) = app
        .bind_listeners(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
    let file = home.join("engine.yaml");
    let original = json!({
        "schema_version":1,"kind":"engine_install","engine":"tensorfold",
        "platform":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH},
        "source":{"git":"https://fixture.invalid/repo.git","commit":"a".repeat(40)},
        "build":{
            "backend":"cmake","cmake":{"build_type":"Release"},
            "tools":[{"name":"cmake","version":"3.25.1"}],
            "limits":{
                "memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB","processes":32
            }
        }
    })
    .to_string();
    std::fs::write(&file, &original).unwrap();
    let run = |args: &[&str]| {
        support::keystone()
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("KEYSTONE_MANAGEMENT_ADDR", address.to_string())
            .arg("--state-dir")
            .arg(&state)
            .args(args)
            .output()
            .unwrap()
    };
    #[track_caller]
    fn success(output: std::process::Output) -> String {
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
    #[track_caller]
    fn failure(output: std::process::Output, code: &str) {
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["code"], code, "{error}");
    }
    let preview_field = |shown: &str, format: &str, key: &str| -> String {
        if format == "json" {
            serde_json::from_str::<Value>(shown).unwrap()[key]
                .as_str()
                .unwrap()
                .to_owned()
        } else {
            shown
                .lines()
                .find_map(|line| {
                    let mut fields = line.split_whitespace();
                    (fields.next()? == key)
                        .then(|| fields.next().unwrap().trim_matches('"').to_owned())
                })
                .unwrap_or_else(|| panic!("preview must print {key}: {shown}"))
        }
    };
    let install = ["engine", "install", "--file", file.to_str().unwrap()];
    failure(
        run(&[&install[..], &["--yes", "--json"]].concat()),
        "confirmation_required",
    );
    // Cancelling an unconfirmed preview leaves no installation to remove.
    let unstarted = success(run(&[&install[..], &["--json"]].concat()));
    let unstarted_operation = preview_field(&unstarted, "json", "operation_id");
    let cancelled: Value = serde_json::from_str(&success(run(&[
        "engine",
        "install",
        "cancel",
        &unstarted_operation,
        "--json",
    ])))
    .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    failure(
        run(&["engine", "uninstall", &unstarted_operation, "--json"]),
        "operation_not_found",
    );
    let old_digest = preview_field(&unstarted, "json", "digest");
    failure(
        run(&[
            "engine",
            "uninstall",
            &unstarted_operation,
            "--confirm",
            &old_digest,
            "--yes",
            "--json",
        ]),
        "operation_not_found",
    );
    for format in ["json", "text"] {
        let shown = success(run(&[
            &install[..],
            if format == "json" { &["--json"] } else { &[] },
        ]
        .concat()));
        let digest = preview_field(&shown, format, "digest");
        let preview_operation = preview_field(&shown, format, "operation_id");
        assert!(digest.starts_with("sha256:"), "{shown}");
        failure(
            run(&[
                &install[..],
                &[
                    "--confirm",
                    &format!("sha256:{}", "0".repeat(64)),
                    "--yes",
                    "--json",
                ],
            ]
            .concat()),
            "confirmation_stale",
        );
        std::fs::write(&file, format!("{original}\n ")).unwrap();
        failure(
            run(&[&install[..], &["--confirm", &digest, "--yes", "--json"]].concat()),
            "confirmation_stale",
        );
        std::fs::write(&file, &original).unwrap();
        // The stale submission neither started nor abandoned the operation.
        // Restoring the exact previewed bytes permits the original consent.
        let admitted: Value = serde_json::from_str(&success(run(&[
            &install[..],
            &["--confirm", &digest, "--yes", "--json"],
        ]
        .concat())))
        .unwrap();
        let operation = admitted["operation_id"].as_str().unwrap();
        assert_eq!(operation, preview_operation);
        // A bare digest is an unambiguous alias, not different consent.
        let replay: Value = serde_json::from_str(&success(run(&[
            &install[..],
            &[
                "--confirm",
                digest.strip_prefix("sha256:").unwrap(),
                "--yes",
                "--json",
            ],
        ]
        .concat())))
        .unwrap();
        assert_eq!(replay["operation_id"], operation);
        // Both printed forms recover the original operation, not a new preview.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status: Value = serde_json::from_str(&success(run(&[
                "engine", "install", "status", operation, "--json",
            ])))
            .unwrap();
            assert_eq!(status["operation_id"], operation);
            if status["charged"] == false {
                assert_eq!(status["state"], "failed", "{status}");
                assert_eq!(status["error"], "command_failed", "{status}");
                assert_eq!(
                    status["command"],
                    json!({"phase":"source_preparation","program":"git","exit_code":23,"signal":null})
                );
                assert_eq!(status["log_status"], "served");
                assert_eq!(status["log_tail_truncated"], true);
                let tail = status["log_tail"].as_str().unwrap();
                assert!(tail.len() <= keystone_adapters::engine_log::TAIL_DEFAULT_BYTES);
                assert!(tail.contains("fixture source preparation failed: missing input"));
                assert!(tail.contains("redacted"));
                for secret in [
                    "fixture-only-secret",
                    "fixture-user",
                    "fixture-pass",
                    "fixture-token",
                ] {
                    assert!(!tail.contains(secret), "{tail}");
                }
                let log_path = Path::new(status["log_path"].as_str().unwrap());
                assert_eq!(log_path.file_name().unwrap(), "build.log");
                assert_eq!(log_path.parent().unwrap().file_name().unwrap(), operation);
                let durable: Value = serde_json::from_slice(
                    &std::fs::read(log_path.with_file_name("job.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(durable["command"], status["command"]);
                let text = success(run(&["engine", "install", "status", operation]));
                assert!(text
                    .chars()
                    .all(|character| character == '\n' || !character.is_control()));
                assert!(text.contains("\\u{1b}"), "{text}");
                assert!(text.contains("\\u{9b}"), "{text}");
                for detail in [
                    "source_preparation",
                    "git",
                    "23",
                    "Build log tail (redacted):\n",
                    "fixture source preparation failed: missing input",
                ] {
                    assert!(text.contains(detail), "{text}");
                }
                for secret in [
                    "fixture-only-secret",
                    "fixture-user",
                    "fixture-pass",
                    "fixture-token",
                ] {
                    assert!(!text.contains(secret), "{text}");
                }
                break;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cancelled: Value = serde_json::from_str(&success(run(&[
            "engine", "install", "cancel", operation, "--json",
        ])))
        .unwrap();
        assert_eq!(cancelled["operation_id"], operation);
        let listed: Value =
            serde_json::from_str(&success(run(&["engine", "installs", "--json"]))).unwrap();
        assert!(listed["installations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["operation_id"] == operation));
        failure(
            run(&["engine", "uninstall", operation, "--yes", "--json"]),
            "confirmation_required",
        );
        let removal = success(run(&[
            &["engine", "uninstall", operation][..],
            if format == "json" { &["--json"] } else { &[] },
        ]
        .concat()));
        let removal_digest = preview_field(&removal, format, "digest");
        assert!(removal_digest.starts_with("sha256:"), "{removal}");
        let removed: Value = serde_json::from_str(&success(run(&[
            "engine",
            "uninstall",
            operation,
            "--confirm",
            &removal_digest,
            "--yes",
            "--json",
        ])))
        .unwrap();
        assert_eq!(removed["operation_id"], operation);
        assert_eq!(removed["state"], "uninstalled", "{removed}");
    }
    server.abort();
    app.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installer_refusal_messages_cannot_control_the_terminal() {
    let fixture = Fixture::new();
    let api = ScriptedManagement::new(fixture.dir.path()).await;
    let output = support::keystone()
        .arg("--state-dir")
        .arg(&api.state)
        .arg("--config")
        .arg(&api.config)
        .args(["engine", "install", "--file"])
        .arg(&fixture.file)
        .args(["--host", "terminal-control"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text
        .chars()
        .all(|character| character == '\n' || !character.is_control()));
    assert!(text.contains("\\u{1b}"), "{text}");
    assert!(text.contains("\\u{9b}"), "{text}");
}
