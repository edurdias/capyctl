//! ADR 0029 §4–§6, §9: the llama-server command and its closed environment.
//! CPU tests only; they prove the rendering, not that llama-server starts,
//! and they do not qualify llama.cpp (only the live rows LC1–LC6 do).
use keystone_adapters::engine_telemetry::EngineTelemetry;
use keystone_adapters::llamacpp::{
    engine_environment, plan_from_effective, recheck_rendered, render_command, LlamacppArgsError,
    LlamacppDirs, LlamacppPlanError, PlanInputLlamacpp,
};
use keystone_config::effective::{
    resolve_effective_with_checkpoint, CheckpointFacts, DeploymentApi, EffectiveDeployment,
};
use keystone_domain::launch::LlamacppGpuLayers;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn plan() -> PlanInputLlamacpp {
    PlanInputLlamacpp {
        engine_bin: "/opt/llama.cpp/bin/llama-server".into(),
        engine_path_extra: Some("/opt/llama.cpp/bin".into()),
        model_file: "/srv/models/qwen/qwen-Q4_K_M.gguf".into(),
        served_model_name: "qwen".into(),
        port: 8101,
        context_length: 15000,
        slots: 4,
        n_gpu_layers: LlamacppGpuLayers::All,
        cache_type: "f16".into(),
        config_dir: "/var/lib/keystone/engines/llamacpp/config".into(),
        cache_dir: "/var/lib/keystone/engines/llamacpp/cache".into(),
        engine_log: Some("/var/lib/keystone/logs/i.log".into()),
        ..PlanInputLlamacpp::default()
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// The reserved block Keystone renders, in order, for [`plan`].
const BLOCK: &[&str] = &[
    "/opt/llama.cpp/bin/llama-server",
    "--host",
    "127.0.0.1",
    "--port",
    "8101",
    "--model",
    "/srv/models/qwen/qwen-Q4_K_M.gguf",
    "--alias",
    "qwen",
    "--ctx-size",
    "60416",
    "--parallel",
    "4",
    "--no-kv-unified",
    "--gpu-layers",
    "all",
    "--cache-type-k",
    "f16",
    "--cache-type-v",
    "f16",
    "--fit",
    "off",
    "--cache-ram",
    "0",
    "--no-context-shift",
    "--metrics",
    "--slots",
    "--offline",
    "--no-webui",
    "--cors-origins",
    "localhost",
    "--no-cors-credentials",
];

// T42 T14 T37 (ADR 0029 §4, §5): `context_length: 15000` with 4 slots renders
// `--ctx-size 60416 --parallel 4` (15104 × 4, each slot padded to 256), and
// the reserved block is complete and in order, CORS and the web UI closed.
#[test]
fn the_reserved_block_is_complete_and_in_order() {
    let rendered = render_command(&plan()).unwrap();
    assert_eq!(rendered.argv, strings(BLOCK));
    let mut input = plan();
    input.n_gpu_layers = LlamacppGpuLayers::Count(20);
    input.cache_type = "q8_0".into();
    input.slots = 1;
    input.context_length = 256;
    input.mmproj_file = Some("/srv/models/qwen/mmproj-F16.gguf".into());
    input.engine_args = strings(&["--threads", "8"]);
    input.extra_args = strings(&["--cache-reuse", "256", "--spec-type", "ngram-mod"]);
    let argv = render_command(&input).unwrap().argv;
    let at = |option: &str| argv.iter().position(|token| token == option).unwrap();
    assert_eq!(argv[at("--ctx-size") + 1], "256");
    assert_eq!(argv[at("--parallel") + 1], "1");
    assert_eq!(argv[at("--gpu-layers") + 1], "20");
    assert_eq!(argv[at("--cache-type-k") + 1], "q8_0");
    assert_eq!(argv[at("--cache-type-v") + 1], "q8_0");
    assert_eq!(argv[at("--mmproj") + 1], "/srv/models/qwen/mmproj-F16.gguf");
    input.cache_type = "f8_e4m3".into();
    let fp8 = render_command(&input).unwrap().argv;
    assert_eq!(fp8[at("--cache-type-k") + 1], "f8_e4m3");
    assert_eq!(fp8[at("--cache-type-v") + 1], "f8_e4m3");
    // The host-fixed arguments, then the deployment's, after Keystone's.
    assert!(at("--mmproj") < at("--threads") && at("--threads") < at("--cache-reuse"));
    assert_eq!(
        argv[argv.len() - 6..],
        strings(&[
            "--threads",
            "8",
            "--cache-reuse",
            "256",
            "--spec-type",
            "ngram-mod"
        ])
    );
}

// T42 T14 (ADR 0029 §6): a reserved option among the pass-through arguments
// is refused at render in every spelling, and so is `--name=value`.
#[test]
fn reserved_pass_through_options_are_refused_at_render() {
    // T42 T14 T21: release additions and persistent generation caches stay closed.
    for name in [
        "--connect",
        "--connect-code",
        "--models-memory-margin",
        "--allow-unauthenticated-tools",
        "--media-allow-private-urls",
        "--ui-agent",
        "--ui-mcp-proxy-allow-private-urls",
        "--lookup-cache-dynamic",
    ] {
        for spelling in [
            name.to_owned(),
            format!("--{}", name.trim_start_matches("--").replace('-', "_")),
        ] {
            for token in [spelling.clone(), format!("{spelling}=1")] {
                for fixed in [false, true] {
                    let mut input = plan();
                    if fixed {
                        input.engine_args = vec![token.clone()];
                    } else {
                        input.extra_args = vec![token.clone()];
                    }
                    assert!(render_command(&input).is_err(), "{token}");
                }
                let mut argv = strings(BLOCK);
                argv.push(token.clone());
                assert!(
                    recheck_rendered(&argv, DeploymentApi::Chat).is_err(),
                    "{token}"
                );
            }
        }
    }
    // `--ple` / `--shard` are rendered only from `engine_config.llamacpp.ple_file`
    // (like `--mmproj`): refused in pass-through args in every spelling, and refused
    // by `recheck_rendered` if duplicated or spelled `--name=value`.
    for token in ["--ple", "--ple=1", "--shard", "--shard=1"] {
        for fixed in [false, true] {
            let mut input = plan();
            if fixed {
                input.engine_args = vec![token.into(), "/p/engram.gguf".into()];
            } else {
                input.extra_args = vec![token.into(), "/p/engram.gguf".into()];
            }
            assert!(render_command(&input).is_err(), "{token}");
        }
    }
    let mut dup_ple = strings(BLOCK);
    dup_ple.extend([
        "--ple".into(),
        "/p/a.gguf".into(),
        "--ple".into(),
        "/p/b.gguf".into(),
    ]);
    assert!(recheck_rendered(&dup_ple, DeploymentApi::Chat).is_err());
    for (fixed, extra) in [
        (&[][..], &["--n_gpu_layers", "20"][..]),
        (&["--ctx-size", "4096"], &[]),
        (&[], &["--no-webui"]),
        (&[], &["--api-key", "k"]),
    ] {
        let mut input = plan();
        input.engine_args = strings(fixed);
        input.extra_args = strings(extra);
        assert!(
            matches!(render_command(&input), Err(LlamacppArgsError::Reserved(_))),
            "{fixed:?} {extra:?}"
        );
    }
    let mut input = plan();
    input.extra_args = strings(&["--cache-reuse=256"]);
    assert!(matches!(
        render_command(&input),
        Err(LlamacppArgsError::Malformed(_))
    ));
    input.extra_args = strings(&["--temp", "1", "--temp", "2"]);
    assert!(matches!(
        render_command(&input),
        Err(LlamacppArgsError::Duplicate(_))
    ));
    for (context_length, slots) in [(0, 4), (8192, 0), (1_000_000_000, 4)] {
        let mut input = plan();
        input.context_length = context_length;
        input.slots = slots;
        assert!(matches!(
            render_command(&input),
            Err(LlamacppArgsError::NoContext)
        ));
    }
    let mut input = plan();
    input.cache_type = "fp8".into();
    assert!(matches!(
        render_command(&input),
        Err(LlamacppArgsError::CacheType(_))
    ));
}

// T42 T14 (ADR 0029 §6, SPEC §8.2): the rendered-argument recheck refuses a
// reserved option that reached the final vector, a rendered one twice or
// not at all, and a `--name=value` spelling.
#[test]
fn the_recheck_refuses_a_reserved_option_in_the_final_vector() {
    let block = strings(BLOCK);
    recheck_rendered(&block, DeploymentApi::Chat).unwrap();
    for (tail, refused) in [
        (&["--ctx-size", "4096"][..], "--ctx-size"),
        (&["--ctx_size", "4096"], "--ctx-size"),
        (&["--n-gpu-layers", "10"], "--gpu-layers"),
        (&["--webui"], "--ui"),
        (&["--api-key", "k"], "--api-key"),
        (&["--tools", "all"], "--tools"),
        (&["--mmproj", "/a.gguf", "--mmproj", "/b.gguf"], "--mmproj"),
        (&["--port=1"], "--port=1"),
    ] {
        let mut argv = block.clone();
        argv.extend(strings(tail));
        assert_eq!(
            recheck_rendered(&argv, DeploymentApi::Chat),
            Err(LlamacppArgsError::RenderedReserved(refused.into())),
            "{tail:?}"
        );
    }
    let without: Vec<String> = block
        .iter()
        .filter(|token| *token != "--metrics")
        .cloned()
        .collect();
    assert_eq!(
        recheck_rendered(&without, DeploymentApi::Chat),
        Err(LlamacppArgsError::RenderedReserved("--metrics".into()))
    );
}

fn embeddings_plan() -> PlanInputLlamacpp {
    PlanInputLlamacpp {
        api: DeploymentApi::Embeddings,
        ..plan()
    }
}

// T47 T14 (ADR 0036 §2): an embeddings deployment renders `--embeddings`,
// and `--ubatch-size` and `--batch-size` equal to the slot window
// (pad256(15000) = 15104), after Keystone's chat block and before the
// arguments; a chat deployment renders none of them.
#[test]
fn an_embeddings_deployment_renders_its_option_and_batch_sizes() {
    let argv = render_command(&embeddings_plan()).unwrap().argv;
    let mut expected = strings(BLOCK);
    expected.extend(strings(&[
        "--embeddings",
        "--ubatch-size",
        "15104",
        "--batch-size",
        "15104",
    ]));
    assert_eq!(argv, expected);
    let chat = render_command(&plan()).unwrap().argv;
    for option in ["--embeddings", "--ubatch-size", "--batch-size"] {
        assert!(!chat.iter().any(|token| token == option), "{option}");
    }
}

// T47 T14 (ADR 0036 §2): a batch size the arguments state wins, host-fixed
// or the deployment's, in either spelling; the other is still rendered.
#[test]
fn an_explicit_batch_size_wins() {
    let count = |argv: &[String], option: &str| argv.iter().filter(|t| *t == option).count();
    let value = |argv: &[String], option: &str| {
        argv.windows(2)
            .find(|w| w[0] == option)
            .map(|w| w[1].clone())
    };
    let mut input = embeddings_plan();
    input.extra_args = strings(&["--batch-size", "2048"]);
    let argv = render_command(&input).unwrap().argv;
    assert_eq!(count(&argv, "--batch-size"), 1);
    assert_eq!(value(&argv, "--batch-size").as_deref(), Some("2048"));
    assert_eq!(value(&argv, "--ubatch-size").as_deref(), Some("15104"));
    let mut input = embeddings_plan();
    input.engine_args = strings(&["--ubatch_size", "512"]);
    let argv = render_command(&input).unwrap().argv;
    assert_eq!(count(&argv, "--ubatch-size"), 0);
    assert_eq!(value(&argv, "--ubatch_size").as_deref(), Some("512"));
    assert_eq!(value(&argv, "--batch-size").as_deref(), Some("15104"));
}

// T47 T14 (ADR 0036 §2): the deployment's own `--pooling` is ordinary on an
// embeddings deployment, once and never `none`; it stays reserved in the
// host-fixed arguments and on a chat deployment, as do `--embedding` and
// `--embeddings` everywhere.
#[test]
fn pooling_is_the_embeddings_deployments_own() {
    let mut input = embeddings_plan();
    input.extra_args = strings(&["--pooling", "last"]);
    let argv = render_command(&input).unwrap().argv;
    assert_eq!(argv[argv.len() - 2..], strings(&["--pooling", "last"]));
    for (api, fixed, extra) in [
        (
            DeploymentApi::Embeddings,
            &[][..],
            &["--pooling", "none"][..],
        ),
        (DeploymentApi::Embeddings, &["--pooling", "mean"], &[]),
        (DeploymentApi::Chat, &[], &["--pooling", "mean"]),
        (DeploymentApi::Embeddings, &[], &["--embedding"]),
        (DeploymentApi::Embeddings, &[], &["--embeddings"]),
        (DeploymentApi::Chat, &[], &["--embeddings"]),
    ] {
        let mut input = PlanInputLlamacpp { api, ..plan() };
        input.engine_args = strings(fixed);
        input.extra_args = strings(extra);
        assert!(
            matches!(render_command(&input), Err(LlamacppArgsError::Reserved(_))),
            "{api:?} {fixed:?} {extra:?}"
        );
    }
    let mut input = embeddings_plan();
    input.extra_args = strings(&["--pooling", "mean", "--pooling", "cls"]);
    assert!(matches!(
        render_command(&input),
        Err(LlamacppArgsError::Duplicate(_))
    ));
    input.extra_args = strings(&["--pooling"]);
    assert!(matches!(
        render_command(&input),
        Err(LlamacppArgsError::Malformed(_))
    ));
}

// T47 T14 (ADR 0036 §2, SPEC §8.2): the recheck holds an embeddings vector to
// `--embeddings` exactly once and `--pooling` at most once, never `none`,
// and refuses either on a chat vector.
#[test]
fn the_recheck_knows_the_embeddings_options() {
    let embeddings = DeploymentApi::Embeddings;
    let rendered = render_command(&embeddings_plan()).unwrap().argv;
    recheck_rendered(&rendered, embeddings).unwrap();
    let mut pooled = rendered.clone();
    pooled.extend(strings(&["--pooling", "mean"]));
    recheck_rendered(&pooled, embeddings).unwrap();
    let without: Vec<String> = rendered
        .iter()
        .filter(|token| *token != "--embeddings")
        .cloned()
        .collect();
    for (argv, api, refused) in [
        (without, embeddings, "--embeddings"),
        (
            [rendered.clone(), strings(&["--embedding"])].concat(),
            embeddings,
            "--embeddings",
        ),
        (
            [pooled.clone(), strings(&["--pooling", "cls"])].concat(),
            embeddings,
            "--pooling",
        ),
        (
            [rendered.clone(), strings(&["--pooling", "none"])].concat(),
            embeddings,
            "--pooling",
        ),
        (rendered.clone(), DeploymentApi::Chat, "--embeddings"),
        (
            [strings(BLOCK), strings(&["--pooling", "mean"])].concat(),
            DeploymentApi::Chat,
            "--pooling",
        ),
    ] {
        assert_eq!(
            recheck_rendered(&argv, api),
            Err(LlamacppArgsError::RenderedReserved(refused.into())),
            "{api:?} {argv:?}"
        );
    }
}

// T42 (ADR 0029 §10): llama-server splits `--alias` at commas and trims it, so
// readiness could never find such a served name listed; it is refused at
// render instead of waiting out the Initialize window.
#[test]
fn a_served_name_llama_server_would_split_is_refused() {
    for served in ["a,b", " qwen", "qwen\t", ""] {
        let mut input = plan();
        input.served_model_name = served.into();
        assert_eq!(
            render_command(&input).unwrap_err(),
            LlamacppArgsError::ServedName(served.into()),
            "{served:?}"
        );
    }
    let mut input = plan();
    input.served_model_name = "org/qwen-3:8b".into();
    assert!(render_command(&input).is_ok());
}

// T42 T37 (ADR 0029 §6, SPEC §13.3): the closed environment holds Keystone's
// XDG_CONFIG_HOME and LLAMA_CACHE, the closed PATH and the GPU pin, and no
// LLAMA_* variable, HOME or XDG_CONFIG_HOME from the caller.
#[test]
fn the_environment_is_closed() {
    let mut input = plan();
    input.cuda_namespaces = vec![keystone_config::effective::CudaNamespace::Uuid(
        "GPU-1".into(),
    )];
    input.build_env = BTreeMap::from([
        ("RUST_LOG".to_owned(), "info".to_owned()),
        ("GGML_CUDA_NO_PINNED".to_owned(), "1".to_owned()),
        ("LLAMA_ARG_CTX_SIZE".to_owned(), "4096".to_owned()),
        ("XDG_CONFIG_HOME".to_owned(), "/home/u/.config".to_owned()),
        ("LLAMA_CACHE".to_owned(), "/tmp/c".to_owned()),
    ]);
    let rendered = render_command(&input).unwrap().env;
    let inherited = |name: &str| match name {
        "HOME" => Some("/home/u".to_owned()),
        "LLAMA_API_KEY" => Some("k".to_owned()),
        "CUDA_VISIBLE_DEVICES" => Some("GPU-0".to_owned()),
        _ => None,
    };
    let env = engine_environment(&rendered, &input, &inherited, EngineTelemetry::Off);
    assert_eq!(
        env.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "KEYSTONE_ENGINE_LOG",
            "CUDA_VISIBLE_DEVICES",
            "DO_NOT_TRACK",
            "GGML_CUDA_NO_PINNED",
            "LLAMA_CACHE",
            "PATH",
            "RUST_LOG",
            "XDG_CONFIG_HOME",
        ]
    );
    // T21 (owner decision 2026-10-22): under the host's `engine_telemetry:
    // off` the convention's opt-out is set; under `allow` nothing is.
    assert_eq!(env["DO_NOT_TRACK"], "1");
    let allowed = engine_environment(&rendered, &input, &inherited, EngineTelemetry::Allow);
    assert!(!allowed.contains_key("DO_NOT_TRACK"));
    assert_eq!(allowed.len(), env.len() - 1);
    assert_eq!(
        env["XDG_CONFIG_HOME"],
        "/var/lib/keystone/engines/llamacpp/config"
    );
    assert_eq!(
        env["LLAMA_CACHE"],
        "/var/lib/keystone/engines/llamacpp/cache"
    );
    assert_eq!(env["CUDA_VISIBLE_DEVICES"], "GPU-1", "the pin wins");
    assert!(
        env["PATH"].starts_with("/opt/llama.cpp/bin:"),
        "{}",
        env["PATH"]
    );
    assert_eq!(env["KEYSTONE_ENGINE_LOG"], "/var/lib/keystone/logs/i.log");
}

// T42 T37 (ADR 0029 §6, SPEC §8.2): the final filter drops the variables that
// replace the leased port and routes, the projector device, router mode or the
// device choice, even when the resolved environment carries them.
#[test]
fn the_environment_drops_listener_and_device_overrides() {
    let mut input = plan();
    let overrides = [
        "AIP_MODE",
        "AIP_HTTP_PORT",
        "AIP_HEALTH_ROUTE",
        "AIP_PREDICT_ROUTE",
        "MTMD_BACKEND_DEVICE",
        "HF_TOKEN",
        "LLAMA_SERVER_ROUTER_PORT",
        "LLAMA_SERVER_CHILD_MODE",
        "GGML_CUDA_DEVICES",
        "GGML_CUDA_ENABLE_UNIFIED_MEMORY",
        "GGML_BACKEND_PATH",
        "LLAMA_ARG_SHARD",
        "LLAMA_ARG_UI_AGENT",
        "LLAMA_SERVER_CHILD_ROLE",
        "LLAMA_MOE_CACHE_TRACE",
        "LLAMA_MOE_RANDOM_ROUTING",
        "LLAMA_MOE_AMAX_SKIP",
        "LLAMA_TRACE",
        "MTMD_DEBUG_EMBEDDINGS",
        "LLGUIDANCE_LOG_LEVEL",
        "GGML_HEXAGON_LIBHTP_DIR",
        "GGML_OPENVINO_NPUW_DUMP_IO",
        "GGML_OPENVINO_DEVICE",
        "HF_HUB_CACHE",
        "HF_HOME",
        "XDG_CACHE_HOME",
        "HF_ENDPOINT",
        "MODEL_ENDPOINT",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "LLAMA_APP_CMD",
    ];
    input.build_env = overrides
        .iter()
        .map(|name| ((*name).to_owned(), "1".to_owned()))
        .chain([("GGML_CUDA_NO_PINNED".to_owned(), "1".to_owned())])
        .collect();
    let rendered = render_command(&input).unwrap().env;
    let env = engine_environment(&rendered, &input, &|_| None, EngineTelemetry::Off);
    for name in overrides {
        assert!(!env.contains_key(name), "{name} reached the engine");
    }
    assert_eq!(env["GGML_CUDA_NO_PINNED"], "1");
}

fn fixture(checkpoint: &Path) -> (Value, Value) {
    let all: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = "llamacpp".into();
    profile["executable"] = "/opt/llama.cpp/bin/llama-server".into();
    profile["build_fingerprint"] = "0.6.0+d812350".into();
    profile["args"] = json!(["--threads", "8"]);
    profile["security"]["deep_park"] = "disabled".into();
    deployment["residency"] = "restart_only".into();
    deployment["model"]["path"] = json!(checkpoint);
    deployment["engine_config"] = json!({"context_length": 15000});
    (deployment, host)
}

fn touch(root: &Path, files: &[&str]) {
    for file in files {
        std::fs::write(root.join(file), b"GGUF").unwrap();
    }
}

/// Resolves as a host that measured the checkpoint does: an unmeasured
/// llama.cpp revision does not resolve (ADR 0029 §9). The fixture states
/// `resources`, so the request is not derived from the header.
fn resolve_measured(deployment: &Value, host: &Value) -> EffectiveDeployment {
    let facts = CheckpointFacts {
        weights_bytes: Some(4),
        ..CheckpointFacts::default()
    };
    resolve_effective_with_checkpoint(deployment, host, facts).unwrap()
}

fn dirs() -> LlamacppDirs {
    LlamacppDirs {
        config: "/var/lib/keystone/engines/llamacpp/config".into(),
        cache: "/var/lib/keystone/engines/llamacpp/cache".into(),
    }
}

// T42 (ADR 0029 §5, §9): the shared builder renders the checkpoint's one
// GGUF, the projector the deployment names, Keystone's defaults and the
// installation's own arguments.
#[test]
fn the_builder_renders_the_checkpoint_gguf() {
    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["qwen-Q4_K_M.gguf", "mmproj-F16.gguf"]);
    let (mut deployment, host) = fixture(checkpoint.path());
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert_eq!(
        PathBuf::from(&plan.model_file),
        checkpoint.path().join("qwen-Q4_K_M.gguf")
    );
    assert_eq!(plan.mmproj_file, None);
    assert_eq!((plan.context_length, plan.slots), (15000, 4));
    assert_eq!(plan.cache_type, "f16");
    assert_eq!(plan.n_gpu_layers, LlamacppGpuLayers::All);
    assert_eq!(plan.served_model_name, "toy");
    assert_eq!(plan.engine_args, strings(&["--threads", "8"]));
    let argv = render_command(&plan).unwrap().argv;
    assert!(argv.windows(2).any(|w| w == ["--ctx-size", "60416"]));
    deployment["engine_config"]["llamacpp"] = json!({"mmproj_file": "mmproj-F16.gguf"});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert_eq!(
        plan.mmproj_file.map(PathBuf::from),
        Some(checkpoint.path().join("mmproj-F16.gguf"))
    );
}

