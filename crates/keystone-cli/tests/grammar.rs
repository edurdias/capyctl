use keystone_cli::grammar::{
    parse, parse_invocation, Command, InitTarget, LifecycleAction, ListResource, Resource, Role,
};

// T56/T58: explicit local preview remains compatible; default preview uses the role.
#[test]
fn engine_install_preview_grammar() {
    let invocation = parse_invocation([
        "keystone",
        "engine",
        "install",
        "--file",
        "engine.yaml",
        "--preview",
        "--format",
        "json",
    ])
    .unwrap();
    assert_eq!(
        invocation.command,
        Command::EngineInstall {
            file: "engine.yaml".into(),
            preview: true,
            host: None,
            confirm: None,
            yes: false,
            python_version: None,
            python_executable: None,
        }
    );
    assert_eq!(invocation.format.as_deref(), Some("json"));
    assert_eq!(invocation.command.label(), "engine install");
    assert!(matches!(
        parse(["keystone", "engine", "install", "--file", "engine.yaml"]),
        Ok(Command::EngineInstall { preview: false, .. })
    ));
    assert!(parse(["keystone", "engine", "install", "--preview"]).is_err());
    assert!(parse([
        "keystone",
        "engine",
        "install",
        "--file",
        "engine.yaml",
        "--preview",
        "--confirm",
        "digest"
    ])
    .is_err());
}

// T03 T56 (owner rule 2026-09-25): a local preview takes its interpreter by
// flag; the role's own preview and a confirmation never do.
#[test]
fn engine_install_preview_takes_the_interpreter_by_flag() {
    let base = ["keystone", "engine", "install", "--file", "engine.yaml"];
    let python = [
        "--python-version",
        "3.12.13",
        "--python-executable",
        "/usr/bin/python3.12",
    ];
    let parsed = |extra: &[&str]| parse(base.iter().chain(extra).chain(&python).copied());
    assert_eq!(
        parsed(&["--preview"]).unwrap(),
        Command::EngineInstall {
            file: "engine.yaml".into(),
            preview: true,
            host: None,
            confirm: None,
            yes: false,
            python_version: Some("3.12.13".into()),
            python_executable: Some("/usr/bin/python3.12".into()),
        }
    );
    for refused in [
        &[][..],
        &["--preview", "--host", "worker"],
        &["--confirm", "digest"],
    ] {
        assert!(parsed(refused).is_err(), "{refused:?}");
    }
}

// T03 T56 (owner rule 2026-09-25, ADR 0044): the installation job flags parse
// on `start standalone` and `start host`, carried as written.
#[test]
fn installation_flags_are_parsed_on_start_standalone_and_host() {
    use keystone_config::install_settings::InstallOverrides;
    for role in ["standalone", "host"] {
        let stated = parse_invocation([
            "keystone",
            "start",
            role,
            "--install-python-version",
            "3.12.13",
            "--install-python-executable",
            "/usr/bin/python3.12",
            "--install-tool-directories",
            "/opt/tools/bin:/usr/bin",
        ])
        .unwrap();
        assert_eq!(
            stated.model_overrides.install,
            InstallOverrides {
                python_version: Some("3.12.13".into()),
                python_executable: Some("/usr/bin/python3.12".into()),
                tool_directories: Some(vec!["/opt/tools/bin".into(), "/usr/bin".into()]),
            }
        );
        // An empty list states nothing; a relative interpreter is the job
        // request's to refuse.
        let carried = parse_invocation([
            "keystone",
            "start",
            role,
            "--install-python-executable",
            "python3",
            "--install-tool-directories",
            "",
        ])
        .unwrap();
        assert_eq!(
            carried.model_overrides.install,
            InstallOverrides {
                python_executable: Some("python3".into()),
                ..Default::default()
            }
        );
    }
    assert!(parse_invocation([
        "keystone",
        "start",
        "server",
        "--install-python-version",
        "3.12.13"
    ])
    .is_err());
}

// T58 / ADR 0044 §3: confirmation requires a digest; status/cancel retain identity.
#[test]
fn engine_install_execution_grammar() {
    let digest = format!("sha256:{}", "a".repeat(64));
    assert!(matches!(
        parse(["keystone", "engine", "install", "--file", "engine.yaml", "--host", "worker", "--confirm", &digest, "--yes"]).unwrap(),
        Command::EngineInstall { host: Some(host), confirm: Some(confirm), yes: true, preview: false, .. }
            if host == "worker" && confirm == digest
    ));
    assert_eq!(
        parse([
            "keystone",
            "engine",
            "install",
            "status",
            "operation",
            "--host",
            "worker"
        ])
        .unwrap(),
        Command::EngineInstallStatus {
            operation: "operation".into(),
            host: Some("worker".into())
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "install", "cancel", "operation"]).unwrap(),
        Command::EngineInstallCancel {
            operation: "operation".into(),
            host: None
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "installs", "--host", "worker"]).unwrap(),
        Command::EngineInstalls {
            host: Some("worker".into())
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "uninstall", "receipt"]).unwrap(),
        Command::EngineUninstall {
            installation: "receipt".into(),
            host: None,
            confirm: None,
            yes: false
        }
    );
    assert!(matches!(
        parse(["keystone", "engine", "uninstall", "receipt", "--confirm", &digest, "--yes"]).unwrap(),
        Command::EngineUninstall { confirm: Some(confirm), yes: true, .. } if confirm == digest
    ));
    assert_eq!(
        parse_invocation([
            "keystone",
            "engine",
            "install",
            "status",
            "operation",
            "--host",
            "worker",
            "--format",
            "json"
        ])
        .unwrap()
        .format
        .as_deref(),
        Some("json")
    );
}

