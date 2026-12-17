//! ADR 0014 §5 (owner decision 2026-09-25): an undeclared context is fitted to
//! the KV cache grant at launch render, on both engines, from the checkpoint's
//! `config.json`. The shared builders run where the checkpoint is (the
//! embedded host, or the host agent), so both paths pass the same value.
//! CPU tests only: nothing here qualifies a native engine recipe.

use keystone_adapters::sglang::frozen_from_effective;
use keystone_adapters::vllm::{plan_from_effective, render_command};
use keystone_config::effective::EffectiveDeployment;
use serde_json::{json, Value};

/// SGLang's own allocations inside its static pool on unified memory.
const OVERHEAD: i64 = keystone_config::context_fit::STATIC_OVERHEAD_BYTES as i64;

/// A dense model at 512 KiB of bfloat16 KV per token: 4 GiB holds 8192.
fn dense() -> Value {
    json!({
        "num_hidden_layers": 32, "num_attention_heads": 32, "hidden_size": 4096,
        "max_position_embeddings": 32768, "torch_dtype": "bfloat16",
    })
}

fn golden(name: &str) -> (Value, Value) {
    let text = match name {
        "vllm" => include_str!("../../keystone-config/tests/fixtures/effective-vllm-golden.json"),
        _ => include_str!("../../keystone-config/tests/fixtures/effective-sglang-golden.json"),
    };
    let source: Value = serde_json::from_str(text).unwrap();
    (
        source["input"]["deployment"].clone(),
        source["input"]["host"].clone(),
    )
}

/// The golden deployment against a real checkpoint directory holding `config`.
fn resolved(
    engine: &str,
    config: Option<&Value>,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> (tempfile::TempDir, EffectiveDeployment) {
    let store = tempfile::tempdir().unwrap();
    let checkpoint = store.path().join("toy");
    std::fs::create_dir(&checkpoint).unwrap();
    if let Some(config) = config {
        std::fs::write(checkpoint.join("config.json"), config.to_string()).unwrap();
    }
    let (mut deployment, mut host) = golden(engine);
    host["model_store"]["path"] = json!(store.path());
    deployment["model"]["path"] = json!(checkpoint);
    deployment["engine_config"]["memory"]["kv_cache"] = json!("4GiB");
    if engine == "vllm" {
        // No host-fixed `--max-model-len`, as the environment profile now is.
        host["runtime_profiles"]["local"]["args"] = json!([]);
    }
    edit(&mut deployment, &mut host);
    // T52: this unified fixture's capacity observation is independent of its
    // managed limit. Rendering retains the exact admitted physical ceiling.
    let effective = keystone_config::effective::resolve_effective_with_checkpoint(
        &deployment,
        &host,
        keystone_config::effective::CheckpointFacts {
            unified_total_bytes: Some(176 << 30),
            ..Default::default()
        },
    )
    .unwrap();
    (store, effective)
}

fn vllm_argv(effective: &EffectiveDeployment) -> Vec<String> {
    let plan = plan_from_effective(effective, 8123, "l".into(), "/r".into()).unwrap();
    render_command(&plan).unwrap().argv
}

fn max_model_len(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|w| w[0] == "--max-model-len")
        .map(|w| w[1].as_str())
}

fn sglang_context(effective: &EffectiveDeployment) -> Option<u32> {
    let frozen = frozen_from_effective(
        effective,
        "binding-1",
        "01K00000000000000000000002",
        "127.0.0.1:8123",
        "toy".into(),
        "sglang-inference-binding-1".into(),
        "sglang-admin-binding-1".into(),
    )
    .unwrap();
    frozen.settings().common.context_length
}

// T14: the fitted value reaches vLLM's `--max-model-len`, leaving
// `VLLM_RESERVED_BLOCKS` 16-token blocks for vLLM's null block and usable-cache
// rounding (#406).
#[test]
fn vllm_renders_the_context_fitted_to_the_grant() {
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, _| {});
    assert_eq!(max_model_len(&vllm_argv(&effective)), Some("8128"));
    // An fp8 KV cache holds twice the tokens.
    let (_store, effective) = resolved("vllm", Some(&dense()), |d, _| {
        d["engine_config"]["kv_cache_dtype"] = json!("fp8");
    });
    assert_eq!(max_model_len(&vllm_argv(&effective)), Some("16320"));
}

// T14: the fitted value reaches SGLang's `context_length` setting, which the
// protected entry renders as `--context-length`.
#[test]
fn sglang_carries_the_context_fitted_to_the_grant() {
    let (_store, effective) = resolved("sglang", Some(&dense()), |_, _| {});
    assert_eq!(sglang_context(&effective), Some(8192));
    let (_store, effective) = resolved("sglang", Some(&dense()), |d, _| {
        d["engine_config"]["memory"]["kv_cache"] = json!("64GiB");
        d["engine_config"]["memory"]["request"] = json!("70GiB");
        d.as_object_mut().unwrap().remove("resources");
    });
    // Capped at the model's maximum position.
    assert_eq!(sglang_context(&effective), Some(32768));
}

// T14: an explicit context_length always wins, on both engines.
#[test]
fn an_explicit_context_wins_on_both_engines() {
    for engine in ["vllm", "sglang"] {
        let (_store, effective) = resolved(engine, Some(&dense()), |d, _| {
            d["engine_config"]["context_length"] = json!(2048);
        });
        match engine {
            "vllm" => assert_eq!(max_model_len(&vllm_argv(&effective)), Some("2048")),
            _ => assert_eq!(sglang_context(&effective), Some(2048)),
        }
    }
}