// T51 (SPEC §8.1): explicit serial intent reaches the launched llama.cpp argv.
#[test]
fn a_serial_baseline_renders_spec_type_none() {
    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["m.gguf"]);
    let (mut deployment, host) = fixture(checkpoint.path());
    deployment["speculation"] = json!("off");
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    let argv = render_command(&plan).unwrap().argv;
    assert_eq!(argv.iter().filter(|arg| *arg == "--spec-type").count(), 1);
    assert!(argv.windows(2).any(|pair| pair == ["--spec-type", "none"]));
}

// T42 (ADR 0029 §9, review focus 4): two quantizations without `gguf_file`
// are refused naming both; with it, the one named renders.
#[test]
fn several_quantizations_need_gguf_file_at_launch() {
    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["m-Q4_K_M.gguf", "m-Q8_0.gguf"]);
    let (mut deployment, host) = fixture(checkpoint.path());
    let effective = resolve_measured(&deployment, &host);
    let error = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap_err();
    assert!(matches!(error, LlamacppPlanError::Checkpoint(_)), "{error}");
    let text = error.to_string();
    assert!(
        text.contains("m-Q4_K_M.gguf") && text.contains("m-Q8_0.gguf"),
        "{text}"
    );
    deployment["engine_config"]["llamacpp"] = json!({"gguf_file": "m-Q8_0.gguf"});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert!(
        plan.model_file.ends_with("/m-Q8_0.gguf"),
        "{}",
        plan.model_file
    );
}

