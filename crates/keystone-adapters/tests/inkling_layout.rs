//! SPEC §§7.5, 8.1–8.2 / ADR 0014 A26. CPU fixtures are not qualification.

use keystone_adapters::sglang::{frozen_from_effective, SglangLaunch};
use keystone_config::effective::{resolve_effective_with_checkpoint, CheckpointFacts};
use serde_json::{json, Value};

// T53: a normal managed deployment reaches the protected renderer with the
// visit-aware context, target/draft KV bound and convolution-slot allocation.
#[test]
fn inkling_managed_render_uses_the_looped_assessment() {
    check_managed_render(false, None);
}

// T52/T53: the native share survives frozen rendering without derived pool flags.
#[test]
fn inkling_fixed_share_render_keeps_native_pools_and_explicit_cap() {
    check_managed_render(true, None);
    check_managed_render(true, Some(300_000));
}

fn check_managed_render(share: bool, cap: Option<u32>) {
    let root = tempfile::tempdir().unwrap();
    let checkpoint = root.path().join("model");
    std::fs::create_dir(&checkpoint).unwrap();
    std::fs::write(
        checkpoint.join("config.json"),
        include_str!("../../keystone-config/src/context_fit/sglang_pool/inkling_config.json"),
    )
    .unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let mut deployment = fixture["input"]["deployment"].clone();
    let mut host = fixture["input"]["host"].clone();
    host["model_store"]["path"] = json!(root.path());
    deployment["model"]["path"] = json!(checkpoint);
    deployment["residency"] = json!("restart_only");
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"]["memory"] = json!({"request": "100GiB", "kv_cache": "64GiB"});
    deployment["engine_config"]["dtype"] = json!("bfloat16");
    deployment["engine_config"]["kv_cache_dtype"] = json!("bfloat16");
    deployment["engine_config"]["max_concurrent_requests"] = json!(48);
    deployment["engine_config"]["context_length"] = Value::Null;
    deployment["engine_config"]["sglang"] =
        json!({"reasoning_parser": "inkling", "tool_call_parser": "inkling2"});
    deployment["engine_config"]["accept_extra_args"] = json!(true);
    deployment["engine_config"]["extra_args"] = json!([
        "--page-size",
        "128",
        "--speculative-algorithm",
        "DSPARK",
        "--speculative-num-draft-tokens",
        "8"
    ]);
    if share {
        host["resource_policy"]["domains"]["unified"]["managed_limit"] = json!("240GiB");
        deployment["engine_config"]["memory"] = json!({"share": 0.80});
        deployment["engine_config"]["context_length"] = json!(262_144);
        if let Some(cap) = cap {
            deployment["engine_config"]["sglang"]["max_total_tokens"] = json!(cap);
        }
    }
    let effective = resolve_effective_with_checkpoint(
        &deployment,
        &host,
        CheckpointFacts {
            weights_bytes: Some(20 << 30),
            state_slot_bytes: Some(2_506_752),
            // SPEC §8.2 / T52: observed physical capacity, not the managed limit.
            unified_total_bytes: Some(256 << 30),
            ..Default::default()
        },
    )
    .unwrap();
    let endpoint = format!("{}:8123", std::net::Ipv4Addr::LOCALHOST);
    let frozen = frozen_from_effective(
        &effective,
        "01K00000000000000000000001",
        "01K00000000000000000000002",
        &endpoint,
        "model".into(),
        "inference-key".into(),
        "admin-key".into(),
    )
    .unwrap();
    let rendered = SglangLaunch::from_frozen(&frozen).unwrap();
    let public = rendered.public_metadata();
    let settings = &public["settings"];
    if share {
        assert_eq!(settings["context_length"], json!(262_144));
        assert_eq!(
            settings["memory"]["share"]["units"],
            json!(8_000_000_000_u64)
        );
        assert_eq!(
            settings["memory"]["share"]["total_bytes"],
            json!(256_i64 << 30)
        );
        assert_eq!(settings["max_total_tokens"], json!(cap));
        assert!(settings["max_mamba_cache_size"].is_null());
    } else {
        assert_eq!(settings["context_length"], json!(1_048_576));
        assert_eq!(settings["max_total_tokens"], json!(1_117_952));
        assert_eq!(settings["max_mamba_cache_size"], json!(240));
    }
    assert_eq!(settings["max_running_requests"], json!(48));
    assert_eq!(settings["reasoning_parser"], json!("inkling"));
    assert_eq!(settings["tool_call_parser"], json!("inkling2"));
}
