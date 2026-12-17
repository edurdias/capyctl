use super::*;
use std::process::Command;

#[path = "startup.rs"]
mod startup;

fn document(parent: &Path, value: &Value) -> PathBuf {
    let path = parent.join("role.yaml");
    file(&path, value.to_string());
    path
}

fn standalone() -> Value {
    serde_json::json!({
        "schema_version": 1, "kind": "standalone", "name": "local",
        "server": {"name": "local"},
        "host": {"name": "local", "runtime_profiles": {}}
    })
}

fn invocation(parent: &Path, root: &Path, config: &Path, role: &str) -> Command {
    let mut command = support::keystone();
    command
        .args(["preflight", "--role", role, "--state-dir"])
        .arg(root)
        .arg("--config")
        .arg(config)
        .args(["--format", "json"])
        .env("HOME", parent)
        .env("XDG_CONFIG_HOME", parent.join("legacy"))
        .env("TMPDIR", parent.join("must-not-create-temp"));
    command
}

fn checked_invocation(parent: &Path, command: &mut Command) -> (Value, i32) {
    let before = tree(parent);
    let output = command.output().unwrap();
    assert_eq!(
        tree(parent),
        before,
        "preflight changed the complete parent tree or access metadata"
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stdout)));
    assert_eq!(value["access"]["atime_preserved"], true, "{value}");
    (value, output.status.code().unwrap())
}

fn configuration_valid(value: &Value) -> bool {
    value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["code"] == "configuration_valid")
}

fn invalid_field(value: &Value, field: &str) {
    let refusal = value["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|refusal| refusal["code"] == "invalid_config")
        .unwrap_or_else(|| panic!("missing invalid_config: {value}"));
    assert!(
        refusal["detail"]
            .as_str()
            .unwrap()
            .starts_with(&format!("role document is invalid at {field} (")),
        "{value}"
    );
}

#[test]
fn explicit_first_credentials_allow_only_the_expected_root_repair() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
    let config = document(parent.path(), &standalone());
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &config, "standalone"),
    );
    determinate_exit(&value, status);
    assert!(value["path"]["would_repair_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|repair| repair["current_mode"] == "0770" && repair["required_mode"] == "0700"));
    mkdir(&root.join("identity"));
    file(&root.join("identity/credentials"), b"existing credentials");
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &config, "standalone"),
    );
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "invalid_config"));
}

#[test]
fn server_does_not_predict_standalone_permission_repairs() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let path = root.join("srv.sqlite3");
    database(&path, keystone_store::migrations::latest_version(), true);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let config = parent.path().join("server.yaml");
    file(
        &config,
        keystone_config::remote_roles::ServerConfig::template(&root),
    );
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &config, "server"),
    );
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "invalid_config"));
    assert_eq!(
        value["path"]["would_repair_permissions"],
        serde_json::json!([])
    );
}

#[test]
fn standalone_runtime_bounds_are_checked_without_changing_aged_metadata() {
    for (section, field, value) in [
        (
            "server",
            "server.switching.drain_timeout",
            serde_json::json!({"switching": {"drain_timeout": "0s"}}),
        ),
        (
            "server",
            "server.switching.drain_timeout",
            serde_json::json!({"switching": {"drain_timeout": "601s"}}),
        ),
        (
            "server",
            "server.lifecycle_defaults.ready_idle_timeout",
            serde_json::json!({"lifecycle_defaults": {"ready_idle_timeout": "0s"}}),
        ),
        (
            "server",
            "server.lifecycle_defaults.parked_idle_timeout",
            serde_json::json!({"lifecycle_defaults": {"parked_idle_timeout": "169h"}}),
        ),
        (
            "server",
            "server.observability.timing_header",
            serde_json::json!({"observability": {"timing_header": "not-a-boolean"}}),
        ),
        (
            "server",
            "server.groups.stall_timeout",
            serde_json::json!({"groups": {"stall_timeout": "0s"}}),
        ),
        (
            "server",
            "server.observability.tracing.sample_ratio",
            serde_json::json!({"observability": {"tracing": {"sample_ratio": 2}}}),
        ),
        (
            "shutdown",
            "shutdown.drain_timeout",
            serde_json::json!({"drain_timeout": "601s"}),
        ),
    ] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let mut config = standalone();
        config[section] = value;
        let path = document(parent.path(), &config);
        age_access(&path);
        age_access(parent.path());
        let (value, status) = checked(parent.path(), &root, &["--config", path.to_str().unwrap()]);
        assert_eq!(status, 2, "{config}: {value}");
        invalid_field(&value, field);
        assert!(!configuration_valid(&value), "{value}");
    }
}

