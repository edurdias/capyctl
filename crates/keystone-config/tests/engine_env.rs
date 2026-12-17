use keystone_config::engine_env::*;
use std::collections::BTreeMap;

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}
fn approved(entries: &[&str]) -> ApprovedEnv {
    ApprovedEnv::parse(&entries.iter().map(|e| e.to_string()).collect::<Vec<_>>()).unwrap()
}

// T37: a deployment name must match an approval; globs match by prefix.
#[test]
fn deployment_names_need_an_approval() {
    let a = approved(&["SGLANG_ENABLE_*", "VLLM_MARLIN_USE_ATOMIC_ADD"]);
    assert!(
        resolve_engine_env(&map(&[]), &a, &map(&[("SGLANG_ENABLE_JIT_DEEPGEMM", "0")])).is_ok()
    );
    assert!(
        resolve_engine_env(&map(&[]), &a, &map(&[("VLLM_MARLIN_USE_ATOMIC_ADD", "1")])).is_ok()
    );
    let err = resolve_engine_env(
        &map(&[]),
        &a,
        &map(&[("TORCH_NCCL_HEARTBEAT_TIMEOUT_SEC", "180")]),
    )
    .unwrap_err();
    assert_eq!(
        err.code(),
        "engine_env_not_approved:TORCH_NCCL_HEARTBEAT_TIMEOUT_SEC"
    );
}

// T37: the profile's own env is host-authored and needs no approval.
#[test]
fn profile_env_needs_no_approval() {
    let r = resolve_engine_env(
        &map(&[("TORCH_NCCL_ASYNC_ERROR_HANDLING", "1")]),
        &approved(&[]),
        &map(&[]),
    )
    .unwrap();
    assert_eq!(
        r.vars["TORCH_NCCL_ASYNC_ERROR_HANDLING"].1,
        EnvSource::Profile
    );
}

