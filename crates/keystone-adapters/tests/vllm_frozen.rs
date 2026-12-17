//! The shared vLLM launch plan built from an already-resolved effective
//! deployment (Spec §3). The embedded coordinator and the remote host agent
//! both render through this one builder, so the live-proven S1 recipe cannot
//! drift between the two paths. Nothing here qualifies a native engine recipe.

use keystone_adapters::vllm::{park_policy, plan_from_effective, render_command, VllmPlanError};
use keystone_adapters::ParkPolicy;
use keystone_config::effective::{resolve_effective, CudaNamespace, EffectiveDeployment};
use keystone_domain::launch::LaunchSettings;
use serde_json::{json, Value};

fn fixture() -> (Value, Value) {
    let source: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    (
        source["input"]["deployment"].clone(),
        source["input"]["host"].clone(),
    )
}

fn effective(deep_park: &str) -> EffectiveDeployment {
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["security"]["deep_park"] = json!(deep_park);
    if deep_park != "enabled" {
        deployment["residency"] = json!("restart_only");
    }
    resolve_effective(&deployment, &host).unwrap()
}

/// Spec §3: keystone owns the listener, the port and the served name; the plan is
/// the frozen profile's, never something a caller supplies as argv.
// T14
#[test]
fn a_plan_renders_the_frozen_profile_on_the_leased_port() {
    let effective = effective("disabled");
    let plan = plan_from_effective(
        &effective,
        8123,
        "/var/log/keystone/i-1.log".into(),
        "/opt/keystone/runtime".into(),
    )
    .unwrap();
    assert_eq!(plan.engine_bin, "/bin/true");
    assert_eq!(plan.engine_path_extra.as_deref(), Some("/bin"));
    assert_eq!(plan.model_path, "/srv/models/toy");
    assert_eq!(plan.port, 8123);
    assert_eq!(plan.served_model_name, "toy");
    assert_eq!(plan.engine_args, vec!["--max-model-len", "4096"]);
    assert_eq!(plan.granted.kv_cache_bytes, Some(4 << 30));
    // ADR 0014 §3: the utilization gate is reserved and rendered by keystone.
    assert_eq!(
        plan.granted.gpu_utilization_units,
        Some(u64::from(keystone_adapters::vllm::GPU_UTILIZATION_GATE_PCT) * 100_000_000)
    );
    assert_eq!(plan.granted.swap_space_bytes, None);
    assert!(plan.api_key.is_none());
    assert_eq!(
        plan.engine_log.as_deref(),
        Some("/var/log/keystone/i-1.log")
    );
    assert_eq!(plan.runtime_dir.as_deref(), Some("/opt/keystone/runtime"));
    let rendered = render_command(&plan).unwrap();
    let argv = rendered.argv.join(" ");
    // Owner decision Q11: the installation's interpreter runs keystone's entry.
    // SPEC §9.1 / T21: -B, no bytecode beside the checked runtime source.
    assert!(argv.starts_with(
        "/bin/python3 -B /opt/keystone/runtime/vllm_entry.py serve /srv/models/toy --host 127.0.0.1"
    ));
    assert!(argv.contains("--port 8123"));
    assert!(argv.contains("--served-model-name toy"));
    assert!(!argv.contains("--api-key"));
}

/// SPEC §9.1: the development mode vLLM's park controls live behind is rendered
/// only when the host enabled deep park and the profile asks for sleep mode.
// T21
#[test]
fn sleep_mode_follows_the_host_deep_park_switch() {
    let disabled = effective("disabled");
    let plan = plan_from_effective(&disabled, 8123, "l".into(), "/r".into()).unwrap();
    assert!(plan.sleep_flags.is_empty());
    assert_eq!(park_policy(&disabled), ParkPolicy::Disabled);
    assert_eq!(
        render_command(&plan)
            .unwrap()
            .env
            .get("VLLM_SERVER_DEV_MODE"),
        Some(&"0".to_string())
    );

    let enabled = effective("enabled");
    let plan = plan_from_effective(&enabled, 8123, "l".into(), "/r".into()).unwrap();
    // ADR 0014 amendment A21 (note of 2026-10-15): an undeclared loader on a
    // parking deployment defaults to `eager` on every memory shape.
    assert_eq!(
        plan.sleep_flags,
        vec![
            "--enable-sleep-mode",
            "--safetensors-load-strategy",
            "eager"
        ]
    );
    assert_eq!(park_policy(&enabled), ParkPolicy::Enabled);
    let rendered = render_command(&plan).unwrap();
    assert_eq!(
        rendered.env.get("VLLM_SERVER_DEV_MODE"),
        Some(&"1".to_string())
    );
    assert!(rendered
        .argv
        .windows(2)
        .any(|w| w == ["--middleware", "keystone_vllm_guard.RequireEngineKey"]));
}