#[test]
fn zero_shutdown_and_runtime_boundary_values_remain_valid() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["shutdown"] = serde_json::json!({"drain_timeout": "0s"});
    config["server"] = serde_json::json!({
        "switching": {"drain_timeout": "1s"},
        "lifecycle_defaults": {"ready_idle_timeout": "1s", "parked_idle_timeout": "168h"},
        "observability": {"timing_header": true}
    });
    let path = document(parent.path(), &config);
    let (value, status) = checked(parent.path(), &root, &["--config", path.to_str().unwrap()]);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

#[test]
fn environment_overrides_yaml_and_last_cli_set_overrides_environment() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["server"]["switching"] = serde_json::json!({"drain_timeout": "0s"});
    let path = document(parent.path(), &config);
    age_access(&path);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    command.env("KEYSTONE_SET__SERVER__SWITCHING__DRAIN_TIMEOUT", "2s");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
    command.env("KEYSTONE_SET__SERVER__SWITCHING__DRAIN_TIMEOUT", "0s");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.switching.drain_timeout");
    command.args([
        "--set",
        "server.switching.drain_timeout=0s",
        "--set",
        "server.switching.drain_timeout=3s",
    ]);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

#[test]
fn standalone_generic_state_changes_cannot_escape_the_selected_root() {
    for field in ["SERVER", "HOST"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let other = parent.path().join("other");
        let path = document(parent.path(), &standalone());
        let mut command = invocation(parent.path(), &root, &path, "standalone");
        command.env(format!("KEYSTONE_SET__{field}__STATE_DIR"), &other);
        let (value, status) = checked_invocation(parent.path(), &mut command);
        assert_eq!(status, 2, "{value}");
        assert!(code(&value, "invalid_config"));
        command
            .env_remove(format!("KEYSTONE_SET__{field}__STATE_DIR"))
            .arg("--set")
            .arg(format!(
                "{}.state_dir={}",
                field.to_lowercase(),
                other.display()
            ));
        let (value, status) = checked_invocation(parent.path(), &mut command);
        assert_eq!(status, 2, "{value}");
        assert!(code(&value, "invalid_config"));
    }
}

#[test]
fn explicit_state_root_wins_over_named_environment_and_document_but_must_agree_with_set() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["state_dir"] = Value::from(parent.path().join("document-root").to_str().unwrap());
    config["server"]["state_dir"] = Value::from(root.join("server").to_str().unwrap());
    config["host"]["state_dir"] = Value::from(root.join("host").to_str().unwrap());
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    command.env("KEYSTONE_STATE_DIR", parent.path().join("environment-root"));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    assert_eq!(value["state_dir"], root.to_str().unwrap());
    determinate_exit(&value, status);
    command.env(
        "KEYSTONE_SET__STATE_DIR",
        parent.path().join("generic-root"),
    );
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "invalid_config"));
    command
        .arg("--set")
        .arg(format!("state_dir={}", root.display()));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

#[test]
fn server_configuration_uses_the_same_generic_override_precedence() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("identity"));
    let config: Value =
        serde_json::from_str(&keystone_config::remote_roles::ServerConfig::template(
            &parent.path().join("document-state"),
        ))
        .unwrap();
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "server");
    command.env("KEYSTONE_SET__SWITCHING__DRAIN_TIMEOUT", "0s");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "switching.drain_timeout");
    command.args(["--set", "switching.drain_timeout=2s"]);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

#[test]
fn invalid_override_diagnostics_do_not_echo_values() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let path = document(parent.path(), &standalone());
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    let sensitive = "credential-bearing-invalid-value";
    command.env(
        "KEYSTONE_SET__SERVER__OBSERVABILITY__TIMING_HEADER",
        sensitive,
    );
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.observability.timing_header");
    assert!(!value.to_string().contains(sensitive));
}