// T14: a checkpoint whose shape cannot be read falls back to 4096.
#[test]
fn an_unreadable_shape_falls_back_on_both_engines() {
    let (_store, effective) = resolved("vllm", None, |_, _| {});
    assert_eq!(max_model_len(&vllm_argv(&effective)), Some("4096"));
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert!(fit.reason.unwrap().contains("config.json"));
    let (_store, effective) = resolved("sglang", Some(&json!({"kv_lora_rank": 512})), |_, _| {});
    assert_eq!(sglang_context(&effective), Some(4096));
}

// T14: a host-fixed `--max-model-len` (an explicit KEYSTONE_ENGINE_ARGS) is kept
// and keystone passes no second one.
#[test]
fn a_host_fixed_context_is_kept() {
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, host| {
        host["runtime_profiles"]["local"]["args"] = json!(["--max-model-len", "4096"]);
    });
    let argv = vllm_argv(&effective);
    assert_eq!(
        argv.iter().filter(|a| *a == "--max-model-len").count(),
        1,
        "{argv:?}"
    );
    assert_eq!(max_model_len(&argv), Some("4096"));
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(
        fit.source,
        keystone_config::context_fit::ContextSource::HostFixed
    );
}

// T14 (found live 2026-10-02): with a draft model, the fitted context counts
// the draft model's KV layers too, on both engines: vLLM 0.30 with DFlash2
// failed to start at the context fitted to the checkpoint's layers alone.
#[test]
fn a_draft_models_kv_layers_shorten_the_fitted_context() {
    let drafters = tempfile::tempdir().unwrap();
    let draft = drafters.path().join("d");
    std::fs::create_dir(&draft).unwrap();
    // 2 × 4 × 8 × 128 × 2 = 16 KiB of bfloat16 KV per token.
    let draft_config = json!({
        "num_hidden_layers": 4, "num_attention_heads": 32, "num_key_value_heads": 8,
        "head_dim": 128, "max_position_embeddings": 32768, "torch_dtype": "bfloat16",
    });
    std::fs::write(draft.join("config.json"), draft_config.to_string()).unwrap();
    let raw = (4u64 << 30) / (512 * 1024 + 16 * 1024);
    let fitted = raw - raw % 16;
    for engine in ["vllm", "sglang"] {
        let (_store, effective) = resolved(engine, Some(&dense()), |d, host| {
            let profile = &mut host["runtime_profiles"]["local"];
            profile["security"]["approved_options"] =
                json!(["--speculative-config", "--speculative-draft-model-path"]);
            profile["security"]["approved_paths"] = json!([drafters.path()]);
            d["engine_config"]["accept_extra_args"] = json!(true);
            d["engine_config"]["extra_args"] = match engine {
                "vllm" => json!([
                    "--speculative-config",
                    json!({"method": "draft_model", "model": draft, "num_speculative_tokens": 3})
                        .to_string()
                ]),
                _ => json!(["--speculative-draft-model-path", draft]),
            };
        });
        match engine {
            // vLLM keeps `VLLM_RESERVED_BLOCKS` 16-token blocks.
            "vllm" => assert_eq!(
                max_model_len(&vllm_argv(&effective)),
                Some(
                    (fitted - u64::from(keystone_config::context_fit::VLLM_RESERVED_BLOCKS) * 16)
                        .to_string()
                        .as_str()
                )
            ),
            _ => assert_eq!(sglang_context(&effective), Some(fitted as u32)),
        }
    }
}

// T14 (ADR 0008 amendment 2026-10-08): a declared drafter's `config.json`
// (here a local drafter beside the checkpoint in the model store) feeds the
// same draft KV fit as a draft model the arguments name, with no approved
// path or option for it on either engine.
#[test]
fn a_declared_drafters_kv_layers_shorten_the_fitted_context() {
    let draft_config = json!({
        "num_hidden_layers": 4, "num_attention_heads": 32, "num_key_value_heads": 8,
        "head_dim": 128, "max_position_embeddings": 32768, "torch_dtype": "bfloat16",
    });
    let raw = (4u64 << 30) / (512 * 1024 + 16 * 1024);
    let fitted = raw - raw % 16;
    for engine in ["vllm", "sglang"] {
        let (store, effective) = resolved(engine, Some(&dense()), |d, host| {
            let profile = &mut host["runtime_profiles"]["local"];
            d["model"]["draft"] = json!("drafts/d");
            d["engine_config"]["accept_extra_args"] = json!(true);
            d["engine_config"]["extra_args"] = match engine {
                "vllm" => {
                    profile["security"]["approved_options"] = json!(["--speculative-config"]);
                    json!([
                        "--speculative-config",
                        json!({"method": "draft_model", "num_speculative_tokens": 3}).to_string()
                    ])
                }
                _ => json!(["--speculative-algorithm", "STANDALONE"]),
            };
        });
        let draft = store.path().join("drafts/d");
        std::fs::create_dir_all(&draft).unwrap();
        std::fs::write(draft.join("config.json"), draft_config.to_string()).unwrap();
        match engine {
            "vllm" => assert_eq!(
                max_model_len(&vllm_argv(&effective)),
                Some(
                    (fitted - u64::from(keystone_config::context_fit::VLLM_RESERVED_BLOCKS) * 16)
                        .to_string()
                        .as_str()
                )
            ),
            _ => assert_eq!(sglang_context(&effective), Some(fitted as u32)),
        }
    }
}

fn max_num_seqs(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|w| w[0] == "--max-num-seqs")
        .map(|w| w[1].as_str())
}