// T42 T37 (ADR 0014 §8, ADR 0029 §8): a draft model inside the approved paths
// lexically but outside them through a symlink is refused before launch.
#[test]
fn a_draft_model_outside_the_approved_paths_is_refused_at_launch() {
    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["m.gguf"]);
    let approved = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    touch(outside.path(), &["d.gguf"]);
    touch(approved.path(), &["inside.gguf"]);
    std::os::unix::fs::symlink(
        outside.path().join("d.gguf"),
        approved.path().join("d.gguf"),
    )
    .unwrap();
    let (mut deployment, mut host) = fixture(checkpoint.path());
    let security = &mut host["runtime_profiles"]["local"]["security"];
    security["approved_options"] = json!(["--model-draft"]);
    security["approved_paths"] = json!([approved.path()]);
    for (draft, admitted) in [("inside.gguf", true), ("d.gguf", false)] {
        deployment["engine_config"] = json!({"context_length": 8192, "accept_extra_args": true,
            "extra_args": ["--model-draft", approved.path().join(draft)]});
        let effective = resolve_measured(&deployment, &host);
        let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs());
        assert_eq!(plan.is_ok(), admitted, "{draft}: {plan:?}");
        if !admitted {
            assert!(matches!(
                plan,
                Err(LlamacppPlanError::PathNotApproved(name)) if name == "--model-draft"
            ));
        }
    }
}