#[test]
fn invalid_runtime_overrides_are_refused_even_when_defaults_would_be_generated() {
    for (key, setting, field) in [
        (
            "KEYSTONE_SET__SERVER__SWITCHING__DRAIN_TIMEOUT",
            "0s",
            "server.switching.drain_timeout",
        ),
        (
            "KEYSTONE_SET__SERVER__OBSERVABILITY__TIMING_HEADER",
            "invalid",
            "server.observability.timing_header",
        ),
        (
            "KEYSTONE_GROUP_STALL_TIMEOUT",
            "0s",
            "server.groups.stall_timeout",
        ),
    ] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let mut command = support::keystone();
        command
            .args(["preflight", "--role", "standalone", "--state-dir"])
            .arg(&root)
            .args(["--format", "json"])
            .env("HOME", parent.path())
            .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
            .env("TMPDIR", parent.path().join("must-not-create-temp"))
            .env(key, setting);
        let (value, status) = checked_invocation(parent.path(), &mut command);
        assert_eq!(status, 2, "{key}: {value}");
        invalid_field(&value, field);
        assert!(!root.exists(), "preflight generated startup state");
    }
}

#[test]
fn named_listener_overrides_are_validated_without_opening_tracing_credentials() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let credentials = parent.path().join("collector-headers");
    file(&credentials, b"this must never be read by preflight");
    age_access(&credentials);
    let mut config = standalone();
    config["server"]["observability"] = serde_json::json!({
        "tracing": {"endpoint": "http://127.0.0.1:4318", "headers_file": credentials}
    });
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
    command.env("KEYSTONE_INFERENCE_ADDR", "not-an-address");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.listeners.inference.bind");
    command
        .env_remove("KEYSTONE_INFERENCE_ADDR")
        .env("KEYSTONE_INFERENCE_AUTH", "invalid");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.listeners.inference.authentication");
}

// T01 T03 T37: named configuration follows startup's environment/CLI
// precedence without opening any unselected role document.
#[test]
fn config_environment_is_used_unless_explicit_config_wins() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut invalid = standalone();
    invalid["server"]["switching"] = serde_json::json!({"drain_timeout": "0s"});
    let environment = document(parent.path(), &invalid);
    let explicit = parent.path().join("explicit.yaml");
    file(&explicit, standalone().to_string());
    age_access(&environment);
    age_access(&explicit);
    age_access(parent.path());
    let mut command = support::keystone();
    command
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(&root)
        .args(["--format", "json"])
        .env("KEYSTONE_CONFIG", &environment)
        .env("HOME", parent.path())
        .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
        .env("TMPDIR", parent.path().join("must-not-create-temp"));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.switching.drain_timeout");
    command.env("KEYSTONE_CONFIG", &explicit);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
    command.env("KEYSTONE_CONFIG", &environment);
    command.arg("--config").arg(&explicit);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

// T01 T03 T33 T37: relative paths use startup's lexical resolver, not a
// filesystem canonicalization that could follow symbolic links.
#[test]
fn relative_paths_on_current_stores_resolve_without_access_changes() {
    for role in ["standalone", "server"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let config = if role == "standalone" {
            standalone()
        } else {
            serde_json::from_str(&keystone_config::remote_roles::ServerConfig::template(
                &root,
            ))
            .unwrap()
        };
        let path = document(parent.path(), &config);
        let database_path = if role == "standalone" {
            root.join("server/srv.sqlite3")
        } else {
            root.join("srv.sqlite3")
        };
        let current = keystone_store::migrations::latest_version();
        database(&database_path, current, true);
        if role == "server" {
            mkdir(&root.join("identity"));
        }
        Connection::open(&database_path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
        for entry in [&path, &database_path, parent.path()] {
            age_access(entry);
        }
        let mut command = support::keystone();
        command
            .current_dir(parent.path())
            .args([
                "preflight",
                "--role",
                role,
                "--state-dir",
                "state",
                "--config",
                "role.yaml",
                "--format",
                "json",
            ])
            .env("HOME", parent.path())
            .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
            .env("TMPDIR", parent.path().join("must-not-create-temp"));
        let (value, status) = checked_invocation(parent.path(), &mut command);
        assert!(configuration_valid(&value), "{value}");
        assert_eq!(value["state_dir"], root.to_str().unwrap());
        if !inspection_visible(&value, status) {
            continue;
        }
        assert_eq!(value["store"]["stamp"], current);
        assert_eq!(value["store"]["compatibility"], "compatible");
        assert_eq!(value["store"]["read_basis"], "immutable_main");
        assert_eq!(
            value["store"]["path"],
            if role == "standalone" {
                root.join("server/srv.sqlite3")
            } else {
                root.join("srv.sqlite3")
            }
            .to_str()
            .unwrap()
        );
        determinate_exit(&value, status);
    }
}

// T01 T03: an empty named-config environment is absent, as it is at start.
#[test]
fn empty_config_environment_uses_implicit_defaults() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut command = support::keystone();
    command
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(&root)
        .arg("--json")
        .env("KEYSTONE_CONFIG", "")
        .env("HOME", parent.path())
        .env("XDG_CONFIG_HOME", parent.path().join("legacy"));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["code"] == "configuration_would_generate"));
    determinate_exit(&value, status);
}

