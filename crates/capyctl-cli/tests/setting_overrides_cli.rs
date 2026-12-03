//! Owner decision 2026-09-25: every YAML setting of a role is settable three
//! ways. `--set path=value` on the role starts, `validate config` and `config
//! show`; `CAPYCTL_SET__PATH=value` in the environment; `--set` over
//! `CAPYCTL_SET__…` over the named flag and variable over YAML over the default,
//! a named form and a generic override of one setting agreeing or refusing
//! the start. `config show` prints the effective configuration with each
//! value's source.
//!
//! The start tests here stop at the refusal, before any side effect, and the
//! positive boot runs the Fake installation: nothing here qualifies an engine
//! recipe (SPEC §18).

mod support;

use std::path::Path;
use std::process::Output;

use serde_json::Value;

fn repo(path: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
        .to_string_lossy()
        .into_owned()
}

/// `capyctl <args>` with no CAPYCTL_* variable of the developer's environment.
fn capyctl(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = support::capyctl();
    for (key, _) in std::env::vars() {
        if key.starts_with("CAPYCTL_") || key == "HF_ENDPOINT" {
            command.env_remove(key);
        }
    }
    command.args(args).envs(env.iter().copied());
    command.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
}

fn setting<'a>(shown: &'a Value, path: &str) -> &'a Value {
    shown["settings"]
        .as_array()
        .and_then(|settings| settings.iter().find(|s| s["path"] == path))
        .unwrap_or_else(|| panic!("{path} is not shown: {shown}"))
}

// T03 (owner decision 2026-09-25): `validate config --set` validates the
// document with the setting changed, for every role, and lists the
// overrides; `CAPYCTL_SET__…` applies too.
#[test]
fn validate_config_applies_set_and_env_overrides() {
    for (file, set) in [
        (
            "docs/examples/server.yaml",
            "control.heartbeat_suspend_after=6s",
        ),
        ("docs/examples/host.yaml", "load_report_interval=2s"),
        (
            "docs/examples/standalone.yaml",
            "server.switching.drain_timeout=12s",
        ),
    ] {
        let out = capyctl(
            &[
                "validate",
                "config",
                "--file",
                &repo(file),
                "--set",
                set,
                "--json",
            ],
            &[("CAPYCTL_SET__SHUTDOWN__DRAIN_TIMEOUT", "45s")],
        );
        assert!(out.status.success(), "{file}: {}", said(&out));
        let value = json(&out);
        let applied = value["overrides"].as_array().unwrap();
        let path = set.split_once('=').unwrap().0;
        assert!(
            applied
                .iter()
                .any(|o| o["path"] == path && o["source"] == "set"),
            "{value}"
        );
        assert!(
            applied
                .iter()
                .any(|o| o["path"] == "shutdown.drain_timeout" && o["source"] == "env"),
            "{value}"
        );
    }
}

// T03 (SPEC §15.3): a value of the wrong type, one the role's range refuses,
// an unknown path (with the nearest valid ones) and a secret on the command
// line are refused, naming the override.
#[test]
fn validate_config_refuses_bad_overrides() {
    let server = repo("docs/examples/server.yaml");
    let host = repo("docs/examples/host.yaml");
    for (file, set, expected) in [
        (
            &server,
            "shutdown.drain_timeout=45",
            "set by --set shutdown.drain_timeout",
        ),
        (&server, "shutdown.drain_timeout=601s", "shutdown"),
        (
            &server,
            "shutdown.drain_timout=45s",
            "shutdown.drain_timeout",
        ),
        (&host, "load_report_intervl=1s", "load_report_interval"),
        (
            &host,
            "model_sources.huggingface_token_file=/etc/token",
            "secret",
        ),
    ] {
        let out = capyctl(&["validate", "config", "--file", file, "--set", set], &[]);
        assert_eq!(out.status.code(), Some(2), "{set}: {}", said(&out));
        assert!(said(&out).contains(expected), "{set}: {}", said(&out));
    }
    // A secret may come from the environment.
    let out = capyctl(
        &["validate", "config", "--file", &host],
        &[(
            "CAPYCTL_SET__MODEL_SOURCES__HUGGINGFACE_TOKEN_FILE",
            "/etc/capyctl/hf-token",
        )],
    );
    assert!(out.status.success(), "{}", said(&out));
}

