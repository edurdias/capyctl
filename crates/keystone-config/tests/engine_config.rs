//! ADR 0014 (owner decisions E1, P2, Q10): deployment engine configuration,
//! reserved and sensitive options, and the memory request. CPU-only tests; none
//! of this is qualification of a native engine recipe.

use keystone_config::effective::{
    decode_effective_snapshot, deployment_command_fingerprint, resolve_effective,
    resolve_effective_with_checkpoint, resolve_memory, CheckpointFacts, MemoryInputs, ModelSource,
    PARKED_RESIDUAL_PLACEHOLDER_BYTES, VLLM_OVERHEAD_MARGIN_BYTES,
};
use keystone_config::{parse_strict, ConfigErrorCode, ConfigKind};
use keystone_domain::launch::{LaunchSettings, SafetensorsLoadStrategy, SettingSource};
use serde_json::{json, Value};

const GIB: i64 = 1 << 30;

fn fixture() -> (Value, Value) {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/f2-deployment.json")).expect("fixture JSON");
    (all["deployment"].clone(), all["host"].clone())
}

// T14: validate the guide's source-selection and draft examples as written,
// supplying only the deployment envelope and deterministic placeholder values.
#[test]
fn configuration_guide_source_examples_parse() {
    let guide = include_str!("../../../docs/operations/configuration.md");
    let mut examples = 0;
    for heading in [
        "### Selecting model source files",
        "### Speculative draft sources",
    ] {
        let section = guide.split_once(heading).expect("guide section").1;
        let end = section
            .find("\n### ")
            .into_iter()
            .chain(section.find("\n## "))
            .min()
            .unwrap_or(section.len());
        let section = &section[..end];
        for block in section.split("```yaml\n").skip(1) {
            let yaml = block.split_once("```").expect("closed YAML fence").0;
            let yaml = yaml
                .replace("<40-character commit>", &"a".repeat(40))
                .replace("<64 hex>", &"b".repeat(64));
            assert!(!yaml.contains('<'), "unhandled guide placeholder: {yaml}");
            let document = format!("name: guide-example\nengine: vllm\n{yaml}");
            let parsed = parse_strict(ConfigKind::Deployment, &document)
                .unwrap_or_else(|error| panic!("{heading}: {error}\n{document}"));
            for field in ["source", "draft"] {
                if let Some(value) = parsed["model"].get(field) {
                    let source: ModelSource = serde_json::from_value(value.clone())
                        .unwrap_or_else(|error| panic!("{heading} model.{field}: {error}"));
                    source
                        .validate()
                        .unwrap_or_else(|error| panic!("{heading} model.{field}: {error}"));
                }
            }
            examples += 1;
        }
    }
    assert_eq!(
        examples, 2,
        "validate every source example touched by PR 333"
    );
}

fn sglang_profile(host: &mut Value) {
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = "sglang".into();
    profile["args"] = json!([]);
    profile["security"]["admin_credential_ref"] = "secret://admin-key".into();
}

/// A deployment with the given extra arguments accepted, on the lab host with no
/// host-fixed arguments.
fn with_extra_args(engine: &str, args: Value) -> (Value, Value) {
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["args"] = json!([]);
    if engine == "sglang" {
        sglang_profile(&mut host);
    }
    deployment["engine_config"]["accept_extra_args"] = true.into();
    deployment["engine_config"]["extra_args"] = args;
    (deployment, host)
}

fn extra_args_error(engine: &str, args: Value) -> String {
    let (deployment, host) = with_extra_args(engine, args.clone());
    let error = resolve_effective(&deployment, &host)
        .expect_err(&format!("{engine} {args} must be refused"));
    assert_eq!(error.path, "engine_config.extra_args", "{args}: {error}");
    error.to_string()
}

/// ADR 0014 §1, SPEC §15.3: a host document still naming the profile's old
/// tuning block is refused with an error naming where the setting lives now,
/// both through the strict YAML walk and through direct resolution.
// T03
#[test]
fn moved_launch_settings_are_refused_with_a_pointer() {
    let (deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["launch_settings"] =
        json!({"engine": "vllm", "kv_cache_dtype": "auto"});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::UnknownField);
    assert_eq!(error.path, "host.runtime_profiles.local.launch_settings");
    assert!(error.to_string().contains("engine_config"), "{error}");

    let text = serde_json::to_string(&host).unwrap();
    let error = parse_strict(ConfigKind::Host, &text).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::UnknownField);
    assert!(error.to_string().contains("engine_config"), "{error}");
}

/// ADR 0014 §2: the typed block is strictly allowlisted by the YAML walk too.
// T03 T14
#[test]
fn strict_yaml_accepts_the_typed_block_and_refuses_unknown_fields() {
    let (mut deployment, _) = fixture();
    deployment["engine_config"] = json!({
        "dtype": "bfloat16", "quantization": "modelopt_fp4", "kv_cache_dtype": "fp8_e4m3",
        "context_length": 32768, "max_concurrent_requests": 16, "cuda_graphs": true,
        "language_model_only": true, "trust_remote_code": false,
        "memory": {"request": "40GiB", "kv_cache": "8GiB"},
        "vllm": {"block_size_tokens": 16, "max_num_batched_tokens": 8192,
                 "safetensors_load_strategy": "lazy"},
        "sglang": {"max_total_tokens": 65536, "chunked_prefill_size": 4096},
        "accept_extra_args": true, "extra_args": ["--reasoning-parser", "qwen3"],
    });
    parse_strict(ConfigKind::Deployment, &deployment.to_string()).unwrap();
    for (pointer, value) in [
        ("/engine_config/surprise", json!(1)),
        ("/engine_config/memory/surprise", json!("1GiB")),
        ("/engine_config/vllm/surprise", json!(1)),
    ] {
        let mut bad = deployment.clone();
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[field] = value;
        let error = parse_strict(ConfigKind::Deployment, &bad.to_string()).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::UnknownField, "{pointer}");
    }
    let mut bad = deployment.clone();
    bad["engine_config"]["memory"]["kv_cache"] = "8".into();
    let error = parse_strict(ConfigKind::Deployment, &bad.to_string()).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::InvalidUnit);
}

/// SPEC §15.3 / ADR 0014 §2 / #236: phase policy is SGLang-only and is
/// retained verbatim by effective snapshots and command identity.
// T03 T09 T14
#[test]
fn sglang_cuda_graph_phases_round_trip_without_changing_booleans() {
    for policy in [
        json!(true),
        json!(false),
        json!({"prefill": true, "decode": true}),
        json!({"prefill": true, "decode": false}),
        json!({"prefill": false, "decode": true}),
        json!({"prefill": false, "decode": false}),
    ] {
        let (mut deployment, mut host) = fixture();
        sglang_profile(&mut host);
        deployment["engine_config"]["cuda_graphs"] = policy.clone();
        parse_strict(ConfigKind::Deployment, &deployment.to_string()).unwrap();
        let effective = resolve_effective(&deployment, &host).unwrap();
        let snapshot = serde_json::to_value(&effective).unwrap();
        assert_eq!(snapshot["engine_config"]["common"]["cuda_graphs"], policy);
        assert_eq!(
            decode_effective_snapshot(&snapshot.to_string()).unwrap(),
            effective
        );
        let fingerprint = deployment_command_fingerprint(&deployment, 300_000).unwrap();
        deployment["engine_config"]["cuda_graphs"] = json!({"prefill": false, "decode": true});
        if policy != deployment["engine_config"]["cuda_graphs"] {
            assert_ne!(
                fingerprint,
                deployment_command_fingerprint(&deployment, 300_000).unwrap()
            );
        }
    }
}