// T03: startup validates the saved standalone document before overrides.
#[test]
fn overrides_cannot_repair_an_invalid_saved_document() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["server"]["switching"] = serde_json::json!({"drain_timeout": "not-a-duration"});
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    command.args(["--set", "server.switching.drain_timeout=2s"]);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "invalid_config"));
}

// T03 T37: server bootstrap and initialized-state checks are distinct.
#[test]
fn server_missing_named_state_and_existing_implicit_identity_are_refused() {
    let parent = fixture!();
    let root = parent.path().join("state");
    let path = parent.path().join("server.yaml");
    file(
        &path,
        keystone_config::remote_roles::ServerConfig::template(&root),
    );
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &path, "server"),
    );
    assert_eq!(status, 2, "{value}");
    assert_eq!(value["path"]["safe"], false);
    assert!(code(&value, "invalid_config"));
    mkdir(&root.join("identity"));
    file(&root.join("identity/server-credentials.json"), b"not read");
    let mut command = support::keystone();
    command
        .args(["preflight", "--role", "server", "--state-dir"])
        .arg(&root)
        .arg("--json")
        .env("HOME", parent.path());
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    assert!(value["refusals"].as_array().unwrap().iter().any(|refusal| {
        refusal["code"] == "invalid_config"
            && refusal["detail"] == "Server identity already exists; use its saved configuration"
    }));
}

// T03 T37: unused registrations cannot refuse a server or require a legacy copy.
#[test]
fn unused_registration_links_do_not_make_copy_predictions_unknown() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root.join("identity"));
    let server = parent.path().join("server.yaml");
    file(
        &server,
        keystone_config::remote_roles::ServerConfig::template(&root),
    );
    for name in ["engines.yaml", "custom-engines.yaml"] {
        std::os::unix::fs::symlink(parent.path().join("missing"), root.join(name)).unwrap();
    }
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &server, "server"),
    );
    assert!(!code(&value, "registration_presence_unknown"), "{value}");
    assert_eq!(value["registrations"][0]["would_copy"], false);
    determinate_exit(&value, status);
    for name in ["engines.yaml", "custom-engines.yaml"] {
        fs::remove_file(root.join(name)).unwrap();
        file(&root.join(name), b"not read");
        std::os::unix::fs::symlink(parent.path().join("missing"), parent.path().join(name))
            .unwrap();
    }
    let config = document(parent.path(), &standalone());
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &config, "standalone"),
    );
    assert!(!code(&value, "registration_presence_unknown"), "{value}");
    assert_eq!(value["registrations"][0]["legacy_exists"], Value::Null);
    assert_eq!(value["registrations"][0]["would_copy"], false);
    determinate_exit(&value, status);
}