/// ADR 0014 §4 (amended 2026-10-07, owner decision 1; amendment A21, note of
/// 2026-10-15): under sleep mode the loader stays beside the switch,
/// resolved from the deployment's choice or keystone's default `eager`;
/// outside sleep mode a declared loader renders once as a typed field and a
/// defaulted one renders nothing (vLLM's own default).
// T14 T21
#[test]
fn the_load_strategy_follows_the_deployment_setting() {
    let strategy = |argv: &[String]| -> Vec<String> {
        argv.windows(2)
            .filter(|w| w[0] == "--safetensors-load-strategy")
            .map(|w| w[1].clone())
            .collect()
    };
    let render = |deep_park: &str, declared: Option<&str>| {
        let (mut deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["security"]["deep_park"] = json!(deep_park);
        if deep_park != "enabled" {
            deployment["residency"] = json!("restart_only");
        }
        if let Some(declared) = declared {
            deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": declared});
        }
        let effective = resolve_effective(&deployment, &host).unwrap();
        let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
        let argv = render_command(&plan).unwrap().argv;
        (plan.sleep_flags, strategy(&argv))
    };

    // The fixture's host is unified memory; an undeclared loader still
    // resolves to `eager` (amendment A21, note of 2026-10-15).
    let (sleep, rendered) = render("enabled", None);
    assert_eq!(
        sleep,
        [
            "--enable-sleep-mode",
            "--safetensors-load-strategy",
            "eager"
        ]
    );
    assert_eq!(rendered, ["eager"]);

    let (sleep, rendered) = render("enabled", Some("lazy"));
    assert_eq!(
        sleep,
        ["--enable-sleep-mode", "--safetensors-load-strategy", "lazy"]
    );
    assert_eq!(rendered, ["lazy"]);

    let (sleep, rendered) = render("disabled", Some("lazy"));
    assert!(sleep.is_empty());
    assert_eq!(rendered, ["lazy"]);

    let (sleep, rendered) = render("disabled", None);
    assert!(sleep.is_empty());
    assert!(rendered.is_empty());
}

/// ADR 0014 amendment A21 (note of 2026-10-15): absent a declared choice, a
/// parking deployment's loader defaults to `eager` on unified memory and on
/// a discrete GPU alike (the fixture parks: residency `deep`, deep park
/// enabled). A declared choice wins on either shape, and the resolved value
/// (declared or defaulted) always renders under sleep mode.
// T14 T21
#[test]
fn the_default_load_strategy_is_eager_on_every_memory_shape() {
    let strategy = |argv: &[String]| -> Vec<String> {
        argv.windows(2)
            .filter(|w| w[0] == "--safetensors-load-strategy")
            .map(|w| w[1].clone())
            .collect()
    };
    let render = |discrete: bool, declared: Option<&str>| {
        let (mut deployment, mut host) = fixture();
        if discrete {
            host["resource_policy"]["domains"] = json!({
                "system": {"memory": "distinct", "managed_limit": "30GiB",
                           "free_reserve": "12GiB", "parked_limit": "15GiB"},
                "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                         "free_reserve": "1536MiB", "parked_limit": "2GiB"}
            });
            host["resource_policy"]["devices"] =
                json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
            let object = deployment.as_object_mut().unwrap();
            object.remove("resources");
            deployment["engine_config"]["memory"] =
                json!({"request": "12GiB", "kv_cache": "4GiB", "startup": "12GiB"});
        }
        if let Some(declared) = declared {
            deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": declared});
        }
        // The fixture already parks (residency `deep`, deep park enabled).
        let effective = resolve_effective(&deployment, &host).unwrap();
        let LaunchSettings::Vllm(settings) = &effective.engine_config else {
            panic!("vLLM settings");
        };
        let defaulted = settings
            .provenance
            .contains_key("vllm.safetensors_load_strategy");
        let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
        let argv = render_command(&plan).unwrap().argv;
        (
            settings
                .safetensors_load_strategy
                .map(|s| s.as_str().to_owned()),
            defaulted,
            plan.sleep_flags,
            strategy(&argv),
        )
    };

    let (effective, defaulted, sleep, rendered) = render(false, None);
    assert_eq!(effective.as_deref(), Some("eager"));
    assert!(defaulted, "an undeclared choice is a keystone default");
    assert_eq!(
        sleep,
        [
            "--enable-sleep-mode",
            "--safetensors-load-strategy",
            "eager"
        ]
    );
    assert_eq!(rendered, ["eager"]);

    let (effective, defaulted, sleep, rendered) = render(true, None);
    assert_eq!(effective.as_deref(), Some("eager"));
    assert!(defaulted, "an undeclared choice is a keystone default");
    assert_eq!(
        sleep,
        [
            "--enable-sleep-mode",
            "--safetensors-load-strategy",
            "eager"
        ]
    );
    assert_eq!(rendered, ["eager"]);

    // An explicit choice wins on either shape and carries no provenance entry.
    let (effective, defaulted, sleep, rendered) = render(false, Some("lazy"));
    assert_eq!(effective.as_deref(), Some("lazy"));
    assert!(!defaulted, "a declared choice has no provenance entry");
    assert_eq!(
        sleep,
        ["--enable-sleep-mode", "--safetensors-load-strategy", "lazy"]
    );
    assert_eq!(rendered, ["lazy"]);

    let (effective, defaulted, sleep, rendered) = render(true, Some("lazy"));
    assert_eq!(effective.as_deref(), Some("lazy"));
    assert!(!defaulted, "a declared choice has no provenance entry");
    assert_eq!(
        sleep,
        ["--enable-sleep-mode", "--safetensors-load-strategy", "lazy"]
    );
    assert_eq!(rendered, ["lazy"]);
}

/// ADR 0014 amendment A21: the parking default only applies to a parking
/// deployment, because that is the only case Keystone actually renders it
/// (`VllmLaunchSettings::renders_eager_loader`). An undeclared, non-parking
/// deployment resolves no strategy at all, on unified memory or a discrete
/// GPU alike: vLLM's own default (`None`) is already memory-mapped (`lazy`)
/// loading (vLLM 0.30 `LoadConfig.safetensors_load_strategy`), so showing a
/// keystone default here would misstate what actually runs, and nothing is
/// rendered either way (command identity unchanged from before this
/// amendment).
// T14 T21
#[test]
fn an_undeclared_strategy_stays_unset_without_parking() {
    let render = |discrete: bool| {
        let (mut deployment, mut host) = fixture();
        host["runtime_profiles"]["local"]["security"]["deep_park"] = json!("disabled");
        deployment["residency"] = json!("restart_only");
        if discrete {
            host["resource_policy"]["domains"] = json!({
                "system": {"memory": "distinct", "managed_limit": "30GiB",
                           "free_reserve": "12GiB", "parked_limit": "15GiB"},
                "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                         "free_reserve": "1536MiB", "parked_limit": "2GiB"}
            });
            host["resource_policy"]["devices"] =
                json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
            let object = deployment.as_object_mut().unwrap();
            object.remove("resources");
            deployment["engine_config"]["memory"] =
                json!({"request": "12GiB", "kv_cache": "4GiB", "startup": "12GiB"});
        }
        let effective = resolve_effective(&deployment, &host).unwrap();
        let LaunchSettings::Vllm(settings) = &effective.engine_config else {
            panic!("vLLM settings");
        };
        assert_eq!(
            settings.safetensors_load_strategy, None,
            "discrete={discrete}"
        );
        assert!(
            !settings
                .provenance
                .contains_key("vllm.safetensors_load_strategy"),
            "discrete={discrete}: no default is shown for a setting with no effect"
        );
        let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
        assert!(plan.sleep_flags.is_empty(), "discrete={discrete}");
        let argv = render_command(&plan).unwrap().argv;
        assert!(
            !argv.contains(&"--safetensors-load-strategy".to_string()),
            "discrete={discrete}: {argv:?}"
        );
    };
    render(false);
    render(true);
}

/// SPEC §6.2: `restart_only` prohibits sleep calls, so an enabled host switch
/// (the ADR 0012 default) still yields no park policy for a deployment that
/// declared the restart-only tier.
// T21
#[test]
fn a_restart_only_deployment_has_no_park_policy() {
    let (mut deployment, host) = fixture();
    deployment["residency"] = json!("restart_only");
    let effective = resolve_effective(&deployment, &host).unwrap();
    assert!(effective.profile.security.deep_park.is_enabled());
    assert_eq!(park_policy(&effective), ParkPolicy::Disabled);
}

/// ADR 0036 §2, §7.2: an embeddings deployment renders `--runner pooling` in
/// the reserved block, before the marker, and parks deep with the sleep
/// mode a deep chat deployment renders; a chat deployment renders no runner.
// T47 T14 T21
#[test]
fn an_embeddings_deployment_renders_the_pooling_runner_and_sleep_mode() {
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["security"]["deep_park"] = json!("enabled");
    deployment["api"] = json!("embeddings");
    deployment.as_object_mut().unwrap().remove("residency");
    let effective = resolve_effective(&deployment, &host).unwrap();
    assert_eq!(park_policy(&effective), ParkPolicy::Enabled);
    let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    assert_eq!(
        plan.api,
        keystone_config::effective::DeploymentApi::Embeddings
    );
    let argv = render_command(&plan).unwrap().argv;
    let marker = argv
        .iter()
        .position(|a| a == keystone_adapters::vllm::USER_ARGS_MARKER)
        .unwrap();
    let runner = argv
        .windows(2)
        .position(|w| w == ["--runner", "pooling"])
        .unwrap();
    assert!(runner < marker, "{argv:?}");
    assert!(!argv.iter().any(|a| a == "--convert"));
    assert!(argv[..marker].iter().any(|a| a == "--enable-sleep-mode"));

    deployment.as_object_mut().unwrap().remove("api");
    let chat = resolve_effective(&deployment, &host).unwrap();
    let argv = render_command(&plan_from_effective(&chat, 8123, "l".into(), "/r".into()).unwrap())
        .unwrap()
        .argv;
    assert!(!argv.iter().any(|a| a == "--runner"));
}

/// Spec §3: a plan is refused rather than invented when the frozen profile
/// carries another family's settings or the deployment serves no route.
// T14
#[test]
fn another_family_or_a_routeless_deployment_is_refused() {
    let mut routeless = effective("disabled");
    routeless.routes.clear();
    assert!(matches!(
        plan_from_effective(&routeless, 8123, "l".into(), "/r".into()),
        Err(VllmPlanError::NoRoute)
    ));

    let source: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let sglang =
        resolve_effective(&source["input"]["deployment"], &source["input"]["host"]).unwrap();
    let refused = plan_from_effective(&sglang, 8123, "l".into(), "/r".into()).unwrap_err();
    assert!(matches!(refused, VllmPlanError::OtherFamily));
    assert_eq!(
        refused.to_string(),
        "the frozen profile declares vLLM but carries another family's launch settings"
    );
}

/// ADR 0014 WE1 interim: the deployment's accepted extra arguments render after
/// the installation's host-fixed ones, its typed KV-cache dtype and block size
/// render in keystone's block, and a typed field this build does not render yet is
/// refused by name rather than silently dropped (WE2 renders it).
// T14 T22
#[test]
fn deployment_engine_config_reaches_the_plan_or_is_refused_by_name() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"] = json!({
        "memory": {"kv_cache": "2GiB"}, "kv_cache_dtype": "fp8",
        "vllm": {"block_size_tokens": 32},
        "accept_extra_args": true, "extra_args": ["--reasoning-parser", "qwen3"],
    });
    let effective = resolve_effective(&deployment, &host).unwrap();
    let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    // ADR 0014 §8: host-fixed arguments and the deployment's extras stay
    // apart; the extras render after their own marker, with the host's
    // approvals beside them for the entry's parsed-destination gate.
    assert_eq!(plan.engine_args, ["--max-model-len", "4096"]);
    assert_eq!(plan.extra_args, ["--reasoning-parser", "qwen3"]);
    assert!(plan.extra_approvals.is_some());
    assert_eq!(plan.granted.kv_cache_bytes, Some(2 << 30));
    let argv = render_command(&plan).unwrap().argv;
    for pair in [["--kv-cache-dtype", "fp8"], ["--block-size", "32"]] {
        assert!(argv.windows(2).any(|w| w == pair), "{pair:?} in {argv:?}");
    }

    // ADR 0014 WE2: every typed field renders; nothing is refused as
    // "not rendered yet" any more.
    let (mut deployment, mut host) = fixture();
    host["runtime_profiles"]["local"]["args"] = json!([]);
    deployment["engine_config"]["dtype"] = json!("bfloat16");
    deployment["engine_config"]["quantization"] = json!("modelopt_fp4");
    deployment["engine_config"]["context_length"] = json!(32768);
    deployment["engine_config"]["max_concurrent_requests"] = json!(16);
    deployment["engine_config"]["cuda_graphs"] = json!(false);
    deployment["engine_config"]["language_model_only"] = json!(true);
    deployment["engine_config"]["vllm"] = json!({"max_num_batched_tokens": 8192});
    let effective = resolve_effective(&deployment, &host).unwrap();
    let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    let argv = render_command(&plan).unwrap().argv;
    for pair in [
        ["--dtype", "bfloat16"],
        ["--quantization", "modelopt_fp4"],
        ["--max-model-len", "32768"],
        ["--max-num-seqs", "16"],
        ["--max-num-batched-tokens", "8192"],
    ] {
        assert!(argv.windows(2).any(|w| w == pair), "{pair:?} in {argv:?}");
    }
    for flag in ["--enforce-eager", "--language-model-only"] {
        assert!(argv.iter().any(|a| a == flag), "{flag} in {argv:?}");
    }
    // Omitted KV dtype and block size render nothing (engine defaults).
    let (deployment, host) = fixture();
    let effective = resolve_effective(&deployment, &host).unwrap();
    let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    let argv = render_command(&plan).unwrap().argv;
    assert!(!argv
        .iter()
        .any(|a| a == "--kv-cache-dtype" || a == "--block-size"));
}

