//! ADR 0024 (owner decision 2026-10-03): tool-call and reasoning parsers chosen
//! by model family for vLLM and SGLang. CPU-only tests; none of this is
//! qualification of a native engine recipe.

use std::path::Path;

use keystone_config::effective::resolve_effective;
use keystone_config::parsers::{
    parsers_for_launch, parsers_on_remote_host, vllm_auto_tool_choice, ParserSource,
};
use serde_json::{json, Value};

fn fixture() -> (Value, Value) {
    let all: Value =
        serde_json::from_str(include_str!("fixtures/f2-deployment.json")).expect("fixture JSON");
    let (deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    host["runtime_profiles"]["local"]["args"] = json!([]);
    (deployment, host)
}

fn on(engine: &str) -> (Value, Value) {
    let (deployment, mut host) = fixture();
    if engine == "sglang" {
        let profile = &mut host["runtime_profiles"]["local"];
        profile["engine"] = "sglang".into();
        profile["security"]["admin_credential_ref"] = "secret://admin-key".into();
    }
    (deployment, host)
}

/// The FrogNano 4B checkpoint's shape: Qwen3.5 architecture, a template with
/// the XML tool-call markup and a thinking block.
const QWEN3_5_TEMPLATE: &str = "{% if tools %}<tools>{{ tools }}</tools> <tool_call>\
    <function=name><parameter=x>1</parameter></function></tool_call>{% endif %}\
    <think>\n";
/// Qwen3 (2025) hybrid-thinking checkpoints: JSON tool calls in `<tool_call>`.
const QWEN3_TEMPLATE: &str = "<tool_call>\n{\"name\": ...}\n</tool_call><think>";

fn checkpoint(config: Value, template: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
    if let Some(template) = template {
        std::fs::write(
            dir.path().join("tokenizer_config.json"),
            json!({"chat_template": template}).to_string(),
        )
        .unwrap();
    }
    dir
}

fn qwen3_5() -> tempfile::TempDir {
    checkpoint(
        json!({"architectures": ["Qwen3_5ForConditionalGeneration"], "model_type": "qwen3_5"}),
        Some(QWEN3_5_TEMPLATE),
    )
}

fn resolve(
    engine: &str,
    edit: impl FnOnce(&mut Value),
) -> keystone_config::effective::EffectiveDeployment {
    let (mut deployment, host) = on(engine);
    edit(&mut deployment);
    resolve_effective(&deployment, &host).expect("resolves")
}

fn launch(
    effective: &keystone_config::effective::EffectiveDeployment,
    root: &Path,
) -> keystone_config::parsers::Parsers {
    parsers_for_launch(
        effective.profile.engine,
        &effective.engine_config,
        &effective.profile.args,
        Some(root),
    )
    .expect("vLLM and SGLang choose parsers")
}

// T14: the Qwen3.5 family (Qwen3.5, Qwen3.6, Qwen3.8) gets the XML tool parser
// and the qwen3 reasoning parser on both engines, with nothing declared.
#[test]
fn qwen3_5_family_gets_its_parsers_on_both_engines() {
    let dir = qwen3_5();
    for engine in ["vllm", "sglang"] {
        let effective = resolve(engine, |_| {});
        let parsers = launch(&effective, dir.path());
        assert_eq!(parsers.family.as_deref(), Some("qwen3_5"), "{engine}");
        assert_eq!(
            parsers.tool_call.name.as_deref(),
            Some("qwen3_coder"),
            "{engine}"
        );
        assert_eq!(parsers.tool_call.source, ParserSource::ModelFamily);
        assert_eq!(parsers.reasoning.name.as_deref(), Some("qwen3"), "{engine}");
        assert_eq!(parsers.reasoning.source, ParserSource::ModelFamily);
    }
    let effective = resolve("vllm", |_| {});
    let parsers = launch(&effective, dir.path());
    assert!(vllm_auto_tool_choice(
        &parsers,
        &effective.profile.args,
        effective.engine_config.extra_args()
    ));
}

// T14: the Qwen3 family uses JSON tool calls: vLLM `hermes`, SGLang `qwen`
// (`qwen` aliases Qwen25Detector from SGLang 0.5.20 onward; 1.0.0 removed `qwen25`).
// The MoE variant and the architecture name alone are recognised too.
#[test]
fn qwen3_family_gets_the_json_tool_parser() {
    for config in [
        json!({"architectures": ["Qwen3ForCausalLM"], "model_type": "qwen3"}),
        json!({"architectures": ["Qwen3MoeForCausalLM"], "model_type": "qwen3_moe"}),
        json!({"architectures": ["Qwen3ForCausalLM"]}),
    ] {
        let dir = checkpoint(config.clone(), Some(QWEN3_TEMPLATE));
        for (engine, tool) in [("vllm", "hermes"), ("sglang", "qwen")] {
            let parsers = launch(&resolve(engine, |_| {}), dir.path());
            assert_eq!(parsers.family.as_deref(), Some("qwen3"), "{config}");
            assert_eq!(
                parsers.tool_call.name.as_deref(),
                Some(tool),
                "{engine} {config}"
            );
            assert_eq!(parsers.reasoning.name.as_deref(), Some("qwen3"), "{engine}");
        }
    }
}

// T14: the template decides what the model emits. An instruct checkpoint with
// no thinking block gets no reasoning parser; a Qwen3 checkpoint whose
// template uses the XML markup (Qwen3-Coder) gets the XML tool parser; one
// with no tool markup gets no tool parser; a template in
// `chat_template.jinja` is read too.
#[test]
fn the_chat_template_decides_which_parsers_apply() {
    let instruct = checkpoint(
        json!({"model_type": "qwen3"}),
        Some("<tool_call>{}</tool_call>"),
    );
    let parsers = launch(&resolve("vllm", |_| {}), instruct.path());
    assert_eq!(parsers.tool_call.name.as_deref(), Some("hermes"));
    assert_eq!(parsers.reasoning.name, None);
    assert_eq!(parsers.reasoning.source, ParserSource::Unsupported);
    assert!(parsers
        .reasoning
        .reason
        .as_deref()
        .unwrap()
        .contains("thinking"));

    let coder = checkpoint(
        json!({"model_type": "qwen3_moe"}),
        Some("<tool_call><function=f>"),
    );
    let parsers = launch(&resolve("sglang", |_| {}), coder.path());
    assert_eq!(parsers.tool_call.name.as_deref(), Some("qwen3_coder"));

    let plain = checkpoint(json!({"model_type": "qwen3_5"}), Some("<think>"));
    let parsers = launch(&resolve("vllm", |_| {}), plain.path());
    assert_eq!(parsers.tool_call.name, None);
    assert_eq!(parsers.tool_call.source, ParserSource::Unsupported);
    assert_eq!(parsers.reasoning.name.as_deref(), Some("qwen3"));

    let jinja = checkpoint(json!({"model_type": "qwen3_5"}), None);
    std::fs::write(jinja.path().join("chat_template.jinja"), QWEN3_5_TEMPLATE).unwrap();
    let parsers = launch(&resolve("vllm", |_| {}), jinja.path());
    assert_eq!(parsers.tool_call.name.as_deref(), Some("qwen3_coder"));

    let none = checkpoint(json!({"model_type": "qwen3_5"}), None);
    let parsers = launch(&resolve("vllm", |_| {}), none.path());
    assert_eq!(
        (parsers.tool_call.name, parsers.reasoning.name),
        (None, None)
    );
    assert!(parsers
        .tool_call
        .reason
        .as_deref()
        .unwrap()
        .contains("chat template"));
}

// T14: an unknown family, or a checkpoint that cannot be read, keeps today's
// behaviour: no parser, with the reason.
#[test]
fn an_unknown_family_gets_no_parsers() {
    let llama = checkpoint(
        json!({"architectures": ["LlamaForCausalLM"], "model_type": "llama"}),
        Some(QWEN3_TEMPLATE),
    );
    let parsers = launch(&resolve("vllm", |_| {}), llama.path());
    assert_eq!(parsers.family, None);
    assert_eq!(parsers.tool_call.name, None);
    assert_eq!(parsers.tool_call.source, ParserSource::UnknownFamily);
    assert!(parsers
        .tool_call
        .reason
        .as_deref()
        .unwrap()
        .contains("llama"));
    assert_eq!(parsers.reasoning.name, None);

    let empty = tempfile::tempdir().unwrap();
    let parsers = launch(&resolve("sglang", |_| {}), empty.path());
    assert_eq!(
        (parsers.tool_call.name, parsers.reasoning.name),
        (None, None)
    );
    assert_eq!(parsers.tool_call.source, ParserSource::UnknownFamily);
}

// T14: `none` turns a parser off, and a named parser is used as written.
#[test]
fn the_deployment_can_name_or_turn_off_each_parser() {
    let dir = qwen3_5();
    for engine in ["vllm", "sglang"] {
        let effective = resolve(engine, |d| {
            d["engine_config"][engine] = json!({"tool_call_parser": "none",
                "reasoning_parser": "deepseek_r1"});
        });
        let parsers = launch(&effective, dir.path());
        assert_eq!(parsers.tool_call.name, None, "{engine}");
        assert_eq!(parsers.tool_call.source, ParserSource::Off);
        assert_eq!(parsers.reasoning.name.as_deref(), Some("deepseek_r1"));
        assert_eq!(parsers.reasoning.source, ParserSource::Declared);
        // `auto` is the default, written out.
        let effective = resolve(engine, |d| {
            d["engine_config"][engine] = json!({"tool_call_parser": "auto"});
        });
        assert_eq!(
            launch(&effective, dir.path()).tool_call.name.as_deref(),
            Some("qwen3_coder")
        );
    }
    // A declared parser on an unknown family is still used.
    let llama = checkpoint(json!({"model_type": "llama"}), None);
    let effective = resolve("vllm", |d| {
        d["engine_config"]["vllm"] = json!({"tool_call_parser": "llama3_json"});
    });
    let parsers = launch(&effective, llama.path());
    assert_eq!(parsers.tool_call.name.as_deref(), Some("llama3_json"));
    assert!(vllm_auto_tool_choice(&parsers, &[], &[]));
}

// T53: explicit SGLang parser names need neither a known family nor a
// readable template. The pinned engine registers both tool names but only
// `inkling` for reasoning.
#[test]
fn explicit_inkling_parsers_do_not_depend_on_template_guessing() {
    for tool in ["inkling", "inkling2"] {
        let effective = resolve("sglang", |d| {
            d["engine_config"]["sglang"] =
                json!({"tool_call_parser": tool, "reasoning_parser": "inkling"});
        });
        for root in [
            checkpoint(json!({"model_type": "inkling2_loop"}), None),
            tempfile::tempdir().unwrap(),
        ] {
            let parsers = launch(&effective, root.path());
            assert_eq!(parsers.tool_call.name.as_deref(), Some(tool));
            assert_eq!(parsers.reasoning.name.as_deref(), Some("inkling"));
            assert_eq!(parsers.tool_call.source, ParserSource::Declared);
            assert_eq!(parsers.reasoning.source, ParserSource::Declared);
        }
        let remote = parsers_on_remote_host(&effective).unwrap();
        assert_eq!(remote.tool_call.name.as_deref(), Some(tool));
        assert_eq!(remote.reasoning.name.as_deref(), Some("inkling"));
    }
}

// T53: Inkling uses typed blocks, not <tool_call>/<think>. Until auto
// understands that format it must not select a generic Qwen parser.
#[test]
fn inkling_auto_does_not_guess_generic_parsers() {
    for template in [
        "<|message_model|><|content_thinking|><|end_message|>\
         <|message_model|>lookup<|content_invoke_tool_json|>{\"name\":\"lookup\",\"args\":{}}",
        QWEN3_TEMPLATE,
        QWEN3_5_TEMPLATE,
    ] {
        let root = checkpoint(json!({"model_type": "inkling2_loop"}), Some(template));
        let parsers = launch(&resolve("sglang", |_| {}), root.path());
        assert_eq!(parsers.tool_call.name, None);
        assert_eq!(parsers.reasoning.name, None);
        assert_eq!(parsers.tool_call.source, ParserSource::UnknownFamily);
        assert_eq!(parsers.reasoning.source, ParserSource::UnknownFamily);
    }
}

// T14: the same option in `extra_args` (as recipes pass it today) or in the
// installation's host-fixed args wins over the family default, and keystone
// renders nothing for it.
#[test]
fn extra_and_host_fixed_args_win_over_the_family_default() {
    let dir = qwen3_5();
    for engine in ["vllm", "sglang"] {
        let effective = resolve(engine, |d| {
            d["engine_config"]["accept_extra_args"] = true.into();
            d["engine_config"]["extra_args"] = json!([
                "--tool-call-parser",
                "qwen3_xml",
                "--reasoning-parser=qwen3"
            ]);
        });
        let parsers = launch(&effective, dir.path());
        assert_eq!(parsers.tool_call.name, None, "{engine}");
        assert_eq!(parsers.tool_call.source, ParserSource::ExtraArgs);
        assert_eq!(parsers.reasoning.source, ParserSource::ExtraArgs);
    }
    let (deployment, mut host) = on("vllm");
    host["runtime_profiles"]["local"]["args"] =
        json!(["--tool-call-parser", "hermes", "--enable-auto-tool-choice"]);
    let effective = resolve_effective(&deployment, &host).unwrap();
    let parsers = launch(&effective, dir.path());
    assert_eq!(parsers.tool_call.source, ParserSource::HostFixed);
    assert_eq!(parsers.reasoning.name.as_deref(), Some("qwen3"));
    assert!(!vllm_auto_tool_choice(
        &parsers,
        &effective.profile.args,
        &[]
    ));

    // vLLM: an extra `--enable-auto-tool-choice` is not rendered twice.
    let effective = resolve("vllm", |d| {
        d["engine_config"]["accept_extra_args"] = true.into();
        d["engine_config"]["extra_args"] = json!(["--enable-auto-tool-choice"]);
    });
    let parsers = launch(&effective, dir.path());
    assert_eq!(parsers.tool_call.name.as_deref(), Some("qwen3_coder"));
    assert!(!vllm_auto_tool_choice(
        &parsers,
        &[],
        effective.engine_config.extra_args()
    ));
}

// T14: a declared parser (or `none`) and the same option in extra or
// host-fixed args contradict each other and are refused at deploy time.
#[test]
fn a_declared_parser_and_the_same_extra_option_are_refused() {
    for engine in ["vllm", "sglang"] {
        for value in ["hermes", "none"] {
            let (mut deployment, host) = on(engine);
            deployment["engine_config"][engine] = json!({"tool_call_parser": value});
            deployment["engine_config"]["accept_extra_args"] = true.into();
            deployment["engine_config"]["extra_args"] = json!(["--tool-call-parser", "x"]);
            let error = resolve_effective(&deployment, &host).unwrap_err();
            assert_eq!(
                error.path,
                format!("engine_config.{engine}.tool_call_parser")
            );
            assert!(error.to_string().contains("--tool-call-parser"), "{error}");
        }
    }
    let (mut deployment, mut host) = on("vllm");
    host["runtime_profiles"]["local"]["args"] = json!(["--reasoning-parser", "qwen3"]);
    deployment["engine_config"]["vllm"] = json!({"reasoning_parser": "qwen3"});
    let error = resolve_effective(&deployment, &host).unwrap_err();
    assert!(error.to_string().contains("host-fixed"), "{error}");
}

// T03: a parser name is one engine token; TensorFold has no parser setting.
#[test]
fn parser_values_are_checked() {
    for bad in ["", "a b", "--x", "x;y"] {
        let (mut deployment, host) = on("vllm");
        deployment["engine_config"]["vllm"] = json!({"reasoning_parser": bad});
        let error = resolve_effective(&deployment, &host).unwrap_err();
        assert_eq!(error.path, "engine_config.vllm.reasoning_parser", "{bad}");
    }
    let (mut deployment, _) = on("vllm");
    deployment["engine_config"]["tensorfold"] = json!({"tool_call_parser": "auto"});
    let text = deployment.to_string();
    assert!(keystone_config::parse_strict(keystone_config::ConfigKind::Deployment, &text).is_err());
}

// T14: what a server shows for a checkpoint on a remote host: a declared or
// overridden choice is known, a family default is chosen by the host.
#[test]
fn a_remote_host_chooses_the_family_default() {
    let effective = resolve("sglang", |d| {
        d["engine_config"]["sglang"] = json!({"reasoning_parser": "none"});
    });
    let parsers = parsers_on_remote_host(&effective).unwrap();
    assert_eq!(parsers.tool_call.source, ParserSource::OnHost);
    assert_eq!(parsers.reasoning.source, ParserSource::Off);
}

// T14: the choice survives the stored revision, and an undeclared choice
// leaves the stored form unchanged.
#[test]
fn the_declared_choice_round_trips_through_the_snapshot() {
    let effective = resolve("vllm", |d| {
        d["engine_config"]["vllm"] = json!({"tool_call_parser": "none"});
    });
    let stored = serde_json::to_string(&effective).unwrap();
    let decoded = keystone_config::effective::decode_effective_snapshot(&stored).unwrap();
    assert_eq!(decoded.engine_config, effective.engine_config);
    let plain = serde_json::to_value(resolve("vllm", |_| {})).unwrap();
    assert!(plain["engine_config"].get("tool_call_parser").is_none());
    assert!(plain["engine_config"].get("reasoning_parser").is_none());
}

// T53: an unmeasured looped checkpoint restarts by default and refuses both
// explicitly requested parking tiers where the checkpoint is readable.
#[test]
fn inkling_loop_residency_is_restart_only() {
    use keystone_config::effective::{
        resolve_effective_with_checkpoint, CheckpointFacts, Residency,
    };
    for config in [
        json!({"model_type": "inkling2_loop"}),
        json!({"model_type": "inkling2_loop_text"}),
        json!({"architectures": ["Inkling2LoopForConditionalGeneration"]}),
    ] {
        let root = checkpoint(config, None);
        let (mut deployment, mut host) = on("sglang");
        deployment.as_object_mut().unwrap().remove("resources");
        deployment.as_object_mut().unwrap().remove("residency");
        deployment["model"]["path"] = root.path().to_str().unwrap().into();
        deployment["engine_config"]["memory"] = json!({"request": "12GiB", "kv_cache": "4GiB"});
        host["model_store"]["path"] = root.path().to_str().unwrap().into();
        let resolve = |deployment: &Value| {
            resolve_effective_with_checkpoint(
                deployment,
                &host,
                CheckpointFacts {
                    weights_bytes: Some(4 << 30),
                    ..Default::default()
                },
            )
        };
        assert_eq!(
            resolve(&deployment).unwrap().residency,
            Residency::RestartOnly
        );
        deployment["residency"] = "restart_only".into();
        assert_eq!(
            resolve(&deployment).unwrap().residency,
            Residency::RestartOnly
        );
        for tier in ["deep", "host_backed"] {
            deployment["residency"] = tier.into();
            let error = resolve(&deployment).unwrap_err();
            assert_eq!(error.path, "residency");
            assert!(error.to_string().contains("restart_only"), "{error}");
            assert!(error.to_string().contains("measured"), "{error}");
        }
    }
}

// T53: a server cannot inspect a remote checkpoint. The host-local lifecycle
// hook refuses parking once it can read it, including resident-weight launches.
#[test]
fn inkling_loop_parking_is_refused_when_the_host_first_reads_the_config() {
    use keystone_domain::launch::LaunchSettings;
    let root = tempfile::tempdir().unwrap();
    let mut effective = resolve("sglang", |_| {});
    effective.model.resolved_path = Some(root.path().to_str().unwrap().into());
    assert_eq!(effective.deep_wake_refusal(), None);
    std::fs::write(
        root.path().join("config.json"),
        json!({"model_type": "inkling2_loop"}).to_string(),
    )
    .unwrap();
    for resident in [false, true] {
        if let LaunchSettings::Sglang(settings) = &mut effective.engine_config {
            settings.weight_restore = if resident { "resident" } else { "disk" }.into();
        }
        let reason = effective.deep_wake_refusal().expect("unmeasured parking");
        assert!(reason.contains("restart_only"), "{reason}");
    }
}