fn compare_start(
    parent: &Path,
    root: &Path,
    role: &str,
    config: Option<&Path>,
    expected: i32,
    expected_code: Option<&str>,
    snapshot: &startup::Snapshot,
) -> Option<Value> {
    let before = snapshot.read();
    let mut preflight = startup::invocation(parent, root, role);
    preflight
        .args(["preflight", "--role", role, "--state-dir"])
        .arg(root)
        .args(["--format", "json"]);
    if let Some(config) = config {
        preflight.env("KEYSTONE_CONFIG", config);
    }
    let output = preflight.output().unwrap();
    assert_eq!(
        snapshot.read(),
        before,
        "preflight changed the complete fixture"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1, "{value}");
    assert_eq!(value["access"]["atime_preserved"], true, "{value}");
    if expected != 2 && !complete_visibility() && output.status.code() == Some(28) {
        assert_eq!(output.status.code(), Some(28), "{value}");
        assert_eq!(value["verdict"], "unavailable", "{value}");
        eprintln!("SKIP startup parity: ownership cannot be determined in this environment");
        return None;
    }
    assert_eq!(output.status.code(), Some(expected), "{value}");
    assert_eq!(
        value["verdict"],
        if expected == 0 { "accepted" } else { "refused" },
        "{value}"
    );
    if let Some(code_name) = expected_code {
        assert!(code(&value, code_name), "{value}");
    }
    let predictions = startup::predictions(&value);
    if expected != 0 {
        assert!(
            predictions.0.is_empty(),
            "unreached creation predicted: {value}"
        );
        assert!(
            predictions.1.is_empty(),
            "unreached repair predicted: {value}"
        );
    }
    let mut start = startup::invocation(parent, root, role);
    if let Some(config) = config {
        start.env("KEYSTONE_CONFIG", config);
    }
    startup::run(&mut start, role, expected, expected_code);
    if expected == 0 {
        startup::check_results(predictions);
    } else if expected == 2 {
        startup::assert_no_startup_writes(&before, &snapshot.read());
    }
    Some(value)
}

// T03 T37: document type is a startup configuration refusal, not an I/O fault
// inside inspection. The preflight snapshot must remain completely unchanged.
#[test]
fn directory_role_documents_match_actual_start_invalid_config() {
    for role in ["standalone", "server"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        let config = parent.path().join("role-directory");
        mkdir(&config);
        age_access(&config);
        age_access(parent.path());
        let (value, status) = checked_invocation(
            parent.path(),
            &mut invocation(parent.path(), &root, &config, role),
        );
        assert_eq!(status, 2, "{value}");
        assert_eq!(value["verdict"], "refused", "{value}");
        assert_eq!(value["code"], "invalid_config", "{value}");
        assert!(code(&value, "invalid_config"), "{value}");
        startup::run(
            startup::invocation(parent.path(), &root, role).env("KEYSTONE_CONFIG", &config),
            role,
            2,
            Some("invalid_config"),
        );
    }
}

// T01 T03 T37: predictions are checked against a real role, not another
// invocation of a validator. Both commands see the same initially absent root.
#[test]
fn standalone_and_server_fresh_start_materialize_every_predicted_path() {
    for role in ["standalone", "server"] {
        let parent = fixture!();
        let root = parent.path().join("missing/state");
        age_access(parent.path());
        let snapshot = startup::Snapshot::open(parent.path());
        if let Some(value) = compare_start(parent.path(), &root, role, None, 0, None, &snapshot) {
            assert!(!value["path"]["would_need_creation"]
                .as_array()
                .unwrap()
                .is_empty());
            assert!(root
                .join(if role == "standalone" {
                    "server/srv.sqlite3"
                } else {
                    "srv.sqlite3"
                })
                .is_file());
        }
    }
}

// T03 T37: implicit server bootstrap must not borrow standalone's repair
// exception for an existing root, even when no store or identity exists yet.
#[test]
fn existing_loose_server_root_is_refused_by_preflight_and_start_without_repairs() {
    let parent = fixture!();
    let root = parent.path().join("state");
    mkdir(&root);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    age_access(&root);
    age_access(parent.path());
    let snapshot = startup::Snapshot::open(parent.path());
    let _ = compare_start(
        parent.path(),
        &root,
        "server",
        None,
        2,
        Some("invalid_config"),
        &snapshot,
    );
}

// T03 T37: compare an actual owner-permission failure. Privileged root can
// create through 0500 on the strict server path, so it is not that fixture.
#[test]
fn absent_roots_under_unwritable_parent_have_the_same_startup_refusal() {
    for role in ["standalone", "server"] {
        let parent = fixture!();
        let blocked = parent.path().join("blocked");
        mkdir(&blocked);
        age_access(&blocked);
        let snapshot = startup::Snapshot::open(parent.path());
        let _mode = startup::restrict(&blocked, 0o500);
        if role == "server"
            && nix::unistd::geteuid().is_root()
            && nix::unistd::faccessat(
                None,
                &blocked,
                nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK,
                nix::fcntl::AtFlags::AT_EACCESS,
            )
            .is_ok()
        {
            eprintln!("SKIP server unwritable-parent fixture: effective root can create here");
            continue;
        }
        let root = blocked.join("missing/state");
        let _ = compare_start(
            parent.path(),
            &root,
            role,
            None,
            2,
            Some("invalid_config"),
            &snapshot,
        );
    }
}