// T14 (owner decision 2026-10-02): vLLM runs as many sequences as Keystone
// keeps in flight per deployment unless the deployment or the installation
// sets its own.
#[test]
fn vllm_runs_the_routers_in_flight_bound_unless_told_otherwise() {
    let bound = keystone_domain::launch::MAX_REQUESTS_PER_DEPLOYMENT.to_string();
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, _| {});
    assert_eq!(max_num_seqs(&vllm_argv(&effective)), Some(bound.as_str()));
    let (_store, effective) = resolved("vllm", Some(&dense()), |d, _| {
        d["engine_config"]["max_concurrent_requests"] = json!(8);
    });
    assert_eq!(max_num_seqs(&vllm_argv(&effective)), Some("8"));
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, host| {
        host["runtime_profiles"]["local"]["args"] = json!(["--max-num-seqs", "64"]);
    });
    let argv = vllm_argv(&effective);
    assert_eq!(
        argv.iter().filter(|a| *a == "--max-num-seqs").count(),
        1,
        "{argv:?}"
    );
    assert_eq!(max_num_seqs(&argv), Some("64"));
}

/// Qwen3.8-27B NVFP4's language model: 48 gated-delta-net layers and 16
/// attention layers with 4 KV heads of 256.
fn qwen38_27b() -> Value {
    let mut types = Vec::new();
    for _ in 0..16 {
        types.extend(["linear_attention", "linear_attention", "linear_attention"]);
        types.push("full_attention");
    }
    json!({"model_type": "qwen3_5", "text_config": {
        "model_type": "qwen3_5_text", "num_hidden_layers": 64, "num_attention_heads": 24,
        "num_key_value_heads": 4, "head_dim": 256, "hidden_size": 5120,
        "max_position_embeddings": 262144, "dtype": "bfloat16", "layer_types": types,
        "full_attention_interval": 4, "linear_conv_kernel_dim": 4, "linear_key_head_dim": 128,
        "linear_num_key_heads": 16, "linear_num_value_heads": 48, "linear_value_head_dim": 128,
        "mamba_ssm_dtype": "float32",
    }})
}

fn sglang_frozen(
    effective: &EffectiveDeployment,
) -> Result<keystone_domain::launch::NativeLaunch, keystone_adapters::RuntimeError> {
    frozen_from_effective(
        effective,
        "01K00000000000000000000001",
        "01K00000000000000000000002",
        "127.0.0.1:8123",
        "toy".into(),
        "sglang-inference-binding-1".into(),
        "sglang-admin-binding-1".into(),
    )
}

/// The settings the protected entry is given.
fn sglang_public(effective: &EffectiveDeployment) -> Value {
    let frozen = sglang_frozen(effective).unwrap();
    let launch = keystone_adapters::sglang::SglangLaunch::from_frozen(&frozen).unwrap();
    launch.public_metadata()["settings"].clone()
}

/// The golden SGLang deployment with `memory`, sized with `weights` of
/// checkpoint weights.
fn sized_sglang(
    config: &Value,
    weights: Option<i64>,
    edit: impl FnOnce(&mut Value),
) -> (tempfile::TempDir, EffectiveDeployment) {
    let store = tempfile::tempdir().unwrap();
    let checkpoint = store.path().join("toy");
    std::fs::create_dir(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), config.to_string()).unwrap();
    let (mut deployment, mut host) = golden("sglang");
    host["model_store"]["path"] = json!(store.path());
    deployment["model"]["path"] = json!(checkpoint);
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"]["kv_cache_dtype"] = json!("fp8_e4m3");
    edit(&mut deployment);
    let facts = keystone_config::effective::CheckpointFacts {
        weights_bytes: weights,
        ..Default::default()
    };
    let effective =
        keystone_config::effective::resolve_effective_with_checkpoint(&deployment, &host, facts)
            .unwrap();
    (store, effective)
}

// T14 (owner decision 2026-10-03, ADR 0014 amendment A14): SGLang is given
// the KV cache as its KV pool in tokens, as vLLM is given it in bytes.
#[test]
fn sglang_is_given_the_kv_cache_as_its_kv_pool() {
    let (_store, effective) = resolved("sglang", Some(&dense()), |_, _| {});
    let settings = sglang_public(&effective);
    // 4 GiB / 512 KiB of bfloat16 KV per token.
    assert_eq!(settings["max_total_tokens"], json!(8192));
    assert_eq!(settings["max_running_requests"], Value::Null);
    assert!(settings.get("max_mamba_cache_size").is_none(), "{settings}");
}

// T14 (amendment A14, found live 2026-10-03): a hybrid model's KV pool counts
// its attention layers only, and its recurrent state is sized for its running
// requests beside the KV cache instead of taking a share of it.
#[test]
fn sglang_sizes_a_hybrid_models_state_beside_its_kv_cache() {
    let weights = 21_920_000_000;
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(weights), |d| {
        d["engine_config"]["memory"] = json!({"request": "96GiB", "kv_cache": "16GiB"});
    });
    let settings = sglang_public(&effective);
    assert_eq!(settings["max_total_tokens"], json!(524288));
    // Undeclared, the hybrid default (owner decision 2026-10-05).
    assert_eq!(settings["max_running_requests"], json!(8));
    assert_eq!(settings["max_mamba_cache_size"], json!(40));
    // A declared count is kept, and its state sized.
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(weights), |d| {
        d["engine_config"]["memory"] = json!({"request": "96GiB", "kv_cache": "16GiB"});
        d["engine_config"]["max_concurrent_requests"] = json!(16);
    });
    let settings = sglang_public(&effective);
    assert_eq!(settings["max_running_requests"], json!(16));
    assert_eq!(settings["max_mamba_cache_size"], json!(80));
}