// T03 (owner decision 2026-09-25): `config show` prints each effective value
// with its source, as a table by default and as JSON with --format json.
#[test]
fn config_show_names_each_values_source() {
    let state = tempfile::tempdir().unwrap();
    let root = state.path().to_str().unwrap();
    let args = [
        "--state-dir",
        root,
        "config",
        "show",
        "--set",
        "server.switching.drain_timeout=12s",
    ];
    let env = [
        ("CAPYCTL_SET__SHUTDOWN__DRAIN_TIMEOUT", "45s"),
        ("CAPYCTL_DEEP_PARK", "off"),
        // T14 T37 (ADR 0008 amendment 2026-10-08).
        ("CAPYCTL_MODEL_SOURCES_PLAIN_HTTP", "allowed"),
    ];
    let mut with_json = args.to_vec();
    with_json.extend(["--format", "json"]);
    let out = capyctl(&with_json, &env);
    assert!(out.status.success(), "{}", said(&out));
    let shown = json(&out);
    assert_eq!(shown["role"], "standalone");
    assert_eq!(shown["document"], Value::Null);
    for (path, value, source) in [
        ("server.switching.drain_timeout", "12s", "set"),
        ("shutdown.drain_timeout", "45s", "env"),
        ("host.local_engine.deep_park", "off", "env"),
        ("state_dir", root, "flag"),
        (
            "server.listeners.management.bind",
            "127.0.0.1:7443",
            "default",
        ),
        ("host.model_sources.max_bytes", "500GiB", "default"),
        ("host.model_sources.plain_http", "allowed", "env"),
    ] {
        let found = setting(&shown, path);
        assert_eq!(
            (found["value"].as_str(), found["source"].as_str()),
            (Some(value), Some(source)),
            "{path}"
        );
    }
    // The same, as a table.
    let out = capyctl(&args, &env);
    assert!(out.status.success(), "{}", said(&out));
    let table = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        table.starts_with("standalone (no document; defaults)\n"),
        "{table}"
    );
    assert!(table.contains("SETTING"), "{table}");
    let row = table
        .lines()
        .find(|line| line.starts_with("server.switching.drain_timeout "))
        .unwrap();
    assert!(
        row.contains("12s") && row.trim_end().ends_with("set"),
        "{row}"
    );
    // A named document: its values are `yaml`.
    let out = capyctl(
        &[
            "--config",
            &repo("docs/examples/host.yaml"),
            "config",
            "show",
            "--json",
        ],
        &[],
    );
    assert!(out.status.success(), "{}", said(&out));
    let shown = json(&out);
    assert_eq!(shown["role"], "host");
    assert_eq!(setting(&shown, "model_store.path")["source"], "yaml");
    assert_eq!(
        setting(&shown, "local_engine.deep_park")["source"],
        "default"
    );
}

// T03 (owner decision 2026-09-25): a named flag or variable and a generic
// override of the same setting must agree, or the start is refused before any
// side effect.
#[test]
fn a_named_form_and_a_generic_override_that_disagree_refuse_the_start() {
    let state = support::safe_state_dir();
    let root = state.path().to_str().unwrap();
    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);
    let cases: [Case; 5] = [
        (
            &[
                "start",
                "standalone",
                "--deep-park",
                "on",
                "--set",
                "host.local_engine.deep_park=off",
            ],
            &[],
            "--deep-park",
        ),
        (
            &["start", "standalone"],
            &[
                ("CAPYCTL_ENGINE_PORTS", "9000-9099"),
                (
                    "CAPYCTL_SET__HOST__RESOURCE_POLICY__ENDPOINT_PORT_RANGE__START",
                    "9100",
                ),
            ],
            "CAPYCTL_ENGINE_PORTS",
        ),
        (
            &[
                "start",
                "standalone",
                "--management-listen",
                "127.0.0.1:7601",
                "--set",
                "server.listeners.management.bind=127.0.0.1:7602",
            ],
            &[],
            "--management-listen",
        ),
        (
            &[
                "start",
                "server",
                "--listen",
                "127.0.0.1:9443",
                "--set",
                "listeners.inference.bind=127.0.0.1:9444",
            ],
            &[],
            "--listen",
        ),
        (
            &[
                "start",
                "host",
                "--runtime-dir",
                "/opt/a",
                "--set",
                "runtime_dir=/opt/b",
            ],
            &[],
            "--runtime-dir",
        ),
    ];
    for (args, env, named) in cases {
        let mut full = vec!["--state-dir", root];
        full.extend_from_slice(args);
        let out = capyctl(&full, env);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", said(&out));
        let text = said(&out);
        assert!(
            text.contains("conflict") && text.contains(named),
            "{args:?}: {text}"
        );
    }
    // Nothing was created under the state root.
    assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 0);
}