/// SPEC §15.3 / ADR 0014 §2 / #236: no partial or open phase objects.
// T03 T14
#[test]
fn cuda_graph_phase_objects_are_closed_and_sglang_only() {
    for policy in [
        json!({}),
        json!({"prefill": false}),
        json!({"prefill": false, "decode": 1}),
        json!({"prefill": false, "decode": true, "other": false}),
    ] {
        let (mut deployment, mut host) = fixture();
        sglang_profile(&mut host);
        deployment["engine_config"]["cuda_graphs"] = policy;
        assert!(resolve_effective(&deployment, &host).is_err());
    }
    for engine in ["vllm", "tensorfold", "llamacpp"] {
        let (mut deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["engine"] = engine.into();
        host["runtime_profiles"]["local"]["args"] = json!([]);
        deployment["residency"] = "restart_only".into();
        deployment["engine_config"]["cuda_graphs"] = json!({"prefill": false, "decode": true});
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.cuda_graphs", "{engine}: {error}");
        assert!(
            error.to_string().contains("only supported by SGLang"),
            "{error}"
        );
    }
}

/// ADR 0014 §6 (owner decision Q10): extra arguments pass only behind the
/// deployment's explicit flag, and a host may deny them outright.
// T14 T21
#[test]
fn extra_args_need_the_flag_and_a_host_that_allows_them() {
    let (mut deployment, host) = with_extra_args("vllm", json!(["--reasoning-parser", "qwen3"]));
    let effective = resolve_effective(&deployment, &host).expect("default host allows");
    assert_eq!(
        effective.engine_config.extra_args(),
        ["--reasoning-parser", "qwen3"]
    );
    assert_eq!(
        serde_json::to_value(&effective).unwrap()["profile"]["security"]["extra_args"],
        "allowed"
    );

    deployment["engine_config"]["accept_extra_args"] = false.into();
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert!(error.to_string().contains("accept_extra_args"), "{error}");
    deployment["engine_config"]
        .as_object_mut()
        .unwrap()
        .remove("accept_extra_args");
    assert!(resolve_effective(&deployment, &host).is_err());

    let (deployment, mut host) = with_extra_args("vllm", json!(["--reasoning-parser", "qwen3"]));
    host["runtime_profiles"]["local"]["security"]["extra_args"] = "denied".into();
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert!(error.to_string().contains("denies"), "{error}");
    // Accepting nothing on a denying host is not a contradiction.
    let (mut deployment, _) = fixture();
    deployment["engine_config"]["accept_extra_args"] = true.into();
    resolve_effective(&deployment, &host).unwrap();
}

/// ADR 0014 §3: reserved settings are refused however they are spelled: exact,
/// abbreviated (both parsers accept unambiguous prefixes), negated, with an
/// inline value, as a whole reserved family, or as a configuration file.
// T14 T21
#[test]
fn reserved_options_are_refused_in_every_spelling() {
    for args in [
        json!(["--port", "9000"]),
        json!(["--po", "9000"]),
        json!(["--host=0.0.0.0"]),
        json!(["--HOST", "0.0.0.0"]),
        json!(["--api_key", "k"]),
        json!(["--no-enable-sleep-mode"]),
        json!(["--gpu-memory-util", "0.9"]),
        json!(["--kv-cache-memory-bytes", "1"]),
        json!(["--ssl-keyfile", "/k"]),
        json!(["--data-parallel-size-local", "2"]),
        json!(["--disable-log-stats"]),
        // SPEC §17 (owner decision 2026-10-09): always on.
        json!(["--enable-per-request-metrics"]),
        json!(["--no-enable-per-request-metrics"]),
        // SPEC §13.3 (owner decision 2026-10-20): request and output logging
        // are rendered off; neither switch may be restated or reversed.
        json!(["--enable-log-requests"]),
        json!(["--no-enable-log-requests"]),
        json!(["--disable-log-requests"]),
        json!(["--enable-log-outputs"]),
        json!(["--no-enable-log-outputs"]),
        json!(["--enable-log-o"]),
        json!(["--middleware", "x"]),
        json!(["--revision", "main"]),
        json!(["--config", "/etc/vllm.yaml"]),
        json!(["--conf=/etc/vllm.yaml"]),
        // The protected entry's own `--keystone-` family (its user-args marker):
        // accepted here, the renderer refused it after the host's durable
        // attempt and the launch waited out its Initialize deadline (found
        // live, matrix M38 on host-b, 2026-09-23).
        json!(["--keystone-matrix-exits-at-once"]),
        json!(["--keystone-user-args"]),
    ] {
        let text = extra_args_error("vllm", args.clone());
        assert!(
            text.contains("reserved") || text.contains("configuration-file"),
            "{args}: {text}"
        );
    }
    for args in [
        json!(["--mem-fraction-static", "0.9"]),
        json!(["--mem-frac", "0.9"]),
        json!(["--tp", "2"]),
        json!(["--tensor-parallel-size", "2"]),
        json!(["--model-path", "/m"]),
        json!(["--enable-metrics"]),
        json!(["--enable-cache-report"]),
        json!(["--enable-memory-saver"]),
        json!(["--ssl-certfile", "/c"]),
        json!(["--modelopt-export-path", "/x"]),
        json!(["--disaggregation-bootstrap-port", "1"]),
        json!(["--log-level", "debug"]),
        json!(["--config", "/etc/sglang.yaml"]),
    ] {
        let text = extra_args_error("sglang", args.clone());
        assert!(
            text.contains("reserved") || text.contains("configuration-file"),
            "{args}: {text}"
        );
    }
}

/// SPEC §8.2 (owner decision 2026-10-20): SGLang options that dump requests,
/// tensors or debug data to disk, and the watermark key file, are reserved,
/// not approval-gated: refused exact, abbreviated, with `=value`, as the
/// tensor dump family, and with every one of them approved by name.
// T21
#[test]
fn sglang_dump_destinations_are_reserved_in_every_spelling() {
    let all: Vec<String> = keystone_config::engine_policy::SGLANG_DUMP_RESERVED
        .iter()
        .map(|(field, _)| format!("--{}", field.replace('_', "-")))
        .collect();
    for args in [
        json!(["--watermark-config", "/srv/key.json"]),
        json!(["--watermark-config={\"key\": 1}"]),
        json!(["--watermark", "/srv/key.json"]),
        json!(["--watermark_config", "/srv/key.json"]),
        json!(["--debug-tensor-dump-output-folder", "/tmp/d"]),
        json!(["--debug-tensor-dump-out=/tmp/d"]),
        json!(["--debug-tensor-dump-layers", "1"]),
        json!(["--debug-tensor-dump-input-file", "/tmp/i"]),
        json!(["--debug-tensor-dump-future-option", "x"]),
        json!(["--msprobe-dump-config", "/c.json"]),
        json!(["--msprobe", "/c.json"]),
        json!(["--export-metrics-to-file"]),
        json!(["--export-metrics", "x"]),
        json!(["--export-metrics-to-file-dir", "/tmp/m"]),
        json!(["--export-metrics-to-file-d=/tmp/m"]),
        json!(["--spec-trace-dir", "/tmp/t"]),
        json!(["--spec-trace=/tmp/t"]),
    ] {
        let (deployment, mut host) = with_extra_args("sglang", args.clone());
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!(all);
        host["runtime_profiles"]["local"]["security"]["approved_paths"] = json!(["/"]);
        let error =
            resolve_effective(&deployment, &host).expect_err(&format!("{args} must be refused"));
        assert_eq!(error.path, "engine_config.extra_args", "{args}: {error}");
        assert!(error.to_string().contains("reserved"), "{args}: {error}");
    }
}

// T21 / ADR 0033 §11: external cache ownership is reserved even with approval.
#[test]
fn sglang_external_linker_is_reserved() {
    for args in [
        json!(["--enable-unified-cache-external-linker"]),
        json!(["--enable-unified-cache-ext"]),
        json!(["--unified-cache-external-linker-backend", "dynamic"]),
        json!(["--unified-cache-external-linker-b=dynamic"]),
        json!(["--unified-cache-external-linker-config", "{}"]),
        json!(["--unified-cache-external-linker-c={}"]),
    ] {
        let (deployment, mut host) = with_extra_args("sglang", args.clone());
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!([
            "--enable-unified-cache-external-linker",
            "--unified-cache-external-linker-backend",
            "--unified-cache-external-linker-config"
        ]);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.extra_args");
        assert!(error.to_string().contains("reserved"), "{args}: {error}");
    }
}

/// SPEC §8.2: rendezvous data is keystone's. Found live 2026-09-23 (M08): the
/// SGLang scheduler's torch TCP rendezvous listened on every interface, so a
/// single rank now uses a private file store and neither the rendezvous
/// address nor its port may be chosen by a deployment, even with approval.
// T21
#[test]
fn sglang_rendezvous_address_and_port_are_reserved() {
    for args in [
        json!(["--nccl-port", "29500"]),
        json!(["--nccl-port=29500"]),
        json!(["--dist-init-addr", "0.0.0.0:29500"]),
        json!(["--nccl-init-addr", "0.0.0.0:29500"]),
    ] {
        let text = extra_args_error("sglang", args.clone());
        assert!(text.contains("reserved"), "{args}: {text}");
    }
}

/// ADR 0014 §3, §4 (amended 2026-10-07, owner decision 1): the loader is the
/// typed `engine_config.vllm.safetensors_load_strategy`, so its raw spelling is
/// refused as an extra argument with or without sleep mode: one way per setting.
// T14
#[test]
fn the_raw_load_strategy_is_refused_with_or_without_sleep_mode() {
    for residency in [None, Some("restart_only")] {
        for args in [
            json!(["--safetensors-load-strategy", "lazy"]),
            json!(["--safetensors-load-strategy=eager"]),
            json!(["--safetensors-load", "lazy"]),
        ] {
            let (mut deployment, host) = with_extra_args("vllm", args.clone());
            if let Some(residency) = residency {
                deployment["residency"] = residency.into();
            }
            let error = resolve_effective(&deployment, &host)
                .expect_err(&format!("{residency:?} {args} must be refused"));
            assert_eq!(error.path, "engine_config.extra_args", "{args}: {error}");
        }
    }
}

#[test]
fn weight_affecting_options_disable_checkpoint_narrowing() {
    use keystone_config::engine_policy::has_weight_affecting_option;
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();

    assert!(!has_weight_affecting_option(&s(&[])));
    assert!(!has_weight_affecting_option(&s(&[
        "--max-model-len",
        "4096",
        "--gpu-memory-utilization=0.9",
    ])));

    for affecting in [
        &["--load-format", "pt"][..],
        &["--load_format=safetensors"][..],
        &["--enable-lora"][..],
        &["--lora-modules", "a=/models/a"][..],
        &["--lora-paths", "/models/a"][..],
        &["--speculative-config", r#"{"method":"ngram"}"#][..],
        &["--speculative-algorithm", "EAGLE"][..],
        &["--speculative-draft-model-path", "/models/draft"][..],
        &["--drafter", "/models/draft"][..],
        &["--model-draft", "/models/draft.gguf"][..],
        &["--mmproj", "/models/mmproj.gguf"][..],
        // Unparseable arguments fail closed.
        &["-f"][..],
        &["positional"][..],
    ] {
        assert!(
            has_weight_affecting_option(&s(affecting)),
            "expected weight-affecting: {affecting:?}"
        );
    }
}

// T34: an index does not describe the weights an arbitrary executable reads.
#[test]
fn only_index_aware_engines_can_exclude_weight_copies() {
    use keystone_config::engine_policy::Engine;
    let (deployment, host) = fixture();
    let mut effective = resolve_effective(&deployment, &host).unwrap();
    for engine in Engine::ALL {
        effective.profile.engine = engine;
        assert_eq!(
            effective.allows_weight_narrowing(),
            matches!(engine, Engine::Vllm | Engine::Sglang),
            "{engine:?}"
        );
    }
}

/// ADR 0014 §4 (amended 2026-10-07): a vLLM deployment may choose `eager` or
/// `lazy`; any other loader, and the field under another engine family, is
/// refused.
// T14
#[test]
fn the_load_strategy_is_a_typed_vllm_field() {
    for (value, expected) in [
        ("lazy", SafetensorsLoadStrategy::Lazy),
        ("eager", SafetensorsLoadStrategy::Eager),
    ] {
        let (mut deployment, host) = fixture();
        deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": value});
        let effective = resolve_effective(&deployment, &host).unwrap();
        let LaunchSettings::Vllm(settings) = &effective.engine_config else {
            panic!("vLLM settings");
        };
        assert_eq!(settings.safetensors_load_strategy, Some(expected));
        assert!(settings.enable_sleep_mode, "the fixture parks");
        let snapshot = serde_json::to_value(&effective).unwrap();
        assert_eq!(
            snapshot["engine_config"]["safetensors_load_strategy"],
            json!(value)
        );
        assert_eq!(
            decode_effective_snapshot(&snapshot.to_string()).unwrap(),
            effective,
            "{value} round-trips through the snapshot"
        );
    }

    for value in [json!("prefetch"), json!("torchao"), json!("Lazy"), json!(1)] {
        let (mut deployment, host) = fixture();
        deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": value});
        assert!(
            resolve_effective(&deployment, &host).is_err(),
            "{value} must be refused"
        );
    }

    let (mut deployment, mut host) = fixture();
    sglang_profile(&mut host);
    deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": "lazy"});
    let error = resolve_effective(&deployment, &host).expect_err("not vLLM");
    assert_eq!(error.path, "engine_config.vllm", "{error}");

    // The installation's host-fixed arguments and the typed field contradict
    // (outside sleep mode, where host-fixed arguments may name the loader).
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["args"] = json!(["--safetensors-load-strategy", "eager"]);
    deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": "lazy"});
    deployment["residency"] = "restart_only".into();
    let error = resolve_effective(&deployment, &host).expect_err("host-fixed duplicate");
    assert_eq!(
        error.path, "engine_config.vllm.safetensors_load_strategy",
        "{error}"
    );
}

/// ADR 0014 §4 (amended 2026-10-07): an omitted loader leaves every existing
/// deployment's command identity as it was; declaring one changes it. The
/// pinned fingerprint is the one `main` computed before the field existed.
/// Amendment A21 (owner decision 2026-10-09; note of 2026-10-15) changed what
/// an omitted loader resolves to in the *effective* configuration (`eager`
/// for a parking deployment on every memory shape, shown with its source),
/// but not the command identity, which is unaffected here either way.
// T09 T52: absent memory.share also preserves this pre-field identity.
#[test]
fn an_omitted_load_strategy_keeps_existing_identities() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"]["vllm"] = json!({"block_size_tokens": 16});
    let original = deployment_command_fingerprint(&deployment, 300_000).unwrap();
    assert_eq!(
        original,
        "c4295e65a6cb2cd8af6af4d15bb2c09e4ad47b9bed67efc8d0d9b4ac6c7f32c0"
    );
    let effective = resolve_effective(&deployment, &host).unwrap();
    let snapshot = serde_json::to_value(&effective).unwrap();
    assert!(snapshot["engine_config"]["memory"].get("share").is_none());
    let LaunchSettings::Vllm(settings) = &effective.engine_config else {
        panic!("vLLM settings");
    };
    // The fixture's host is unified memory and the fixture parks (amendment
    // A21, note of 2026-10-15): an omitted loader resolves to `eager`, shown
    // with its source.
    assert_eq!(
        settings.safetensors_load_strategy,
        Some(SafetensorsLoadStrategy::Eager)
    );
    assert_eq!(
        snapshot["engine_config"]["safetensors_load_strategy"],
        json!("eager")
    );
    assert_eq!(
        snapshot["engine_config"]["provenance"]["vllm.safetensors_load_strategy"],
        json!("keystone default")
    );
    assert_eq!(
        decode_effective_snapshot(&snapshot.to_string()).unwrap(),
        effective,
        "a defaulted loader round-trips through the snapshot"
    );

    let mut declared = deployment.clone();
    declared["engine_config"]["vllm"]["safetensors_load_strategy"] = "eager".into();
    assert_ne!(
        original,
        deployment_command_fingerprint(&declared, 300_000).unwrap()
    );

    // A declared `lazy` wins and carries no provenance entry.
    let mut lazy = deployment.clone();
    lazy["engine_config"]["vllm"]["safetensors_load_strategy"] = "lazy".into();
    let lazy = resolve_effective(&lazy, &host).unwrap();
    let LaunchSettings::Vllm(settings) = &lazy.engine_config else {
        panic!("vLLM settings");
    };
    assert_eq!(
        settings.safetensors_load_strategy,
        Some(SafetensorsLoadStrategy::Lazy)
    );
    assert!(!settings
        .provenance
        .contains_key("vllm.safetensors_load_strategy"));
}

/// ADR 0014 §2, §6: shape and duplicates. A typed field's native spelling is a
/// duplicate of the typed field; host-fixed and extra arguments may not both set
/// one option; short options and stray positionals are refused.
// T14
#[test]
fn duplicates_typed_spellings_and_malformed_lists_are_refused() {
    for (args, expected) in [
        (json!(["--max-model-len", "4096"]), "context_length"),
        (json!(["--dtype", "half"]), "dtype"),
        (json!(["--trust-remote-code"]), "trust_remote_code"),
        (json!(["--no-enforce-eager"]), "cuda_graphs"),
        (json!(["--block-size", "32"]), "block_size_tokens"),
        (json!(["--seed", "1", "--seed", "2"]), "duplicate"),
        (
            json!(["--enable-prefix-caching", "--no-enable-prefix-caching"]),
            "duplicate",
        ),
        (json!(["-q", "fp8"]), "short option"),
        (json!(["stray"]), "positional"),
        (json!(["--seed", "1", "2"]), "positional"),
        (json!(["--seed="]), "requires a value"),
    ] {
        let text = extra_args_error("vllm", args.clone());
        assert!(text.contains(expected), "{args}: {text}");
    }
    for (args, expected) in [
        (json!(["--context-length", "4096"]), "context_length"),
        (json!(["--disable-cuda-graph"]), "cuda_graphs"),
        (json!(["--max-total-tokens", "4096"]), "max_total_tokens"),
    ] {
        let text = extra_args_error("sglang", args.clone());
        assert!(text.contains(expected), "{args}: {text}");
    }
    // A negative number is a value, not a short option.
    let (deployment, host) =
        with_extra_args("sglang", json!(["--schedule-conservativeness", "-1"]));
    resolve_effective(&deployment, &host).expect("negative values pass");

    let (mut deployment, host) = fixture();
    deployment["engine_config"]["accept_extra_args"] = true.into();
    deployment["engine_config"]["extra_args"] = json!(["--max-model-len", "8192"]);
    // The lab profile fixes `--max-model-len` as a host-fixed argument.
    assert!(resolve_effective(&deployment, &host).is_err());
    let (mut deployment, host) = fixture();
    deployment["engine_config"]["context_length"] = 8192.into();
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.path, "engine_config.context_length");
}