// T14 (amendment A14): a state that does not fit the memory request is
// refused before anything starts, naming the request that would hold it, and
// status shows the same reason beforehand.
#[test]
fn sglang_refuses_a_hybrid_state_the_request_cannot_hold() {
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(21_920_000_000), |d| {
        d["engine_config"]["memory"] = json!({"request": "40GiB", "kv_cache": "16GiB"});
        d["engine_config"]["max_concurrent_requests"] = json!(8);
    });
    let Err(error) = sglang_frozen(&effective) else {
        panic!("refused")
    };
    let error = error.to_string();
    assert!(
        error.contains("engine_config.memory.request") && error.contains("max_concurrent_requests"),
        "{error}"
    );
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert!(fit
        .warning
        .is_some_and(|warning| warning.contains("engine_config.memory.request")),);
}

// T14 (#40's rule): extra arguments that size the state pool win, and
// Keystone passes nothing for it.
#[test]
fn extra_arguments_that_size_sglangs_state_pool_win() {
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(21_920_000_000), |d| {
        d["engine_config"]["memory"] = json!({"request": "96GiB", "kv_cache": "16GiB"});
        d["engine_config"]["accept_extra_args"] = json!(true);
        d["engine_config"]["extra_args"] = json!(["--max-mamba-cache-size", "64"]);
    });
    let settings = sglang_public(&effective);
    assert!(settings.get("max_mamba_cache_size").is_none(), "{settings}");
    assert_eq!(settings["max_running_requests"], Value::Null);
    assert_eq!(settings["max_total_tokens"], json!(524288));
}

// T14 (owner decision 2026-10-03): a derived request fits what it can: the
// state takes part of the margin, SGLang's static pool grows by it, and the
// running requests are limited to what fits.
#[test]
fn a_derived_request_lends_the_state_part_of_its_margin() {
    let weights = 21_920_000_000i64;
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(weights), |d| {
        d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
    });
    let settings = sglang_public(&effective);
    let state = 153_944_064i64;
    assert_eq!(settings["max_running_requests"], json!(5));
    assert_eq!(settings["max_mamba_cache_size"], json!(25));
    let gib = 1i64 << 30;
    assert_eq!(
        settings["memory"]["static_bytes"],
        json!(weights + 4 * gib + 26 * state + OVERHEAD)
    );
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, Some(5));
}

// T14 (amendment A14, found live 2026-10-03): a revision that declares its
// request and KV cache records no weights, so the launch sizes the weight
// files it reads and still refuses a state that does not fit.
#[test]
fn sglang_sizes_the_weights_at_launch_when_the_revision_has_none() {
    let (store, effective) = sized_sglang(&qwen38_27b(), None, |d| {
        d["engine_config"]["memory"] = json!({"request": "40GiB", "kv_cache": "16GiB"});
        d["engine_config"]["max_concurrent_requests"] = json!(8);
    });
    // A sparse file stands for the weights.
    std::fs::File::create(store.path().join("toy/model.safetensors"))
        .unwrap()
        .set_len(21_920_000_000)
        .unwrap();
    let Err(error) = sglang_frozen(&effective) else {
        panic!("refused")
    };
    let error = error.to_string();
    assert!(error.contains("21920000000 bytes of weights"), "{error}");
}

/// FrogNano-4B-2609's language model: 24 gated-delta-net layers and 8
/// attention layers of 4 KV heads of 256; 51511296 bytes of state a request.
fn frognano_4b() -> Value {
    let mut types = Vec::new();
    for _ in 0..8 {
        types.extend(["linear_attention", "linear_attention", "linear_attention"]);
        types.push("full_attention");
    }
    json!({"model_type": "qwen3_5", "text_config": {
        "model_type": "qwen3_5_text", "num_hidden_layers": 32, "num_attention_heads": 16,
        "num_key_value_heads": 4, "head_dim": 256, "hidden_size": 2560,
        "max_position_embeddings": 262144, "dtype": "bfloat16", "layer_types": types,
        "full_attention_interval": 4, "linear_conv_kernel_dim": 4, "linear_key_head_dim": 128,
        "linear_num_key_heads": 16, "linear_num_value_heads": 32, "linear_value_head_dim": 128,
        "mamba_ssm_dtype": "float32",
    }})
}

/// The golden SGLang deployment, stating no memory, on a 16 GB laptop GPU
/// (16376 MiB, the standalone host's device domain: 8 % reserved).
fn laptop_sglang(
    config: &Value,
    weights: i64,
    edit: impl FnOnce(&mut Value),
) -> (tempfile::TempDir, EffectiveDeployment) {
    let store = tempfile::tempdir().unwrap();
    let checkpoint = store.path().join("toy");
    std::fs::create_dir(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), config.to_string()).unwrap();
    let (mut deployment, mut host) = golden("sglang");
    host["model_store"]["path"] = json!(store.path());
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "30GiB", "free_reserve": "12GiB",
                   "parked_limit": "15GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "15797762136B",
                 "free_reserve": "1373718440B", "parked_limit": "4292870144B"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    deployment["model"]["path"] = json!(checkpoint);
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"]
        .as_object_mut()
        .unwrap()
        .remove("memory");
    edit(&mut deployment);
    let facts = keystone_config::effective::CheckpointFacts {
        weights_bytes: Some(weights),
        ..Default::default()
    };
    let effective =
        keystone_config::effective::resolve_effective_with_checkpoint(&deployment, &host, facts)
            .unwrap();
    (store, effective)
}