#[test]
fn action_first_grammar() {
    assert!(matches!(
        parse(["keystone", "start", "server"]),
        Ok(Command::Start(Role::Server))
    ));
    assert!(matches!(
        parse(["keystone", "deploy", "model"]),
        Ok(Command::Deploy {
            activate: false,
            wait: false,
            ..
        })
    ));
    assert!(matches!(parse(["keystone", "stop", "deployment", "dep_x"]),
        Ok(Command::Lifecycle{action: LifecycleAction::Stop, deployment}) if deployment == "dep_x"));
    assert!(
        parse(["keystone", "server", "run"]).is_err(),
        "legacy grammar rejected"
    );
    assert!(
        parse(["keystone", "start", "power-on", "host-1"]).is_err(),
        "start targets roles, not remote machines"
    );
}

#[test]
fn list_and_status_never_activate() {
    // grammar carries no activation side effect; enforced by Command shape
    // (Status/List carry no boolean activation flag at all).
    assert!(matches!(
        parse(["keystone", "list", "hosts"]),
        Ok(Command::List {
            resource: ListResource::Hosts
        })
    ));
    assert!(matches!(
        parse(["keystone", "list", "deployments"]),
        Ok(Command::List {
            resource: ListResource::Deployments
        })
    ));
    assert!(
        matches!(parse(["keystone", "status", "deployment", "dep_x"]),
        Ok(Command::Status{deployment, watch: false}) if deployment == "dep_x")
    );
    assert!(matches!(
        parse(["keystone", "status", "deployment", "dep_x", "--watch"]),
        Ok(Command::Status { watch: true, .. })
    ));
}

#[test]
fn start_roles_with_config() {
    assert!(matches!(
        parse(["keystone", "start", "host"]),
        Ok(Command::Start(Role::Host))
    ));
    assert!(matches!(
        parse(["keystone", "start", "standalone"]),
        Ok(Command::Start(Role::Standalone))
    ));
    let inv = parse_invocation(["keystone", "start", "server", "--config", "server.yaml"]).unwrap();
    assert!(matches!(inv.command, Command::Start(Role::Server)));
    assert_eq!(
        inv.config.as_deref(),
        Some(std::path::Path::new("server.yaml"))
    );
}

#[test]
fn init_targets() {
    assert!(matches!(
        parse(["keystone", "init", "server"]),
        Ok(Command::Init(InitTarget::Server))
    ));
    assert!(matches!(
        parse(["keystone", "init", "host"]),
        Ok(Command::Init(InitTarget::Host))
    ));
}

#[test]
fn invite_join_inspect_doctor() {
    let invite = parse(["keystone", "invite", "host", "--name", "host-a"]).unwrap();
    assert!(matches!(invite, Command::Invite{name, recover: false} if name == "host-a"));

    let join = parse(["keystone", "join", "host", "--join-file", "host-a.join"]).unwrap();
    assert!(
        matches!(join, Command::Join{join_file, recover: false} if join_file == std::path::Path::new("host-a.join"))
    );

    // T05 T06 (ADR 0016): recovery is explicit on both sides; the host is
    // named positionally or with --name, never both.
    let recover = parse(["keystone", "invite", "host", "host-a", "--recover"]).unwrap();
    assert!(matches!(recover, Command::Invite{name, recover: true} if name == "host-a"));
    let recover = parse([
        "keystone",
        "invite",
        "host",
        "--name",
        "host-a",
        "--recover",
    ])
    .unwrap();
    assert!(matches!(recover, Command::Invite{name, recover: true} if name == "host-a"));
    assert!(parse(["keystone", "invite", "host", "host-a", "--name", "host-a"]).is_err());
    assert!(parse(["keystone", "invite", "host", "--recover"]).is_err());
    let join = parse([
        "keystone",
        "join",
        "host",
        "--join-file",
        "host-a.join",
        "--recover",
    ])
    .unwrap();
    assert!(matches!(join, Command::Join { recover: true, .. }));

    let inspect_host = parse(["keystone", "inspect", "host", "host-a"]).unwrap();
    assert!(
        matches!(inspect_host, Command::Inspect{resource: Resource::Host, id: Some(id), effective: false} if id == "host-a")
    );

    let inspect_dep = parse([
        "keystone",
        "inspect",
        "deployment",
        "dep_x",
        "--effective-config",
    ])
    .unwrap();
    assert!(
        matches!(inspect_dep, Command::Inspect{resource: Resource::Deployment, id: Some(id), effective: true} if id == "dep_x")
    );

    let inspect_cfg = parse([
        "keystone",
        "inspect",
        "config",
        "--role",
        "host",
        "--effective",
    ])
    .unwrap();
    assert!(
        matches!(inspect_cfg, Command::Inspect{resource: Resource::Config, id: Some(role), effective: true} if role == "host")
    );

    assert!(matches!(parse(["keystone", "doctor", "host", "host-a"]),
        Ok(Command::Doctor{host}) if host == "host-a"));
}

#[test]
fn deploy_flags() {
    let c = parse([
        "keystone",
        "deploy",
        "model",
        "--file",
        "d.yaml",
        "--activate",
        "--wait",
    ])
    .unwrap();
    assert!(
        matches!(c, Command::Deploy{file: Some(f), activate: true, wait: true, revision: None, hf_endpoint: None, ..} if f == std::path::Path::new("d.yaml"))
    );
}

