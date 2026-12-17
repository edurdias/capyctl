use super::*;
use serde_json::json;

fn sets(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn env(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

// T03 (owner decision 2026-09-25): a value is typed as the same plain YAML
// scalar would be, a list is a YAML flow list, and a path matches the schema
// case-insensitively (variables are upper case).
#[test]
fn values_are_typed_as_yaml_and_paths_match_the_schema() {
    let overrides = SettingOverrides::parse(
        ConfigKind::Host,
        &sets(&[
            "shutdown.drain_timeout=45s",
            "local_engine.trust_remote_code=true",
            "resource_policy.endpoint_port_range.start=9100",
            "local_engine.args=[--enforce-eager, --max-num-seqs, 4]",
            "resource_policy.labels.zone=lab",
        ]),
        &env(&[
            ("KEYSTONE_SET__LOAD_REPORT_INTERVAL", "2s"),
            ("KEYSTONE_SET__RUNTIME_PROFILES__VLLM__ARGS", "[--x]"),
            ("UNRELATED", "1"),
        ]),
    )
    .unwrap();
    let values: Vec<(String, Value, Source)> = overrides
        .effective()
        .into_iter()
        .map(|item| (item.path.clone(), item.value.clone(), item.source))
        .collect();
    assert_eq!(
        values,
        vec![
            ("load_report_interval".into(), json!("2s"), Source::Env),
            (
                "local_engine.args".into(),
                json!(["--enforce-eager", "--max-num-seqs", 4]),
                Source::Set
            ),
            (
                "local_engine.trust_remote_code".into(),
                json!(true),
                Source::Set
            ),
            (
                "resource_policy.endpoint_port_range.start".into(),
                json!(9100),
                Source::Set
            ),
            (
                "resource_policy.labels.zone".into(),
                json!("lab"),
                Source::Set
            ),
            (
                "runtime_profiles.vllm.args".into(),
                json!(["--x"]),
                Source::Env
            ),
            ("shutdown.drain_timeout".into(), json!("45s"), Source::Set),
        ]
    );
    let mut document = json!({"schema_version": 1, "kind": "host", "name": "h",
        "resource_policy": {"endpoint_port_range": {"start": 8100, "end": 8199}}});
    overrides.apply(&mut document).unwrap();
    assert_eq!(document["shutdown"]["drain_timeout"], "45s");
    assert_eq!(
        document["resource_policy"]["endpoint_port_range"]["start"],
        9100
    );
    assert_eq!(
        document["resource_policy"]["endpoint_port_range"]["end"],
        8199
    );
    assert_eq!(document["runtime_profiles"]["vllm"]["args"], json!(["--x"]));
}

// T03: `--set` wins over `KEYSTONE_SET__…` for the same path, the last `--set`
// over an earlier one.
#[test]
fn the_command_line_wins_over_the_environment() {
    let overrides = SettingOverrides::parse(
        ConfigKind::Server,
        &sets(&["shutdown.drain_timeout=10s", "shutdown.drain_timeout=20s"]),
        &env(&[("KEYSTONE_SET__SHUTDOWN__DRAIN_TIMEOUT", "5s")]),
    )
    .unwrap();
    let item = overrides.get("shutdown.drain_timeout").unwrap();
    assert_eq!(
        (item.value.clone(), item.source),
        (json!("20s"), Source::Set)
    );
    assert_eq!(overrides.effective().len(), 1);
}

// T03 (SPEC §15.3): an override is validated exactly as YAML; the error at
// its path names it.
#[test]
fn an_override_is_validated_like_yaml() {
    let document = json!({"schema_version": 1, "kind": "server", "name": "s"});
    for (set, path) in [
        ("shutdown.drain_timeout=30", "shutdown.drain_timeout"),
        ("shutdown.drain_timeout=soon", "shutdown.drain_timeout"),
        (
            "lifecycle_defaults.ready_idle_timeout=10GiB",
            "lifecycle_defaults.ready_idle_timeout",
        ),
    ] {
        let overrides = SettingOverrides::parse(ConfigKind::Server, &sets(&[set]), &[]).unwrap();
        let error = overrides.apply_and_validate(document.clone()).unwrap_err();
        assert_eq!(error.path, path, "{set}");
        assert!(error.detail.contains("(set by --set"), "{error}");
    }
    let overrides = SettingOverrides::parse(
        ConfigKind::Server,
        &sets(&["shutdown.drain_timeout=45s"]),
        &[],
    )
    .unwrap();
    let valid = overrides.apply_and_validate(document).unwrap();
    assert_eq!(valid["shutdown"]["drain_timeout"], "45s");
}

// T03: an unknown path is refused with the valid paths nearest the typo.
#[test]
fn an_unknown_path_names_the_nearest_settings() {
    for (kind, given, near) in [
        (
            ConfigKind::Server,
            "shutdown.drain_timout=1s",
            "shutdown.drain_timeout",
        ),
        (
            ConfigKind::Host,
            "load_report_intervall=1s",
            "load_report_interval",
        ),
        (
            ConfigKind::Standalone,
            "server.switching.drain=1s",
            "server.switching.drain_timeout",
        ),
        (
            ConfigKind::Server,
            "listeners.inference.bnd=0.0.0.0:1",
            "listeners.inference.bind",
        ),
    ] {
        let error = SettingOverrides::parse(kind, &sets(&[given]), &[]).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::UnknownField, "{given}");
        assert!(error.detail.contains(near), "{given}: {error}");
    }
    let error = SettingOverrides::parse(
        ConfigKind::Host,
        &[],
        &env(&[("KEYSTONE_SET__LOAD__REPORT", "1s")]),
    )
    .unwrap_err();
    assert!(
        error.detail.contains("KEYSTONE_SET__LOAD__REPORT"),
        "{error}"
    );
    // A block is not a value, and the document's identity is not a setting.
    let error =
        SettingOverrides::parse(ConfigKind::Server, &sets(&["shutdown=1s"]), &[]).unwrap_err();
    assert!(error.detail.contains("shutdown.drain_timeout"), "{error}");
    assert!(SettingOverrides::parse(ConfigKind::Server, &sets(&["kind=host"]), &[]).is_err());
    assert!(
        SettingOverrides::parse(ConfigKind::Server, &sets(&["shutdown.drain_timeout"]), &[])
            .is_err()
    );
    assert!(
        SettingOverrides::parse(ConfigKind::Server, &sets(&["shutdown.drain_timeout="]), &[])
            .is_err()
    );
    assert!(
        SettingOverrides::parse(ConfigKind::Host, &sets(&["local_engine.args=--x"]), &[]).is_err()
    );
    // Only role documents take overrides.
    assert!(SettingOverrides::parse(ConfigKind::Deployment, &sets(&["name=x"]), &[]).is_err());
}

// T03 T21 (owner rule: a secret is never a flag): a secret-bearing setting is
// refused on the command line and accepted from the environment.
#[test]
fn a_secret_is_refused_on_the_command_line() {
    for set in [
        "model_sources.huggingface_token_file=/etc/keystone/hf-token",
        "runtime_profiles.vllm.security.credential_ref=secret://k",
        "runtime_profiles.vllm.security.admin_credential_ref=secret://k",
        "runtime_profiles.vllm.env.HF_TOKEN=abc",
    ] {
        let error = SettingOverrides::parse(ConfigKind::Host, &sets(&[set]), &[]).unwrap_err();
        assert!(error.detail.contains("secret"), "{set}: {error}");
    }
    let overrides = SettingOverrides::parse(
        ConfigKind::Host,
        &[],
        &env(&[(
            "KEYSTONE_SET__MODEL_SOURCES__HUGGINGFACE_TOKEN_FILE",
            "/etc/keystone/hf-token",
        )]),
    )
    .unwrap();
    assert!(overrides
        .get("model_sources.huggingface_token_file")
        .is_some());
    assert!(!is_secret("resource_policy.planner_max_states"));
    assert!(!is_secret("engine_config.sglang.max_total_tokens"));
}

// T03 (owner decision 2026-09-25): a named form and a generic override of the
// same setting must agree, whatever spelling each uses.
#[test]
fn a_named_form_and_a_generic_override_must_agree() {
    let overrides = SettingOverrides::parse(
        ConfigKind::Host,
        &sets(&["local_engine.deep_park=off", "model_sources.http=disabled"]),
        &env(&[("KEYSTONE_SET__LOCAL_ENGINE__TRUST_REMOTE_CODE", "on")]),
    )
    .unwrap();
    let named = |path: &str, value: Value, origin: &str| NamedValue {
        path: path.into(),
        value,
        source: Source::Flag,
        origin: origin.into(),
    };
    overrides
        .check_named(&[
            named("local_engine.deep_park", json!("off"), "--deep-park"),
            named("model_sources.http", json!("denied"), "--model-sources"),
            named(
                "local_engine.trust_remote_code",
                json!(true),
                "KEYSTONE_TRUST_REMOTE_CODE",
            ),
            named("runtime_dir", json!("/opt/r"), "--runtime-dir"),
        ])
        .unwrap();
    let error = overrides
        .check_named(&[named("local_engine.deep_park", json!("on"), "--deep-park")])
        .unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::ConflictingArgs);
    assert!(
        error.detail.contains("--set local_engine.deep_park")
            && error.detail.contains("--deep-park"),
        "{error}"
    );
}

