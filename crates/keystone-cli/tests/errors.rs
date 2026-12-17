mod support;

use keystone_cli::grammar::parse;
use keystone_cli::output::{
    exit_code_for_cli_error, ExitCode, OperationError, OutputFormat, StructuredError,
};

#[test]
fn exit_code_table_matches_design_section_7() {
    assert_eq!(OperationError::InvalidConfig.exit_code(), ExitCode(2));
    assert_eq!(OperationError::Unauthorized.exit_code(), ExitCode(3));
    assert_eq!(
        OperationError::InsufficientResources.exit_code(),
        ExitCode(4)
    );
    assert_eq!(OperationError::Unsupported.exit_code(), ExitCode(5));
    assert_eq!(OperationError::Unreconciled.exit_code(), ExitCode(6));
    assert_eq!(OperationError::DeviceConflict.exit_code(), ExitCode(7));
    assert_eq!(OperationError::CategoryLimit.exit_code(), ExitCode(8));
    assert_eq!(OperationError::ActivationTimeout.exit_code(), ExitCode(10));
    assert_eq!(OperationError::TopologyUnknown.exit_code(), ExitCode(11));
    assert_eq!(OperationError::NoSafeEstimate.exit_code(), ExitCode(12));
    assert_eq!(ExitCode::SUCCESS, ExitCode(0));
}

#[test]
fn parse_errors_map_to_invalid_config() {
    let err = parse(["keystone", "server", "run"]).unwrap_err();
    assert_eq!(exit_code_for_cli_error(&err), ExitCode(2));
    let err = parse(["keystone", "stop", "model", "dep_x"]).unwrap_err();
    assert_eq!(exit_code_for_cli_error(&err), ExitCode(2));
}

#[test]
fn structured_error_json_shape() {
    let e = StructuredError {
        code: "not_implemented",
        message: "stop deployment \"x\"\nsecond\tline".to_string(),
        retry_after_ms: None,
    };
    let json = e.to_json();
    assert!(json.starts_with('{') && json.ends_with('}'));
    assert!(json.contains("\"code\":\"not_implemented\""));
    assert!(json.contains("\"message\":\"stop deployment \\\"x\\\"\\nsecond\\tline\""));
}

// ADR 0046: a desktop retry delay is an optional field; every other error keeps
// its two-field shape, so existing consumers read it unchanged.
#[test]
fn retry_after_ms_is_optional_in_the_json_error() {
    let mut e = StructuredError {
        code: "queue_full",
        message: "Keystone is busy with other requests. Wait a moment and try again.".into(),
        retry_after_ms: None,
    };
    let plain: serde_json::Value = serde_json::from_str(&e.to_json()).unwrap();
    assert_eq!(plain.as_object().unwrap().len(), 2);
    e.retry_after_ms = Some(61_000);
    let retry: serde_json::Value = serde_json::from_str(&e.to_json()).unwrap();
    assert_eq!(retry["code"], "queue_full");
    assert_eq!(retry["retry_after_ms"], 61_000);
    assert_eq!(retry.as_object().unwrap().len(), 3);
}

// ADR 0046 / ADR 0021: not_found keeps the invalid-configuration exit (2); a
// credential the role does not accept is the unauthorized exit (3).
#[test]
fn desktop_request_refusals_have_documented_exits() {
    for (code, exit) in [
        ("not_found", 2),
        ("deployment_already_running", 2),
        ("unauthenticated", 3),
    ] {
        let error = StructuredError {
            code,
            message: String::new(),
            retry_after_ms: None,
        };
        assert_eq!(error.exit_code(), ExitCode(exit), "{code}");
    }
}

#[test]
fn not_yet_implemented_error() {
    let e = StructuredError::not_yet_implemented("start server");
    assert_eq!(e.code, "not_implemented");
    assert_eq!(e.exit_code(), ExitCode(5));
    assert!(e.message.contains("start server"));
}