/// Discrete GPU design §§6–7: with several GPUs, the selected one narrows the
/// engine's CUDA namespace (its published UUID, else its PCI-ordered index);
/// a one-device unified host keeps the agent's own pass-through as before.
// T27 T21
#[test]
fn the_selected_gpu_narrows_the_namespace_only_where_there_is_a_choice() {
    const UUID: &str = "GPU-11111111-1111-1111-1111-111111111111";
    let render = |devices: Value, selected: &str| {
        let (mut deployment, mut host) = fixture();
        deployment["residency"] = json!("restart_only");
        host["runtime_profiles"]["local"]["security"]["deep_park"] = json!("disabled");
        host["resource_policy"]["devices"] = devices;
        let claim = json!([{"id": selected, "sharing": "shared"}]);
        deployment["devices"] = claim.clone();
        for phase in ["cold", "ready", "parking", "wake"] {
            deployment["resources"][phase]["devices"] = claim.clone();
        }
        let effective = resolve_effective(&deployment, &host).unwrap();
        let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
        (
            plan.cuda_namespaces.first().cloned(),
            render_command(&plan)
                .unwrap()
                .env
                .get("CUDA_VISIBLE_DEVICES")
                .cloned(),
        )
    };
    let one =
        json!({"gpu0": {"domain": "unified", "sharing": "shared", "physical_gpu_uuid": UUID}});
    assert_eq!(render(one, "gpu0"), (None, None));
    let two = json!({
        "gpu0": {"domain": "unified", "sharing": "shared"},
        "gpu1": {"domain": "unified", "sharing": "shared", "physical_gpu_uuid": UUID}
    });
    assert_eq!(
        render(two.clone(), "gpu1"),
        (
            Some(CudaNamespace::Uuid(UUID.to_string())),
            Some(UUID.to_string())
        )
    );
    // No UUID published for the selected GPU: its index pins it, never a
    // pass-through of every GPU (review decision; see device_namespace.rs).
    assert_eq!(
        render(two, "gpu0"),
        (Some(CudaNamespace::PciIndex(0)), Some("0".to_string()))
    );
}