// T03: an unknown path or a secret refuses a role start with its reason.
#[test]
fn a_bad_override_refuses_a_role_start() {
    let state = support::safe_state_dir();
    let root = state.path().to_str().unwrap();
    for (role, set, expected) in [
        (
            "standalone",
            "shutdown.drain_timout=5s",
            "shutdown.drain_timeout",
        ),
        (
            "standalone",
            "host.model_sources.huggingface_token_file=/x",
            "secret",
        ),
        ("standalone", "shutdown.drain_timeout=601s", "shutdown"),
        ("host", "load_report_intervall=1s", "load_report_interval"),
        (
            "server",
            "control.heartbeat_suspend_afte=5s",
            "control.heartbeat_suspend_after",
        ),
    ] {
        let out = capyctl(&["--state-dir", root, "start", role, "--set", set], &[]);
        assert_ne!(out.status.code(), Some(0), "{set}");
        assert!(said(&out).contains(expected), "{set}: {}", said(&out));
    }
}

// T01 T03 T14: scalar bounds are configuration refusals for every role and
// input source, not deployment faults or conflicts between valid settings.
#[test]
fn role_scalar_bounds_are_invalid_config() {
    for (role, path, value, diagnostic) in [
        (
            "host",
            "resource_policy.queue.max_pending_total",
            "16385",
            "given 16385; allowed range: 1 to 16384",
        ),
        (
            "standalone",
            "host.resource_policy.queue.max_pending_total",
            "16385",
            "given 16385; allowed range: 1 to 16384",
        ),
        (
            "host",
            "resource_policy.queue.request_deadline",
            "12h",
            "given 43200000 ms; allowed range: 1 to 3600000 ms",
        ),
        (
            "standalone",
            "host.resource_policy.queue.request_deadline",
            "12h",
            "given 43200000 ms; allowed range: 1 to 3600000 ms",
        ),
        (
            "server",
            "groups.stall_timeout",
            "3601s",
            "given 3601s; allowed range: 1s to 3600s",
        ),
        (
            "standalone",
            "server.groups.stall_timeout",
            "3601s",
            "given 3601s; allowed range: 1s to 3600s",
        ),
        (
            "server",
            "switching.drain_timeout",
            "601s",
            "given \"601s\"; allowed range: 1s to 600s",
        ),
        (
            "standalone",
            "server.switching.drain_timeout",
            "601s",
            "given \"601s\"; allowed range: 1s to 600s",
        ),
        (
            "host",
            "load_report_interval",
            "6s",
            "given \"6s\"; allowed range: 250ms to 5s",
        ),
    ] {
        for source in ["yaml", "set", "env", "named_env"] {
            if source == "named_env" && !path.contains("groups") {
                continue;
            }
            let temp = support::safe_state_dir();
            let state = temp.path().join("state");
            std::fs::create_dir(&state).unwrap();
            let document = temp.path().join("role.yaml");
            let mut config = role_document(role, &state);
            if source == "yaml" {
                let mut field = &mut config;
                for part in path.split('.') {
                    if field.is_null() {
                        *field = serde_json::json!({});
                    }
                    field = &mut field[part];
                }
                *field = value
                    .parse::<u64>()
                    .map(Value::from)
                    .unwrap_or_else(|_| Value::from(value));
            }
            std::fs::write(&document, serde_json::to_vec(&config).unwrap()).unwrap();
            let set = format!("{path}={value}");
            let env_key = format!("CAPYCTL_SET__{}", path.replace('.', "__").to_uppercase());
            let mut command = support::capyctl();
            command.args([
                "--state-dir",
                state.to_str().unwrap(),
                "start",
                role,
                "--config",
                document.to_str().unwrap(),
                "--json",
            ]);
            if source == "set" {
                command.args(["--set", &set]);
            } else if source == "env" {
                command.env(&env_key, value);
            } else if source == "named_env" {
                command.env("CAPYCTL_GROUP_STALL_TIMEOUT", value);
            }
            let before = state_snapshot(&state);
            let out =
                support::process::output_within(&mut command, std::time::Duration::from_secs(10));
            let context = format!("{role} {source} {path}: {}", said(&out));
            assert_eq!(out.status.code(), Some(2), "{context}");
            let error: Value = serde_json::from_slice(&out.stderr).expect(&context);
            assert_eq!(error["code"], "invalid_config", "{context}");
            let message = error["message"].as_str().expect(&context);
            // Named variables are themselves the diagnostic path; document
            // and generic overrides must retain the complete role field path.
            let field = if source == "named_env" {
                "CAPYCTL_GROUP_STALL_TIMEOUT"
            } else {
                path
            };
            assert!(
                message.contains(&format!("{field}:")) || message.contains(&format!("`{field}`")),
                "missing complete path {field}: {context}"
            );
            assert!(message.contains(diagnostic), "{context}");
            if role == "standalone" && path.starts_with("server.") {
                if source == "set" {
                    assert!(
                        message.contains(&format!("set by --set {set}")),
                        "{context}"
                    );
                } else if source == "env" {
                    assert!(message.contains(&format!("set by {env_key}")), "{context}");
                }
            }
            assert!(!message.contains("deploy:"), "{context}");
            assert!(!message.contains("unsupported combination"), "{context}");
            assert!(!message.contains("unsupported_combination"), "{context}");
            assert_eq!(state_snapshot(&state), before, "{context}");
        }
    }
}