// T47 T14 (ADR 0036 §2): a resolved embeddings deployment's plan carries its
// API, and its command renders `--embeddings`, the batch sizes at the slot
// window and the deployment's own `--pooling`; the same deployment as chat
// renders none of them.
#[test]
fn the_builder_renders_an_embeddings_deployment() {
    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["e5-large-f16.gguf"]);
    let (mut deployment, host) = fixture(checkpoint.path());
    deployment["api"] = "embeddings".into();
    deployment["engine_config"] = json!({"context_length": 512, "accept_extra_args": true,
        "extra_args": ["--pooling", "mean"]});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert_eq!(plan.api, DeploymentApi::Embeddings);
    let argv = render_command(&plan).unwrap().argv;
    for pair in [
        ["--ubatch-size", "512"],
        ["--batch-size", "512"],
        ["--pooling", "mean"],
    ] {
        assert!(argv.windows(2).any(|w| w == pair), "{pair:?}: {argv:?}");
    }
    assert_eq!(argv.iter().filter(|t| *t == "--embeddings").count(), 1);
    deployment.as_object_mut().unwrap().remove("api");
    deployment["engine_config"] = json!({"context_length": 512});
    let chat = plan_from_effective(
        &resolve_measured(&deployment, &host),
        8101,
        "/l/i.log".into(),
        &dirs(),
    )
    .unwrap();
    assert_eq!(chat.api, DeploymentApi::Chat);
    let argv = render_command(&chat).unwrap().argv;
    for option in ["--embeddings", "--ubatch-size", "--batch-size"] {
        assert!(!argv.iter().any(|t| t == option), "{option}");
    }
}