/// The golden deployment on a discrete host: one 16 GB card (`gpu0`, a device
/// domain) beside host RAM (`system`), its phases derived from a 12 GiB device
/// request.
fn discrete_effective() -> EffectiveDeployment {
    let (mut deployment, mut host) = fixture();
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "30GiB", "free_reserve": "12GiB",
                   "parked_limit": "15GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                 "free_reserve": "1536MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    let object = deployment.as_object_mut().unwrap();
    object.remove("resources");
    deployment["engine_config"]["memory"] =
        json!({"request": "12GiB", "kv_cache": "4GiB", "startup": "12GiB"});
    resolve_effective(&deployment, &host).unwrap()
}

/// Discrete GPU design §6 (ADR 0019): on a device domain the utilization vLLM
/// checks at start is the device request's share of the observed card, not
/// the unified gate, and the KV bytes are the grant's. A launch whose card
/// total was not observed is refused before a plan exists.
// T26
#[test]
fn a_discrete_plan_sizes_utilization_from_the_device_request() {
    let effective = discrete_effective();
    // The card is charged the request and the CUDA context and graphs; vLLM
    // is sized from the request alone (76 % of the card below).
    assert_eq!(
        effective.ready_device_allocation(),
        Some((
            Some(0),
            (12 << 30) + keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES
        ))
    );
    // Without the card's total the plan keeps the gate; the launch paths
    // refuse such a launch before building it (`with_device_total`).
    let gated = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    assert_eq!(
        gated.granted.gpu_utilization_units,
        Some(u64::from(keystone_adapters::vllm::GPU_UTILIZATION_GATE_PCT) * 100_000_000)
    );
    assert!(effective.clone().with_device_total(|_| None).is_err());
    assert!(effective
        .clone()
        .with_device_total(|index| (index == 1).then_some(16376 << 20))
        .is_err());
    let sized = effective
        .with_device_total(|index| (index == 0).then_some(16376 << 20))
        .unwrap();
    let plan = plan_from_effective(&sized, 8123, "l".into(), "/r".into()).unwrap();
    assert_eq!(plan.granted.gpu_utilization_units, Some(7_503_663_899));
    assert_eq!(plan.granted.kv_cache_bytes, Some(4 << 30));
    let argv = render_command(&plan).unwrap().argv;
    assert!(argv
        .windows(2)
        .any(|w| w == ["--gpu-memory-utilization", "0.7503663899"]));
    // A unified deployment is never given a device total.
    let unified = effective_with_deep_park_disabled();
    let same = unified.clone().with_device_total(|_| Some(1)).unwrap();
    assert_eq!(same.engine_config.memory().device_total_bytes, None);
}