fn role_document(role: &str, state: &Path) -> Value {
    let yaml = std::fs::read_to_string(repo(&format!("docs/examples/{role}.yaml"))).unwrap();
    let mut document = capyctl_config::parse_document(&yaml).unwrap();
    if role == "standalone" {
        for part in ["server", "host"] {
            document[part]["state_dir"] = state.join(part).to_str().unwrap().into();
        }
    } else {
        document["state_dir"] = state.to_str().unwrap().into();
        if role == "host" {
            document["identity_dir"] = state.join("identity").to_str().unwrap().into();
            document["runtime_profiles"] = serde_json::json!({});
        }
    }
    document
}

fn state_snapshot(root: &Path) -> Vec<(std::path::PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;

    fn visit(root: &Path, path: &Path, entries: &mut Vec<(std::path::PathBuf, u32, Vec<u8>)>) {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        let bytes = if metadata.file_type().is_symlink() {
            std::fs::read_link(path)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else if metadata.is_file() {
            std::fs::read(path).unwrap()
        } else {
            Vec::new()
        };
        entries.push((
            path.strip_prefix(root).unwrap().to_owned(),
            metadata.mode(),
            bytes,
        ));
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), entries);
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries.sort();
    entries
}

// T03: an omitted resource policy keeps the legacy host startup path.
#[test]
fn a_host_without_resource_policy_reaches_enrollment() {
    let temp = support::safe_state_dir();
    let state = temp.path().join("state");
    let document = temp.path().join("host.yaml");
    let mut config = role_document("host", &state);
    config.as_object_mut().unwrap().remove("resource_policy");
    std::fs::write(&document, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut command = support::capyctl();
    command.args([
        "--state-dir",
        state.to_str().unwrap(),
        "start",
        "host",
        "--config",
        document.to_str().unwrap(),
        "--json",
    ]);
    let out = support::process::output_within(&mut command, std::time::Duration::from_secs(10));
    let error: Value =
        serde_json::from_slice(&out.stderr).unwrap_or_else(|_| panic!("{}", said(&out)));
    assert_eq!(out.status.code(), Some(2), "{}", said(&out));
    assert_eq!(error["code"], "invalid_config");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("join host"), "{message}");
    assert!(!message.contains("resource_policy"), "{message}");
    assert!(state.join("runtime/.capyctl-managed-runtime").is_file());
}