// Issue #474: `model.draft` resolves a single GGUF, a named `draft_gguf_file`,
// or a split GGUF first shard and renders `--model-draft <resolved-path>`
// automatically while rejecting ambiguous/missing draft files and conflicting
// `--model-draft` / `--spec-draft-model` pass-through arguments.
#[test]
fn model_draft_renders_model_draft_and_rejects_conflicts() {
    use std::os::unix::fs::PermissionsExt;

    let checkpoint = tempfile::tempdir().unwrap();
    touch(checkpoint.path(), &["target.gguf"]);

    // Private root for local draft directories outside `model_store` (matching
    // `CheckpointVerifier`'s non-world-writable own-root requirement).
    let private_root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(private_root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    // 1. Single GGUF in `model.draft` renders `--model-draft` automatically.
    let single_draft = private_root.path().join("single-draft");
    std::fs::create_dir(&single_draft).unwrap();
    touch(&single_draft, &["draft-dflash2.gguf"]);
    let (mut deployment, host) = fixture(checkpoint.path());
    deployment["model"]["draft"] = json!({"type": "local", "path": &single_draft});
    deployment["engine_config"] = json!({
        "context_length": 8192,
        "memory": {"kv_cache": "1GiB"},
        "accept_extra_args": true,
        "extra_args": ["--spec-type", "draft-dflash2"],
    });
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    let expected = single_draft
        .join("draft-dflash2.gguf")
        .to_string_lossy()
        .into_owned();
    assert_eq!(plan.draft_model_file.as_deref(), Some(expected.as_str()));
    let argv = render_command(&plan).unwrap().argv;
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--model-draft", expected.as_str()]),
        "{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--spec-type", "draft-dflash2"]),
        "{argv:?}"
    );

    // 2. Multi-file `model.draft`: refused without `draft_gguf_file` naming
    // candidates and `draft_gguf_file`; renders selected file with it; refused
    // cleanly on a missing file.
    let multi_draft = private_root.path().join("multi-draft");
    std::fs::create_dir(&multi_draft).unwrap();
    touch(&multi_draft, &["d-Q4_K_M.gguf", "d-Q8_0.gguf"]);
    deployment["model"]["draft"] = json!({"type": "local", "path": &multi_draft});
    let effective = resolve_measured(&deployment, &host);
    let err = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap_err();
    assert!(matches!(err, LlamacppPlanError::Checkpoint(_)), "{err}");
    let text = err.to_string();
    assert!(
        text.contains("d-Q4_K_M.gguf")
            && text.contains("d-Q8_0.gguf")
            && text.contains("engine_config.llamacpp.draft_gguf_file"),
        "{text}"
    );

    deployment["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "d-Q8_0.gguf"});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert!(
        plan.draft_model_file
            .as_deref()
            .is_some_and(|p| p.ends_with("/d-Q8_0.gguf")),
        "{:?}",
        plan.draft_model_file
    );

    deployment["engine_config"]["llamacpp"] = json!({"draft_gguf_file": "missing.gguf"});
    let effective = resolve_measured(&deployment, &host);
    let err = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap_err();
    assert!(matches!(err, LlamacppPlanError::Checkpoint(_)), "{err}");

    // 3. Split GGUF in `model.draft` renders the first shard.
    let split_draft = private_root.path().join("split-draft");
    std::fs::create_dir(&split_draft).unwrap();
    touch(
        &split_draft,
        &["d-00001-of-00002.gguf", "d-00002-of-00002.gguf"],
    );
    deployment["model"]["draft"] = json!({"type": "local", "path": &split_draft});
    deployment["engine_config"]
        .as_object_mut()
        .unwrap()
        .remove("llamacpp");
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert!(
        plan.draft_model_file
            .as_deref()
            .is_some_and(|p| p.ends_with("/d-00001-of-00002.gguf")),
        "{:?}",
        plan.draft_model_file
    );

    // 4. Direct render rejects conflicting `--model-draft` / `--spec-draft-model`
    // in `extra_args` or `engine_args` when `draft_model_file` is set.
    for option in ["--model-draft", "--spec-draft-model"] {
        let mut with_extra = plan.clone();
        with_extra.extra_args = vec![option.into(), "/srv/drafts/other.gguf".into()];
        assert_eq!(
            render_command(&with_extra).unwrap_err(),
            LlamacppArgsError::Reserved(option.into())
        );

        let mut with_fixed = plan.clone();
        with_fixed.engine_args = vec![option.into(), "/srv/drafts/other.gguf".into()];
        assert_eq!(
            render_command(&with_fixed).unwrap_err(),
            LlamacppArgsError::Reserved(option.into())
        );
    }

    // 5. Nested `draft_gguf_file` (> 1 directory level) resolves cleanly while
    // dot-prefixed entries are ignored and escaping or directory symlinks are
    // refused fail-closed.
    let nested_draft = private_root.path().join("nested-draft");
    std::fs::create_dir_all(nested_draft.join("variants/q8")).unwrap();
    std::fs::create_dir_all(nested_draft.join(".cache")).unwrap();
    touch(&nested_draft.join("variants/q8"), &["draft-nested.gguf"]);
    touch(&nested_draft, &[".hidden.gguf"]);
    touch(&nested_draft.join(".cache"), &["cached.gguf"]);
    deployment["model"]["draft"] = json!({"type": "local", "path": &nested_draft});
    deployment["engine_config"]["llamacpp"] =
        json!({"draft_gguf_file": "variants/q8/draft-nested.gguf"});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert!(
        plan.draft_model_file
            .as_deref()
            .is_some_and(|p| p.ends_with("/variants/q8/draft-nested.gguf")),
        "{:?}",
        plan.draft_model_file
    );

    // Explicitly naming a dot-prefixed file is refused.
    deployment["engine_config"]["llamacpp"] = json!({"draft_gguf_file": ".hidden.gguf"});
    let effective = resolve_measured(&deployment, &host);
    assert!(matches!(
        plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()),
        Err(LlamacppPlanError::Checkpoint(_))
    ));

    // Escaping symlink and directory symlink inside `model.draft` are refused.
    let outside = tempfile::tempdir().unwrap();
    touch(outside.path(), &["escaped.gguf"]);
    let escaping_draft = private_root.path().join("escaping-draft");
    std::fs::create_dir(&escaping_draft).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("escaped.gguf"),
        escaping_draft.join("link.gguf"),
    )
    .unwrap();
    deployment["model"]["draft"] = json!({"type": "local", "path": &escaping_draft});
    deployment["engine_config"]
        .as_object_mut()
        .unwrap()
        .remove("llamacpp");
    let effective = resolve_measured(&deployment, &host);
    assert!(matches!(
        plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()),
        Err(LlamacppPlanError::Checkpoint(_))
    ));

    let dir_link_draft = private_root.path().join("dir-link-draft");
    std::fs::create_dir(&dir_link_draft).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir_link_draft.join("sub")).unwrap();
    deployment["model"]["draft"] = json!({"type": "local", "path": &dir_link_draft});
    let effective = resolve_measured(&deployment, &host);
    assert!(matches!(
        plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()),
        Err(LlamacppPlanError::Checkpoint(_))
    ));

    // 6. A valid local Hugging Face cache snapshot outside `model_store`
    // linking into the repository blobs and shared hub blobs renders cleanly.
    let hub = private_root.path().join("hf-hub");
    std::fs::create_dir(&hub).unwrap();
    std::fs::set_permissions(&hub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let repo_blobs = hub.join("models--org--draft/blobs");
    let snap = hub.join("models--org--draft/snapshots/deadbeef");
    let shared_blobs = hub.join("blobs/ab");
    std::fs::create_dir_all(&repo_blobs).unwrap();
    std::fs::create_dir_all(&snap).unwrap();
    std::fs::create_dir_all(&shared_blobs).unwrap();
    touch(&shared_blobs, &["blobhash"]);
    std::os::unix::fs::symlink("../../blobs/ab/blobhash", repo_blobs.join("blobhash")).unwrap();
    std::os::unix::fs::symlink("../../blobs/blobhash", snap.join("draft.gguf")).unwrap();
    deployment["model"]["draft"] = json!({"type": "local", "path": &snap});
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert!(
        plan.draft_model_file
            .as_deref()
            .is_some_and(|p| p.ends_with("/models--org--draft/snapshots/deadbeef/draft.gguf")),
        "{:?}",
        plan.draft_model_file
    );

    // 7. A local draft outside `model_store` whose parent root is
    // world-writable is refused (matching `CheckpointVerifier`).
    let world_parent = tempfile::tempdir().unwrap();
    std::fs::set_permissions(world_parent.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let world_draft = world_parent.path().join("draft");
    std::fs::create_dir(&world_draft).unwrap();
    touch(&world_draft, &["d.gguf"]);
    deployment["model"]["draft"] = json!({"type": "local", "path": &world_draft});
    let effective = resolve_measured(&deployment, &host);
    assert!(matches!(
        plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()),
        Err(LlamacppPlanError::Checkpoint(_))
    ));
}