/// SPEC §7.2: launches carry Ready charges on the compiler pool: unified
/// allocations on unified memory, system allocations on discrete machines.
// T21 T26
#[test]
fn the_plan_carries_the_compiler_pool_ready_charge() {
    let unified = effective_with_deep_park_disabled();
    let charged: i64 = unified
        .resources
        .ready
        .allocations
        .iter()
        .map(|allocation| allocation.bytes)
        .sum();
    assert!(charged > 0);
    let plan = plan_from_effective(&unified, 8123, "l".into(), "/r".into()).unwrap();
    assert_eq!(plan.build_ready_bytes, charged as u64);
    // Issue #330: it also carries the unified domain's free reserve.
    let reserve = unified.host.domains["unified"].free_reserve;
    assert!(reserve > 0);
    assert_eq!(plan.build_reserve_bytes, Some(reserve as u64));
    let discrete = discrete_effective();
    let plan = plan_from_effective(&discrete, 8123, "l".into(), "/r".into()).unwrap();
    let system_charge: i64 = discrete
        .resources
        .ready
        .allocations
        .iter()
        .filter(|allocation| allocation.domain == "system")
        .map(|allocation| allocation.bytes)
        .sum();
    assert!(system_charge > 0);
    assert_eq!(plan.build_ready_bytes, system_charge as u64);
    // The compilers run in host RAM there: the system domain's 12 GiB.
    assert_eq!(plan.build_reserve_bytes, Some(12 << 30));
}