/// ADR 0014 §8: code loading, paths, listeners and egress need the
/// installation to approve the option by name, and a path value must lie inside
/// an approved directory. Messages name options, never values.
// T21
#[test]
fn sensitive_options_need_named_host_approval() {
    for (engine, args) in [
        ("vllm", json!(["--worker-extension-cls", "pkg.Ext"])),
        ("vllm", json!(["--tool-parser-plugin", "/srv/plugins/p.py"])),
        ("vllm", json!(["--hf-token", "hf_secret_token_value"])),
        // ADR 0037 §7 (owner decision 2026-10-27 q7): `--otlp-traces-endpoint`
        // is owned now, refused whatever the host approves (not listed here).
        ("vllm", json!(["--load-format", "runai_streamer"])),
        ("vllm", json!(["--download-dir", "/srv/cache"])),
        ("vllm", json!(["--future-sidecar-port", "9100"])),
        ("vllm", json!(["--future-thing-path", "/tmp/x"])),
        ("sglang", json!(["--enable-custom-logit-processor"])),
        ("sglang", json!(["--tool-server", "http://mcp"])),
        // `--nccl-port` is reserved now (T21); another listener shape.
        ("sglang", json!(["--engine-info-bootstrap-port", "29500"])),
        ("sglang", json!(["--lora-paths", "/srv/lora/a"])),
    ] {
        let text = extra_args_error(engine, args.clone());
        assert!(text.contains("approved_options"), "{args}: {text}");
        assert!(!text.contains("hf_secret_token_value"), "{text}");
        assert!(!text.contains("collector"), "{text}");
    }

    let approve = |host: &mut Value, options: Value, paths: Value| {
        let security = &mut host["runtime_profiles"]["local"]["security"];
        security["approved_options"] = options;
        security["approved_paths"] = paths;
    };
    let (deployment, mut host) = with_extra_args("vllm", json!(["--worker-extension-cls", "x"]));
    approve(&mut host, json!(["--worker-extension-cls"]), json!([]));
    resolve_effective(&deployment, &host).expect("approved by name");

    let (deployment, mut host) =
        with_extra_args("vllm", json!(["--download-dir", "/srv/cache/hf"]));
    approve(&mut host, json!(["--download-dir"]), json!([]));
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert!(error.to_string().contains("approved_paths"), "{error}");
    approve(&mut host, json!(["--download-dir"]), json!(["/srv/cache"]));
    resolve_effective(&deployment, &host).expect("inside an approved path");
    for escape in ["/srv/cache/../etc", "/srv/cachex", "relative/dir"] {
        let (deployment, _) = with_extra_args("vllm", json!([format!("--download-dir={escape}")]));
        assert!(resolve_effective(&deployment, &host).is_err(), "{escape}");
    }

    // A chat template inside the checkpoint is ordinary; outside, it is a path.
    let (deployment, host) = with_extra_args(
        "vllm",
        json!(["--chat-template", "/srv/models/toy/chat.jinja"]),
    );
    resolve_effective(&deployment, &host).expect("inside the checkpoint");
    let (deployment, host) = with_extra_args("vllm", json!(["--chat-template", "/tmp/chat.jinja"]));
    assert!(resolve_effective(&deployment, &host).is_err());

    // An ordinary option whose name prefixes a sensitive one is still ordinary.
    let (deployment, host) = with_extra_args("vllm", json!(["--reasoning-parser", "qwen3"]));
    resolve_effective(&deployment, &host).expect("ordinary");
    // Its abbreviation of the sensitive one is not.
    extra_args_error("vllm", json!(["--reasoning-parser-plug", "x"]));
}