#[test]
fn ple_file_renders_ple_option_and_allows_replaced_split_shard() {
    let store = tempfile::tempdir().unwrap();
    let ckpt = store.path().join("dsv41");
    std::fs::create_dir_all(&ckpt).unwrap();
    touch(
        &ckpt,
        &[
            "m-00001-of-00003.gguf",
            "m-00003-of-00003.gguf",
            "engram-IQ4_NL.gguf",
        ],
    );
    let (mut deployment, host) = fixture(&ckpt);
    deployment["engine_config"] = json!({
        "context_length": 32768,
        "llamacpp": {
            "gguf_file": "m-00001-of-00003.gguf",
            "ple_file": "engram-IQ4_NL.gguf",
        },
        "accept_extra_args": true,
        "extra_args": ["--lazy-mode", "on"],
    });
    let effective = resolve_measured(&deployment, &host);
    let plan = plan_from_effective(&effective, 8101, "/l/i.log".into(), &dirs()).unwrap();
    assert_eq!(
        plan.ple_file.as_deref(),
        Some(ckpt.join("engram-IQ4_NL.gguf").to_string_lossy().as_ref())
    );
    let rendered = render_command(&plan).unwrap();
    let ple_idx = rendered
        .argv
        .iter()
        .position(|a| a == "--ple")
        .expect("--ple rendered");
    assert_eq!(
        rendered.argv[ple_idx + 1],
        ckpt.join("engram-IQ4_NL.gguf").to_string_lossy()
    );
}
