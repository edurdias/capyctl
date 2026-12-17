//! Owner rule 2026-09-25 (every setting three ways), ADR 0044: the
//! installation job settings in role documents. CPU-only tests; none of this
//! is qualification of an engine installation.

use keystone_config::install_settings::InstallOverrides;
use keystone_config::model_settings::ModelOverrides;
use keystone_config::remote_roles::HostConfig;
use keystone_config::{parse_strict, ConfigKind};
use serde_json::json;
use std::path::Path;

/// The block as the settings guide writes it.
fn guide_block() -> &'static str {
    let guide = include_str!("../../../docs/operations/configuration.md");
    let section = guide.split_once("### Installation jobs").unwrap().1;
    let yaml = section.split_once("```yaml\n").unwrap().1;
    yaml.split_once("```").unwrap().0
}

// T03 T56: a host document states the block as the settings guide writes
// it, and the document the host publishes carries the resolved values.
#[test]
fn a_host_document_states_and_publishes_the_installation_settings() {
    let yaml = format!(
        "schema_version: 1\nkind: host\nname: gpu-box\n{}",
        guide_block()
    );
    let stated = parse_strict(ConfigKind::Host, &yaml).unwrap();
    assert_eq!(
        stated["engine_install"],
        json!({"python": {"version": "3.12.13", "executable": "/usr/bin/python3.12"},
               "tool_directories": ["/usr/bin", "/bin"]})
    );
    let root = Path::new("/home/me/.local/state/keystone");
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let mut document = json!({
        "schema_version": 1, "kind": "host", "name": "gpu-box",
        "state_dir": root, "identity_dir": root.join("identity"),
        "engine_install": stated["engine_install"],
    });
    for field in [
        "hardware_fingerprint",
        "environment_fingerprint",
        "resource_policy",
        "runtime_profiles",
    ] {
        document[field] = fixture["host"][field].clone();
    }
    let env = ModelOverrides {
        install: InstallOverrides {
            python_version: Some("3.11.2".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let config = HostConfig::parse(&document.to_string())
        .unwrap()
        .with_models(
            &ModelOverrides::default(),
            &env,
            Some(Path::new("/home/me")),
        )
        .unwrap();
    assert_eq!(
        config.document["engine_install"],
        json!({"python": {"version": "3.11.2", "executable": "/usr/bin/python3.12"},
               "tool_directories": ["/usr/bin", "/bin"]})
    );
    HostConfig::parse(&config.document.to_string()).expect("the published document is valid");
    // No deployment is resolved against the block: the policy is unchanged.
    let policy = |document: &serde_json::Value| {
        let local = keystone_config::remote_resources::local_host_document(document).unwrap();
        keystone_config::effective::normalize_host_policy(&local).unwrap()
    };
    let mut without = config.document.clone();
    without.as_object_mut().unwrap().remove("engine_install");
    assert_eq!(policy(&config.document), policy(&without));
    // A wrong value is the job request's to refuse, not the document's.
    document["engine_install"] = json!({"python": {"executable": "python3"}});
    HostConfig::parse(&document.to_string()).unwrap();
    for malformed in [
        json!({"python": {"version": ["3.12.13"]}}),
        json!({"python": {"path": "/usr/bin/python3"}}),
        json!({"tool_directories": "/usr/bin"}),
    ] {
        document["engine_install"] = malformed.clone();
        assert!(
            HostConfig::parse(&document.to_string())
                .and_then(|config| config.with_models(
                    &ModelOverrides::default(),
                    &ModelOverrides::default(),
                    Some(Path::new("/home/me"))
                ))
                .is_err(),
            "{malformed}"
        );
    }
}

// T03 T56 (owner rule: standalone is a server plus one host): the same block
// under `host:` of a standalone document.
#[test]
fn a_standalone_document_states_them_under_host() {
    let indented = guide_block().replace('\n', "\n  ");
    let yaml = format!(
        "schema_version: 1\nkind: standalone\nname: gpu-box\nhost:\n  {}\n",
        indented.trim_end()
    );
    let document = parse_strict(ConfigKind::Standalone, &yaml).unwrap();
    assert_eq!(
        document["host"]["engine_install"]["tool_directories"],
        json!(["/usr/bin", "/bin"])
    );
    let state = Path::new("/home/me/.local/state/keystone");
    keystone_config::standalone::check_honoured(&document, Path::new("/home/me"), state).unwrap();
    let malformed = parse_strict(
        ConfigKind::Standalone,
        "schema_version: 1\nkind: standalone\nname: gpu-box\nhost:\n  engine_install:\n    python: {version: [a]}\n",
    )
    .and_then(|document| {
        keystone_config::standalone::check_honoured(&document, Path::new("/home/me"), state)
    });
    assert!(malformed.is_err());
}