#[test]
fn output_format_flag_parsing() {
    assert_eq!(OutputFormat::from_flag("json"), Some(OutputFormat::Json));
    assert_eq!(OutputFormat::from_flag("text"), Some(OutputFormat::Text));
    assert_eq!(OutputFormat::from_flag("server.yaml"), None);
    assert_eq!(OutputFormat::default(), OutputFormat::Text);
}
#[test]
fn internal_failures_exit_13_not_invalid_config() {
    // F1 design §4: store/I-O/runtime-boot failures get a distinct internal
    // code so scripts never mistake a broken state dir for bad config.
    assert_eq!(ExitCode::INTERNAL.0, 13);
    let internal = StructuredError {
        code: "internal",
        message: "store: sqlite".into(),
        retry_after_ms: None,
    };
    assert_eq!(internal.exit_code(), ExitCode(13));
    let config = StructuredError {
        code: "invalid_config",
        message: "bad yaml".into(),
        retry_after_ms: None,
    };
    assert_eq!(config.exit_code(), ExitCode(2));
    assert_ne!(internal.exit_code(), config.exit_code());
}

// T01 T03: genuine boot faults retain the internal class even when scalar
// configuration refusals are removed from the deployment-error path.
#[test]
fn a_start_store_fault_remains_internal() {
    let temp = support::safe_state_dir();
    let state = temp.path().join("state");
    std::fs::create_dir_all(state.join("server")).unwrap();
    // SQLite cannot open a directory as its database. Keeping the path
    // present also prevents first-run credential generation masking the fault.
    std::fs::create_dir(state.join("server/srv.sqlite3")).unwrap();
    let config = temp.path().join("standalone.yaml");
    let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/standalone.yaml");
    let mut document =
        keystone_config::parse_document(&std::fs::read_to_string(example).unwrap()).unwrap();
    for part in ["server", "host"] {
        document[part]["state_dir"] = state.join(part).to_str().unwrap().into();
    }
    std::fs::write(&config, serde_json::to_vec(&document).unwrap()).unwrap();
    let mut command = support::keystone();
    command.args([
        "--state-dir",
        state.to_str().unwrap(),
        "start",
        "standalone",
        "--config",
        config.to_str().unwrap(),
        "--json",
    ]);
    let out = support::process::output_within(&mut command, std::time::Duration::from_secs(10));
    let context = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(13), "{context}");
    let error: serde_json::Value = serde_json::from_slice(&out.stderr).expect(&context);
    assert_eq!(error["code"], "internal", "{context}");
    let message = error["message"].as_str().expect(&context);
    assert!(message.contains("store:"), "{context}");
    assert!(!message.contains("invalid_config"), "{context}");
}

// T33 (SPEC §13.2): a store written by a newer keystone is reported with its own
// code and a recovery hint, and exits as unsupported (5), which the packaged
// service units do not restart: restarting the same binary never heals it.
#[test]
fn a_store_from_a_newer_version_is_a_non_restartable_refusal() {
    let newer = keystone_store::StoreError::FromNewerVersion {
        found: 99,
        supported: 31,
    };
    for error in [
        keystone_cli::roles::StartError::Store(newer),
        keystone_cli::roles::StartError::Ownership(keystone_controller::OwnedStateError::Store(
            keystone_store::StoreError::FromNewerVersion {
                found: 99,
                supported: 31,
            },
        )),
    ] {
        let e = StructuredError::from(error);
        assert_eq!(e.code, keystone_cli::output::STORE_FROM_NEWER_VERSION);
        assert_eq!(e.exit_code(), ExitCode(5));
        assert!(
            e.message.contains("99") && e.message.contains("31"),
            "{}",
            e.message
        );
        assert!(e.message.contains("backup"), "{}", e.message);
    }
}