// T03: every settable path is listed, a listener by its name.
#[test]
fn the_setting_paths_of_each_role() {
    let server = setting_paths(ConfigKind::Server);
    for path in [
        "shutdown.drain_timeout",
        "control.heartbeat_suspend_after",
        "lifecycle_defaults.ready_idle_timeout",
        "listeners.management.bind",
        "observability.timing_header",
    ] {
        assert!(server.contains(&path.to_owned()), "{path}");
    }
    assert!(!server.contains(&"kind".to_owned()));
    let standalone = setting_paths(ConfigKind::Standalone);
    assert!(standalone.contains(&"host.local_engine.cuda_home".to_owned()));
    assert!(standalone.contains(&"server.listeners.management.bind".to_owned()));
}

// T03 (final review I8, owner rule: standalone is a server and a host in one
// process): the management address and the state directory have the same
// named flag and variable on every role that has them.
#[test]
fn management_address_and_state_dir_are_named_alike_on_every_role() {
    let management = Some(("--management-listen", "KEYSTONE_MANAGEMENT_ADDR"));
    assert_eq!(
        named_forms(ConfigKind::Server, "listeners.management.bind"),
        management
    );
    assert_eq!(
        named_forms(ConfigKind::Standalone, "server.listeners.management.bind"),
        management
    );
    let state = Some(("--state-dir", "KEYSTONE_STATE_DIR"));
    for kind in [ConfigKind::Server, ConfigKind::Host, ConfigKind::Standalone] {
        assert_eq!(named_forms(kind, "state_dir"), state, "{kind:?}");
    }
}