// T01 T03 T04 T37: PR369's pre-lock search/write rules distinguish the root
// from the lock's own directory, and distinguish retained from absent locks.
#[test]
fn prepared_standalone_restricted_directories_match_actual_start() {
    for directory in ["root", "server"] {
        for mode in [0o500, 0o600, 0o300] {
            for lock_present in [false, true] {
                let parent = fixture!();
                let root = parent.path().join("state");
                startup::run(
                    &mut startup::invocation(parent.path(), &root, "standalone"),
                    "standalone",
                    0,
                    None,
                );
                let lock = root.join("server/controller.lock");
                assert!(lock.is_file());
                if !lock_present {
                    fs::remove_file(&lock).unwrap();
                }
                let target = if directory == "root" {
                    root.clone()
                } else {
                    root.join("server")
                };
                age_access(&target);
                let snapshot = startup::Snapshot::open(parent.path());
                let _mode = startup::restrict(&target, mode);
                let accepted =
                    mode != 0o600 && (mode != 0o500 || directory == "root" || lock_present);
                let _ = compare_start(
                    parent.path(),
                    &root,
                    "standalone",
                    None,
                    if accepted { 0 } else { 2 },
                    if accepted {
                        None
                    } else {
                        Some("invalid_config")
                    },
                    &snapshot,
                );
            }
        }
    }
}

// T01 T03 T37: every emitted chmod prediction names a real startup repair.
#[test]
fn normal_standalone_permission_repairs_match_the_roles_actual_chmods() {
    let parent = fixture!();
    let root = parent.path().join("state");
    startup::run(
        &mut startup::invocation(parent.path(), &root, "standalone"),
        "standalone",
        0,
        None,
    );
    let server = root.join("server");
    let store = server.join("srv.sqlite3");
    fs::set_permissions(&server, fs::Permissions::from_mode(0o775)).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o644)).unwrap();
    age_access(&store);
    age_access(parent.path());
    let snapshot = startup::Snapshot::open(parent.path());
    if let Some(value) = compare_start(parent.path(), &root, "standalone", None, 0, None, &snapshot)
    {
        let repairs = value["path"]["would_repair_permissions"]
            .as_array()
            .unwrap();
        for path in [&server, &store] {
            assert!(
                repairs
                    .iter()
                    .any(|repair| repair["path"] == path.to_str().unwrap()),
                "{value}"
            );
        }
        assert_eq!(fs::metadata(server).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::metadata(store).unwrap().mode() & 0o7777, 0o600);
    }
}

// T03 T33 T37: directories at the store path and corrupt SQLite bytes are
// genuine store faults, never configuration refusals or environmental unknowns.
#[test]
fn broken_stores_match_actual_start_internal_code_and_exit() {
    for shape in ["directory", "corrupt"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        mkdir(&root.join("config"));
        mkdir(&root.join("server"));
        file(
            &root.join("config/standalone.yaml"),
            standalone().to_string(),
        );
        let store = root.join("server/srv.sqlite3");
        if shape == "directory" {
            mkdir(&store);
        } else {
            file(&store, vec![0x5a; 8192]);
            age_access(&store);
        }
        let snapshot = startup::Snapshot::open(parent.path());
        let _ = compare_start(
            parent.path(),
            &root,
            "standalone",
            None,
            13,
            Some("internal"),
            &snapshot,
        );
    }
}

// Server preserves its existing controller-state error mapping from merged
// startup. This is not a path-only refusal: a winning start may prepare state.
#[test]
fn server_store_faults_keep_actual_startups_existing_refusal_class() {
    for shape in ["directory", "corrupt"] {
        let parent = fixture!();
        let root = parent.path().join("state");
        startup::run(
            &mut startup::invocation(parent.path(), &root, "server"),
            "server",
            0,
            None,
        );
        let store = root.join("srv.sqlite3");
        // Finish a checkpoint through the real store API before introducing
        // corruption: an original nonempty WAL could still be authoritative.
        drop(keystone_store::Store::open(&store).unwrap());
        let wal = root.join("srv.sqlite3-wal");
        assert!(!wal.exists() || fs::metadata(wal).unwrap().len() == 0);
        if shape == "directory" {
            fs::remove_file(&store).unwrap();
            mkdir(&store);
        } else {
            file(&store, vec![0x5a; 8192]);
            age_access(&store);
        }
        let snapshot = startup::Snapshot::open(parent.path());
        let before = snapshot.read();
        let mut command = startup::invocation(parent.path(), &root, "server");
        command
            .args(["preflight", "--role", "server", "--state-dir"])
            .arg(&root)
            .arg("--json");
        let output = command.output().unwrap();
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(2), "{value}");
        assert_eq!(value["verdict"], "refused");
        assert!(code(&value, "invalid_config"), "{value}");
        assert_eq!(snapshot.read(), before, "preflight changed the fixture");
        startup::run(
            &mut startup::invocation(parent.path(), &root, "server"),
            "server",
            2,
            Some("invalid_config"),
        );
    }
}