// T33: ambiguous prerelease schemas require recovery, not a restart loop.
#[test]
fn an_incompatible_prerelease_store_is_a_non_restartable_refusal() {
    let incompatible = || keystone_store::StoreError::IncompatiblePrereleaseSchema {
        found: 59,
        reason: keystone_store::migrations::IncompatibleLineage::MissingBrowserAuth,
    };
    for error in [
        keystone_cli::roles::StartError::Store(incompatible()),
        keystone_cli::roles::StartError::Ownership(keystone_controller::OwnedStateError::Store(
            incompatible(),
        )),
    ] {
        let e = StructuredError::from(error);
        assert_eq!(e.code, keystone_cli::output::STORE_FROM_NEWER_VERSION);
        assert_eq!(e.exit_code(), ExitCode::UNSUPPORTED);
        assert!(e.message.contains("59"), "{}", e.message);
        assert!(
            e.message.contains("pre-release") && e.message.contains("Back up"),
            "{}",
            e.message
        );
    }
}

// T06 (SPEC §4.1, ADR 0016, owner decision 2026-09-24): a host the controller
// revoked exits with its own code, distinct from every other one, and says
// how to recover with the real CLI verbs. The packaged host units list this
// code in RestartPreventExitStatus (scripts/verify-packaging.sh checks it).
#[test]
fn a_revoked_host_exits_with_its_own_code_and_the_recovery_commands() {
    assert_eq!(ExitCode::HOST_REVOKED, ExitCode(14));
    for other in [
        ExitCode::SUCCESS,
        ExitCode::INVALID_CONFIG,
        ExitCode::UNAUTHORIZED,
        ExitCode::INSUFFICIENT_RESOURCES,
        ExitCode::UNSUPPORTED,
        ExitCode::UNRECONCILED,
        ExitCode::DEVICE_CONFLICT,
        ExitCode::CATEGORY_LIMIT,
        ExitCode::ACTIVATION_TIMEOUT,
        ExitCode::TOPOLOGY_UNKNOWN,
        ExitCode::NO_SAFE_ESTIMATE,
        ExitCode::INTERNAL,
        ExitCode::HOST_INELIGIBLE,
    ] {
        assert_ne!(other, ExitCode::HOST_REVOKED);
    }
    let e = keystone_cli::remote_roles::host_revoked("01HOSTID");
    assert_eq!(e.code, keystone_cli::output::HOST_REVOKED);
    assert_eq!(e.exit_code(), ExitCode(14));
    assert!(!e.message.contains('\n'), "one line: {}", e.message);
    assert!(e.message.contains("engines keep running"), "{}", e.message);
    assert!(
        e.message
            .contains("keystone invite host 01HOSTID --recover --output FILE"),
        "{}",
        e.message
    );
    assert!(
        e.message
            .contains("keystone join host --join-file FILE --recover"),
        "{}",
        e.message
    );
    // The commands named in the message parse with the real grammar.
    parse([
        "keystone",
        "invite",
        "host",
        "01HOSTID",
        "--recover",
        "--output",
        "FILE",
    ])
    .unwrap();
    parse([
        "keystone",
        "join",
        "host",
        "--join-file",
        "FILE",
        "--recover",
    ])
    .unwrap();
}

// T23 (owner decision 2026-09-25): a start refused because no allowed host is
// eligible exits with its own code, 15, distinct from every other one and in
// particular from the revoked host's 14 (9 stays a reserved gap).
#[test]
fn a_start_with_no_eligible_host_exits_15() {
    assert_eq!(ExitCode::HOST_INELIGIBLE, ExitCode(15));
    let e = StructuredError {
        code: "host_ineligible",
        message: "host_ineligible: no allowed host is eligible for placement".into(),
        retry_after_ms: None,
    };
    assert_eq!(e.exit_code(), ExitCode(15));
    for other in [
        ExitCode::SUCCESS,
        ExitCode::INVALID_CONFIG,
        ExitCode::UNAUTHORIZED,
        ExitCode::INSUFFICIENT_RESOURCES,
        ExitCode::UNSUPPORTED,
        ExitCode::UNRECONCILED,
        ExitCode::DEVICE_CONFLICT,
        ExitCode::CATEGORY_LIMIT,
        ExitCode::ACTIVATION_TIMEOUT,
        ExitCode::TOPOLOGY_UNKNOWN,
        ExitCode::NO_SAFE_ESTIMATE,
        ExitCode::INTERNAL,
        ExitCode::HOST_REVOKED,
        ExitCode::ENGINE_NOT_FOUND,
        ExitCode::ENGINE_UNSUPPORTED,
        ExitCode::ENGINE_VERSION_FAILED,
        ExitCode::PROFILE_EXISTS,
        ExitCode::PROFILE_IN_USE,
        ExitCode::PUBLISH_REJECTED,
        ExitCode::AGENT_UNREACHABLE,
        ExitCode::NOT_INTERACTIVE,
        ExitCode::PROFILE_NOT_PUBLISHED,
        ExitCode::TOOLCHAIN_MISSING,
    ] {
        assert_ne!(other, ExitCode::HOST_INELIGIBLE);
    }
}