fn named_mib(text: &str) -> String {
    text.split("memory.request to \"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .unwrap_or_else(|| panic!("no named request: {text}"))
        .to_owned()
}

// Found live 2026-10-04 (FrogNano-4B BF16, SGLang 0.5.21, a 16 GB laptop
// GPU): a deployment stating no memory was refused for one running request.
// Its derived request fits what it can: the state takes up to half of the KV
// cache Keystone chose, the KV pool and the fitted context hold the rest, and
// status says so before the start, as the start does.
#[test]
fn a_derived_hybrid_on_a_discrete_gpu_fits_what_it_can() {
    let weights = 9_319_820_920i64;
    let (_store, effective) = laptop_sglang(&frognano_4b(), weights, |_| {});
    let kv = effective.engine_config.memory().kv_cache_bytes;
    assert_eq!(kv, 15_797_762_136 / 4);
    let state = 36 * 51_511_296i64;
    let pool_tokens = (kv - state) / 32768;
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.warning, None);
    assert_eq!(fit.running_limit, Some(7));
    assert_eq!(fit.tokens, Some((pool_tokens - pool_tokens % 16) as u32));
    let sized = effective
        .with_device_total(|index| (index == 0).then_some(16376 << 20))
        .unwrap();
    let settings = sglang_public(&sized);
    assert_eq!(settings["max_running_requests"], json!(7));
    assert_eq!(settings["max_mamba_cache_size"], json!(35));
    assert_eq!(settings["max_total_tokens"], json!(pool_tokens));
    assert_eq!(settings["context_length"], json!(fit.tokens));
}

// Found live 2026-10-04: status sized a discrete deployment's static pool as
// unified memory's, so it named another request than the refused start.
#[test]
fn status_and_a_refused_discrete_start_name_the_same_request() {
    let (_store, effective) = laptop_sglang(&frognano_4b(), 9_319_820_920, |d| {
        d["engine_config"]["memory"] = json!({"request": "12GiB", "kv_cache": "3GiB"});
    });
    let warning = keystone_config::context_fit::fit_for_effective(&effective)
        .warning
        .expect("status warns");
    let sized = effective
        .with_device_total(|index| (index == 0).then_some(16376 << 20))
        .unwrap();
    let Err(error) = sglang_frozen(&sized) else {
        panic!("refused")
    };
    assert_eq!(named_mib(&warning), named_mib(&error.to_string()));
}

// ADR 0014, note on amendment A14 (found live 2026-10-04, FrogNano-4B BF16,
// SGLang 0.5.21, a 16 GB laptop GPU): SGLang took its fraction of the 15.24
// GiB free when it started, not of the card's 15.99 GiB, and held 42778 of the
// 63935 KV tokens passed. The fraction for a discrete launch whose pools are
// fixed now carries the baseline allowance; unified memory renders as before.
#[test]
fn a_discrete_sglang_fraction_carries_the_baseline_allowance() {
    let weights = 9_319_820_920i64;
    let (_store, effective) = laptop_sglang(&frognano_4b(), weights, |_| {});
    let sized = effective
        .with_device_total(|index| (index == 0).then_some(16376 << 20))
        .unwrap();
    let memory = sized.engine_config.memory();
    let static_pool = memory.request_bytes - (memory.request_bytes - memory.kv_cache_bytes) / 11;
    let settings = sglang_public(&sized);
    assert_eq!(settings["memory"]["static_bytes"], json!(static_pool));
    assert_eq!(
        settings["memory"]["static_allowance_bytes"],
        json!(keystone_config::context_fit::DISCRETE_BASELINE_ALLOWANCE_BYTES)
    );
    let weights = 21_920_000_000;
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(weights), |d| {
        d["engine_config"]["memory"] = json!({"request": "96GiB", "kv_cache": "16GiB"});
    });
    let settings = sglang_public(&effective);
    assert_eq!(settings["memory"]["static_bytes"], json!(88i64 << 30));
    assert!(settings["memory"].get("static_allowance_bytes").is_none());
}

/// The golden SGLang deployment stating `memory`, on a unified host managing
/// `managed`, resolved with the measured weights and (ADR 0014 amendment A16)
/// the state slot the host measured beside them.
fn unified_sglang(
    config: &Value,
    weights: i64,
    state_slot: Option<i64>,
    managed: &str,
    edit: impl FnOnce(&mut Value),
) -> (tempfile::TempDir, EffectiveDeployment) {
    let store = tempfile::tempdir().unwrap();
    let checkpoint = store.path().join("toy");
    std::fs::create_dir(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), config.to_string()).unwrap();
    let (mut deployment, mut host) = golden("sglang");
    host["model_store"]["path"] = json!(store.path());
    host["resource_policy"]["domains"]["unified"]["managed_limit"] = json!(managed);
    deployment["model"]["path"] = json!(checkpoint);
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"]["kv_cache_dtype"] = json!("fp8_e4m3");
    edit(&mut deployment);
    let facts = keystone_config::effective::CheckpointFacts {
        weights_bytes: Some(weights),
        state_slot_bytes: state_slot,
        ..Default::default()
    };
    let effective =
        keystone_config::effective::resolve_effective_with_checkpoint(&deployment, &host, facts)
            .unwrap();
    (store, effective)
}

const QWEN38_STATE: i64 = 153_944_064;
const GIB: i64 = 1 << 30;

// T14 (ADR 0014 amendment A16): with the state slot measured beside the
// weights, a derived request holds the state of its running requests (the
// hybrid default of 8, owner decision 2026-10-05), so SGLang runs them all
// with the whole KV cache and nothing is lent from the margin.
#[test]
fn a_derived_request_holds_the_state_of_its_running_requests() {
    let weights = 21_920_000_000i64;
    let (_store, effective) =
        unified_sglang(&qwen38_27b(), weights, Some(QWEN38_STATE), "120GiB", |d| {
            d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
        });
    let state = 41 * QWEN38_STATE;
    let memory = effective.engine_config.memory();
    assert_eq!(memory.state_slot_bytes, Some(QWEN38_STATE));
    assert_eq!(memory.state_bytes, Some(state));
    assert_eq!(memory.request_bytes, weights + 4 * GIB + 8 * GIB + state);
    let settings = sglang_public(&effective);
    assert_eq!(settings["max_running_requests"], json!(8));
    assert_eq!(settings["max_mamba_cache_size"], json!(40));
    assert_eq!(settings["max_total_tokens"], json!(131072));
    assert_eq!(
        settings["memory"]["static_bytes"],
        json!(weights + 4 * GIB + state + OVERHEAD)
    );
    // Status shows the limit below the router's in-flight bound.
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, Some(8));
    // A declared count reserves its own state.
    let (_store, effective) =
        unified_sglang(&qwen38_27b(), weights, Some(QWEN38_STATE), "120GiB", |d| {
            d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
            d["engine_config"]["max_concurrent_requests"] = json!(32);
        });
    assert_eq!(
        effective.engine_config.memory().state_bytes,
        Some(161 * QWEN38_STATE)
    );
    let settings = sglang_public(&effective);
    assert_eq!(settings["max_running_requests"], json!(32));
    assert_eq!(settings["max_mamba_cache_size"], json!(160));
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, None);
}