// T48: a tracing header read failure is operator configuration, before the
// standalone credentials, store or managed runtime are created.
#[test]
fn unreadable_tracing_headers_refuse_without_state_writes() {
    let temp = support::safe_state_dir();
    let state = temp.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let document = temp.path().join("standalone.yaml");
    let mut config = role_document("standalone", &state);
    config["server"]["observability"] = serde_json::json!({
        "tracing": {
            "endpoint": "http://127.0.0.1:4318/v1/traces",
            "headers_file": temp.path().join("missing-headers")
        }
    });
    std::fs::write(&document, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut command = support::capyctl();
    command.args([
        "--state-dir",
        state.to_str().unwrap(),
        "start",
        "standalone",
        "--config",
        document.to_str().unwrap(),
        "--json",
    ]);
    let before = state_snapshot(&state);
    let out = support::process::output_within(&mut command, std::time::Duration::from_secs(10));
    let error: Value =
        serde_json::from_slice(&out.stderr).unwrap_or_else(|_| panic!("{}", said(&out)));
    assert_eq!(out.status.code(), Some(2), "{}", said(&out));
    assert_eq!(error["code"], "invalid_config");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("cannot open the tracing headers file"),
        "{message}"
    );
    assert!(!message.contains("deploy:"), "{message}");
    assert_eq!(state_snapshot(&state), before);
}

// T03 T37 (owner decision 2026-09-25): the standalone listeners and the
// switch drain bound follow the overrides at boot, `--set` over
// `CAPYCTL_SET__…` over the document; management stays on loopback.
#[tokio::test(flavor = "current_thread")]
async fn a_standalone_boot_honours_its_overrides() {
    use capyctl_cli::roles::SettingOverrides;
    use capyctl_config::ConfigKind;
    let state = support::safe_state_dir();
    let overrides = SettingOverrides::parse(
        ConfigKind::Standalone,
        &["server.listeners.management.bind=127.0.0.1:7611".to_owned()],
        &[
            (
                "CAPYCTL_SET__SERVER__LISTENERS__MANAGEMENT__BIND".to_owned(),
                "127.0.0.1:7612".to_owned(),
            ),
            (
                "CAPYCTL_SET__SERVER__LISTENERS__INFERENCE__BIND".to_owned(),
                "127.0.0.1:8611".to_owned(),
            ),
        ],
    )
    .unwrap();
    let app = support::boot_with_overrides(state.path(), None, &overrides)
        .await
        .expect("standalone boots with overrides");
    assert_eq!(app.management_bind().to_string(), "127.0.0.1:7611");
    assert_eq!(app.inference_bind().to_string(), "127.0.0.1:8611");
    let _ = app.shutdown().await;
    // A management address off loopback is refused like the YAML value.
    let refused = SettingOverrides::parse(
        ConfigKind::Standalone,
        &["server.listeners.management.bind=0.0.0.0:7611".to_owned()],
        &[],
    )
    .unwrap();
    let error = match support::boot_with_overrides(state.path(), None, &refused).await {
        Ok(_) => panic!("a public management address booted"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("server.listeners.management.bind"),
        "{error}"
    );
}

// T03 (owner decision 2026-09-25): a client command finds the standalone
// management address the document states, so moving it in YAML moves the
// clients too; `CAPYCTL_MANAGEMENT_ADDR` still wins (checked in the binary).
#[test]
fn clients_find_the_management_address_in_the_standalone_document() {
    let state = tempfile::tempdir().unwrap();
    let config = state.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("standalone.yaml"),
        "schema_version: 1\nkind: standalone\nname: s\nserver:\n  listeners:\n    management:\n      bind: \"127.0.0.1:7621\"\n",
    )
    .unwrap();
    if std::env::var_os(capyctl_cli::roles::MANAGEMENT_ADDR_ENV).is_none()
        && std::env::var_os(capyctl_cli::roles::DEPRECATED_MANAGEMENT_ADDR_ENV).is_none()
    {
        assert_eq!(
            capyctl_cli::roles::standalone_management_address(state.path())
                .unwrap()
                .to_string(),
            "127.0.0.1:7621"
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            capyctl_cli::roles::standalone_management_address(empty.path())
                .unwrap()
                .to_string(),
            "127.0.0.1:7443"
        );
    }
    // Through the binary: the variable wins over the document, and a bad
    // one is refused with its name.
    std::fs::create_dir_all(state.path().join("identity")).unwrap();
    std::fs::write(
        state.path().join("identity/credentials"),
        "admin_token: test\n",
    )
    .unwrap();
    let out = capyctl(
        &[
            "--state-dir",
            state.path().to_str().unwrap(),
            "list",
            "deployments",
        ],
        &[("CAPYCTL_MANAGEMENT_ADDR", "0.0.0.0:7621")],
    );
    assert!(!out.status.success());
    assert!(
        said(&out).contains("CAPYCTL_MANAGEMENT_ADDR"),
        "{}",
        said(&out)
    );
}