// T01 (ADR 0018 §6): the engine codes exit 16 to 23; 9 stays unused.
#[test]
fn engine_codes_have_their_exit_codes() {
    for (code, exit) in [
        ("engine_not_found", 16),
        ("engine_unsupported", 17),
        ("engine_version_failed", 18),
        ("profile_exists", 19),
        ("profile_in_use", 20),
        ("publish_rejected", 21),
        ("agent_unreachable", 22),
        ("not_interactive", 23),
    ] {
        let error = StructuredError {
            code,
            message: String::new(),
            retry_after_ms: None,
        };
        assert_eq!(error.exit_code(), ExitCode(exit), "{code}");
        assert_ne!(error.exit_code(), ExitCode(9));
    }
}

// T01 (ADR 0018 §7): a deploy refused for an unpublished profile exits 24.
#[test]
fn profile_not_published_exits_24() {
    let error = StructuredError {
        code: "profile_not_published",
        message: String::new(),
        retry_after_ms: None,
    };
    assert_eq!(error.exit_code(), ExitCode(24));
    assert_eq!(ExitCode::PROFILE_NOT_PUBLISHED, ExitCode(24));
}

// T26 T29 (design §11): the discrete GPU closed codes travel inside a
// refusal's message (a management `invalid_config` or `command_rejected`, a
// failed operation, a boot error). The CLI exits with the code's class: 4 for
// memory, 5 for unsupported, 2 for configuration. No new exit number.
#[test]
fn discrete_gpu_codes_exit_with_their_spec_class() {
    let cases = [
        ("insufficient_device_memory", 4),
        ("device_unobserved", 4),
        ("multi_gpu_unsupported", 5),
        ("unsupported_gpu_topology", 5),
        ("host_backed_unavailable", 5),
        ("device_policy_mismatch", 2),
        ("missing_system_allocation", 2),
    ];
    for (code, exit) in cases {
        // The code itself.
        let direct = StructuredError {
            code,
            message: "refused".into(),
            retry_after_ms: None,
        };
        assert_eq!(direct.exit_code(), ExitCode(exit), "{code}");
        // As a detail prefix under each generic class that carries it.
        for carrier in [
            "invalid_config",
            "command_rejected",
            "operation_failed",
            "internal",
            "management_unavailable",
            "insufficient_resources",
        ] {
            let wrapped = StructuredError {
                code: carrier,
                message: format!(
                    "invalid_config: Invalid deployment configuration: unsupported combination \
                 at `resources`: {code}: the detail"
                ),
                retry_after_ms: None,
            };
            assert_eq!(wrapped.exit_code(), ExitCode(exit), "{carrier} {code}");
            assert_eq!(wrapped.closed_code(), code, "{carrier} {code}");
        }
    }
    // A code named without its detail colon, or inside a longer word, is not
    // the refusal's code.
    let prose = StructuredError {
        code: "invalid_config",
        message: "see device_unobserved docs; xdevice_unobserved: no".into(),
        retry_after_ms: None,
    };
    assert_eq!(prose.exit_code(), ExitCode(2));
    // A specific code is never overridden by its message.
    let specific = StructuredError {
        code: "unauthorized",
        message: "device_unobserved: x".into(),
        retry_after_ms: None,
    };
    assert_eq!(specific.exit_code(), ExitCode(3));
}

