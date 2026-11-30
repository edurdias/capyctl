//! T54 / SPEC §15.3, ADR 0044: CPU-only previews execute no upstream code.

use capyctl_cli::engine::{execute_in, is_engine_command};
use capyctl_cli::grammar::Command;
use capyctl_cli::table::HostNames;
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
        capyctl_config::test_support::write_executable(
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
        }
    }

    fn env(&self, key: &str) -> Option<String> {
        match key {
            "HOME" => Some(self.dir.path().to_string_lossy().into_owned()),
            "CAPYCTL_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
            "CAPYCTL_INSTALL_PYTHON_EXECUTABLE" => Some(self.python.to_string_lossy().into_owned()),
            _ => None,
        }
    }

    fn binary(&self) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_capyctl"));
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .env("CAPYCTL_INSTALL_PYTHON_VERSION", "3.12.12")
            .env("CAPYCTL_INSTALL_PYTHON_EXECUTABLE", &self.python)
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

// T54: refusal precedes spec reads, local facts and role/config/state discovery.
#[tokio::test]
async fn execution_is_unimplemented_before_reading_any_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let command = Command::EngineInstall {
        file: dir.path().join("missing.yaml"),
        preview: false,
    };
    assert!(is_engine_command(&command));
    let err = execute_in(
        &command,
        Some(&dir.path().join("missing-role.yaml")),
        &dir.path().join("state"),
        &|_| panic!("execution refusal must not read environment facts"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "not_implemented");
    assert!(err.message.contains("not implemented in this build"));
    assert!(snapshot(dir.path()).is_empty());
}

// T54: real parser/planner, sentinel executable, full tree before/after evidence.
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
    let text = capyctl_cli::views::render(
        &command,
        &value,
        &capyctl_cli::views::Context {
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

// T54: missing or incomplete exact interpreter facts refuse without probing.
#[tokio::test]
async fn missing_python_facts_refuse_without_execution_or_state() {
    let fixture = Fixture::new();
    let before = snapshot(fixture.dir.path());
    for omitted in [
        "both",
        "CAPYCTL_INSTALL_PYTHON_VERSION",
        "CAPYCTL_INSTALL_PYTHON_EXECUTABLE",
    ] {
        let err = execute_in(
            &fixture.command(),
            None,
            &fixture.dir.path().join("state"),
            &|key| {
                if key.starts_with("CAPYCTL_INSTALL_PYTHON_")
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

// T54: XDG destinations outside HOME, including symlink escapes, never write.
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

// T54: binary dispatch and both output modes stay local, offline and read-only.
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
    assert!(refusal.contains("not_implemented"));
    assert!(refusal.contains("not implemented in this build"));
    assert_eq!(snapshot(fixture.dir.path()), before);
}

// T54: malformed input is refused before reading any local host facts.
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