#[test]
fn lifecycle_forms() {
    assert!(
        matches!(parse(["keystone", "start", "deployment", "dep_x"]),
        Ok(Command::Lifecycle{action: LifecycleAction::Start, deployment}) if deployment == "dep_x")
    );
    assert!(matches!(
        parse(["keystone", "park", "deployment", "dep_x"]),
        Ok(Command::Lifecycle {
            action: LifecycleAction::Park,
            ..
        })
    ));
    assert!(matches!(
        parse(["keystone", "preinitialize", "deployment", "dep_x"]),
        Ok(Command::Lifecycle {
            action: LifecycleAction::Preinitialize,
            ..
        })
    ));
}

// T09 T10, SPEC §6.3 (owner decision 2026-09-23): `delete deployment` names
// the object removed; `--stop` stops every instance first. `undeploy` is gone.
#[test]
fn delete_deployment_forms() {
    assert!(
        matches!(parse(["keystone", "delete", "deployment", "dep_x"]),
        Ok(Command::Delete{deployment, stop: false}) if deployment == "dep_x")
    );
    assert!(
        matches!(parse(["keystone", "delete", "deployment", "dep_x", "--stop"]),
        Ok(Command::Delete{deployment, stop: true}) if deployment == "dep_x")
    );
    let request = ulid::Ulid::new().to_string();
    let inv = parse_invocation([
        "keystone",
        "delete",
        "deployment",
        "dep_x",
        "--stop",
        "--request-id",
        &request,
    ])
    .unwrap();
    assert_eq!(inv.request_id.as_deref(), Some(request.as_str()));
    assert_eq!(inv.command.label(), "delete deployment dep_x --stop");
    assert!(
        parse(["keystone", "undeploy", "model", "dep_x"]).is_err(),
        "undeploy was dropped"
    );
    assert!(
        parse(["keystone", "delete", "model", "dep_x"]).is_err(),
        "delete targets deployments"
    );
    assert!(
        parse(["keystone", "delete", "deployment"]).is_err(),
        "delete needs a deployment"
    );
}

// T09 T13, SPEC §6.4: a request identity is one ULID however it is spelled.
// A lowercase (or otherwise non-canonical) retry of the printed identity must
// recover the same journal and idempotency key, not open a second request.
#[test]
fn request_identity_is_canonicalized() {
    let request = ulid::Ulid::new().to_string();
    let lower = request.to_ascii_lowercase();
    let inv = parse_invocation([
        "keystone",
        "start",
        "deployment",
        "dep_x",
        "--request-id",
        &lower,
    ])
    .unwrap();
    assert_eq!(inv.request_id.as_deref(), Some(request.as_str()));
}

#[test]
fn validate_config_file() {
    let c = parse(["keystone", "validate", "config", "--file", "host.yaml"]).unwrap();
    assert!(
        matches!(c, Command::Validate{file, hosts, ..} if file == std::path::Path::new("host.yaml") && hosts.is_empty())
    );
    let c = parse([
        "keystone", "validate", "config", "--file", "d.yaml", "--host", "h.yaml",
    ])
    .unwrap();
    assert!(matches!(c, Command::Validate{file, hosts, ..}
        if file == std::path::Path::new("d.yaml") && hosts == [std::path::PathBuf::from("h.yaml")]));
    // T03 (ADR 0028, design §15): `--host` repeats, once per named host.
    let c = parse([
        "keystone", "validate", "config", "--file", "d.yaml", "--host", "a.yaml", "--host",
        "b.yaml",
    ])
    .unwrap();
    assert!(matches!(c, Command::Validate{hosts, ..}
        if hosts == [std::path::PathBuf::from("a.yaml"), std::path::PathBuf::from("b.yaml")]));
}

#[test]
fn machine_mode_output_flag() {
    let inv = parse_invocation(["keystone", "deploy", "model", "--output", "json"]).unwrap();
    assert_eq!(inv.output.as_deref(), Some("json"));
    let inv = parse_invocation([
        "keystone",
        "status",
        "deployment",
        "dep_x",
        "--output",
        "text",
    ])
    .unwrap();
    assert_eq!(inv.output.as_deref(), Some("text"));
}

// Owner decision 2026-09-25: `--format table|json`, `--json` for short;
// anything else, or both at once, is a usage error.
#[test]
fn format_flag_selects_table_or_json() {
    let format = |args: &[&str]| parse_invocation(args).map(|inv| inv.format);
    assert_eq!(format(&["keystone", "list", "hosts"]).unwrap(), None);
    assert_eq!(
        format(&["keystone", "list", "hosts", "--format", "json"])
            .unwrap()
            .as_deref(),
        Some("json")
    );
    assert_eq!(
        format(&["keystone", "--format", "table", "list", "deployments"])
            .unwrap()
            .as_deref(),
        Some("table")
    );
    assert_eq!(
        format(&["keystone", "engine", "list", "--json"])
            .unwrap()
            .as_deref(),
        Some("json")
    );
    assert!(format(&["keystone", "list", "hosts", "--format", "yaml"]).is_err());
    assert!(format(&["keystone", "list", "hosts", "--format", "table", "--json"]).is_err());
}

#[test]
fn malformed_invocations_rejected() {
    assert!(
        parse(["keystone", "start"]).is_err(),
        "start requires a role"
    );
    assert!(
        parse(["keystone", "stop", "model", "dep_x"]).is_err(),
        "stop targets deployments"
    );
    assert!(
        parse(["keystone", "undeploy", "deployment", "dep_x"]).is_err(),
        "undeploy is not a verb"
    );
    assert!(
        parse(["keystone", "deploy", "model", "--activate", "--file"]).is_err(),
        "--file needs a value"
    );
    assert!(
        parse(["keystone"]).is_err(),
        "bare invocation needs an action"
    );
}