// T46 (ADR 0035 §13): a model on several GPUs of one host adds closed codes
// and no exit number: too few GPUs exits 4 as memory does, the resolution
// refusals 5, a `devices` list against the topology 2, and `auto` beside a
// group 2. Each is found as a detail prefix under the generic classes, and
// the codes `group_shape_unsupported:<engine>` and
// `capability_missing:deep_park` keep their exits.
#[test]
fn multi_gpu_codes_exit_with_their_class() {
    let cases = [
        ("insufficient_gpus", 4),
        ("multi_gpu_unsupported", 5),
        ("multi_gpu_mixed_devices", 5),
        ("tensor_parallel_indivisible", 5),
        ("topology_devices_mismatch", 2),
        ("group_topology_invalid", 2),
        ("group_shape_unsupported:vllm", 5),
    ];
    for (code, exit) in cases {
        for carrier in ["invalid_config", "command_rejected", "operation_failed"] {
            let wrapped = StructuredError {
                code: carrier,
                message: format!(
                    "invalid_config: Invalid deployment configuration: unsupported combination \
                 at `topology`: {code}: the detail; what would fit: `topology: \
                 {{tensor_parallel: 2}}`"
                ),
                retry_after_ms: None,
            };
            assert_eq!(wrapped.exit_code(), ExitCode(exit), "{carrier} {code}");
            assert_eq!(wrapped.closed_code(), code, "{carrier} {code}");
        }
    }
    // A memory refusal that names a tensor-parallel size is still memory.
    let memory = StructuredError {
        code: "invalid_config",
        message: "insufficient_device_memory: 70 GiB per GPU; what would fit: \
              `topology: {tensor_parallel: 2}`"
            .into(),
        retry_after_ms: None,
    };
    assert_eq!(memory.exit_code(), ExitCode(4));
}

// T46 (ADR 0035 §§1a, 11, 13): the placement refusals of a model on several
// GPUs of one host, as a start refused at placement carries them (the
// store's texts, as `multi_gpu_placement.rs` pins them, inside the server's
// configuration refusal): too few identical GPUs and no size that fits exit
// 4 whatever the carrier, and a host too old for the launch exits 5, the
// exit the other `host_capability_missing` codes take.
#[test]
fn multi_gpu_placement_refusals_exit_with_their_class() {
    let cases = [
        (
            "insufficient_gpus",
            "insufficient_gpus: no allowed host can run the deployment as declared (host lab: \
             insufficient_gpus: no tensor_parallel up to this host's 2 GPU(s) fits; at \
             tensor_parallel: 2 each GPU is charged 39191576510 bytes (36.50 GiB), above the \
             25769803776 bytes (24.00 GiB) each GPU here manages; about 5 identical GPUs like \
             these would hold it (estimated from the candidate table))",
            4,
        ),
        (
            "insufficient_device_memory",
            "insufficient_device_memory: no allowed host can run the deployment as declared \
             (host lab: insufficient_device_memory: no tensor_parallel up to this host's 2 \
             GPU(s) fits; at tensor_parallel: 2 each GPU is charged 35433480129 bytes (33.00 \
             GiB), above the 21474836480 bytes (20.00 GiB) the largest GPU here manages; 2 \
             identical GPUs each managing at least that would hold it)",
            4,
        ),
        (
            "host_capability_missing:local_tensor_parallel",
            "host_capability_missing:local_tensor_parallel: no allowed host can run the \
             deployment as declared (host host-a: host_capability_missing:local_tensor_parallel)",
            5,
        ),
    ];
    for (code, reason, exit) in cases {
        for carrier in ["invalid_config", "command_rejected", "operation_failed"] {
            let refused = StructuredError {
                code: carrier,
                message: format!("Invalid deployment configuration: {reason}"),
                retry_after_ms: None,
            };
            assert_eq!(refused.closed_code(), code, "{carrier} {code}");
            assert_eq!(refused.exit_code(), ExitCode(exit), "{carrier} {code}");
        }
    }
}