// T14, SPEC §10 and §17 (owner decision 2026-10-08): the load read names the
// running requests a launch is held to and where the figure came from, as
// status shows it: what Keystone passes (declared, its default, a hybrid
// model's state cache), what the installation's arguments pass, or nothing
// known (the engine chooses, or the host sizes it at launch).
#[test]
fn the_running_limit_names_its_source() {
    use keystone_config::context_fit::{
        fit_for_effective, fit_on_remote_host, max_running_for_effective, MaxRunningSource,
    };
    let local = |effective: &EffectiveDeployment| {
        let running = max_running_for_effective(effective, &fit_for_effective(effective), false);
        (running.count, running.source)
    };
    let remote = |effective: &EffectiveDeployment| {
        let running = max_running_for_effective(effective, &fit_on_remote_host(effective), true);
        (running.count, running.source)
    };
    // vLLM: the router's bound unless the deployment or the installation says.
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, _| {});
    assert_eq!(local(&effective), (Some(32), MaxRunningSource::Default));
    assert_eq!(remote(&effective), (Some(32), MaxRunningSource::Default));
    let (_store, effective) = resolved("vllm", Some(&dense()), |d, _| {
        d["engine_config"]["max_concurrent_requests"] = json!(8);
    });
    assert_eq!(local(&effective), (Some(8), MaxRunningSource::Declared));
    let (_store, effective) = resolved("vllm", Some(&dense()), |_, host| {
        host["runtime_profiles"]["local"]["args"] = json!(["--max-num-seqs", "64"]);
    });
    assert_eq!(local(&effective), (Some(64), MaxRunningSource::HostFixed));
    // SGLang, dense and undeclared: SGLang chooses at start.
    let (_store, effective) = resolved("sglang", Some(&dense()), |_, _| {});
    assert_eq!(local(&effective), (None, MaxRunningSource::EngineDefault));
    assert_eq!(remote(&effective), (None, MaxRunningSource::OnHost));
    let (_store, effective) = resolved("sglang", Some(&dense()), |d, _| {
        d["engine_config"]["max_concurrent_requests"] = json!(16);
    });
    assert_eq!(local(&effective), (Some(16), MaxRunningSource::Declared));
    assert_eq!(remote(&effective), (Some(16), MaxRunningSource::Declared));
    // SGLang, hybrid: the state cache holds the default 8.
    let (_store, effective) = unified_sglang(
        &qwen38_27b(),
        21_920_000_000,
        Some(QWEN38_STATE),
        "120GiB",
        |d| {
            d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
        },
    );
    assert_eq!(local(&effective), (Some(8), MaxRunningSource::StateCache));
    let reported = keystone_config::context_fit::MaxRunning::reported(5);
    assert_eq!(
        (reported.count, reported.source),
        (Some(5), MaxRunningSource::Engine)
    );
}

// T14 (amendment A16): the state reserved is what the memory domain still
// holds beside the request, the engine's CUDA context and the first-start
// graph allowance; the running requests are limited to it, and status says so.
#[test]
fn a_derived_request_reserves_the_state_its_domain_holds() {
    let weights = 21_920_000_000i64;
    let (_store, effective) =
        unified_sglang(&qwen38_27b(), weights, Some(QWEN38_STATE), "48GiB", |d| {
            d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
            d["engine_config"]["max_concurrent_requests"] = json!(32);
        });
    // 48 GiB less 20.41 GiB of weights, 4 GiB of KV cache, 8 GiB of margin
    // and 2.5 GiB of context and graphs leaves 91 slots: 18 requests.
    let memory = effective.engine_config.memory();
    assert_eq!(memory.state_bytes, Some(91 * QWEN38_STATE));
    let charged = memory.request_bytes + (5 << 28) + (5 << 28);
    assert!(charged <= 48 * GIB && charged + 5 * QWEN38_STATE > 48 * GIB);
    let settings = sglang_public(&effective);
    assert_eq!(settings["max_running_requests"], json!(18));
    assert_eq!(settings["max_mamba_cache_size"], json!(90));
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, Some(18));
}

// T14 (amendment A16): an explicit request stays strict and reserves
// nothing, and a revision measured before the fact keeps lending its margin.
#[test]
fn an_explicit_or_legacy_request_reserves_no_state() {
    let weights = 21_920_000_000i64;
    let (_store, effective) =
        unified_sglang(&qwen38_27b(), weights, Some(QWEN38_STATE), "120GiB", |d| {
            d["engine_config"]["memory"] = json!({"request": "96GiB", "kv_cache": "16GiB"});
        });
    let memory = effective.engine_config.memory();
    assert_eq!((memory.request_bytes, memory.state_bytes), (96 * GIB, None));
    let (_store, effective) = unified_sglang(&qwen38_27b(), weights, None, "120GiB", |d| {
        d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
    });
    let memory = effective.engine_config.memory();
    assert_eq!(memory.request_bytes, weights + 12 * GIB);
    assert_eq!((memory.state_slot_bytes, memory.state_bytes), (None, None));
    assert_eq!(sglang_public(&effective)["max_running_requests"], json!(5));
}