// T22: full native logs require an explicit standalone-only operator flag.
#[test]
fn debug_engine_logs_are_explicit_and_scoped_to_standalone() {
    assert!(
        !parse_invocation(["keystone", "start", "standalone"])
            .unwrap()
            .debug_engine_logs
    );
    assert!(
        parse_invocation(["keystone", "start", "standalone", "--debug-engine-logs"])
            .unwrap()
            .debug_engine_logs
    );
    assert!(parse_invocation([
        "keystone",
        "start",
        "deployment",
        "d",
        "--debug-engine-logs"
    ])
    .is_err());
    assert!(parse_invocation([
        "keystone",
        "status",
        "deployment",
        "d",
        "--debug-engine-logs"
    ])
    .is_err());
}

// SPEC §14 (deploy model): updating an existing deployment requires an
// explicit revision-aware operation. `--revision` names the revision the
// update replaces; it cannot be combined with activation (a count change
// keeps running instances, any other change restarts them, ADR 0013 §7).
// Found live 2026-09-23: the matrix drove count changes through the raw
// management API because the CLI had no way to revise a deployment.
// T08 T09
#[test]
fn deploy_model_accepts_an_explicit_expected_revision() {
    let revise = |extra: &[&'static str]| {
        let mut argv = vec!["keystone", "deploy", "model", "--file", "d.yaml"];
        argv.extend_from_slice(extra);
        parse(argv)
    };
    assert!(matches!(
        revise(&["--revision", "3"]),
        Ok(Command::Deploy {
            revision: Some(3),
            activate: false,
            ..
        })
    ));
    assert!(matches!(
        revise(&[]),
        Ok(Command::Deploy { revision: None, .. })
    ));
    assert!(revise(&["--revision", "3", "--activate"]).is_err());
    assert!(revise(&["--revision", "0"]).is_err());
}

/// SPEC §6.4: `start deployment` and `start instance` take `--wait`, which
/// observes the start's operation to its end; no other command takes it that
/// way, and without it a start returns at acceptance.
// T08
#[test]
fn start_takes_wait() {
    assert!(
        parse_invocation(["keystone", "start", "deployment", "d", "--wait"])
            .unwrap()
            .wait
    );
    assert!(
        parse_invocation(["keystone", "start", "instance", "d/0", "--wait", "--evict"])
            .unwrap()
            .wait
    );
    assert!(
        !parse_invocation(["keystone", "start", "deployment", "d"])
            .unwrap()
            .wait
    );
    assert!(
        !parse_invocation([
            "keystone",
            "deploy",
            "model",
            "--file",
            "d.yaml",
            "--activate",
            "--wait"
        ])
        .unwrap()
        .wait
    );
    assert!(parse_invocation(["keystone", "stop", "deployment", "d", "--wait"]).is_err());
}

// T08: a stop receipt is not verified cleanup. Refuse unsupported waiting
// before sending a command, with a scriptable failure and an actual next step.
#[test]
fn stop_wait_refusal_explains_how_to_observe_cleanup() {
    let keystone_cli::grammar::CliError::Clap(error) =
        parse_invocation(["keystone", "stop", "deployment", "d", "--wait"]).unwrap_err();
    assert_eq!(error.exit_code(), 2);
    let error = error.to_string();
    assert!(error.contains("stop is asynchronous"), "{error}");
    assert!(error.contains("keystone status deployment d"), "{error}");
    assert!(error.contains("nothing was stopped"), "{error}");
}

#[test]
fn unsupported_stop_wait_is_hidden_from_help() {
    let keystone_cli::grammar::CliError::Clap(help) =
        parse_invocation(["keystone", "stop", "deployment", "--help"]).unwrap_err();
    assert_eq!(help.exit_code(), 0);
    assert!(!help.to_string().contains("--wait"));
}

// T37 T44: removal accepts --yes as a compatibility no-op.
#[test]
fn engine_remove_accepts_yes() {
    let command = parse(["keystone", "engine", "remove", "sample", "--yes"]).unwrap();
    assert_eq!(command.label(), "engine remove sample");
}

/// SPEC §§4.1, 13.3, 14: `revoke host <name|id>` is an action-first verb that
/// takes a request identity like every other mutation.
// T01 T06
#[test]
fn revoke_host_parses_with_a_request_identity() {
    assert_eq!(
        parse(["keystone", "revoke", "host", "host-a"]).unwrap(),
        Command::Revoke {
            host: "host-a".into()
        }
    );
    let id = ulid::Ulid::new().to_string();
    let invocation =
        parse_invocation(["keystone", "revoke", "host", "host-a", "--request-id", &id]).unwrap();
    assert_eq!(invocation.request_id.as_deref(), Some(id.as_str()));
    assert_eq!(invocation.command.label(), "revoke host host-a");
    assert!(parse(["keystone", "revoke", "host"]).is_err());
    assert!(parse(["keystone", "revoke", "deployment", "d"]).is_err());
}

/// SPEC §6.3, ADR 0008: `prune sources` is explicit: it names the host
/// document whose store it prunes and only lists unless `--apply` is given.
// T01
#[test]
fn prune_sources_parses_and_lists_by_default() {
    assert_eq!(
        parse(["keystone", "prune", "sources", "--host-config", "host.yaml"]).unwrap(),
        Command::PruneSources {
            host_config: "host.yaml".into(),
            apply: false,
            referenced_file: None,
        }
    );
    let applied = parse([
        "keystone",
        "prune",
        "sources",
        "--host-config",
        "h.yaml",
        "--apply",
        "--referenced-file",
        "refs.json",
    ])
    .unwrap();
    assert_eq!(applied.label(), "prune sources --apply");
    assert!(matches!(
        applied,
        Command::PruneSources {
            apply: true,
            referenced_file: Some(_),
            ..
        }
    ));
    assert!(
        parse(["keystone", "prune", "sources"]).is_err(),
        "the store is named explicitly"
    );
    assert!(parse(["keystone", "prune", "deployment", "d"]).is_err());
}