// T01 T41 (ADR 0023 §2): a missing TensorFold build toolchain exits 26.
#[test]
fn toolchain_missing_exits_26() {
    let error = StructuredError {
        code: "toolchain_missing",
        message: String::new(),
        retry_after_ms: None,
    };
    assert_eq!(error.exit_code(), ExitCode(26));
    assert_eq!(ExitCode::TOOLCHAIN_MISSING, ExitCode(26));
}

// T44 T14 (ADR 0031 §10): a refused manifest exits 27, alone or carried in a
// configuration refusal; a host without `custom_engines` exits as
// unsupported; resolution's custom refusals exit as invalid configuration;
// a declined confirmation exits 2.
#[test]
fn custom_engine_codes_map_to_exits() {
    assert_eq!(ExitCode::CUSTOM_MANIFEST_INVALID, ExitCode(27));
    for (code, message, exit, closed) in [
        ("custom_manifest_invalid", "", 27, "custom_manifest_invalid"),
        (
            "invalid_config",
            "runtime_profiles.basal.custom: custom_manifest_invalid: `args` ...",
            27,
            "custom_manifest_invalid",
        ),
        (
            "invalid_config",
            "host_capability_missing:custom_engines: host `a` cannot run custom engines",
            5,
            "host_capability_missing:custom_engines",
        ),
        (
            "invalid_config",
            "engine_config.dtype: custom_field_unsupported:dtype",
            2,
            "custom_field_unsupported:dtype",
        ),
        (
            "invalid_config",
            "custom_placeholder_unset:context_length",
            2,
            "custom_placeholder_unset:context_length",
        ),
        // ADR 0031 §8: a value that would read as an option.
        (
            "invalid_config",
            "routes: custom_value_invalid:served_name: a custom engine's served name ...",
            2,
            "custom_value_invalid:served_name",
        ),
        (
            "operation_failed",
            "Operation 01J failed: custom_value_invalid:model_dir",
            2,
            "custom_value_invalid:model_dir",
        ),
        // ADR 0031 Amendment A1: a custom profile without its engine-key
        // reference.
        (
            "invalid_config",
            "runtime_profiles.security.credential_ref: custom_credential_ref_missing: a custom ...",
            2,
            "custom_credential_ref_missing",
        ),
        ("declined", "", 2, "declined"),
    ] {
        let error = StructuredError {
            code,
            message: message.into(),
            retry_after_ms: None,
        };
        assert_eq!(error.exit_code(), ExitCode(exit), "{code} {message}");
        assert_eq!(error.closed_code(), closed, "{code} {message}");
    }
}