fn effective_with_deep_park_disabled() -> EffectiveDeployment {
    effective("disabled")
}

/// #225: the issue's discrete host, one RTX PRO 6000 (97887 MiB) and host RAM,
/// with `memory` as the deployment states it and the checkpoint's weights
/// (Gemma 4 31B NVFP4 with its DFlash2 drafter, about 21 GiB) measured.
fn pro_6000(memory: Value) -> EffectiveDeployment {
    let (mut deployment, mut host) = fixture();
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "100GiB", "free_reserve": "12GiB",
                   "parked_limit": "15GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "90056MiB",
                 "free_reserve": "7831MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["residency"] = json!("restart_only");
    deployment["engine_config"]["memory"] = memory;
    keystone_config::effective::resolve_effective_with_checkpoint(
        &deployment,
        &host,
        keystone_config::effective::CheckpointFacts {
            weights_bytes: Some(21 << 30),
            ..Default::default()
        },
    )
    .unwrap()
    .with_device_total(|index| (index == 0).then_some(97887 << 20))
    .unwrap()
}

fn utilization(effective: &EffectiveDeployment) -> String {
    let plan = plan_from_effective(effective, 8123, "l".into(), "/r".into()).unwrap();
    let argv = render_command(&plan).unwrap().argv;
    let at = argv
        .iter()
        .position(|a| a == "--gpu-memory-utilization")
        .unwrap();
    argv[at + 1].clone()
}