/// SPEC §6.4: `--wait` observes the accepted target operation. A deploy
/// without `--activate` has no operation beyond its durable acceptance, which
/// it already returns after, so `--wait` alone is refused with the reason
/// instead of being silently ignored.
// T08
#[test]
fn deploy_wait_without_activate_is_refused_with_its_reason() {
    let refused = parse_invocation(["keystone", "deploy", "model", "--file", "d.yaml", "--wait"])
        .expect_err("deploy --wait without --activate was accepted");
    let message = refused.to_string();
    assert!(message.contains("--wait requires --activate"), "{message}");
    assert!(parse_invocation([
        "keystone",
        "deploy",
        "model",
        "--file",
        "d.yaml",
        "--activate",
        "--wait"
    ])
    .is_ok());
    assert!(parse_invocation(["keystone", "deploy", "model", "--file", "d.yaml"]).is_ok());
    assert!(parse_invocation([
        "keystone",
        "deploy",
        "model",
        "--file",
        "d.yaml",
        "--revision",
        "2",
        "--wait"
    ])
    .is_err());
}

use keystone_cli::grammar::{DeepParkChoice, DriftChoice};

// T01 (ADR 0018 §1): the engine commands and `list engines` parse strictly.
#[test]
fn engine_commands_parse() {
    assert_eq!(
        parse([
            "keystone",
            "engine",
            "add",
            "/v",
            "--name",
            "vllm-patched",
            "--deep-park",
            "disabled",
            "--drift",
            "refuse",
            "--arg",
            "--max-num-seqs",
            "--arg",
            "8",
            "--approve-option",
            "--speculative-config",
            "--approve-path",
            "/srv/drafters",
            "--approve-path",
            "/srv/other",
            "--allow-remote-code"
        ])
        .unwrap(),
        Command::EngineAdd {
            path: Some("/v".into()),
            name: Some("vllm-patched".into()),
            deep_park: Some(DeepParkChoice::Disabled),
            drift: DriftChoice::Refuse,
            args: vec!["--max-num-seqs".into(), "8".into()],
            approved_options: vec!["--speculative-config".into()],
            approved_paths: vec!["/srv/drafters".into(), "/srv/other".into()],
            env: vec![],
            approved_env: vec![],
            allow_remote_code: true,
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "add"]).unwrap(),
        Command::EngineAdd {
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
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "detect", "--path", "/a", "--path", "/b"]).unwrap(),
        Command::EngineDetect {
            paths: vec!["/a".into(), "/b".into()]
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "list"]).unwrap(),
        Command::EngineList
    );
    assert_eq!(
        parse(["keystone", "engine", "remove", "vllm", "--drain"]).unwrap(),
        Command::EngineRemove {
            name: "vllm".into(),
            drain: true,
            yes: false,
        }
    );
    assert_eq!(
        parse(["keystone", "list", "engines"]).unwrap(),
        Command::List {
            resource: ListResource::Engines
        }
    );
    assert!(parse(["keystone", "engine", "add", "--deep-park", "maybe"]).is_err());
    assert!(parse(["keystone", "engine", "remove"]).is_err());
    assert_eq!(
        parse(["keystone", "engine", "remove", "vllm"])
            .unwrap()
            .label(),
        "engine remove vllm"
    );
    assert_eq!(
        parse(["keystone", "list", "engines"]).unwrap().label(),
        "list engines"
    );
}

// T21, ADR 0021: `engine flags <family> [--version V]` names a known family.
#[test]
fn engine_flags_parses() {
    use keystone_config::engine_policy::Engine;
    assert_eq!(
        parse([
            "keystone",
            "engine",
            "flags",
            "sglang",
            "--version",
            "0.5.22"
        ])
        .unwrap(),
        Command::EngineFlags {
            engine: Engine::Sglang,
            version: Some("0.5.22".into()),
        }
    );
    assert_eq!(
        parse(["keystone", "engine", "flags", "llamacpp"])
            .unwrap()
            .label(),
        "engine flags llamacpp"
    );
    assert!(parse(["keystone", "engine", "flags"]).is_err());
    assert!(parse(["keystone", "engine", "flags", "SGLang"]).is_err());
}

// T01 (design §9): `--listen <addr:port>` narrows the inference bind of
// `start standalone` and `start server`, and of no other command.
#[test]
fn listen_is_parsed_on_start_standalone_and_server() {
    let i = parse_invocation([
        "keystone",
        "start",
        "standalone",
        "--listen",
        "100.64.0.5:8443",
    ])
    .unwrap();
    assert!(matches!(i.command, Command::Start(Role::Standalone)));
    assert_eq!(i.listen, Some("100.64.0.5:8443".parse().unwrap()));
    let i = parse_invocation(["keystone", "start", "server", "--listen", "[::]:9443"]).unwrap();
    assert!(matches!(i.command, Command::Start(Role::Server)));
    assert_eq!(i.listen, Some("[::]:9443".parse().unwrap()));
    assert_eq!(
        parse_invocation(["keystone", "start", "standalone"])
            .unwrap()
            .listen,
        None
    );
    for bad in ["bad", "0.0.0.0:0", "224.0.0.1:8443", "0.0.0.0"] {
        assert!(
            parse_invocation(["keystone", "start", "standalone", "--listen", bad]).is_err(),
            "{bad}"
        );
    }
    assert!(parse_invocation(["keystone", "start", "host", "--listen", "0.0.0.0:1"]).is_err());
    assert!(parse_invocation(["keystone", "status", "--listen", "0.0.0.0:1"]).is_err());
}