// T03 (owner decision 2026-10-07, ADR 0014 amendment A19): a host's parked
// growth bound is set three ways, `--set resource_policy.parked_growth_limit`
// over `KEYSTONE_SET__RESOURCE_POLICY__PARKED_GROWTH_LIMIT` over the YAML.
#[test]
fn a_hosts_parked_growth_limit_is_set_three_ways() {
    const FLAG: &str = "resource_policy.parked_growth_limit=50%";
    const ENV: &str = "KEYSTONE_SET__RESOURCE_POLICY__PARKED_GROWTH_LIMIT";
    let document = json!({
        "schema_version": 1, "kind": "host", "name": "h",
        "resource_policy": {"parked_growth_limit": "8GiB"},
    });
    let growth = |flags: &[&str], vars: &[(&str, &str)]| {
        let overrides =
            SettingOverrides::parse(ConfigKind::Host, &sets(flags), &env(vars)).unwrap();
        overrides.apply_and_validate(document.clone()).unwrap()["resource_policy"]
            ["parked_growth_limit"]
            .clone()
    };
    assert_eq!(growth(&[FLAG], &[(ENV, "off")]), "50%", "the flag wins");
    assert_eq!(
        growth(&[], &[(ENV, "off")]),
        "off",
        "the environment over YAML"
    );
    assert_eq!(growth(&[], &[]), "8GiB", "the YAML");
}