/// #225, ADR 0019 §§3–4 (owner decision 2026-11-09): derived and declared
/// requests both render their own card share, without the historical 75% floor.
/// Explicit KV bytes and CUDA-context accounting are unchanged.
// T26 T14
#[test]
fn derived_and_declared_requests_render_their_own_card_share() {
    const GIB: i64 = 1 << 30;
    let overhead = keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
    let derived = pro_6000(json!({"kv_cache": "12GiB"}));
    let request = (21 * GIB / 100) * 110 + 12 * GIB;
    assert_eq!(derived.engine_config.memory().request_bytes, request);
    assert_eq!(
        derived.ready_device_allocation(),
        Some((Some(0), request + overhead))
    );
    assert_eq!(utilization(&derived), "0.3671825677");

    let declared = pro_6000(json!({"request": "43GiB", "kv_cache": "12GiB"}));
    assert_eq!(declared.engine_config.memory().request_bytes, 43 * GIB);
    let charged = 43 * GIB + overhead;
    assert_eq!(declared.ready_device_allocation(), Some((Some(0), charged)));
    assert_eq!(utilization(&declared), "0.4498247980");
    let plan = plan_from_effective(&declared, 8123, "l".into(), "/r".into()).unwrap();
    assert_eq!(plan.granted.kv_cache_bytes, Some(12 * GIB));
    // The issue's second model (a 22.6 GiB request and its CUDA context)
    // fits beside it within the card's managed limit.
    let second = (226 * GIB) / 10 + overhead;
    assert!(charged + second <= 90056 << 20);
}

// T14 T26 — ADR 0014 §7: recorded revisions re-render without a schema migration.
#[test]
fn a_recorded_vllm_plan_decodes_and_renders_with_precise_utilization() {
    let source: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let effective =
        keystone_config::effective::decode_effective_snapshot(&source["effective"].to_string())
            .unwrap();
    let plan = plan_from_effective(&effective, 8123, "l".into(), "/r".into()).unwrap();
    let argv = render_command(&plan).unwrap().argv;
    assert!(argv
        .windows(2)
        .any(|w| w == ["--gpu-memory-utilization", "0.1000000000"]));
}