// T01 T37 (design §9): `--no-inference-auth` turns the inference key off for
// one run of `start standalone` and `start server`, and of no other command.
#[test]
fn no_inference_auth_is_parsed_on_start_standalone_and_server() {
    let i = parse_invocation(["keystone", "start", "standalone", "--no-inference-auth"]).unwrap();
    assert!(matches!(i.command, Command::Start(Role::Standalone)));
    assert!(i.no_inference_auth);
    let i = parse_invocation(["keystone", "start", "server", "--no-inference-auth"]).unwrap();
    assert!(matches!(i.command, Command::Start(Role::Server)));
    assert!(i.no_inference_auth);
    assert!(
        !parse_invocation(["keystone", "start", "standalone"])
            .unwrap()
            .no_inference_auth
    );
    assert!(parse_invocation(["keystone", "start", "host", "--no-inference-auth"]).is_err());
    assert!(parse_invocation(["keystone", "status", "--no-inference-auth"]).is_err());
}

// T01 T03 (owner decision 2026-09-25): `--models-root`, `--model-sources` and
// `--model-sources-max` on `start standalone` and `start host`, the roles
// that hold a model store; malformed values are refused at parse time.
#[test]
fn model_flags_are_parsed_on_start_standalone_and_host() {
    use keystone_config::model_source::SourceSwitch;
    for role in ["standalone", "host"] {
        let i = parse_invocation([
            "keystone",
            "start",
            role,
            "--models-root",
            "/data/models",
            "--model-sources",
            "disabled",
            "--model-sources-max",
            "100GiB",
        ])
        .unwrap();
        assert_eq!(
            i.model_overrides.models_root.as_deref(),
            Some(std::path::Path::new("/data/models"))
        );
        assert_eq!(i.model_overrides.sources, Some(SourceSwitch::Denied));
        assert_eq!(i.model_overrides.sources_max.as_deref(), Some("100GiB"));
        let i =
            parse_invocation(["keystone", "start", role, "--model-sources", "allowed"]).unwrap();
        assert_eq!(i.model_overrides.sources, Some(SourceSwitch::Allowed));
        assert!(parse_invocation(["keystone", "start", role, "--model-sources", "maybe"]).is_err());
        assert!(
            parse_invocation(["keystone", "start", role, "--model-sources-max", "lots"]).is_err()
        );
        // A relative directory is made absolute against the working directory.
        let i = parse_invocation(["keystone", "start", role, "--models-root", "m"]).unwrap();
        assert!(i.model_overrides.models_root.unwrap().is_absolute());
    }
    assert_eq!(
        parse_invocation(["keystone", "start", "standalone"])
            .unwrap()
            .model_overrides,
        Default::default()
    );
    assert!(parse_invocation(["keystone", "start", "server", "--models-root", "/m"]).is_err());
}