// T14 (ADR 0028 §16): every closed group code exits with its class, whether
// it is the code itself or travels as a detail inside a refusal's message (a
// management `invalid_config`, a configuration refusal, a failed start). A
// code with a `:<detail>` form (`group_drift:<field>`, a port, an engine, an
// environment name) matches by its prefix. No new exit number.
#[test]
fn group_codes_map_to_exits() {
    let cases = [
        ("group_placement_required", 2),
        ("group_topology_invalid", 2),
        ("group_profile_mismatch", 2),
        ("group_checkpoint_mismatch", 2),
        ("group_model_path_mismatch", 2),
        ("peer_address_missing", 2),
        ("peer_address_not_local", 2),
        ("engine_env_reserved:NCCL_DEBUG", 2),
        ("engine_env_not_approved:X", 2),
        ("engine_env_conflict:SGLANG_ENABLE_X", 2),
        ("rendezvous_ports_exhausted", 4),
        ("rendezvous_port_in_use:25000", 4),
        ("service_port_in_use:8100", 4),
        ("host_tuning_missing:memlock", 4),
        ("host_tuning_missing:infiniband", 4),
        ("group_shape_unsupported", 5),
        ("group_shape_unsupported:tensorfold", 5),
        ("group_instances_unsupported", 5),
        ("group_drift:node_rank", 5),
        ("host_capability_missing:engine_groups", 5),
        // ADR 0023 §2, ADR 0028 §16: an existing code keeps its exit when a
        // configuration refusal carries it (it was classed invalid_config).
        ("capability_missing:deep_park", 5),
        // T43 (ADR 0030 §1): an installation or a host that cannot serve
        // decision models.
        ("capability_missing:decisions", 5),
        ("host_capability_missing:decisions", 5),
        // T47 (ADR 0036 §1): TensorFold, which has no embeddings route, or a
        // host too old for embedding models.
        ("capability_missing:embeddings", 5),
        ("host_capability_missing:embeddings", 5),
        ("lmcache_unavailable:embeddings_unsupported", 5),
    ];
    for (code, exit) in cases {
        let direct = StructuredError {
            code,
            message: "refused".into(),
            retry_after_ms: None,
        };
        assert_eq!(direct.exit_code(), ExitCode(exit), "{code}");
        for carrier in [
            "invalid_config",
            "command_rejected",
            "operation_failed",
            "internal",
            "unsupported",
        ] {
            for message in [
                format!(
                    "invalid_config: Invalid deployment configuration: unsupported combination \
                     at `topology`: {code}: the detail"
                ),
                format!("Operation 01J failed: {code}"),
            ] {
                let wrapped = StructuredError {
                    code: carrier,
                    message,
                    retry_after_ms: None,
                };
                assert_eq!(wrapped.exit_code(), ExitCode(exit), "{carrier} {code}");
                assert_eq!(wrapped.closed_code(), code, "{carrier} {code}");
            }
        }
    }
    // An engine's name and a bare code are told apart by what follows the colon.
    let bare = StructuredError {
        code: "invalid_config",
        message: "group_shape_unsupported: more than one local rank per host".into(),
        retry_after_ms: None,
    };
    assert_eq!(bare.closed_code(), "group_shape_unsupported");
    // Prose that names a code, or a longer word holding one, is not the code.
    for prose in [
        "see group_drift docs",
        "xgroup_drift:node_rank: no",
        "rendezvous_port_in_use: no port named",
        "the host_capability_missing:other gate",
    ] {
        let error = StructuredError {
            code: "invalid_config",
            message: prose.into(),
            retry_after_ms: None,
        };
        assert_eq!(error.exit_code(), ExitCode(2), "{prose}");
        assert_eq!(error.closed_code(), "invalid_config", "{prose}");
    }
}

// T14 (ADR 0028 §16): the group codes with no exit appear only in status and
// `last_error`; a refusal that carries one keeps its own class's exit.
#[test]
fn group_status_codes_have_no_exit() {
    for code in [
        "host_tuning_warning:compaction",
        "group_member_failed",
        "group_member_uncertain",
        "group_wake_mismatch",
        "wake_mismatch",
        "wake_reload_failed",
        "wake_uncertain",
        "group_stalled",
    ] {
        for (carrier, exit) in [("operation_failed", 13), ("invalid_config", 2)] {
            let error = StructuredError {
                code: carrier,
                message: format!("Operation 01J failed: {code}: rank 1: the member exited"),
                retry_after_ms: None,
            };
            assert_eq!(error.exit_code(), ExitCode(exit), "{carrier} {code}");
            assert_eq!(error.closed_code(), carrier, "{carrier} {code}");
        }
    }
}