// T21, T37, Review Focus 1: owned names are refused at both levels, even through wide globs.
#[test]
fn owned_names_are_never_settable() {
    let a = approved(&["N*", "G*", "M*", "V*", "S*", "T*", "H*", "P*", "C*"]);
    for name in [
        "NCCL_IB_HCA",
        "GLOO_SOCKET_IFNAME",
        "MASTER_ADDR",
        "VLLM_HOST_IP",
        "SGLANG_HOST_IP",
        "HOST_IP",
        "SGLANG_LOCAL_IP_NIC",
        "SGLANG_DISTRIBUTED_INIT_METHOD_OVERRIDE",
        "TF_COMM_BACKEND",
        "TF_NCCL_LIB",
        "KEYSTONE_ENGINE_KEY",
        "LD_PRELOAD",
        "PATH",
        "CUDA_VISIBLE_DEVICES",
        "VLLM_PORT",
        "VLLM_ALLOW_INSECURE_SERIALIZATION",
        "PYTHONHOME",
        "PYTHONSTARTUP",
        "PYTHONPATH",
        "VLLM_PLUGINS",
        "VLLM_SERVER_DEV_MODE",
        "VLLM_API_KEY",
        "TENSORFOLD_API_KEY",
        "TORCH_EXTENSIONS_DIR",
        "TENSORFOLD_CUDA_MEMORY_LIMIT_GB",
        "TENSORFOLD_NO_UPDATE_CHECK",
        "HOME",
        "CUDA_DEVICE_ORDER",
        "HF_HUB_OFFLINE",
        "TRANSFORMERS_OFFLINE",
        // ADR 0008 amendment 2026-10-17: SGLang's plugin selection is
        // Keystone's, and smg-grpc-servicer's settings are closed.
        "SGLANG_PLUGINS",
        "SGLANG_PLATFORM",
        "SMG_SGLANG_ZMQ_HANDSHAKE",
        // T21 / ADR 0017 §2: Python auth cannot be replaced by another server.
        "SGLANG_RUST_SERVER",
        "SGLANG_HTTP_SERVER_APP_PATH",
        "SGLANG_GRPC_PORT",
    ] {
        let e = resolve_engine_env(&map(&[]), &a, &map(&[(name, "x")])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
        let e = resolve_engine_env(&map(&[(name, "x")]), &a, &map(&[])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
    }
    // T21 (owner decision 2026-10-22): the usage-reporting opt-outs are the
    // host's `engine_telemetry`; a profile or a deployment cannot set them,
    // whatever the approval and whatever the case.
    let wide = approved(&["D*", "V*"]);
    for name in [
        "DO_NOT_TRACK",
        "VLLM_DO_NOT_TRACK",
        "VLLM_NO_USAGE_STATS",
        "do_not_track",
    ] {
        let e = resolve_engine_env(&map(&[]), &wide, &map(&[(name, "0")])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
        let e = resolve_engine_env(&map(&[(name, "0")]), &wide, &map(&[])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
    }
    // T21: the TensorFold key is refused whatever its case, through its own
    // prefix glob too; naming it alone is not a valid approval.
    assert!(ApprovedEnv::parse(&["TENSORFOLD_API_KEY".to_string()]).is_err());
    let named = approved(&["TENSORFOLD_*"]);
    for name in ["tensorfold_api_key", "TensorFold_Api_Key"] {
        for approval in [&a, &named] {
            assert!(resolve_engine_env(&map(&[]), approval, &map(&[(name, "x")])).is_err());
            assert!(resolve_engine_env(&map(&[(name, "x")]), approval, &map(&[])).is_err());
        }
    }
}

// T21 T37 / ADR 0017 §2: even a named host approval cannot select a server.
#[test]
fn sglang_server_selection_cannot_be_approved() {
    for name in [
        "SGLANG_RUST_SERVER",
        "SGLANG_HTTP_SERVER_APP_PATH",
        "SGLANG_GRPC_PORT",
    ] {
        let error = ApprovedEnv::parse(&[name.to_owned()]).unwrap_err();
        assert_eq!(error.code(), format!("engine_env_reserved:{name}"));
    }
}

// T21, ADR 0008 amendment 2026-10-17: the selection Keystone renders is the
// one the runtime guard accepts, and no approval reaches smg's settings.
#[test]
fn the_sglang_plugin_selection_matches_the_runtime_guard() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../runtime/sglang_startup_guards.py");
    let source = std::fs::read_to_string(&path).unwrap();
    assert!(source.contains(&format!(
        "\nNO_PLUGINS_SELECTION = \"{SGLANG_NO_PLUGINS}\"\n"
    )));
    assert!(matches!(
        ApprovedEnv::parse(&["SMG_*".to_string()]),
        Err(EnvRefusal::Reserved(_))
    ));
    let e = resolve_engine_env(
        &map(&[]),
        &approved(&["SGLANG_*", "S*"]),
        &map(&[(SGLANG_PLUGINS, SGLANG_NO_PLUGINS)]),
    )
    .unwrap_err();
    assert_eq!(e.code(), "engine_env_reserved:SGLANG_PLUGINS");
}

// T03: approval entries are validated; a bare glob and owned-only entries are refused.
#[test]
fn approval_entries_are_validated() {
    for bad in [
        "*",
        "mbx_*",
        "MBX_**",
        "A*B",
        "NCCL_*",
        "VLLM_HOST_IP",
        "TF_COMM_BACKEND",
        "",
    ] {
        assert!(ApprovedEnv::parse(&[bad.to_string()]).is_err(), "{bad}");
    }
    assert!(ApprovedEnv::parse(&(0..65).map(|i| format!("V{i}")).collect::<Vec<_>>()).is_err());
}

// T14: the deployment overrides the profile for one name, with provenance.
#[test]
fn deployment_overrides_profile_with_provenance() {
    let r = resolve_engine_env(
        &map(&[("SGLANG_ENABLE_X", "1")]),
        &approved(&["SGLANG_ENABLE_*"]),
        &map(&[("SGLANG_ENABLE_X", "0")]),
    )
    .unwrap();
    assert_eq!(
        r.vars["SGLANG_ENABLE_X"],
        ("0".to_string(), EnvSource::Deployment)
    );
}

// T03: values are bounded and single-line; the safe names keep their rules.
#[test]
fn values_are_bounded_and_safe_names_keep_rules() {
    let a = approved(&["MBX_*"]);
    assert!(resolve_engine_env(&map(&[]), &a, &map(&[("MBX_X", "a\nb")])).is_err());
    assert!(resolve_engine_env(&map(&[]), &a, &map(&[("MBX_X", &"x".repeat(4097))])).is_err());
    assert!(resolve_engine_env(&map(&[]), &a, &map(&[("MAX_JOBS", "4")])).is_ok());
    assert!(resolve_engine_env(&map(&[]), &a, &map(&[("MAX_JOBS", "0")])).is_err());
}

// ADR 0028 §2.1: PYTHONUNBUFFERED is the one PYTHON name that stays settable;
// an approval entry inside the owned PYTHON family is refused.
#[test]
fn python_family_is_owned_except_the_safe_name() {
    assert!(resolve_engine_env(
        &map(&[("PYTHONUNBUFFERED", "1")]),
        &approved(&[]),
        &map(&[])
    )
    .is_ok());
    assert!(ApprovedEnv::parse(&["PYTHONHOME".to_string()]).is_err());
    assert!(ApprovedEnv::parse(&["PYTHONSTART*".to_string()]).is_err());
}

// ADR 0028 §2.1: output carries name and source, never the value.
#[test]
fn redacted_view_hides_values_and_keeps_sources() {
    let r = resolve_engine_env(
        &map(&[("HF_TOKEN", "hf_secret")]),
        &approved(&["MBX_*"]),
        &map(&[("MBX_X", "also-secret")]),
    )
    .unwrap();
    let shown = serde_json::to_string(&r.redacted()).unwrap();
    assert!(!shown.contains("secret"), "{shown}");
    assert!(
        shown.contains("\"HF_TOKEN\":{\"value\":\"<redacted>\",\"source\":\"profile\"}"),
        "{shown}"
    );
    assert!(shown.contains("\"source\":\"deployment\""), "{shown}");
    assert_eq!(r.values()["HF_TOKEN"], "hf_secret");
}

// ADR 0028 §2.1: Debug output never carries a value.
#[test]
fn debug_output_hides_values() {
    let r = resolve_engine_env(
        &map(&[("HF_TOKEN", "hf_secret")]),
        &approved(&[]),
        &map(&[]),
    )
    .unwrap();
    assert!(!format!("{r:?}").contains("hf_secret"));
}

// T21: SPEC §8.2 (owner decision 2026-10-20). SGLang's dumper family and the
// SGLang names that dump requests or tensors to disk are reserved at both
// levels, in any case, whatever an approval says; a glob that only reaches a
// reserved family is not a valid approval.
#[test]
fn dump_environment_names_are_reserved() {
    let wide = approved(&["SGLANG_*", "S*", "D*"]);
    for name in [
        "DUMPER_ENABLE",
        "dumper_enable",
        "Dumper_Dir",
        "DUMPER_SERVER_PORT",
        "DUMPER_SOURCE_PATCHER_CONFIG",
        "SGLANG_DUMP_LOADER_DIR",
        "sglang_dumper_anything",
        "SGLANG_KERNEL_API_LOGLEVEL",
        "SGLANG_KERNEL_API_DUMP_DIR",
        "SGLANG_CUDA_COREDUMP",
        "sglang_cuda_coredump_dir",
        "SGLANG_DSPARK_DEBUG_DUMP",
        "SGLANG_DSPARK_ENABLE_SPS_RECORD",
        "SGLANG_EXPERT_DISTRIBUTION_RECORDER_DIR",
        "SGLANG_TORCH_PROFILER_DIR",
    ] {
        let e = resolve_engine_env(&map(&[]), &wide, &map(&[(name, "1")])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
        let e = resolve_engine_env(&map(&[(name, "1")]), &wide, &map(&[])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
    }
    for glob in [
        "DUMPER_*",
        "DUMPER_EN*",
        "SGLANG_KERNEL_API_*",
        "SGLANG_DUMP*",
    ] {
        assert!(
            matches!(
                ApprovedEnv::parse(&[glob.to_string()]),
                Err(EnvRefusal::Reserved(_))
            ),
            "{glob}"
        );
    }
    // A neighbouring SGLang name stays approvable.
    assert!(resolve_engine_env(
        &map(&[]),
        &wide,
        &map(&[("SGLANG_ENABLE_JIT_DEEPGEMM", "0")])
    )
    .is_ok());
}

// T21, ADR 0021: the published environment table is the one the check reads:
// every owned or reserved row is refused, every ordinary row is accepted.
#[test]
fn the_environment_table_matches_the_check() {
    let rows = env_table();
    assert!(rows.iter().any(|row| row.name == "DUMPER_"
        && row.class == keystone_config::engine_policy::FlagClass::Reserved));
    for row in rows {
        use keystone_config::engine_policy::{FlagClass, NameMatch};
        let name = match row.name_match {
            NameMatch::Name => row.name.clone(),
            NameMatch::Prefix => format!("{}X", row.name),
        };
        let value = if row.name == "MAX_JOBS" || row.name == "FLASHINFER_NVCC_THREADS" {
            "2"
        } else {
            "1"
        };
        let result =
            resolve_engine_env(&map(&[(&name, value)]), &ApprovedEnv::default(), &map(&[]));
        match row.class {
            FlagClass::Owned | FlagClass::Reserved => assert_eq!(
                result.unwrap_err().code(),
                format!("engine_env_reserved:{name}")
            ),
            FlagClass::Ordinary => assert!(result.is_ok(), "{name}"),
            FlagClass::Sensitive => panic!("no sensitive environment row: {name}"),
        }
    }
}

// T21 / ADR 0018 amendment A7: SGLang 1.0.0 reads `SGLANG_ADMIN_API_KEY` when
// `--admin-api-key` is unset (such as on group workers), so Keystone owns it.
#[test]
fn sglang_admin_api_key_env_is_owned() {
    let wide = ApprovedEnv::parse(&["SGLANG_*".to_owned()]).unwrap();
    for name in ["SGLANG_ADMIN_API_KEY", "sglang_admin_api_key"] {
        let e = resolve_engine_env(&map(&[]), &wide, &map(&[(name, "secret")])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
        let e = resolve_engine_env(&map(&[(name, "secret")]), &wide, &map(&[])).unwrap_err();
        assert_eq!(e.code(), format!("engine_env_reserved:{name}"));
    }
}