// T03 (owner rule 2026-09-25: every setting three ways): the engine and
// download flags parse on `start standalone` and `start host`, `--kv-cache`
// on standalone only, `--state-dir` on every command, and `--hf-endpoint` on
// `deploy model`; a malformed value is refused by the parser.
#[test]
fn engine_flags_are_parsed_on_start_standalone_and_host() {
    use keystone_config::effective::InstallationDrift;
    use keystone_config::engine_settings::EngineOverrides;
    for role in ["standalone", "host"] {
        let i = parse_invocation([
            "keystone",
            "start",
            role,
            "--vllm-bin",
            "/opt/vllm/bin/vllm",
            "--sglang-bin",
            "/opt/sglang/bin/python3",
            "--tensorfold-bin",
            "/opt/tensorfold/bin/tensorfold",
            // T42 (ADR 0029 §2).
            "--llamacpp-bin",
            "/opt/llama.cpp/bin/llama-server",
            "--engine-fingerprint",
            "vllm 0.29.0",
            "--engine-args",
            "--enforce-eager --max-num-seqs 4",
            "--deep-park",
            "off",
            "--trust-remote-code",
            "true",
            "--installation-drift",
            "refuse",
            "--runtime-dir",
            "/opt/keystone/runtime",
            "--engine-ports",
            "9000-9099",
            "--cuda-home",
            "/usr/local/cuda-13.0",
            // T14: ADR 0028 §3 group policy flags, on both roles.
            "--peer-address",
            "192.0.2.10",
            "--rendezvous-ports",
            "26000-26009",
            "--require-rdma",
            "true",
            "--model-sources-path",
            "/data/downloads",
            "--hf-endpoint",
            "https://mirror.example",
            // T14 T37 (ADR 0008 amendment 2026-10-08).
            "--model-sources-plain-http",
            "allowed",
        ])
        .unwrap();
        assert_eq!(
            i.engine_overrides,
            EngineOverrides {
                vllm: Some("/opt/vllm/bin/vllm".into()),
                sglang: Some("/opt/sglang/bin/python3".into()),
                tensorfold: Some("/opt/tensorfold/bin/tensorfold".into()),
                llamacpp: Some("/opt/llama.cpp/bin/llama-server".into()),
                build_fingerprint: Some("vllm 0.29.0".into()),
                args: Some(vec![
                    "--enforce-eager".into(),
                    "--max-num-seqs".into(),
                    "4".into()
                ]),
                kv_cache: None,
                deep_park: Some(false),
                trust_remote_code: Some(true),
                installation_drift: Some(InstallationDrift::Refuse),
                runtime_dir: Some("/opt/keystone/runtime".into()),
                engine_ports: Some((9000, 9099)),
                cuda_home: Some("/usr/local/cuda-13.0".into()),
                peer_address: Some("192.0.2.10".parse().unwrap()),
                rendezvous_ports: Some((26000, 26009)),
                require_rdma: Some(true),
            }
        );
        assert_eq!(
            i.model_overrides.sources_path.as_deref(),
            Some(std::path::Path::new("/data/downloads"))
        );
        assert_eq!(
            i.model_overrides.hf_endpoint.as_deref(),
            Some("https://mirror.example")
        );
        assert_eq!(
            i.model_overrides.plain_http,
            Some(keystone_config::model_source::SourceSwitch::Allowed)
        );
        for (flag, bad) in [
            ("--deep-park", "disabled"),
            ("--trust-remote-code", "yes"),
            ("--installation-drift", "ignore"),
            ("--engine-ports", "80-90"),
            ("--peer-address", "127.0.0.1"),
            ("--peer-address", "0.0.0.0"),
            ("--rendezvous-ports", "26009-26000"),
            ("--require-rdma", "maybe"),
            ("--hf-endpoint", "http://mirror.example"),
            ("--model-sources-plain-http", "yes"),
        ] {
            assert!(
                parse_invocation(["keystone", "start", role, flag, bad]).is_err(),
                "{flag} {bad}"
            );
        }
    }
    let i = parse_invocation(["keystone", "start", "standalone", "--kv-cache", "8GiB"]).unwrap();
    assert_eq!(i.engine_overrides.kv_cache.as_deref(), Some("8GiB"));
    assert!(parse_invocation(["keystone", "start", "host", "--kv-cache", "8GiB"]).is_err());
    assert!(parse_invocation(["keystone", "start", "standalone", "--kv-cache", "lots"]).is_err());
    assert!(parse_invocation(["keystone", "start", "server", "--vllm-bin", "/v"]).is_err());
    // `--state-dir` on any command.
    let i =
        parse_invocation(["keystone", "--state-dir", "/srv/keystone", "list", "hosts"]).unwrap();
    assert_eq!(
        i.state_dir.as_deref(),
        Some(std::path::Path::new("/srv/keystone"))
    );
    let i = parse_invocation(["keystone", "start", "standalone", "--state-dir", "/srv/s"]).unwrap();
    assert_eq!(i.state_dir.as_deref(), Some(std::path::Path::new("/srv/s")));
    // `--hf-endpoint` on `deploy model`.
    assert!(matches!(
        parse([
            "keystone",
            "deploy",
            "model",
            "--file",
            "d.yaml",
            "--hf-endpoint",
            "http://127.0.0.1:9"
        ]),
        Ok(Command::Deploy { hf_endpoint: Some(endpoint), .. }) if endpoint == "http://127.0.0.1:9"
    ));
}

// T14 (decided 2026-10-06, ADR 0028 §11): `--group-stall-timeout` on `start
// server`; a zero or unreadable duration is refused by the parser, and the
// flag belongs to no other start.
#[test]
fn group_stall_timeout_is_a_start_server_flag() {
    let i = parse_invocation([
        "keystone",
        "start",
        "server",
        "--group-stall-timeout",
        "90s",
    ])
    .unwrap();
    assert_eq!(
        i.group_stall_timeout,
        Some(std::time::Duration::from_secs(90))
    );
    let i = parse_invocation(["keystone", "start", "server"]).unwrap();
    assert_eq!(i.group_stall_timeout, None);
    for bad in ["0s", "soon", "3601s"] {
        assert!(
            parse_invocation(["keystone", "start", "server", "--group-stall-timeout", bad])
                .is_err(),
            "{bad}"
        );
    }
    for role in ["host", "standalone"] {
        assert!(
            parse_invocation(["keystone", "start", role, "--group-stall-timeout", "90s"]).is_err(),
            "{role}"
        );
    }
}