// T45 T36 (ADR 0033 §14): every LMCache refusal exits 5 and shows its own
// closed code, as the code itself or nested in a generic refusal: a deploy's
// `invalid_config`, a start refused at activation, a failed launch.
// `lmcache_unavailable:<reason>` holds for every reason.
#[test]
fn lmcache_codes_map_to_exit_5() {
    let mut codes: Vec<String> = keystone_config::lmcache::LmcacheOffReason::ALL
        .iter()
        .map(|reason| format!("lmcache_unavailable:{}", reason.code()))
        .collect();
    codes.extend(
        [
            "retention_zero:lmcache",
            "host_capability_missing:lmcache",
            "host_capability_missing:retention",
        ]
        .map(str::to_owned),
    );
    for code in &codes {
        for (carrier, message) in [
            (
                "invalid_config",
                format!(
                    "invalid_config: Invalid deployment configuration: unsupported combination \
                     at `lmcache`: {code}: host `host-a` has `lmcache: off`"
                ),
            ),
            (
                "invalid_config",
                format!(
                    "invalid_config: Invalid deployment configuration: {code}: no allowed host \
                     can run the deployment as declared (host host-a: {code})"
                ),
            ),
            ("operation_failed", format!("Operation 01J failed: {code}")),
            ("command_rejected", format!("{code}: refused")),
        ] {
            let error = StructuredError {
                code: carrier,
                message,
                retry_after_ms: None,
            };
            assert_eq!(error.exit_code(), ExitCode(5), "{carrier} {code}");
            assert_eq!(error.closed_code(), code, "{carrier} {code}");
            assert!(error.to_string().starts_with(&format!("error [{code}]")));
        }
    }
    for code in [
        "lmcache_unavailable:host_off",
        "retention_zero:lmcache",
        "host_capability_missing:lmcache",
        "host_capability_missing:retention",
    ] {
        let direct = StructuredError {
            code,
            message: "refused".into(),
            retry_after_ms: None,
        };
        assert_eq!(direct.exit_code(), ExitCode(5), "{code}");
    }
    // A bare `lmcache_unavailable` names no reason and is not the code.
    let bare = StructuredError {
        code: "invalid_config",
        message: "see lmcache_unavailable in the guide".into(),
        retry_after_ms: None,
    };
    assert_eq!(bare.exit_code(), ExitCode(2));
}

// T41 T36 (ADR 0039 §§4, 15, 16): the native line's zero-retention refusals
// and its missing host capability exit 5 and show their own closed code, as
// `retention_zero:lmcache` does; the listener code decides no exit.
#[test]
fn tensorfold_native_codes_map_to_exit_5() {
    for code in [
        keystone_config::tensorfold_native::RETENTION_ZERO_COMPACTION,
        keystone_config::tensorfold_native::RETENTION_ZERO_ENGINE_DISK,
        keystone_config::tensorfold_native::HOST_CAPABILITY_MISSING,
    ] {
        for (carrier, message) in [
            (
                "invalid_config",
                format!(
                    "deployment.yaml: deployment document: unsupported_combination at \
                     `engine_config.extra_args`: {code}: `--compact-at` compacts conversations"
                ),
            ),
            (
                "invalid_config",
                format!(
                    "invalid_config: Invalid deployment configuration: {code}: no allowed host \
                     can run the deployment as declared (host host-a: {code}: the host has \
                     `retention: zero`)"
                ),
            ),
            ("command_rejected", format!("{code}: refused")),
        ] {
            let error = StructuredError {
                code: carrier,
                message,
                retry_after_ms: None,
            };
            assert_eq!(error.exit_code(), ExitCode(5), "{carrier} {code}");
            assert_eq!(error.closed_code(), code, "{carrier} {code}");
        }
        let direct = StructuredError {
            code,
            message: "refused".into(),
            retry_after_ms: None,
        };
        assert_eq!(direct.exit_code(), ExitCode(5), "{code}");
    }
    let listener = StructuredError {
        code: "operation_failed",
        message: format!(
            "Operation 01J failed: {}: the engine listens on 0.0.0.0:9000",
            keystone_config::tensorfold_native::LISTENER_EXPOSED
        ),
        retry_after_ms: None,
    };
    assert_eq!(listener.closed_code(), "operation_failed");
    assert_eq!(listener.exit_code(), ExitCode(13));
}