// T03 T56 (owner rule 2026-09-25, ADR 0044): the installation job settings
// are named host settings, under `host:` in a standalone document.
#[test]
fn installation_settings_are_named_host_settings() {
    use crate::install_settings::InstallOverrides;
    const FORMS: [(&str, &str, &str); 3] = [
        (
            "engine_install.python.version",
            "--install-python-version",
            "KEYSTONE_INSTALL_PYTHON_VERSION",
        ),
        (
            "engine_install.python.executable",
            "--install-python-executable",
            "KEYSTONE_INSTALL_PYTHON_EXECUTABLE",
        ),
        (
            "engine_install.tool_directories",
            "--install-tool-directories",
            "KEYSTONE_INSTALL_TOOL_DIRECTORIES",
        ),
    ];
    let layer = NamedLayer {
        models: crate::model_settings::ModelOverrides {
            install: InstallOverrides {
                python_version: Some("3.12.13".into()),
                python_executable: Some("/usr/bin/python3.12".into()),
                tool_directories: Some(vec!["/opt/tools/bin".into(), "/usr/bin".into()]),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let stated = [
        json!("3.12.13"),
        json!("/usr/bin/python3.12"),
        json!(["/opt/tools/bin", "/usr/bin"]),
    ];
    for (kind, prefix) in [(ConfigKind::Host, ""), (ConfigKind::Standalone, "host.")] {
        let values = layer.values(kind, Source::Flag);
        for ((path, flag, variable), value) in FORMS.iter().zip(&stated) {
            let path = format!("{prefix}{path}");
            assert_eq!(named_forms(kind, &path), Some((*flag, *variable)), "{path}");
            assert!(setting_paths(kind).contains(&path), "{path}");
            let named = values.iter().find(|named| named.path == path).unwrap();
            assert_eq!((&named.value, named.origin.as_str()), (value, *flag));
        }
        let document = json!({"schema_version": 1, "kind": kind.as_str(), "name": "h"});
        let agreeing = SettingOverrides::parse(
            kind,
            &sets(&[
                &format!("{prefix}engine_install.python.version=3.12.13"),
                &format!("{prefix}engine_install.tool_directories=[/opt/tools/bin, /usr/bin]"),
            ]),
            &[],
        )
        .unwrap();
        agreeing.check_named(&values).unwrap();
        if kind == ConfigKind::Host {
            let applied = agreeing.apply_and_validate(document.clone()).unwrap();
            assert_eq!(
                applied["engine_install"],
                json!({"python": {"version": "3.12.13"},
                       "tool_directories": ["/opt/tools/bin", "/usr/bin"]})
            );
        }
        let other = SettingOverrides::parse(
            kind,
            &sets(&[&format!("{prefix}engine_install.python.version=3.11.2")]),
            &[],
        )
        .unwrap();
        let error = other.check_named(&values).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::ConflictingArgs);
        assert!(error.detail.contains("--install-python-version"), "{error}");
        let tools = format!("{prefix}engine_install.tool_directories");
        let listed = defaults(kind, None, std::path::Path::new("/state"));
        assert!(
            listed.contains(&(tools, json!(["/usr/bin", "/bin"]))),
            "{listed:?}"
        );
    }
    assert_eq!(
        named_forms(ConfigKind::Server, "engine_install.python.version"),
        None
    );
    let unknown = SettingOverrides::parse(
        ConfigKind::Host,
        &sets(&["engine_install.python.path=/usr/bin/python3"]),
        &[],
    )
    .unwrap_err();
    assert_eq!(unknown.code, ConfigErrorCode::UnknownField);
}