// T14 (amendment A16): a revision with the fact re-resolves from its
// snapshot exactly, and a provisional one takes the reservation once the
// digest records the weights and the state slot.
#[test]
fn the_state_slot_travels_with_the_snapshot() {
    let weights = 21_920_000_000i64;
    let (_store, effective) =
        unified_sglang(&qwen38_27b(), weights, Some(QWEN38_STATE), "120GiB", |d| {
            d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
        });
    let text = serde_json::to_string(&effective).unwrap();
    let decoded = keystone_config::effective::decode_effective_snapshot(&text).unwrap();
    assert_eq!(decoded, effective);
    let (_store, provisional) = unified_sglang(&qwen38_27b(), 0, None, "120GiB", |d| {
        d["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
    });
    let facts = keystone_config::effective::CheckpointFacts {
        weights_bytes: Some(weights),
        state_slot_bytes: Some(QWEN38_STATE),
        ..Default::default()
    };
    let measured = keystone_config::effective::resolve_snapshot_with_checkpoint(
        &serde_json::to_string(&provisional).unwrap(),
        facts,
    )
    .unwrap();
    assert_eq!(
        measured.engine_config.memory().state_bytes,
        Some(41 * QWEN38_STATE)
    );
}

// T14 (amendment A16, a 16 GB laptop GPU): the card holds no state beside
// the default KV cache, so the default deployment keeps amendment A14's
// sizing (7 requests out of the KV cache); with a smaller KV cache the
// derived request holds the state that fits the card and the KV pool keeps
// the whole KV cache.
#[test]
fn a_derived_discrete_request_holds_the_state_the_card_fits() {
    let weights = 9_319_820_920i64;
    let slot = 51_511_296i64;
    let laptop = |edit: fn(&mut Value)| {
        let (store, mut effective) = laptop_sglang(&frognano_4b(), weights, edit);
        let facts = keystone_config::effective::CheckpointFacts {
            weights_bytes: Some(weights),
            state_slot_bytes: Some(slot),
            ..Default::default()
        };
        effective = keystone_config::effective::resolve_snapshot_with_checkpoint(
            &serde_json::to_string(&effective).unwrap(),
            facts,
        )
        .unwrap();
        (store, effective)
    };
    let (_store, effective) = laptop(|_| {});
    assert_eq!(effective.engine_config.memory().state_bytes, None);
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, Some(7));
    let (_store, effective) = laptop(|d| {
        d["engine_config"]["memory"] = json!({"kv_cache": "2GiB"});
    });
    let memory = effective.engine_config.memory();
    // 15797762136 managed, less 1.25 GiB of context and graphs and
    // (weights + state) x 1.10 + 2 GiB, holds 36 slots: 7 requests.
    assert_eq!(memory.state_bytes, Some(36 * slot));
    assert_eq!(
        memory.request_bytes,
        (weights + 36 * slot) / 100 * 110 + 2 * GIB
    );
    let fit = keystone_config::context_fit::fit_for_effective(&effective);
    assert_eq!(fit.running_limit, Some(7));
    let sized = effective
        .with_device_total(|index| (index == 0).then_some(16376 << 20))
        .unwrap();
    let settings = sglang_public(&sized);
    assert_eq!(settings["max_running_requests"], json!(7));
    assert_eq!(settings["max_mamba_cache_size"], json!(35));
    assert_eq!(settings["max_total_tokens"], json!(2 * GIB / 32768));
}

// T14/T39: the immutable physical assessment and the protected renderer agree
// on ReplaySSM, including argument-owned slots and explicitly declared limits.
#[test]
fn sglang_replayssm_renders_the_shared_sizing_result() {
    let (_store, effective) = sized_sglang(&qwen38_27b(), Some(21_920_000_000), |d| {
        d["engine_config"]["memory"] = json!({"request": "79GiB", "kv_cache": "29GiB"});
        d["engine_config"]["context_length"] = json!(12345);
        d["engine_config"]["max_concurrent_requests"] = json!(22);
        d["engine_config"]["sglang"]["max_total_tokens"] = json!(23456);
        d["engine_config"]["accept_extra_args"] = json!(true);
        d["engine_config"]["extra_args"] = json!([
            "--speculative-algorithm",
            "EAGLE",
            "--speculative-num-draft-tokens",
            "4",
            "--max-mamba-cache-size",
            "110",
            "--enable-linear-replayssm-spec"
        ]);
    });
    let keystone_domain::launch::LaunchSettings::Sglang(settings) = &effective.engine_config else {
        panic!("SGLang settings");
    };
    let sizing = keystone_config::context_fit::sglang_sizing_for_launch(
        settings,
        &effective.profile.args,
        effective
            .model
            .resolved_path
            .as_deref()
            .map(std::path::Path::new),
        None,
    );
    let physical = sizing.breakdown().unwrap();
    let rendered = sglang_public(&effective);
    assert_eq!(rendered["context_length"], json!(12345));
    assert_eq!(rendered["max_total_tokens"], json!(23456));
    assert_eq!(rendered["max_running_requests"], json!(22));
    assert!(rendered.get("max_mamba_cache_size").is_none());
    assert_eq!(physical.context.tokens, Some(12345));
    assert_eq!(physical.kv_tokens, Some(23456));
    assert_eq!(physical.recurrent_slots, Some(110));
    assert_eq!(physical.recurrent_bytes, Some(111 * 153_944_064));
    assert_eq!(physical.speculative_scratch_bytes, Some(23 * 31_211_520));
    assert_eq!(
        rendered["memory"]["static_bytes"],
        json!(physical.static_bytes)
    );
    assert_eq!(physical.static_bytes, 71 * GIB);
}

