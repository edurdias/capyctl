use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

mod support;
use support::process::{free_ports, output_within, Guarded};

/// How long a role start that must refuse is given to exit. A refusal that
/// regressed into a serving role fails the test here instead of hanging it.
const REFUSAL_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

/// A role start that must refuse and exit, bounded by [`REFUSAL_BOUND`].
fn refused_start(root: &Path, args: &[&str]) -> std::process::Output {
    output_within(
        support::keystone()
            .args(args)
            .env("KEYSTONE_STATE_DIR", root)
            .env_remove("KEYSTONE_VLLM_BIN")
            .env_remove("KEYSTONE_SGLANG_BIN"),
        REFUSAL_BOUND,
    )
}
fn root() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}
fn cli(root: &Path, args: &[&str]) -> std::process::Output {
    support::keystone()
        .args(args)
        .env("KEYSTONE_STATE_DIR", root)
        .env_remove("KEYSTONE_VLLM_BIN")
        .env_remove("KEYSTONE_SGLANG_BIN")
        .output()
        .unwrap()
}
// `init` writes YAML to a .yaml path and JSON to a .json path, and both validate.
#[test]
fn init_writes_yaml_for_yaml_paths_and_json_for_json_paths() {
    let temp = root();
    for role in ["server", "host"] {
        let yaml = temp.path().join(format!("{role}.yaml"));
        let json = temp.path().join(format!("{role}.json"));
        for (n, out) in [&yaml, &json].into_iter().enumerate() {
            let state = temp.path().join(format!("state-{role}-{n}"));
            let result = cli(&state, &["init", role, "--output", out.to_str().unwrap()]);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let yaml_text = fs::read_to_string(&yaml).unwrap();
        assert!(!yaml_text.trim_start().starts_with('{'), "{yaml_text}");
        assert!(serde_json::from_str::<serde_json::Value>(&yaml_text).is_err());
        assert!(fs::read_to_string(&json)
            .unwrap()
            .trim_start()
            .starts_with('{'));
        let parsed = keystone_config::parse_document(&yaml_text).unwrap();
        assert_eq!(parsed["kind"], role);
        for file in [&yaml, &json] {
            let check = cli(
                temp.path(),
                &["validate", "config", "--file", file.to_str().unwrap()],
            );
            assert!(
                check.status.success(),
                "{}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }
}
// T02, T04: initialization protects identity and never overwrites existing files.
#[test]
fn initialize_server_and_host_without_engines_or_secret_output() {
    let temp = root();
    let server = temp.path().join("server.yaml");
    let out = cli(
        &temp.path().join("server-state"),
        &["init", "server", "--output", server.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let original = fs::read(&server).unwrap();
    assert_eq!(
        fs::metadata(&server).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE KEY"));
    let duplicate = cli(
        &temp.path().join("server-state"),
        &["init", "server", "--output", server.to_str().unwrap()],
    );
    assert!(!duplicate.status.success());
    assert_eq!(fs::read(&server).unwrap(), original);
    let host = temp.path().join("host.yaml");
    assert!(cli(
        &temp.path().join("host-state"),
        &["init", "host", "--output", host.to_str().unwrap()]
    )
    .status
    .success());
    let offline = refused_start(
        &temp.path().join("host-state"),
        &["start", "host", "--config", host.to_str().unwrap()],
    );
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("join host"));
}
/// Every regular file under `dir`, with its bytes, for before/after checks.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

// T21 T37: SPEC §3.3 / ADR 0001 (owner decision 2026-09-24). `init host`
// writes the embedded runtime to the managed `<state_dir>/runtime`, owner-only
// and marked; `start host` restores a tampered managed tree before anything
// else, and never writes to a runtime_dir the document declares.
#[test]
fn the_host_runtime_is_managed_unless_the_document_declares_one() {
    let temp = root();
    let state = temp.path().join("host-state");
    let config = temp.path().join("host.yaml");
    let out = cli(
        &state,
        &[
            "init",
            "host",
            "--output",
            config.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let runtime = state.join("runtime");
    let reported: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reported["runtime_dir"], serde_json::json!(runtime));
    assert_eq!(
        fs::metadata(&runtime).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    let guard = runtime.join("keystone_vllm_guard.py");
    assert_eq!(
        fs::metadata(&guard).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert!(runtime.join(".keystone-managed-runtime").is_file());
    assert!(runtime.join("sglang_entry.py").is_file());
    assert!(
        !runtime.join("tests").exists(),
        "runtime tests are never shipped"
    );
    let pristine = tree(&runtime);

    // Tampering is repaired at the next start, even one that then refuses.
    fs::write(&guard, b"# rewritten by someone else\n").unwrap();
    let offline = refused_start(
        &state,
        &["start", "host", "--config", config.to_str().unwrap()],
    );
    assert!(!offline.status.success());
    let stderr = String::from_utf8_lossy(&offline.stderr);
    assert!(stderr.contains("restored"), "{stderr}");
    assert!(!stderr.contains("rewritten by someone else"), "{stderr}");
    assert_eq!(tree(&runtime), pristine);

    // A declared runtime_dir is the operator's: never created, never written.
    let operator = temp.path().join("operator-runtime");
    fs::create_dir(&operator).unwrap();
    fs::write(operator.join("vllm_entry.py"), b"# operator copy\n").unwrap();
    let mut document: serde_json::Value =
        keystone_config::parse_document(&fs::read_to_string(&config).unwrap()).unwrap();
    document["runtime_dir"] = serde_json::json!(operator);
    let declared = temp.path().join("declared.yaml");
    fs::write(&declared, document.to_string()).unwrap();
    fs::set_permissions(&declared, fs::Permissions::from_mode(0o600)).unwrap();
    let offline = refused_start(
        &state,
        &["start", "host", "--config", declared.to_str().unwrap()],
    );
    assert!(!offline.status.success());
    assert_eq!(
        tree(&operator),
        vec![("vllm_entry.py".to_owned(), b"# operator copy\n".to_vec())]
    );

    // An unmarked directory at the managed path is refused, not overwritten.
    fs::remove_dir_all(&runtime).unwrap();
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("vllm_entry.py"), b"# copied by hand\n").unwrap();
    let refused = refused_start(
        &state,
        &["start", "host", "--config", config.to_str().unwrap()],
    );
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("managed runtime directory"), "{stderr}");
    assert_eq!(
        tree(&runtime),
        vec![("vllm_entry.py".to_owned(), b"# copied by hand\n".to_vec())]
    );
}
// T04 (W12, U5 live): `join host --join-file NAME` with a bare relative name
// reads the invitation from the working directory. It used to fail before
// reading anything because the empty parent could not be canonicalized.
#[test]
fn join_reads_a_relative_invitation_from_the_working_directory() {
    let temp = root();
    let state = temp.path().join("host-state");
    let config = temp.path().join("host.yaml");
    assert!(cli(
        &state,
        &["init", "host", "--output", config.to_str().unwrap()]
    )
    .status
    .success());
    let invitation = temp.path().join("host.join");
    fs::write(&invitation, b"not an invitation").unwrap();
    fs::set_permissions(&invitation, fs::Permissions::from_mode(0o600)).unwrap();
    let joined = support::keystone()
        .current_dir(temp.path())
        .args([
            "join",
            "host",
            "--join-file",
            "host.join",
            "--config",
            config.to_str().unwrap(),
            "--format",
            "json",
        ])
        .env("KEYSTONE_STATE_DIR", &state)
        .output()
        .unwrap();
    assert!(!joined.status.success());
    // The file was found and read; only its content is refused.
    let stderr = String::from_utf8_lossy(&joined.stderr);
    assert!(stderr.contains("Invalid join invitation"), "{stderr}");
}
// T04 (U5 live): an invitation copied with a wider mode (scp under umask 022
// gives 0644) is refused with its path and the command that fixes it.
#[test]
fn join_names_an_invitation_with_a_wide_mode() {
    let temp = root();
    let state = temp.path().join("host-state");
    let config = temp.path().join("host.yaml");
    assert!(cli(
        &state,
        &["init", "host", "--output", config.to_str().unwrap()]
    )
    .status
    .success());
    let invitation = temp.path().join("host.join");
    fs::write(&invitation, b"not an invitation").unwrap();
    fs::set_permissions(&invitation, fs::Permissions::from_mode(0o644)).unwrap();
    let joined = cli(
        &state,
        &[
            "join",
            "host",
            "--join-file",
            invitation.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
    );
    assert!(!joined.status.success());
    let stderr = String::from_utf8_lossy(&joined.stderr);
    assert!(
        stderr.contains(&format!(
            "Unsafe or incomplete private file {}: it has mode 0644; run `chmod 600 {}`",
            invitation.display(),
            invitation.display()
        )),
        "{stderr}"
    );
}
// T03: invalid explicit config never generates state or falls back. SPEC
// §15.2 (R13): the standalone role honours `--config` the same way; a missing
// explicit document exits as invalid configuration (2).
#[test]
fn explicit_missing_role_config_has_no_side_effects() {
    let temp = root();
    let state = temp.path().join("state");
    for role in ["server", "host", "standalone"] {
        let result = refused_start(
            &state,
            &[
                "start",
                role,
                "--config",
                "/definitely/missing/keystone.yaml",
            ],
        );
        assert!(!result.status.success());
        assert!(!state.exists(), "{role}");
        if role == "standalone" {
            assert_eq!(result.status.code(), Some(2), "{result:?}");
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                stderr.contains("/definitely/missing/keystone.yaml"),
                "{stderr}"
            );
            assert!(!stderr.contains("not_implemented"), "{stderr}");
        }
    }
}

// T04: competing initializers cannot replace a winner's configuration or keys.
#[test]
fn concurrent_initialization_has_one_winner_and_preserves_identity() {
    let temp = root();
    let state = temp.path().join("state");
    let output = temp.path().join("server.yaml");
    let start = || {
        support::keystone()
            .args(["init", "server", "--output", output.to_str().unwrap()])
            .env("KEYSTONE_STATE_DIR", &state)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut first = start();
    let mut second = start();
    assert_eq!(
        usize::from(first.wait().unwrap().success())
            + usize::from(second.wait().unwrap().success()),
        1
    );
    let ca = fs::read(state.join("identity/controller-ca.json")).unwrap();
    assert!(!cli(
        &state,
        &["init", "server", "--output", output.to_str().unwrap()]
    )
    .status
    .success());
    assert_eq!(
        fs::read(state.join("identity/controller-ca.json")).unwrap(),
        ca
    );
}
// T01, T37: host log retention is an explicit local option.
#[test]
fn host_debug_logging_requires_the_flag() {
    use keystone_cli::grammar::parse_invocation;
    assert!(
        !parse_invocation(["keystone", "start", "host"])
            .unwrap()
            .debug_engine_logs
    );
    assert!(
        parse_invocation(["keystone", "start", "host", "--debug-engine-logs"])
            .unwrap()
            .debug_engine_logs
    );
    assert!(parse_invocation(["keystone", "start", "server", "--debug-engine-logs"]).is_err());
}

/// A running role; dropping it kills its process group (support::process).
struct Service(Guarded);
impl Service {
    fn start(root: &Path, role: &str, config: &Path) -> Self {
        Self(Guarded::spawn(
            support::keystone()
                .args(["start", role, "--config", config.to_str().unwrap()])
                .env("KEYSTONE_STATE_DIR", root)
                .env_remove("KEYSTONE_VLLM_BIN")
                .env_remove("KEYSTONE_SGLANG_BIN")
                .stdout(std::process::Stdio::null())
                .stderr(fs::File::create(root.join("role-stderr")).unwrap()),
        ))
    }
    fn stop(&mut self) {
        self.0.signal(libc::SIGTERM);
        self.0
            .exit_within(std::time::Duration::from_secs(5), "the role");
    }
}
fn hosts(root: &Path, config: &Path, online: bool, expected: usize) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let out = cli(
            root,
            &[
                "list",
                "hosts",
                "--config",
                config.to_str().unwrap(),
                "--format",
                "json",
            ],
        );
        if out.status.success() {
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            if value["hosts"].as_array().is_some_and(|hosts| {
                hosts.len() == expected && hosts.iter().all(|h| h["online"] == online)
            }) {
                return value;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "role did not reach expected host connectivity: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
// T01–T07, T33, T34: real binary, TLS enrollment, independent roles and restart.
#[test]
fn product_enrolls_unprepared_host_and_reconnects_without_identity_change() {
    enrolls_and_reconnects(false);
}

#[test]
fn host_starts_and_warns_about_an_unpublishable_legacy_custom_registration() {
    enrolls_and_reconnects(true);
}

fn enrolls_and_reconnects(legacy_registration: bool) {
    let temp = root();
    let server_root = temp.path().join("server");
    let host_root = temp.path().join("host");
    let server_config = temp.path().join("server.yaml");
    let host_config = temp.path().join("host.yaml");
    for (state, role, config) in [
        (&server_root, "server", &server_config),
        (&host_root, "host", &host_config),
    ] {
        let result = cli(state, &["init", role, "--output", config.to_str().unwrap()]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let mut document: serde_json::Value =
        keystone_config::parse_document(&std::fs::read_to_string(&server_config).unwrap()).unwrap();
    // Chosen below the ephemeral range, where no outbound connection of a
    // parallel test can take them before the server binds (support::process).
    let ports = free_ports(4, false);
    for (i, name) in ["management", "inference", "bootstrap", "control"]
        .iter()
        .enumerate()
    {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[i]));
        document["listeners"][name]["bind"] = addr.to_string().into();
        if matches!(*name, "bootstrap" | "control") {
            document["enrollment"][format!("{name}_address")] = format!("https://{addr}").into();
        }
    }
    fs::write(&server_config, serde_json::to_vec(&document).unwrap()).unwrap();
    let mut server = Service::start(&server_root, "server", &server_config);
    hosts(&server_root, &server_config, false, 0);
    let invitation = temp.path().join("host.join");
    let invited = cli(
        &server_root,
        &[
            "invite",
            "host",
            "--name",
            "test-spark",
            "--config",
            server_config.to_str().unwrap(),
            "--output",
            invitation.to_str().unwrap(),
        ],
    );
    assert!(
        invited.status.success(),
        "{}",
        String::from_utf8_lossy(&invited.stderr)
    );
    // W12 (U5 live): an operator joins from the directory holding the
    // invitation, so `--join-file` is a bare relative name.
    assert!(invitation.parent() == Some(temp.path()));
    let joined = support::keystone()
        .current_dir(temp.path())
        .args([
            "join",
            "host",
            "--join-file",
            "host.join",
            "--config",
            host_config.to_str().unwrap(),
        ])
        .env("KEYSTONE_STATE_DIR", &host_root)
        .env_remove("KEYSTONE_VLLM_BIN")
        .env_remove("KEYSTONE_SGLANG_BIN")
        .output()
        .unwrap();
    assert!(
        joined.status.success(),
        "{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let identity = fs::read(host_root.join("identity/host-identity.json")).unwrap();
    let engines = keystone_config::test_support::host_engines_path(&host_config);
    let custom = keystone_config::registration::custom_engines_beside(&engines);
    if legacy_registration {
        support::legacy_custom_registration(&engines, "healthy-custom", "2.2.0");
        support::legacy_custom_registration(&engines, "legacy-custom", "2.2.0\u{a0}legacy");
    }
    let registered_before = legacy_registration.then(|| fs::read(&custom).unwrap());
    let mut host = Service::start(&host_root, "host", &host_config);
    // `init host` writes the resource policy derived from this machine
    // (standalone's defaults), so the host publishes its measured domains:
    // host memory, and each GPU with memory of its own as a device domain.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let snapshot = loop {
        let snapshot = hosts(&server_root, &server_config, true, 1);
        // First inventory publishes domains; only the subsequent completed
        // history reconciliation can make that same session eligible.
        if snapshot["hosts"][0]["session"]["reconciled"] == true
            && snapshot["hosts"][0]["session"]["domains"]
                .as_array()
                .is_some_and(|d| !d.is_empty())
        {
            break snapshot;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "host never reconciled: {snapshot}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(
        snapshot["hosts"][0]["eligible"], legacy_registration,
        "{snapshot}"
    );
    let domains = snapshot["hosts"][0]["session"]["domains"]
        .as_array()
        .unwrap();
    assert!(
        domains.iter().any(|d| d["kind"] == "system")
            && domains
                .iter()
                .all(|d| d["kind"] == "system" || d["kind"] == "device"),
        "{snapshot}"
    );
    if legacy_registration {
        let profiles = snapshot["hosts"][0]["session"]["profiles"]
            .as_array()
            .unwrap();
        assert_eq!(profiles.len(), 1, "{snapshot}");
        let published = serde_json::to_string(profiles).unwrap();
        assert!(published.contains("healthy-custom"), "{snapshot}");
        assert!(!published.contains("legacy-custom"), "{snapshot}");
        let warning = fs::read_to_string(host_root.join("role-stderr")).unwrap();
        assert!(warning.contains("legacy-custom"), "{warning}");
        assert!(warning.contains("custom-engines.yaml"), "{warning}");
        assert!(
            warning.contains("remove and register it again with an ASCII version"),
            "{warning}"
        );
        assert_eq!(fs::read(&custom).unwrap(), registered_before.unwrap());
    } else {
        assert_eq!(
            snapshot["hosts"][0]["session"]["profiles"],
            serde_json::json!([])
        );
    }
    let id = snapshot["hosts"][0]["host_id"].clone();
    host.stop();
    hosts(&server_root, &server_config, false, 1);
    host = Service::start(&host_root, "host", &host_config);
    assert_eq!(
        hosts(&server_root, &server_config, true, 1)["hosts"][0]["host_id"],
        id
    );
    server.stop();
    server = Service::start(&server_root, "server", &server_config);
    assert_eq!(
        hosts(&server_root, &server_config, true, 1)["hosts"][0]["host_id"],
        id
    );
    assert_eq!(
        fs::read(host_root.join("identity/host-identity.json")).unwrap(),
        identity
    );
    host.stop();
    server.stop();
}

/// Initialize a server and a host, enroll the host through the product and
/// start the server. Returns the server and the paths the host role needs.
fn enrolled_server(
    temp: &Path,
    host_name: &str,
) -> (
    Service,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let server_root = temp.join("server");
    let host_root = temp.join("host");
    let server_config = temp.join("server.yaml");
    let host_config = temp.join("host.yaml");
    for (state, role, config) in [
        (&server_root, "server", &server_config),
        (&host_root, "host", &host_config),
    ] {
        let result = cli(state, &["init", role, "--output", config.to_str().unwrap()]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let mut document: serde_json::Value =
        keystone_config::parse_document(&std::fs::read_to_string(&server_config).unwrap()).unwrap();
    let ports = free_ports(4, false);
    for (i, name) in ["management", "inference", "bootstrap", "control"]
        .iter()
        .enumerate()
    {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[i]));
        document["listeners"][name]["bind"] = addr.to_string().into();
        if matches!(*name, "bootstrap" | "control") {
            document["enrollment"][format!("{name}_address")] = format!("https://{addr}").into();
        }
    }
    fs::write(&server_config, serde_json::to_vec(&document).unwrap()).unwrap();
    let server = Service::start(&server_root, "server", &server_config);
    hosts(&server_root, &server_config, false, 0);
    let invitation = temp.join(format!("{host_name}.join"));
    let invited = cli(
        &server_root,
        &[
            "invite",
            "host",
            "--name",
            host_name,
            "--config",
            server_config.to_str().unwrap(),
            "--output",
            invitation.to_str().unwrap(),
        ],
    );
    assert!(
        invited.status.success(),
        "{}",
        String::from_utf8_lossy(&invited.stderr)
    );
    let joined = cli(
        &host_root,
        &[
            "join",
            "host",
            "--join-file",
            invitation.to_str().unwrap(),
            "--config",
            host_config.to_str().unwrap(),
        ],
    );
    assert!(
        joined.status.success(),
        "{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    (server, server_root, server_config, host_root, host_config)
}

// T03 T68, SPEC R01 / ADR 0038: start and reload name held-out profiles,
// whether inline or registered, and keep publishing the available vLLM.
#[test]
fn remote_host_skips_held_out_profiles_without_losing_vllm() {
    use keystone_config::registration::{engines_path, EnginesFile};
    for inline in [false, true] {
        let temp = root();
        let (mut server, server_root, server_config, host_root, host_config) =
            enrolled_server(temp.path(), "holdout-host");
        // T03/T68: use the complete typed shape engine add writes. An
        // incomplete hand-built profile fails once default policy is prepared.
        let profile = keystone_config::registration::profile_document(
            &keystone_config::registration::ProfileSpec {
                engine: keystone_config::engine_policy::Engine::Vllm,
                executable: "/bin/true".into(),
                build_fingerprint: "0.29.0".into(),
                deep_park: false,
                installation_drift: Default::default(),
                args: Vec::new(),
                cuda_home: None,
                approved_options: Vec::new(),
                approved_paths: Vec::new(),
                env: Default::default(),
                approved_env: Vec::new(),
                trust_remote_code: false,
                lmcache: None,
                line: Default::default(),
                native: None,
            },
        );
        keystone_config::effective::check_runtime_profile(&profile).unwrap();
        let mut held = profile.clone();
        held["engine"] = serde_json::json!("tensorrt-llm");
        let path = engines_path(&host_root);
        let mut file = EnginesFile::load(&path).unwrap();
        file.profiles.insert("available-vllm".into(), profile);
        if inline {
            let mut document =
                keystone_config::parse_document(&fs::read_to_string(&host_config).unwrap())
                    .unwrap();
            document["runtime_profiles"]["historical-trt"] = held.clone();
            fs::write(&host_config, document.to_string()).unwrap();
        } else {
            file.profiles.insert("historical-trt".into(), held.clone());
        }
        fs::write(&path, file.render(1)).unwrap();
        let log = temp.path().join("host-stderr");
        let mut host = Service(Guarded::spawn(
            support::keystone()
                .args(["start", "host", "--config", host_config.to_str().unwrap()])
                .env("KEYSTONE_STATE_DIR", &host_root)
                .env_remove("KEYSTONE_VLLM_BIN")
                .env_remove("KEYSTONE_SGLANG_BIN")
                .env_remove("KEYSTONE_TENSORRT_LLM_BIN")
                .stdout(std::process::Stdio::null())
                .stderr(fs::File::create(&log).unwrap()),
        ));
        let connected = std::panic::catch_unwind(|| {
            hosts(&server_root, &server_config, true, 1);
        });
        if let Err(error) = connected {
            eprintln!(
                "inline={inline}; host startup exited {:?}; host log: {}; server log: {}",
                host.0.child().try_wait().unwrap(),
                fs::read_to_string(&log).unwrap(),
                fs::read_to_string(server_root.join("role-stderr")).unwrap()
            );
            std::panic::resume_unwind(error);
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let request = |request: &keystone_agent::control_socket::ControlRequest| {
            runtime
                .block_on(keystone_agent::control_socket::request(
                    &host_root.join("control.sock"),
                    request,
                    std::time::Duration::from_secs(10),
                ))
                .unwrap()
        };
        let reply = request(&keystone_agent::control_socket::ControlRequest::List);
        assert_eq!(
            reply["accepted"]["available-vllm"]["engine"], "vllm",
            "{reply}"
        );
        assert!(reply["accepted"].get("historical-trt").is_none(), "{reply}");
        let warning = fs::read_to_string(&log).unwrap();
        assert!(warning.contains("profile historical-trt"), "{warning}");
        assert!(
            warning.contains("keystone engine remove historical-trt"),
            "{warning}"
        );
        assert!(
            warning.contains("engine_unavailable_in_release:tensorrt_llm"),
            "{warning}"
        );

        if inline {
            let mut document =
                keystone_config::parse_document(&fs::read_to_string(&host_config).unwrap())
                    .unwrap();
            document["runtime_profiles"]["reloaded-trt"] = held;
            fs::write(&host_config, document.to_string()).unwrap();
        } else {
            file.profiles.insert("reloaded-trt".into(), held);
            fs::write(&path, file.render(2)).unwrap();
        }
        let reply = request(&keystone_agent::control_socket::ControlRequest::Add);
        assert_eq!(reply["ok"], true, "{reply}");
        let reply = request(&keystone_agent::control_socket::ControlRequest::List);
        assert_eq!(
            reply["accepted"]["available-vllm"]["engine"], "vllm",
            "{reply}"
        );
        assert!(reply["accepted"].get("reloaded-trt").is_none(), "{reply}");
        let warning = fs::read_to_string(&log).unwrap();
        assert!(warning.contains("profile reloaded-trt"), "{warning}");
        assert!(
            warning.contains("keystone engine remove reloaded-trt"),
            "{warning}"
        );
        host.stop();
        server.stop();
    }
}

fn revoke(
    root: &Path,
    config: &Path,
    host: &str,
    request_id: Option<&str>,
) -> std::process::Output {
    let mut args = vec![
        "revoke",
        "host",
        host,
        "--config",
        config.to_str().unwrap(),
        "--format",
        "json",
    ];
    if let Some(id) = request_id {
        args.extend(["--request-id", id]);
    }
    cli(root, &args)
}

// T06 (SPEC §§4.1, 13.3, 14; F3 revocation gate): `keystone revoke host` through
// the real binaries and mutual TLS. The live session closes, the host shows
// `revoked` and offline, its reconnects (including a restarted host role with
// the same identity) are refused, a replay with the same request identity is an
// idempotent no-op, one request identity cannot name another host, and an
// unknown host is `not_found`. CPU-only; the live row (M45) is separate.
#[test]
fn revoke_host_closes_the_session_and_keeps_the_host_out() {
    let temp = root();
    let (mut server, server_root, server_config, host_root, host_config) =
        enrolled_server(temp.path(), "revoked-spark");
    let mut host = Service::start(&host_root, "host", &host_config);
    let snapshot = hosts(&server_root, &server_config, true, 1);
    let id = snapshot["hosts"][0]["host_id"].as_str().unwrap().to_owned();
    assert_eq!(snapshot["hosts"][0]["revoked"], false);

    let request = ulid::Ulid::new().to_string();
    let out = revoke(
        &server_root,
        &server_config,
        "revoked-spark",
        Some(&request),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let revoked: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(revoked["host_id"], id.as_str());
    assert_eq!(revoked["name"], "revoked-spark");
    assert_eq!(revoked["revoked"], true);
    assert_eq!(revoked["newly_revoked"], true);
    assert_eq!(revoked["engines"], "retained");
    assert_eq!(revoked["request_id"], request.as_str());

    // The live session closes without the host role stopping.
    let listed = hosts(&server_root, &server_config, false, 1);
    assert_eq!(listed["hosts"][0]["revoked"], true);
    assert_eq!(listed["hosts"][0]["eligible"], false);
    // It keeps retrying with its old certificate and is refused every time,
    // and a restarted host role with the same identity fares no better.
    host.stop();
    host = Service::start(&host_root, "host", &host_config);
    for _ in 0..30 {
        let listed = hosts(&server_root, &server_config, false, 1);
        assert_eq!(listed["hosts"][0]["revoked"], true);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // SPEC §6.4: the same request identity replays; the host was already
    // revoked, so nothing changes.
    let out = revoke(&server_root, &server_config, &id, Some(&request));
    assert!(
        !out.status.success(),
        "one request identity named two spellings of the host"
    );
    let out = revoke(
        &server_root,
        &server_config,
        "revoked-spark",
        Some(&request),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let replay: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(replay["newly_revoked"], false);
    let out = revoke(&server_root, &server_config, &id, None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let by_id: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(by_id["host_id"], id.as_str());
    assert_eq!(by_id["newly_revoked"], false);
    // SPEC §14: an unknown host is a typed `not_found`.
    let out = revoke(&server_root, &server_config, "no-such-host", None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not_found"), "{stderr}");
    // Still out after a server restart: revocation is durable.
    server.stop();
    server = Service::start(&server_root, "server", &server_config);
    for _ in 0..20 {
        let listed = hosts(&server_root, &server_config, false, 1);
        assert_eq!(listed["hosts"][0]["revoked"], true);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    host.stop();
    server.stop();
}

// Test hygiene for the role-driving suites (support::process). T33: a role and
// anything it forked into its process group are gone when the test's guard
// drops, even though the grandchild was never known to the test.
#[test]
fn a_guarded_role_takes_its_process_group_with_it() {
    use std::io::BufRead as _;
    let mut role = Guarded::spawn(
        Command::new("sh")
            .args(["-c", "sleep 60 & echo $!; wait"])
            .stdout(std::process::Stdio::piped()),
    );
    let mut line = String::new();
    std::io::BufReader::new(role.child().stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let grandchild: i32 = line.trim().parse().unwrap();
    assert!(Path::new(&format!("/proc/{grandchild}")).exists());
    drop(role);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
        .is_ok_and(|stat| !stat.contains(") Z "))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the group outlived its guard"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

// Test hygiene: a start that must refuse but keeps running fails its test
// within the bound instead of hanging the suite, and is killed.
#[test]
fn a_refusal_that_never_exits_fails_within_its_bound() {
    let hung = std::panic::catch_unwind(|| {
        output_within(
            Command::new("sleep").arg("60"),
            std::time::Duration::from_millis(300),
        )
    });
    assert!(hung.is_err());
}

// Test hygiene: ports handed out for role listeners are distinct, free when
// chosen, and below the kernel's ephemeral range, where no outbound
// connection of a parallel test can take one before the role binds it.
#[test]
fn test_ports_avoid_the_ephemeral_range_and_never_repeat() {
    let low: u16 = fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..50 {
        for port in free_ports(3, false) {
            assert!(port < low, "{port} is in the ephemeral range from {low}");
            assert!(seen.insert(port), "{port} handed out twice");
        }
    }
    let run = free_ports(4, true);
    assert!(run.windows(2).all(|pair| pair[1] == pair[0] + 1), "{run:?}");
}

// T37 (ADR 0018 §3): a started host serves an owner-only control socket that
// answers `list`, and the server has a retirement service installed.
#[test]
fn a_started_host_serves_its_control_socket() {
    use std::os::unix::fs::PermissionsExt;
    let temp = root();
    let (mut server, server_root, server_config, host_root, host_config) =
        enrolled_server(temp.path(), "socket-spark");
    let mut host = Service::start(&host_root, "host", &host_config);
    hosts(&server_root, &server_config, true, 1);
    let state: serde_json::Value =
        keystone_config::parse_document(&std::fs::read_to_string(&host_config).unwrap()).unwrap();
    let socket = Path::new(state["state_dir"].as_str().unwrap()).join("control.sock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let list = || {
        runtime
            .block_on(keystone_agent::control_socket::request(
                &socket,
                &keystone_agent::control_socket::ControlRequest::List,
                std::time::Duration::from_secs(5),
            ))
            .unwrap()
    };
    // The session may still be reconciling when the host is first listed.
    let mut reply = list();
    while reply["connected"] != true && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        reply = list();
    }
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["connected"], true, "{reply}");
    assert_eq!(reply["live_profile_update"], true, "{reply}");
    host.stop();
    // The role removes its socket when it stops.
    assert!(!socket.exists());
    server.stop();
}

// T03 T26 (ADR 0019, discrete GPU design §2): a host whose document declares
// a device domain its GPUs cannot back refuses to start, exit 2, with
// `device_policy_mismatch` naming the domain, before anything else (no
// enrollment is looked at, nothing connects). `gpu7` is backed by no GPU on
// any machine this suite runs on: a host without a GPU, with a unified GPU,
// or with fewer than eight discrete GPUs all refuse it.
#[test]
fn a_host_whose_device_domain_no_gpu_backs_refuses_to_start() {
    let temp = root();
    let state = temp.path().join("host-state");
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut host = golden["input"]["host"].clone();
    host["state_dir"] = serde_json::json!(state);
    host["identity_dir"] = serde_json::json!(state.join("identity"));
    host["model_store"]["path"] = serde_json::json!(temp.path().join("models"));
    host["runtime_profiles"] = serde_json::json!({});
    host["resource_policy"]["domains"] = serde_json::json!({
        "system": {"memory": "distinct", "managed_limit": "8GiB", "free_reserve": "1GiB"},
        "gpu7": {"memory": "device", "device": "gpu7", "managed_limit": "14GiB",
                 "free_reserve": "1GiB"}
    });
    host["resource_policy"]["devices"] =
        serde_json::json!({"gpu7": {"domain": "gpu7", "sharing": "shared"}});
    let config = temp.path().join("host.yaml");
    fs::write(&config, host.to_string()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let refused = refused_start(
        &state,
        &["start", "host", "--config", config.to_str().unwrap()],
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("device_policy_mismatch: gpu7"), "{stderr}");
    assert!(!stderr.contains("join host"), "{stderr}");
}

// T03 T26 (issue 384): a host whose document declares a device domain, started
// where `nvidia-smi` gives no usable reading, asks again for its bounded time
// and then refuses `device_unobserved`, exit 4 (which the units restart), not
// as a machine with no GPU (exit 2, never restarted). The document is the one
// `init host` generated on a machine with a card, as written: it states no
// `model_store`, which the resolved policy needs, and the declaration is found
// all the same. The refusal comes under identity custody and before anything
// else is written: all that is left is the identity directory and its lock.
// The reading is a pinned malformed one (a failed run) and the retry window is
// shortened by the debug-only test setting, so nothing here waits.
#[test]
fn a_host_that_declares_a_device_domain_and_cannot_read_its_gpus_refuses_untouched() {
    let temp = root();
    let state = temp.path().join("host-state");
    let card =
        "0, GPU-00000000-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 1536, 14840";
    let output = temp.path().join("generated.json");
    let initialized = output_within(
        support::keystone()
            .args(["init", "host", "--output", output.to_str().unwrap()])
            .env("KEYSTONE_STATE_DIR", temp.path().join("template-state"))
            .env(keystone_agent::gpu_memory::TEST_PINNED_GPU_ENV, card),
        REFUSAL_BOUND,
    );
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let mut host: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
    assert!(
        host["resource_policy"]["domains"]["gpu0"]["memory"] == "device"
            && host.get("model_store").is_none(),
        "the generated document declares a card and no model_store: {host}"
    );
    host["state_dir"] = serde_json::json!(state);
    host["identity_dir"] = serde_json::json!(state.join("identity"));
    let config = temp.path().join("host.json");
    fs::write(&config, host.to_string()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let refused = output_within(
        support::keystone()
            .args(["start", "host", "--config", config.to_str().unwrap()])
            .env("KEYSTONE_STATE_DIR", &state)
            .env(
                keystone_agent::gpu_memory::TEST_PINNED_GPU_ENV,
                "not a gpu row",
            )
            .env(
                keystone_agent::gpu_memory::TEST_BOOT_RETRY_WINDOW_MS_ENV,
                "200",
            )
            .env_remove("KEYSTONE_VLLM_BIN")
            .env_remove("KEYSTONE_SGLANG_BIN"),
        REFUSAL_BOUND,
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(4), "{stderr}");
    assert!(stderr.contains("device_unobserved"), "{stderr}");
    assert!(stderr.contains("nvidia-smi"), "{stderr}");
    fn listing(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            out.push(path.strip_prefix(root).unwrap().display().to_string());
            if path.is_dir() {
                listing(&path, root, out);
            }
        }
    }
    let mut left = Vec::new();
    listing(&state, &state, &mut left);
    left.sort();
    assert_eq!(
        left,
        ["identity", "identity/identity.lock"],
        "a refused host start left more than the identity lock"
    );
}

/// A host document `init host` wrote, repointed at `state` (a directory that
/// need not exist), as JSON the tests can edit.
fn generated_host_document(temp: &Path, state: &Path) -> serde_json::Value {
    let output = temp.join("generated.json");
    let template = temp.join("template-state");
    let initialized = cli(
        &template,
        &["init", "host", "--output", output.to_str().unwrap()],
    );
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
    document["state_dir"] = serde_json::json!(state);
    document["identity_dir"] = serde_json::json!(state.join("identity"));
    document
}

// T03 (SPEC §15.3): an invalid host document or queue bound is refused before
// identity custody, so a state directory that does not exist is not created;
// an invalid document names its path, and a queue bound names its field.
#[test]
fn an_invalid_host_document_is_refused_before_identity_custody() {
    for (case, expected) in [
        (
            "load_report_interval",
            "Invalid host configuration at load_report_interval",
        ),
        ("queue", "given 16385; allowed range: 1 to 16384"),
    ] {
        let temp = root();
        let state = temp.path().join("host-state");
        let mut document = generated_host_document(temp.path(), &state);
        if case == "queue" {
            document["resource_policy"]["queue"]["max_pending_total"] = serde_json::json!(16385);
        } else {
            document[case] = serde_json::json!("6s");
        }
        let config = temp.path().join("host.json");
        fs::write(&config, document.to_string()).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let refused = refused_start(
            &state,
            &["start", "host", "--config", config.to_str().unwrap()],
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{case}: {stderr}");
        assert!(stderr.contains(expected), "{case}: {stderr}");
        if case != "queue" {
            assert!(
                stderr.contains(&config.display().to_string()),
                "{case}: {stderr}"
            );
        }
        assert!(!state.exists(), "{case}: custody created {state:?}");
    }
}

// T04 (SPEC §§4.1, 13.1): a second server is still refused by its identity
// lock, with the identity message and the old exit, and writes nothing.
#[test]
fn a_losing_server_start_names_the_identity_in_use() {
    let temp = root();
    let state = temp.path().join("server-state");
    let initialized = cli(&state, &["init", "server"]);
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let owner =
        keystone_agent::identity_storage::IdentityDirectory::open(&state.join("identity")).unwrap();
    let refused = refused_start(&state, &["start", "server"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("Server identity refused:"), "{stderr}");
    assert!(
        stderr.contains("is in use by another keystone process"),
        "{stderr}"
    );
    assert!(!state.join("controller.lock").exists());
    drop(owner);
}

// SPEC §15.2 / T02 T03: first-run root refusal keeps its original text and
// never changes the root's permissions or creates controller/identity state.
#[test]
fn first_server_start_keeps_the_specific_unsafe_root_refusal() {
    let temp = root();
    for mode in [0o755, 0o777] {
        let state = temp.path().join(format!("server-{mode:o}"));
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(mode)).unwrap();
        let refused = refused_start(&state, &["start", "server"]);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("Existing role state directory is unsafe; no permissions were changed"),
            "{stderr}"
        );
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            mode
        );
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }
}

// T02 T04 (SPEC §§4.1, 13.1, ADR 0018 A4): `join host` copies the legacy
// registration files only while it holds the identity lock; a loser leaves
// the state registry untouched, and the owner still migrates once.
#[test]
fn join_host_migrates_registrations_only_under_identity_custody() {
    let temp = root();
    let state = temp.path().join("host-state");
    let config = temp.path().join("host.yaml");
    let initialized = cli(
        &state,
        &["init", "host", "--output", config.to_str().unwrap()],
    );
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let legacy = temp.path().join("engines.yaml");
    fs::write(
        &legacy,
        "# keystone-document-revision: 7\nschema_version: 1\nkind: engines\nruntime_profiles: {}\n",
    )
    .unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
    let invitation = temp.path().join("host.join");
    fs::write(
        &invitation,
        serde_json::json!({
            "version": 1,
            "server_address": "127.0.0.1:1",
            "control_address": "127.0.0.1:1",
            "server_ca": "-",
            "invitation_id": "-",
            "invitation_secret": "-",
            "host_name": "late",
            "expires_unix": 0
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(&invitation, fs::Permissions::from_mode(0o600)).unwrap();
    let join = || {
        cli(
            &state,
            &[
                "join",
                "host",
                "--join-file",
                invitation.to_str().unwrap(),
                "--config",
                config.to_str().unwrap(),
            ],
        )
    };
    let owner =
        keystone_agent::identity_storage::IdentityDirectory::open(&state.join("identity")).unwrap();
    let refused = join();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(stderr.contains("Host identity refused:"), "{stderr}");
    assert!(
        stderr.contains("is in use by another keystone process"),
        "{stderr}"
    );
    assert!(!state.join("engines.yaml").exists());
    assert!(!state.join("engines.yaml.lock").exists());
    drop(owner);
    // Without the competing owner the join reaches (and fails) enrollment, but
    // only after the one-time copy.
    assert!(!join().status.success());
    assert_eq!(
        fs::read(state.join("engines.yaml")).unwrap(),
        fs::read(&legacy).unwrap()
    );
}