// T14 T21 / ADR 0018 amendment A5: new 0.34 controls cannot redirect ownership;
// scheduling and load order remain ordinary engine tuning.
#[test]
fn vllm_0340_options_keep_owned_controls_closed() {
    for option in [
        "--headless-client-handshake-address",
        "--enable-extensible-kv-cache",
        "--no-enable-extensible-kv-cache",
        "--disable-extensible-kv-cache",
        "--checkpoint-prepare-on-startup",
        "--no-checkpoint-prepare-on-startup",
    ] {
        assert!(extra_args_error("vllm", json!([option, "true"])).contains("reserved"));
    }
    for args in [
        json!(["--max-num-inflight-kv-loads", "4"]),
        json!(["--cache-aware-admission-window", "8"]),
        json!(["--cache-aware-admission-threshold", "0.5"]),
        json!(["--shuffle-safetensors-files"]),
        json!(["--no-shuffle-safetensors-files"]),
    ] {
        let (deployment, host) = with_extra_args("vllm", args);
        resolve_effective(&deployment, &host).expect("ordinary engine tuning");
    }
}

// T14 T21 / ADR 0018 amendment A6: new 0.35 controls keep scale-out, S3 tensor
// fetches, cross-process SHM naming and EC event publishing closed; ordinary
// scheduler, LoRA and tokenizer tuning remain available.
#[test]
fn vllm_0350_options_keep_owned_controls_closed() {
    for option in [
        "--tokens-only",
        "--no-tokens-only",
        "--mm-tensor-refs-config",
        "--mm-tensor-refs-config.s3_allowed_uri_prefix",
        "--mm-shm-cache-buffer-name",
        "--data-parallel-coordinator-startup-timeout-seconds",
    ] {
        let args = if option.contains("tokens-only") {
            json!([option])
        } else {
            json!([option, "value"])
        };
        let (deployment, mut host) = with_extra_args("vllm", args);
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!([option]);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert!(
            error.to_string().contains("reserved option"),
            "{option}: {error}"
        );
    }
    for args in [
        json!(["--ec-events-config", r#"{"enable_ec_cache_events":true}"#]),
        json!(["--ec-events", r#"{"enable_ec_cache_events":true}"#]),
    ] {
        let text = extra_args_error("vllm", args.clone());
        assert!(text.contains("approved_options"), "{args}: {text}");
    }
    let (deployment, mut host) = with_extra_args(
        "vllm",
        json!(["--ec-events-config", r#"{"enable_ec_cache_events":true}"#]),
    );
    host["runtime_profiles"]["local"]["security"]["approved_options"] =
        json!(["--ec-events-config"]);
    resolve_effective(&deployment, &host).expect("explicitly approved ec-events-config");

    for args in [
        json!(["--async-scheduling-depth", "2"]),
        json!(["--dbo-schedule", "balanced"]),
        json!(["--enable-lora-embedding-modules"]),
        json!(["--encoder-cache-size", "256"]),
        json!(["--lora-split-k-reduction", "kernel"]),
        json!(["--mamba-prefill-backend", "triton"]),
        json!(["--masked-token-ids", "0"]),
        json!(["--max-async-kv-loads-per-step", "4"]),
        json!(["--max-expert-lora-rank", "16"]),
        json!(["--pp-microbatch-min-tokens", "128"]),
        json!(["--max-tokenize-tokens", "65536"]),
        json!(["--mm-shm-cache-max-object-size-mb", "64"]),
    ] {
        let (deployment, host) = with_extra_args("vllm", args);
        resolve_effective(&deployment, &host).expect("ordinary 0.35 engine tuning");
    }
}

// T14 T21 / ADR 0018 amendment A7: new SGLang 1.0.0 controls keep local media
// file access, KDA DWDP sharding, HiCache storage extensions and disaggregation
// knobs closed, require named host approval for JSON configs and remote media
// domain allowlists, and keep ordinary 1.0.0 tuning flags available.
#[test]
fn sglang_100_options_keep_owned_controls_closed() {
    for (option, args) in [
        (
            "--allow-local-media-files",
            json!(["--allow-local-media-files"]),
        ),
        (
            "--no-allow-local-media-files",
            json!(["--no-allow-local-media-files"]),
        ),
        ("--kda-dwdp-size", json!(["--kda-dwdp-size", "2"])),
        (
            "--hicache-storage-head-partition",
            json!(["--hicache-storage-head-partition", "1"]),
        ),
        (
            "--hicache-storage-key-scheme",
            json!(["--hicache-storage-key-scheme", "v1"]),
        ),
        (
            "--hicache-storage-layer-partition",
            json!(["--hicache-storage-layer-partition", "1"]),
        ),
        (
            "--disaggregation-max-top-logprobs-num",
            json!(["--disaggregation-max-top-logprobs-num", "16"]),
        ),
    ] {
        let (deployment, mut host) = with_extra_args("sglang", args);
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!([option]);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert!(
            error.to_string().contains("reserved option"),
            "{option}: {error}"
        );
    }
    for args in [
        json!(["--engram-config", r#"{"placement":"cpu"}"#]),
        json!(["--engram-c", r#"{"placement":"cpu"}"#]),
        json!(["--moe-ascend-ops-config", r#"{"prefill":"alltoallv"}"#]),
        json!(["--moe-ascend-ops", r#"{"prefill":"alltoallv"}"#]),
        json!(["--allowed-media-domains", "example.com"]),
        json!(["--allowed-media", "example.com"]),
    ] {
        let text = extra_args_error("sglang", args.clone());
        assert!(text.contains("approved_options"), "{args}: {text}");
    }
    for (option, value) in [
        ("--engram-config", r#"{"placement":"cpu"}"#),
        ("--moe-ascend-ops-config", r#"{"prefill":"alltoallv"}"#),
        ("--allowed-media-domains", "example.com"),
    ] {
        let (deployment, mut host) = with_extra_args("sglang", json!([option, value]));
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!([option]);
        resolve_effective(&deployment, &host).expect("explicitly approved 1.0.0 option");
    }
    for args in [
        json!(["--hybrid-cache-checkpoints-level", "3"]),
        json!(["--gc-freeze-on-idle-secs", "30"]),
        json!(["--shortest-prefill-aging-factor", "2.0"]),
        json!(["--paged-experts-enable-disk"]),
        json!(["--paged-experts-host-memory-gb", "48"]),
        json!(["--disable-normalize-embedding"]),
        json!(["--media-url-timeout", "10"]),
        json!(["--log-schedule-decisions"]),
        json!(["--enable-token-space-processor"]),
        json!(["--enable-prefill-weight-versions"]),
        json!(["--speculative-dspark-lm-head-dtype", "mxfp8"]),
    ] {
        let (deployment, host) = with_extra_args("sglang", args);
        resolve_effective(&deployment, &host).expect("ordinary SGLang 1.0.0 tuning");
    }
}

/// ADR 0037 §7 (owner decision 2026-10-27, question 7): the engines' tracing
/// options are Keystone's; an approval that admitted `--otlp-traces-endpoint`
/// before no longer does. Messages name the option, never the value.
// T48 T21
#[test]
fn an_approved_tracing_endpoint_is_refused_as_owned() {
    for (engine, args) in [
        (
            "vllm",
            json!(["--otlp-traces-endpoint", "http://collector:4317"]),
        ),
        (
            "vllm",
            json!(["--otlp_traces_endpoint=http://collector:4317"]),
        ),
        ("vllm", json!(["--collect-detailed-traces", "all"])),
        (
            "sglang",
            json!(["--otlp-traces-endpoint", "http://collector:4317"]),
        ),
        ("sglang", json!(["--enable-trace"])),
    ] {
        let (deployment, mut host) = with_extra_args(engine, args.clone());
        host["runtime_profiles"]["local"]["security"]["approved_options"] = json!([
            "--otlp-traces-endpoint",
            "--collect-detailed-traces",
            "--enable-trace"
        ]);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.extra_args", "{args}: {error}");
        let text = error.to_string();
        assert!(text.contains("reserved option"), "{args}: {text}");
        assert!(!text.contains("collector"), "{text}");
    }
}

/// ADR 0014 §8: vLLM `--speculative-config` is a JSON object. With named
/// approval it is admitted when every key is on the closed list and its draft
/// `model` lies inside an approved directory; anything else is refused (found
/// live 2026-09-25: as a plain path option no value could ever be approved).
// T21
#[test]
fn speculative_config_is_admitted_key_by_key() {
    let approve = |host: &mut Value| {
        let security = &mut host["runtime_profiles"]["local"]["security"];
        security["approved_options"] = json!(["--speculative-config"]);
        security["approved_paths"] = json!(["/srv/models"]);
    };
    for config in [
        r#"{"method":"mtp","num_speculative_tokens":3}"#,
        r#"{"method":"dflash","model":"/srv/models/draft","num_speculative_tokens":7}"#,
        r#"{"model":"/srv/models/draft","num_speculative_tokens":2}"#,
        r#"{"method":"mtp","num_speculative_tokens":3,"moe_backend":"triton"}"#,
        r#"{"method":"dflash","model":"/srv/models/draft","draft_lm_head_quantization":"fp8"}"#,
        r#"{"method":"eagle3","model":"/srv/models/draft","draft_lm_head_quantization":"nvfp4"}"#,
    ] {
        let (deployment, mut host) =
            with_extra_args("vllm", json!(["--speculative-config", config]));
        approve(&mut host);
        resolve_effective(&deployment, &host).unwrap_or_else(|e| panic!("{config}: {e}"));
    }
    // Unapproved by name: refused even without a path.
    let text = extra_args_error(
        "vllm",
        json!(["--speculative-config", r#"{"method":"mtp"}"#]),
    );
    assert!(text.contains("approved_options"), "{text}");
    for config in [
        r#"{"model":"/etc/draft"}"#,
        r#"{"model":"/srv/models/../etc"}"#,
        r#"{"model":"org/repo"}"#,
        r#"{"model":["/srv/models/draft"]}"#,
        r#"{"method":"mtp","tokenizer":"/srv/models/t"}"#,
        r#"{"method":"mtp","draft_model_config":{"x":1}}"#,
        r#"["/srv/models/draft"]"#,
        "/srv/models/draft",
    ] {
        let (deployment, mut host) =
            with_extra_args("vllm", json!(["--speculative-config", config]));
        approve(&mut host);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert!(
            error.to_string().contains("approved_paths"),
            "{config}: {error}"
        );
        assert!(!error.to_string().contains("/etc"), "{error}");
    }
}

/// ADR 0014 §8, SPEC §8.2: sensitive shapes are matched on what the option can
/// resolve to, not only on the spelling given. Listener, bind, endpoint, IP,
/// folder and JSON configuration options (a `*-config` value can name paths
/// and endpoints the checks here never see) need named approval, including
/// abbreviations of the installed parsers' own names; multi-node rendezvous
/// and the gRPC and SSL-refresh servers are keystone's, so they are reserved.
// T21 T22
#[test]
fn sensitive_shapes_and_abbreviations_need_approval() {
    for (engine, args) in [
        (
            "sglang",
            json!(["--decoupled-spec-bind", "tcp://0.0.0.0:1"]),
        ),
        (
            "sglang",
            json!(["--decoupled-spec-connect-endpoints", "tcp://x"]),
        ),
        ("sglang", json!(["--engine-info", "29500"])),
        ("sglang", json!(["--decrypted-config", "/tmp/c"])),
        (
            "sglang",
            json!([
                "--remote-instance-weight-loader-seed-instance-ip",
                "10.0.0.1"
            ]),
        ),
        ("sglang", json!(["--model-loader-extra-config", "{}"])),
        ("vllm", json!(["--compilation-config", "{\"level\": 3}"])),
        ("vllm", json!(["--compilation-config.level", "3"])),
        ("vllm", json!(["--future-peer-endpoints", "a,b"])),
        ("vllm", json!(["--future-peer-ip", "10.0.0.1"])),
        ("vllm", json!(["--numa-bind"])),
        ("vllm", json!(["--kv-events", "{}"])),
        // vLLM 0.30.0: watermarking and Engram JSON configurations, and
        // abbreviations of them.
        ("vllm", json!(["--watermark-config", "{}"])),
        ("vllm", json!(["--watermark", "{}"])),
        ("vllm", json!(["--engram-config", "{}"])),
        ("vllm", json!(["--engram", "{}"])),
        // Code loading: a class, a plugin or a loader, and abbreviations.
        ("vllm", json!(["--scheduler-cls", "pkg.Scheduler"])),
        ("vllm", json!(["--scheduler-c", "pkg.Scheduler"])),
        ("vllm", json!(["--io-processor-plugin", "p"])),
        ("vllm", json!(["--io-processor", "p"])),
        ("sglang", json!(["--custom-weight-loader", "pkg.load"])),
        ("sglang", json!(["--future-thing-class", "pkg.C"])),
    ] {
        let text = extra_args_error(engine, args.clone());
        assert!(text.contains("approved_options"), "{engine} {args}: {text}");
    }
    for args in [
        json!(["--master-ad", "10.0.0.1"]),
        json!(["--master-addr", "10.0.0.1"]),
        json!(["--master-port", "29500"]),
        json!(["--nnodes", "2"]),
        json!(["--node-rank", "1"]),
        json!(["--grpc"]),
        json!(["--enable-ssl-refresh"]),
        // vLLM 0.30.0: scale-out registers extra serving routes.
        json!(["--enable-scale-out"]),
        json!(["--enable-scale"]),
        json!(["--no-enable-scale-out"]),
        // vLLM 0.32.0: a second, gRPC listener beside HTTP.
        json!(["--grpc-port", "50051"]),
        json!(["--grpc-port=0"]),
        // T14 T21 / SPEC §8.2: vLLM 0.33.0's backend and stack dumps.
        json!(["--sleep-mode-backend", "checkpoint"]),
        json!(["--sleep_mode_backend=checkpoint"]),
        json!(["--sleep-mode-b", "checkpoint"]),
        json!(["--watchdog-config", "{\"dump_dir\":\"/tmp/dumps\"}"]),
        json!(["--watchdog-config.dump_dir=/tmp/dumps"]),
        json!(["--watchdog-c", "{}"]),
        // T14 T21: EnableDisableAction aliases keep their reservations.
        json!(["--disable-sleep-mode"]),
        json!(["--disable-log-outputs"]),
        json!(["--disable-per-request-metrics"]),
        json!(["--enable-log-stats"]),
        json!(["--enable-uvicorn-access-log"]),
        json!(["--disable-ssl-refresh"]),
        json!(["--disable-scale-out"]),
    ] {
        let text = extra_args_error("vllm", args.clone());
        assert!(text.contains("reserved"), "{args}: {text}");
    }
    // Approved by name, the configuration option passes.
    let (deployment, mut host) =
        with_extra_args("vllm", json!(["--compilation-config", "{\"level\": 3}"]));
    host["runtime_profiles"]["local"]["security"]["approved_options"] =
        json!(["--compilation-config"]);
    resolve_effective(&deployment, &host).expect("approved by name");
}

/// ADR 0014 §8: approvals are long option names and absolute directories.
// T03
#[test]
fn approval_lists_are_validated() {
    for (field, value) in [
        ("approved_options", json!(["worker-cls"])),
        ("approved_options", json!(["--worker-cls=x"])),
        ("approved_paths", json!(["relative"])),
        ("approved_paths", json!(["/srv/../etc"])),
    ] {
        let (deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["security"][field] = value.clone();
        assert!(
            resolve_effective(&deployment, &host).is_err(),
            "{field} {value}"
        );
    }
}

/// ADR 0014 §5 (owner decision P2): the memory request arithmetic.
// T14
#[test]
fn memory_request_is_declared_or_derived() {
    let margin = VLLM_OVERHEAD_MARGIN_BYTES;
    let base = MemoryInputs {
        request: None,
        kv_cache: None,
        declared_ready_total: None,
        weights: None,
        margin,
    };
    // Neither declared: refused, an engine default takes all free memory.
    let error = resolve_memory(base).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::MissingRequired);

    // Request derived from weights + KV + margin.
    let (memory, derived) = resolve_memory(MemoryInputs {
        kv_cache: Some(8 * GIB),
        weights: Some(16 * GIB),
        ..base
    })
    .unwrap();
    assert_eq!(memory.request_bytes, 16 * GIB + 8 * GIB + margin);
    assert_eq!(derived, [("memory.request", SettingSource::Derived)]);

    // KV derived from request − weights − margin.
    let (memory, derived) = resolve_memory(MemoryInputs {
        request: Some(40 * GIB),
        weights: Some(16 * GIB),
        ..base
    })
    .unwrap();
    assert_eq!(memory.kv_cache_bytes, 40 * GIB - 16 * GIB - margin);
    assert_eq!(derived, [("memory.kv_cache", SettingSource::Derived)]);

    // A derived KV that is not positive is refused.
    let error = resolve_memory(MemoryInputs {
        request: Some(20 * GIB),
        weights: Some(16 * GIB),
        ..base
    })
    .unwrap_err();
    assert_eq!(error.path, "engine_config.memory.kv_cache");

    // Derivation without the checkpoint's size is not materializable yet.
    for inputs in [
        MemoryInputs {
            kv_cache: Some(8 * GIB),
            ..base
        },
        MemoryInputs {
            request: Some(40 * GIB),
            ..base
        },
    ] {
        let error = resolve_memory(inputs).unwrap_err();
        assert_eq!(error.code, ConfigErrorCode::NotMaterializable, "{error}");
    }

    // Both declared: no weights needed; KV above the request refused.
    let (memory, derived) = resolve_memory(MemoryInputs {
        request: Some(40 * GIB),
        kv_cache: Some(8 * GIB),
        ..base
    })
    .unwrap();
    assert_eq!(
        (memory.request_bytes, memory.kv_cache_bytes),
        (40 * GIB, 8 * GIB)
    );
    assert!(derived.is_empty());
    assert!(resolve_memory(MemoryInputs {
        request: Some(8 * GIB),
        kv_cache: Some(9 * GIB),
        ..base
    })
    .is_err());
    // Weights plus KV must fit in a declared request.
    assert!(resolve_memory(MemoryInputs {
        request: Some(20 * GIB),
        kv_cache: Some(8 * GIB),
        weights: Some(16 * GIB),
        ..base
    })
    .is_err());
    // An explicit resources Ready total is the request; a different declared
    // request is a contradiction.
    let (memory, _) = resolve_memory(MemoryInputs {
        kv_cache: Some(4 * GIB),
        declared_ready_total: Some(8 * GIB),
        ..base
    })
    .unwrap();
    assert_eq!(memory.request_bytes, 8 * GIB);
    assert!(resolve_memory(MemoryInputs {
        request: Some(9 * GIB),
        kv_cache: Some(4 * GIB),
        declared_ready_total: Some(8 * GIB),
        ..base
    })
    .is_err());
    // Overflow and non-positive values are refused, never wrapped.
    for inputs in [
        MemoryInputs {
            kv_cache: Some(i64::MAX),
            weights: Some(i64::MAX),
            ..base
        },
        MemoryInputs {
            request: Some(i64::MAX),
            weights: Some(-1),
            ..base
        },
        MemoryInputs {
            request: Some(0),
            kv_cache: Some(1),
            ..base
        },
        MemoryInputs {
            request: Some(1),
            kv_cache: Some(-1),
            ..base
        },
    ] {
        assert!(resolve_memory(inputs).is_err(), "{inputs:?}");
    }
}

/// Non-positive derived KV diagnostics expose the actual byte operands.
/// `weight_bytes` is the weights this instance is sized with, not the source total.
// T14
#[test]
fn non_positive_derived_kv_names_request_weights_and_margin() {
    for request in [20 * GIB, 24 * GIB] {
        let error = resolve_memory(MemoryInputs {
            request: Some(request),
            kv_cache: None,
            declared_ready_total: None,
            weights: Some(16 * GIB),
            margin: 8 * GIB,
        })
        .unwrap_err();
        assert_eq!(error.path, "engine_config.memory.kv_cache");
        assert_eq!(error.code, ConfigErrorCode::UnsupportedCombination);
        assert!(
            error.to_string().contains(&format!(
                "the derived KV cache (request_bytes={request} minus \
                 weight_bytes=17179869184 minus margin_bytes=8589934592) is not positive \
                 (derived_kv_cache_bytes={})",
                request - 24 * GIB
            )),
            "{error}"
        );
    }
}

fn without_resources(deployment: &mut Value) {
    deployment.as_object_mut().unwrap().remove("resources");
}

/// ADR 0014 §5: with no `resources:` block the phases are derived from the
/// memory request; the effective configuration says so, and a snapshot
/// re-derives them exactly.
// T14 T08
#[test]
fn phases_derive_from_the_memory_request_and_snapshot_exactly() {
    for (residency, parked) in [
        ("deep", PARKED_RESIDUAL_PLACEHOLDER_BYTES),
        ("restart_only", 0),
    ] {
        let (mut deployment, host) = fixture();
        without_resources(&mut deployment);
        deployment["residency"] = residency.into();
        deployment["engine_config"]["memory"] = json!({"request": "12GiB", "kv_cache": "4GiB"});
        let effective = resolve_effective(&deployment, &host).unwrap();
        let overhead = keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
        // ADR 0014 amendment A8: the cold phase adds the first start's graphs.
        assert_eq!(
            effective.resources.cold.allocations[0].bytes,
            12 * GIB + keystone_config::effective::STARTUP_GRAPH_ALLOWANCE_BYTES + overhead,
            "{residency}"
        );
        for phase in [
            &effective.resources.cold,
            &effective.resources.ready,
            &effective.resources.parking,
            &effective.resources.wake,
        ] {
            // The request and the engine's CUDA context and graphs.
            if !std::ptr::eq(phase, &effective.resources.cold) {
                assert_eq!(
                    phase.allocations[0].bytes,
                    12 * GIB + overhead,
                    "{residency}"
                );
            }
            assert_eq!(phase.allocations[0].domain, "unified");
            assert_eq!(phase.devices.len(), 1);
        }
        assert_eq!(effective.resources.parked.allocations[0].bytes, parked);
        assert!(effective.resources.parked.devices.is_empty());
        assert_eq!(
            effective.engine_config.provenance()["resources"],
            SettingSource::Derived
        );
        let snapshot = serde_json::to_value(&effective).unwrap();
        assert_eq!(
            decode_effective_snapshot(&snapshot.to_string()).unwrap(),
            effective,
            "{residency}"
        );
        // A forged derived phase is refused: it is re-derived, not trusted.
        let mut forged = snapshot.clone();
        forged["resources"]["ready"]["allocations"][0]["bytes"] = json!(13 * GIB);
        assert!(decode_effective_snapshot(&forged.to_string()).is_err());
    }
}

/// ADR 0014 §5, §7: the checkpoint manifest's weight size lets a deployment
/// omit its request; the snapshot records the weights so it re-derives the
/// same request, and a forged weight size is refused.
// T14 T08
#[test]
fn a_request_derived_from_checkpoint_weights_round_trips() {
    let (mut deployment, host) = fixture();
    without_resources(&mut deployment);
    deployment["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert_eq!(error.code, ConfigErrorCode::NotMaterializable);

    let facts = CheckpointFacts {
        weights_bytes: Some(10 * GIB),
        ..Default::default()
    };
    let effective = resolve_effective_with_checkpoint(&deployment, &host, facts).unwrap();
    let memory = effective.engine_config.memory();
    assert_eq!(
        memory.request_bytes,
        10 * GIB + 4 * GIB + VLLM_OVERHEAD_MARGIN_BYTES
    );
    assert_eq!(memory.weights_bytes, Some(10 * GIB));
    assert_eq!(
        effective.resources.ready.allocations[0].bytes,
        memory.request_bytes + keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES
    );
    let snapshot = serde_json::to_value(&effective).unwrap();
    assert_eq!(
        decode_effective_snapshot(&snapshot.to_string()).unwrap(),
        effective
    );
    let mut forged = snapshot.clone();
    forged["engine_config"]["memory"]["weights_bytes"] = json!(9 * GIB);
    assert!(decode_effective_snapshot(&forged.to_string()).is_err());
}

/// T14 / ADR 0014 §4: defaults and derivations snapshot and re-derive; a
/// snapshot cannot claim a keystone default it did not get.
// T14
#[test]
fn engine_config_snapshots_revalidate_and_cannot_be_forged() {
    for engine in ["vllm", "sglang"] {
        let (mut deployment, mut host) = fixture();
        if engine == "sglang" {
            sglang_profile(&mut host);
        } else {
            host["runtime_profiles"]["local"]["args"] = json!([]);
        }
        deployment["engine_config"] = json!({
            "dtype": "bfloat16", "context_length": 8192, "language_model_only": true,
            "memory": {"kv_cache": "4GiB"}, "accept_extra_args": true,
            "extra_args": ["--seed", "7"],
        });
        let effective = resolve_effective(&deployment, &host).unwrap();
        let snapshot = serde_json::to_value(&effective).unwrap();
        assert_eq!(
            decode_effective_snapshot(&snapshot.to_string()).unwrap(),
            effective,
            "{engine}"
        );
        for (pointer, value) in [
            ("/engine_config/common/context_length", json!(4096)),
            ("/engine_config/extra_args", json!(["--seed", "8"])),
            ("/engine_config/memory/request_bytes", json!(9 * GIB)),
        ] {
            let mut forged = snapshot.clone();
            *forged.pointer_mut(pointer).unwrap() = value;
            assert!(
                decode_effective_snapshot(&forged.to_string()).is_err(),
                "{engine} {pointer}"
            );
        }
        if engine == "sglang" {
            let mut forged = snapshot.clone();
            forged["engine_config"]["tokenizer_workers"] = json!(4);
            assert!(decode_effective_snapshot(&forged.to_string()).is_err());
        }
    }
}

/// ADR 0014 §1: the engine configuration is part of what a deploy command asks
/// for, so two commands differing only there have different identities.
// T09
#[test]
fn engine_config_is_part_of_the_command_identity() {
    let (deployment, _) = fixture();
    let original = deployment_command_fingerprint(&deployment, 300_000).unwrap();
    let mut changed = deployment.clone();
    changed["engine_config"]["context_length"] = 8192.into();
    assert_ne!(
        original,
        deployment_command_fingerprint(&changed, 300_000).unwrap()
    );
    let mut equivalent = deployment.clone();
    equivalent["engine_config"]["memory"]["kv_cache"] = "4096MiB".into();
    assert_eq!(
        original,
        deployment_command_fingerprint(&equivalent, 300_000).unwrap()
    );
    let mut derived = deployment;
    without_resources(&mut derived);
    derived["engine_config"]["memory"]["request"] = "8GiB".into();
    deployment_command_fingerprint(&derived, 300_000).expect("resources may be omitted");
}

/// ADR 0014 §5: derivation needs one memory domain and a selected device.
// T14
#[test]
fn derivation_refuses_what_it_cannot_place() {
    let (mut deployment, host) = fixture();
    without_resources(&mut deployment);
    deployment["engine_config"]["memory"] = json!({"request": "8GiB", "kv_cache": "4GiB"});
    deployment["devices"] = json!([]);
    assert!(resolve_effective(&deployment, &host).is_err());
}

/// SPEC §3: vLLM's development mode is never derived for a host that opted out.
// T21
#[test]
fn sleep_mode_follows_the_host_switch() {
    let (mut deployment, mut host) = fixture();
    deployment["residency"] = "restart_only".into();
    host["runtime_profiles"]["local"]["security"]["deep_park"] = "disabled".into();
    let effective = resolve_effective(&deployment, &host).unwrap();
    let LaunchSettings::Vllm(settings) = &effective.engine_config else {
        panic!("vLLM settings");
    };
    assert!(!settings.enable_sleep_mode);
}

/// SPEC §13.3 amendment (owner decision 2026-09-25): `cuda_home` is an
/// optional, host-approved profile field (absolute and normalized). It reaches
/// the effective profile and the recipe fingerprint only when set, so existing
/// fingerprints do not change.
// T21 T03
#[test]
fn a_profile_cuda_home_is_absolute_and_only_fingerprinted_when_set() {
    let (deployment, host) = fixture();
    let plain = resolve_effective(&deployment, &host).unwrap();
    assert_eq!(plain.profile.cuda_home, None);
    let encoded = serde_json::to_value(&plain.profile).unwrap();
    assert!(encoded.get("cuda_home").is_none(), "{encoded}");

    let mut with_cuda = host.clone();
    with_cuda["runtime_profiles"]["local"]["cuda_home"] = json!("/usr/local/cuda-13.0");
    let resolved = resolve_effective(&deployment, &with_cuda).unwrap();
    assert_eq!(
        resolved.profile.cuda_home.as_deref(),
        Some("/usr/local/cuda-13.0")
    );
    assert_ne!(resolved.recipe_fingerprint, plain.recipe_fingerprint);

    for bad in ["usr/local/cuda", "/usr/local/../cuda", ""] {
        let mut host = host.clone();
        host["runtime_profiles"]["local"]["cuda_home"] = json!(bad);
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "runtime_profiles.cuda_home", "{bad}: {error}");
    }
}

/// Owner decision 2026-09-25: a profile `env` may override the JIT build
/// limits with a positive integer; anything else stays refused. (ADR 0028
/// §2.1: other non-owned names are now admitted, so they are not refused here.)
// T21
#[test]
fn profile_env_build_limits_are_positive_integers() {
    let (deployment, host) = fixture();
    let mut ok = host.clone();
    ok["runtime_profiles"]["local"]["env"] =
        json!({"MAX_JOBS": "4", "FLASHINFER_NVCC_THREADS": "1"});
    resolve_effective(&deployment, &ok).expect("positive build limits");
    for (name, value) in [
        ("MAX_JOBS", "0"),
        ("MAX_JOBS", "many"),
        ("FLASHINFER_NVCC_THREADS", "-1"),
    ] {
        let mut bad = host.clone();
        bad["runtime_profiles"]["local"]["env"] = json!({ name: value });
        let error = resolve_effective(&deployment, &bad).unwrap_err();
        assert_eq!(
            error.path, "runtime_profiles.env",
            "{name}={value}: {error}"
        );
    }
}
