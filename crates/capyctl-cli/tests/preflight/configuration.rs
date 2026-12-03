use super::*;
use std::process::Command;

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
    let mut command = support::capyctl();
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
    let value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stdout)));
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
    let parent = fixture();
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
    assert!(code(&value, "unsafe_state_path"));
}

#[test]
fn server_does_not_predict_standalone_permission_repairs() {
    let parent = fixture();
    let root = parent.path().join("state");
    let path = root.join("srv.sqlite3");
    database(&path, 66, true);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let config = parent.path().join("server.yaml");
    file(
        &config,
        capyctl_config::remote_roles::ServerConfig::template(&root),
    );
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &config, "server"),
    );
    assert_eq!(status, 2, "{value}");
    assert!(code(&value, "unsafe_state_path"));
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
        let parent = fixture();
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
    let parent = fixture();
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
    let parent = fixture();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["server"]["switching"] = serde_json::json!({"drain_timeout": "0s"});
    let path = document(parent.path(), &config);
    age_access(&path);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    command.env("CAPYCTL_SET__SERVER__SWITCHING__DRAIN_TIMEOUT", "2s");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
    command.env("CAPYCTL_SET__SERVER__SWITCHING__DRAIN_TIMEOUT", "0s");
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
        let parent = fixture();
        let root = parent.path().join("state");
        let other = parent.path().join("other");
        let path = document(parent.path(), &standalone());
        let mut command = invocation(parent.path(), &root, &path, "standalone");
        command.env(format!("CAPYCTL_SET__{field}__STATE_DIR"), &other);
        let (value, status) = checked_invocation(parent.path(), &mut command);
        assert_eq!(status, 2, "{value}");
        assert!(code(&value, "invalid_config"));
        command
            .env_remove(format!("CAPYCTL_SET__{field}__STATE_DIR"))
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
    let parent = fixture();
    let root = parent.path().join("state");
    let mut config = standalone();
    config["state_dir"] = Value::from(parent.path().join("document-root").to_str().unwrap());
    config["server"]["state_dir"] = Value::from(root.join("server").to_str().unwrap());
    config["host"]["state_dir"] = Value::from(root.join("host").to_str().unwrap());
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    command.env("CAPYCTL_STATE_DIR", parent.path().join("environment-root"));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    assert_eq!(value["state_dir"], root.to_str().unwrap());
    determinate_exit(&value, status);
    command.env("CAPYCTL_SET__STATE_DIR", parent.path().join("generic-root"));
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
    let parent = fixture();
    let root = parent.path().join("state");
    mkdir(&root);
    let config: Value =
        serde_json::from_str(&capyctl_config::remote_roles::ServerConfig::template(
            &parent.path().join("document-state"),
        ))
        .unwrap();
    let path = document(parent.path(), &config);
    let mut command = invocation(parent.path(), &root, &path, "server");
    command.env("CAPYCTL_SET__SWITCHING__DRAIN_TIMEOUT", "0s");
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
    let parent = fixture();
    let root = parent.path().join("state");
    let path = document(parent.path(), &standalone());
    let mut command = invocation(parent.path(), &root, &path, "standalone");
    let sensitive = "credential-bearing-invalid-value";
    command.env(
        "CAPYCTL_SET__SERVER__OBSERVABILITY__TIMING_HEADER",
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
            "CAPYCTL_SET__SERVER__SWITCHING__DRAIN_TIMEOUT",
            "0s",
            "server.switching.drain_timeout",
        ),
        (
            "CAPYCTL_SET__SERVER__OBSERVABILITY__TIMING_HEADER",
            "invalid",
            "server.observability.timing_header",
        ),
        (
            "CAPYCTL_GROUP_STALL_TIMEOUT",
            "0s",
            "server.groups.stall_timeout",
        ),
    ] {
        let parent = fixture();
        let root = parent.path().join("state");
        let mut command = support::capyctl();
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
    let parent = fixture();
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
    command.env("CAPYCTL_INFERENCE_ADDR", "not-an-address");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.listeners.inference.bind");
    command
        .env_remove("CAPYCTL_INFERENCE_ADDR")
        .env("CAPYCTL_INFERENCE_AUTH", "invalid");
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.listeners.inference.authentication");
}

// T01 T03 T37: named configuration follows startup's environment/CLI
// precedence without opening any unselected role document.
#[test]
fn config_environment_is_used_unless_explicit_config_wins() {
    let parent = fixture();
    let root = parent.path().join("state");
    let mut invalid = standalone();
    invalid["server"]["switching"] = serde_json::json!({"drain_timeout": "0s"});
    let environment = document(parent.path(), &invalid);
    let explicit = parent.path().join("explicit.yaml");
    file(&explicit, standalone().to_string());
    age_access(&environment);
    age_access(&explicit);
    age_access(parent.path());
    let mut command = support::capyctl();
    command
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(&root)
        .args(["--format", "json"])
        .env("CAPYCTL_CONFIG", &environment)
        .env("HOME", parent.path())
        .env("XDG_CONFIG_HOME", parent.path().join("legacy"))
        .env("TMPDIR", parent.path().join("must-not-create-temp"));
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert_eq!(status, 2, "{value}");
    invalid_field(&value, "server.switching.drain_timeout");
    command.env("CAPYCTL_CONFIG", &explicit);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
    command.env("CAPYCTL_CONFIG", &environment);
    command.arg("--config").arg(&explicit);
    let (value, status) = checked_invocation(parent.path(), &mut command);
    assert!(configuration_valid(&value), "{value}");
    determinate_exit(&value, status);
}

// T01 T03 T33 T37: relative paths use startup's lexical resolver, not a
// filesystem canonicalization that could follow symbolic links.
#[test]
fn relative_state_and_config_paths_resolve_without_access_changes() {
    for role in ["standalone", "server"] {
        let parent = fixture();
        let root = parent.path().join("state");
        let config = if role == "standalone" {
            standalone()
        } else {
            serde_json::from_str(&capyctl_config::remote_roles::ServerConfig::template(&root))
                .unwrap()
        };
        let path = document(parent.path(), &config);
        let database_path = if role == "standalone" {
            root.join("server/srv.sqlite3")
        } else {
            root.join("srv.sqlite3")
        };
        database(&database_path, 66, true);
        Connection::open(&database_path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
        for entry in [&path, &database_path, parent.path()] {
            age_access(entry);
        }
        let mut command = support::capyctl();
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
        assert_eq!(value["store"]["stamp"], 66);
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
    let parent = fixture();
    let root = parent.path().join("state");
    let mut command = support::capyctl();
    command
        .args(["preflight", "--role", "standalone", "--state-dir"])
        .arg(&root)
        .arg("--json")
        .env("CAPYCTL_CONFIG", "")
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
    let parent = fixture();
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
    let parent = fixture();
    let root = parent.path().join("state");
    let path = parent.path().join("server.yaml");
    file(
        &path,
        capyctl_config::remote_roles::ServerConfig::template(&root),
    );
    let (value, status) = checked_invocation(
        parent.path(),
        &mut invocation(parent.path(), &root, &path, "server"),
    );
    assert_eq!(status, 2, "{value}");
    assert_eq!(value["path"]["safe"], false);
    assert!(code(&value, "unsafe_state_path"));
    mkdir(&root.join("identity"));
    file(&root.join("identity/server-credentials.json"), b"not read");
    let mut command = support::capyctl();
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
    let parent = fixture();
    let root = parent.path().join("state");
    mkdir(&root);
    let server = parent.path().join("server.yaml");
    file(
        &server,
        capyctl_config::remote_roles::ServerConfig::template(&root),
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