// T03 (owner decision 2026-09-25): `--set path=value` (repeatable) on every
// role start, `validate config` and `config show`; `--management-listen` on
// `start standalone` (loopback only).
#[test]
fn generic_overrides_and_config_show_parse() {
    for role in ["server", "host", "standalone"] {
        let i = parse_invocation([
            "keystone",
            "start",
            role,
            "--set",
            "shutdown.drain_timeout=45s",
            "--set",
            "a.b=c=d",
        ])
        .unwrap();
        assert_eq!(
            i.sets,
            vec!["shutdown.drain_timeout=45s", "a.b=c=d"],
            "{role}"
        );
        for bad in ["novalue", "=x", "a.b="] {
            assert!(
                parse_invocation(["keystone", "start", role, "--set", bad]).is_err(),
                "{role} {bad}"
            );
        }
    }
    let i = parse_invocation([
        "keystone", "validate", "config", "--file", "s.yaml", "--set", "name=x",
    ])
    .unwrap();
    assert!(matches!(&i.command, Command::Validate { sets, .. } if sets == &["name=x"]));
    assert_eq!(i.sets, vec!["name=x"]);
    let i = parse_invocation([
        "keystone",
        "config",
        "show",
        "--role",
        "host",
        "--set",
        "load_report_interval=2s",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        &i.command,
        Command::ConfigShow { role: Some(Role::Host), sets } if sets == &["load_report_interval=2s"]
    ));
    assert!(parse_invocation(["keystone", "config", "show", "--role", "engine"]).is_err());
    assert!(parse_invocation(["keystone", "list", "hosts", "--set", "a=b"]).is_err());
    let i = parse_invocation([
        "keystone",
        "start",
        "standalone",
        "--management-listen",
        "127.0.0.1:7543",
    ])
    .unwrap();
    assert_eq!(i.management_listen, Some("127.0.0.1:7543".parse().unwrap()));
    for bad in ["127.0.0.1:0", "localhost"] {
        assert!(
            parse_invocation([
                "keystone",
                "start",
                "standalone",
                "--management-listen",
                bad
            ])
            .is_err(),
            "{bad}"
        );
    }
    // T03 / ADR 0040: defer remote authorization until YAML and --set are read.
    let i = parse_invocation([
        "keystone",
        "start",
        "server",
        "--management-listen",
        "127.0.0.1:7543",
    ])
    .unwrap();
    assert_eq!(i.management_listen, Some("127.0.0.1:7543".parse().unwrap()));
    assert!(parse_invocation([
        "keystone",
        "start",
        "server",
        "--management-listen",
        "0.0.0.0:7543"
    ])
    .is_ok());
    assert!(parse_invocation([
        "keystone",
        "start",
        "host",
        "--management-listen",
        "127.0.0.1:7543"
    ])
    .is_err());
    // `join host --set` applies the host document's overrides as `start host`.
    let i = parse_invocation([
        "keystone",
        "join",
        "host",
        "--join-file",
        "/tmp/j",
        "--set",
        "load_report_interval=2s",
    ])
    .unwrap();
    assert_eq!(i.sets, ["load_report_interval=2s"]);
}

// T03: `--output` is described at the top level and on the commands that
// write a file with it, not on every subcommand's help; it still parses
// anywhere on the line.
#[test]
fn output_help_is_shown_only_where_it_means_something() {
    let texts = keystone_cli::grammar::help_texts();
    let with_output: Vec<&str> = texts
        .iter()
        .filter(|(_, text)| text.contains("--output"))
        .map(|(path, _)| path.as_str())
        .collect();
    assert!(with_output.contains(&"keystone"), "{with_output:?}");
    assert!(
        with_output.contains(&"keystone init host"),
        "{with_output:?}"
    );
    assert!(with_output.contains(&"keystone invite"), "{with_output:?}");
    assert!(
        with_output.iter().all(|path| *path == "keystone"
            || path.starts_with("keystone init")
            || *path == "keystone invite"),
        "{with_output:?}"
    );
    let inv =
        parse_invocation(["keystone", "status", "deployment", "d", "--output", "json"]).unwrap();
    assert_eq!(inv.output.as_deref(), Some("json"));
    let inv = parse_invocation(["keystone", "--output", "json", "list", "hosts"]).unwrap();
    assert_eq!(inv.output.as_deref(), Some("json"));
    let inv = parse_invocation(["keystone", "init", "host", "--output", "h.yaml"]).unwrap();
    assert_eq!(inv.output.as_deref(), Some("h.yaml"));
    let inv = parse_invocation(["keystone", "invite", "host", "a", "--output", "i.json"]).unwrap();
    assert_eq!(inv.output.as_deref(), Some("i.json"));
}

// T01: preflight has a required explicit root, only coordinator roles, and
// ADR 0021's ordinary text-default / explicit JSON command output.
#[test]
fn preflight_grammar_is_local_and_bounded() {
    use keystone_cli::grammar::PreflightRole;
    for role in ["standalone", "server"] {
        let invocation = parse_invocation([
            "keystone",
            "preflight",
            "--state-dir",
            "/home/me/state",
            "--role",
            role,
        ])
        .unwrap();
        assert!(matches!(invocation.command, Command::Preflight { .. }));
        assert_eq!(invocation.format, None);
    }
    let invocation = parse_invocation([
        "keystone",
        "preflight",
        "--state-dir",
        "/home/me/state",
        "--role",
        "standalone",
        "--format",
        "json",
        "--config",
        "/home/me/standalone.yaml",
    ])
    .unwrap();
    assert_eq!(invocation.format.as_deref(), Some("json"));
    assert!(matches!(
        invocation.command,
        Command::Preflight {
            role: PreflightRole::Standalone,
        }
    ));
    assert!(parse(["keystone", "preflight", "--role", "standalone"]).is_err());
    assert!(parse([
        "keystone",
        "preflight",
        "--state-dir",
        "/home/me/state",
        "--role",
        "host"
    ])
    .is_err());
    assert!(parse(["keystone", "preflight", "--state-dir", "/home/me/state"]).is_err());
}

#[test]
fn preflight_parses_role_overrides_without_relaxing_explicit_root() {
    for role in ["standalone", "server"] {
        let invocation = parse_invocation([
            "keystone",
            "preflight",
            "--role",
            role,
            "--state-dir",
            "/home/me/state",
            "--set",
            "shutdown.drain_timeout=0s",
            "--set",
            "name=local",
        ])
        .unwrap();
        assert_eq!(invocation.sets, ["shutdown.drain_timeout=0s", "name=local"]);
        assert!(parse_invocation([
            "keystone",
            "preflight",
            "--role",
            role,
            "--set",
            "name=local",
        ])
        .is_err());
        for malformed in ["novalue", "=value", "name="] {
            assert!(parse_invocation([
                "keystone",
                "preflight",
                "--role",
                role,
                "--state-dir",
                "/home/me/state",
                "--set",
                malformed,
            ])
            .is_err());
        }
    }
}