// T03 T33 T37: compatibility refusals agree with the actual store-open path.
#[test]
fn incompatible_stores_match_actual_start_code_and_exit() {
    let current = keystone_store::migrations::latest_version();
    for (stamp, lineage) in [(current + 1, true), (current, false)] {
        let parent = fixture!();
        let root = parent.path().join("state");
        mkdir(&root.join("config"));
        file(
            &root.join("config/standalone.yaml"),
            standalone().to_string(),
        );
        database(&root.join("server/srv.sqlite3"), stamp, lineage);
        let snapshot = startup::Snapshot::open(parent.path());
        let _ = compare_start(
            parent.path(),
            &root,
            "standalone",
            None,
            5,
            Some("store_from_newer_version"),
            &snapshot,
        );
    }
}

// T03 T37: only the named non-owner plain-RO fallback may change atime.
// Dropping one capability in the child avoids weakening its whole namespace
// or changing any fixture permissions merely to force the fallback.
#[test]
fn non_owner_plain_read_fallback_reports_the_only_permitted_atime_exception() {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("SKIP non-owner fallback: requires fixture chown and parent CAP_FOWNER");
        return;
    }
    let parent = fixture!();
    let root = parent.path().join("state");
    let config = document(parent.path(), &standalone());
    if let Err(error) = std::os::unix::fs::chown(&config, Some(65534), None) {
        eprintln!("SKIP non-owner fallback: fixture ownership cannot be changed: {error}");
        return;
    }
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    if let Err(error) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW)
        .open(&config)
    {
        eprintln!("SKIP non-owner fallback: parent cannot snapshot without atime changes: {error}");
        return;
    }
    age_access(&config);
    age_access(parent.path());
    let before = tree(parent.path());
    let mut command = invocation(parent.path(), &root, &config, "standalone");
    startup::without_fowner(&mut command);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "SKIP non-owner fallback: capability bounding-set changes are unavailable: {error}"
            );
            return;
        }
        Err(error) => panic!("cannot run non-owner preflight: {error}"),
    };
    assert!(output.stderr.is_empty(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["access"]["atime_preserved"], false, "{value}");
    assert_eq!(
        value["access"]["atime_may_have_changed"],
        serde_json::json!([config]),
        "{value}"
    );
    assert!(
        value["checks"].as_array().unwrap().iter().any(|check| {
            check["code"] == "inspection_atime_may_change"
                && check["detail"]
                    .as_str()
                    .unwrap()
                    .contains(config.to_str().unwrap())
        }),
        "{value}"
    );
    let mut after = tree(parent.path());
    after.get_mut(&config).unwrap().atime = before[&config].atime;
    assert_eq!(
        after, before,
        "fallback changed more than its explicitly listed file atime"
    );
    determinate_exit(&value, output.status.code().unwrap());
}

// T01 T03 T37: first credentials permit standalone, but not server, to
// tighten an existing root. Check the emitted repair against the real chmod.
#[test]
fn first_standalone_start_performs_its_predicted_root_repair() {
    for mode in [0o755, 0o770] {
        let parent = fixture!();
        let root = parent.path().join("state");
        mkdir(&root);
        fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
        age_access(&root);
        age_access(parent.path());
        let snapshot = startup::Snapshot::open(parent.path());
        if let Some(value) =
            compare_start(parent.path(), &root, "standalone", None, 0, None, &snapshot)
        {
            assert!(value["path"]["would_repair_permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|repair| repair["path"] == root.to_str().unwrap()));
            assert_eq!(fs::metadata(&root).unwrap().mode() & 0o7777, 0o700);
        }
    }
}