// T52: the declared numeric share reaches both frozen renderers without a KV
// grant or derived state/token cap changing the native recipe.
#[test]
fn fixed_memory_share_is_rendered_exactly_without_derived_pool_caps() {
    for engine in ["vllm", "sglang"] {
        for shape in [dense(), frognano_4b()] {
            let (_store, effective) = resolved(engine, Some(&shape), |deployment, host| {
                deployment.as_object_mut().unwrap().remove("resources");
                deployment["engine_config"] = json!({
                    "context_length": 4096, "memory": {"share": 0.8123456789}
                });
                host["runtime_profiles"]["local"]["args"] = json!([]);
                host["resource_policy"]["domains"]["unified"]["managed_limit"] = json!("160GiB");
                host["resource_policy"]["domains"]["unified"]["free_reserve"] = json!("16GiB");
            });
            if engine == "vllm" {
                let argv = vllm_argv(&effective);
                assert!(argv
                    .windows(2)
                    .any(|w| w == ["--gpu-memory-utilization", "0.8123456789"]));
                assert!(!argv.iter().any(|arg| arg == "--kv-cache-memory-bytes"));
                assert_eq!(max_model_len(&argv), Some("4096"));
            } else {
                let public = sglang_public(&effective);
                assert_eq!(public["memory"]["share"]["units"], json!(8_123_456_789u64));
                assert!(public["max_total_tokens"].is_null());
                assert!(public.get("max_mamba_cache_size").is_none());
                assert!(public["max_running_requests"].is_null());
                assert_eq!(public["context_length"], json!(4096));
            }
        }
    }
}

/// Qwen3-4B's text geometry: 144 KiB of bfloat16 KV per token, so one
/// 32768-token context needs 4.5 GiB.
fn qwen3_4b() -> Value {
    json!({
        "model_type": "qwen3", "num_hidden_layers": 36, "num_attention_heads": 32,
        "num_key_value_heads": 8, "head_dim": 128, "hidden_size": 2560,
        "max_position_embeddings": 40960, "torch_dtype": "bfloat16",
        "sliding_window": null, "use_sliding_window": false,
    })
}

fn one_context_refusal(
    config: &Value,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> Option<String> {
    let (_store, effective) = resolved("vllm", Some(config), |d, host| {
        d["engine_config"]["context_length"] = json!(32768);
        edit(d, host);
    });
    keystone_config::context_fit::vllm_one_context_refusal(&effective)
}

// T14 #458 (found live, vLLM 0.35.0 on a 16 GiB discrete GPU): a 4 GiB grant
// cannot hold one 32768-token context of Qwen3-4B; the start is refused
// before launch, naming kv_cache and the size that holds one context. 4800 MiB
// started live and is not refused.
#[test]
fn a_kv_grant_below_one_declared_context_is_refused_for_vllm() {
    let refusal = one_context_refusal(&qwen3_4b(), |_, _| {}).expect("refused");
    assert!(
        refusal.starts_with("kv_cache_below_one_context: "),
        "{refusal}"
    );
    assert!(refusal.contains("32768-token context"), "{refusal}");
    assert!(refusal.contains("4.5 GiB"), "{refusal}");
    assert!(
        refusal.contains("engine_config.memory.kv_cache"),
        "{refusal}"
    );
    assert!(refusal.contains("at least 4608MiB"), "{refusal}");
    assert_eq!(
        one_context_refusal(&qwen3_4b(), |d, _| {
            d["engine_config"]["memory"]["kv_cache"] = json!("4800MiB");
        }),
        None
    );
    // An fp8 KV cache halves what one context needs.
    assert_eq!(
        one_context_refusal(&qwen3_4b(), |d, _| {
            d["engine_config"]["kv_cache_dtype"] = json!("fp8");
        }),
        None
    );
}

// T14 #458: only a certain geometry is refused. Sliding-window, hybrid,
// multi-head latent attention and unlisted families, a quantized checkpoint
// whose KV dtype is the engine's choice, and arguments that change the KV
// layout or the model's configuration leave the decision to the engine.
#[test]
fn an_uncertain_kv_geometry_is_never_refused() {
    let mut sliding = qwen3_4b();
    sliding["sliding_window"] = json!(4096);
    sliding["use_sliding_window"] = json!(true);
    let mut hybrid = qwen3_4b();
    hybrid["layer_types"] = json!(["full_attention", "linear_attention"]);
    let mut latent = qwen3_4b();
    latent["kv_lora_rank"] = json!(512);
    let mut unlisted = qwen3_4b();
    unlisted["model_type"] = json!("llama4_text");
    let mut quantized = qwen3_4b();
    quantized["quantization_config"] = json!({"quant_method": "modelopt"});
    for config in [sliding, hybrid, latent, unlisted, quantized] {
        assert_eq!(one_context_refusal(&config, |_, _| {}), None, "{config}");
    }
    // Host-fixed arguments.
    for extra in [
        json!(["--kv-cache-dtype", "fp8"]),
        json!(["--hf-overrides", "{}"]),
    ] {
        let refusal = one_context_refusal(&qwen3_4b(), |_, host| {
            host["runtime_profiles"]["local"]["args"] = extra.clone();
        });
        assert_eq!(refusal, None, "{extra}");
    }
    // An undeclared context is fitted to the grant, so there is nothing to refuse.
    let (_store, effective) = resolved("vllm", Some(&qwen3_4b()), |_, _| {});
    assert_eq!(
        keystone_config::context_fit::vllm_one_context_refusal(&effective),
        None
    );
}
