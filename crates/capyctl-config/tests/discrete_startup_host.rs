//! T54 / ADR 0019 amendment 2026-11-30: CPU evidence, not engine qualification.
use capyctl_config::effective::{
    decode_effective_snapshot, resolve_effective_with_checkpoint, CheckpointFacts,
    ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES,
};
use serde_json::{json, Value};

const GIB: i64 = 1 << 30;

fn fixture() -> (Value, Value) {
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["residency"] = json!("deep");
    deployment["engine_config"] = json!({"memory": {"request": "26GiB", "kv_cache": "2GiB"}});
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "16GiB", "free_reserve": "6GiB", "parked_limit": "8GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "30GiB", "free_reserve": "2GiB", "parked_limit": "4GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    host["runtime_profiles"]["local"]["args"] = json!([]);
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] = json!("secret://admin");
    (deployment, host)
}

fn facts(bytes: i64) -> CheckpointFacts {
    CheckpointFacts {
        weights_bytes: Some(bytes),
        ..Default::default()
    }
}

fn system(phase: &capyctl_config::effective::PhaseFootprint) -> i64 {
    phase
        .allocations
        .iter()
        .find(|a| a.domain == "system")
        .unwrap()
        .bytes
}

// T54: #241's 18.8 GB checkpoint held 28,262,187,008 bytes (26.3 GiB)
// while the former placeholder charged 4 GiB under a 16 GiB managed limit.
#[test]
fn the_reported_eager_load_is_not_charged_only_four_gib() {
    let (deployment, host) = fixture();
    let e = resolve_effective_with_checkpoint(&deployment, &host, facts(18_800_000_000)).unwrap();
    let estimate = 18_800_000_000 + 32 * GIB + 4 * GIB;
    assert_eq!(system(&e.resources.cold), estimate);
    assert!(estimate > 28_262_187_008);
    assert!(estimate > 16 * GIB);
    for phase in [
        &e.resources.ready,
        &e.resources.parking,
        &e.resources.parked,
        &e.resources.wake,
    ] {
        assert_eq!(system(phase), ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES);
    }
    assert_eq!(
        decode_effective_snapshot(&serde_json::to_string(&e).unwrap()).unwrap(),
        e
    );
}

// T54: lazy safetensors maps files, but the same automatic loader accepts
// PyTorch checkpoints. Without format proof, keep a lighter conservative bound.
#[test]
fn a_lazy_loader_keeps_a_lighter_conservative_host_estimate() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"]["vllm"] = json!({"safetensors_load_strategy": "lazy"});
    let e = resolve_effective_with_checkpoint(&deployment, &host, facts(18_800_000_000)).unwrap();
    let estimate = 18_800_000_000 * 9 / 4 + 4 * GIB;
    assert_eq!(system(&e.resources.cold), estimate);
    assert!(estimate < 18_800_000_000 + 36 * GIB);
    assert!(e
        .engine_config
        .provenance()
        .contains_key("memory.startup_host"));
}

// T54: declared peaks retain precedence over placeholders.
#[test]
fn a_declared_startup_keeps_its_existing_contract() {
    let (mut deployment, host) = fixture();
    deployment["engine_config"]["memory"]["startup"] = json!("27GiB");
    let e = resolve_effective_with_checkpoint(&deployment, &host, facts(18_800_000_000)).unwrap();
    assert_eq!(system(&e.resources.cold), 4 * GIB);
    assert_eq!(e.resources.cold.allocations[0].bytes, 27 * GIB + (5 << 28));
}

// T54: only llama.cpp's mmap path has a guaranteed file-backed GGUF loader.
// Other families retain a conservative allowance, not invented format ratios.
#[test]
fn each_engines_host_rule_is_explicit() {
    use capyctl_domain::gguf::{GgufFacts, GgufKv, GgufKvShape};
    for (engine, build, expected) in [
        ("sglang", "0.5.22", 22 * GIB),
        ("llamacpp", "0.7.0+abcdef0", 4 * GIB),
        ("tensorrt-llm", "1.2.1", 22 * GIB),
    ] {
        let (mut d, mut h) = fixture();
        d["residency"] = json!("restart_only");
        d["engine_config"]["context_length"] = json!(4096);
        let profile = &mut h["runtime_profiles"]["local"];
        profile["engine"] = json!(engine);
        profile["build_fingerprint"] = json!(build);
        profile["args"] = json!([]);
        profile["security"]["deep_park"] = json!("disabled");
        let mut facts = facts(8 * GIB);
        if engine == "llamacpp" {
            facts.gguf = Some(GgufFacts {
                weights_bytes: 8 * GIB,
                training_context: Some(32768),
                kv: GgufKv::Attention(GgufKvShape {
                    layers: 32,
                    k_values: 32768,
                    v_values: 32768,
                    v_values_padded: 32768,
                }),
            });
        }
        let e = resolve_effective_with_checkpoint(&d, &h, facts).unwrap();
        assert_eq!(system(&e.resources.cold), expected, "{engine}");
        assert_eq!(system(&e.resources.ready), 4 * GIB, "{engine}");
        assert_eq!(
            decode_effective_snapshot(&serde_json::to_string(&e).unwrap()).unwrap(),
            e
        );
        let legacy = resolve_effective_with_checkpoint(
            &d,
            &h,
            CheckpointFacts {
                legacy_discrete_host_startup: true,
                ..facts
            },
        )
        .unwrap();
        assert_eq!(
            e.recipe_fingerprint != legacy.recipe_fingerprint,
            expected != 4 * GIB,
            "{engine}"
        );
        if engine == "llamacpp" {
            h["runtime_profiles"]["local"]["args"] = json!(["--no-mmap"]);
            let copied = resolve_effective_with_checkpoint(&d, &h, facts).unwrap();
            assert_eq!(system(&copied.resources.cold), 22 * GIB);
            assert_eq!(system(&copied.resources.ready), 4 * GIB);
            assert_eq!(
                decode_effective_snapshot(&serde_json::to_string(&copied).unwrap()).unwrap(),
                copied
            );
        }
    }
}

// T54 T41: TensorFold requires explicit resources, so it never gets a
// derived first-start placeholder. Its declared host charge stays authoritative.
#[test]
fn tensorfold_keeps_its_declared_system_budget() {
    let (mut d, mut h) = fixture();
    d["residency"] = json!("restart_only");
    d["engine_config"] = json!({"context_length": 4096, "memory": {"kv_cache": "2GiB"}});
    h["runtime_profiles"]["local"]["engine"] = json!("tensorfold");
    h["runtime_profiles"]["local"]["build_fingerprint"] = json!("0.6.6");
    h["runtime_profiles"]["local"]["security"]["deep_park"] = json!("disabled");
    d["resources"] = json!({});
    for phase in ["cold", "ready", "parking", "parked", "wake"] {
        let stopped = phase == "parked";
        d["resources"][phase] = json!({
            "allocations": [
                {"domain": "gpu0", "bytes": if stopped { "0B" } else { "26GiB" }, "host_kv_bytes": "0B"},
                {"domain": "system", "bytes": if stopped { "0B" } else { "12GiB" }, "host_kv_bytes": "0B"}
            ],
            "devices": if stopped { json!([]) } else { json!([{"id": "gpu0", "sharing": "shared"}]) }
        });
    }
    let e = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
    assert_eq!(system(&e.resources.cold), 12 * GIB);
    assert_eq!(system(&e.resources.ready), 12 * GIB);
    assert_eq!(
        capyctl_config::effective::estimated_startup_host(&e, Some(8 * GIB)).unwrap(),
        None
    );
    assert_eq!(
        decode_effective_snapshot(&serde_json::to_string(&e).unwrap()).unwrap(),
        e
    );
}

// T54 T52: a CPU parking backup is already charged, not a second
// simultaneous loader copy. The card's fixed share does not size host RAM.
#[test]
fn host_backed_and_fixed_share_keep_separate_host_accounting() {
    let (mut d, mut h) = fixture();
    h["resource_policy"]["domains"]["system"]["parked_limit"] = json!("16GiB");
    d["residency"] = json!("host_backed");
    let e = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
    assert_eq!(system(&e.resources.ready), 16 * GIB);
    assert_eq!(system(&e.resources.parked), 16 * GIB);
    assert_eq!(system(&e.resources.cold), 8 * GIB * 18 / 5 + 4 * GIB);
    d["residency"] = json!("deep");
    d["engine_config"] = json!({"context_length": 4096, "memory": {"share": 0.8}});
    let e = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
    assert_eq!(system(&e.resources.cold), 8 * GIB * 18 / 5 + 4 * GIB);
    assert_eq!(system(&e.resources.ready), 4 * GIB);
    d["engine_config"]["memory"]["startup"] = json!("20GiB");
    let declared = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
    assert_eq!(system(&declared.resources.cold), 8 * GIB * 18 / 5 + 4 * GIB);
    assert_eq!(
        declared.resources.cold.allocations[0].bytes,
        20 * GIB + (5 << 28)
    );
    let legacy = resolve_effective_with_checkpoint(
        &d,
        &h,
        CheckpointFacts {
            legacy_discrete_host_startup: true,
            ..facts(8 * GIB)
        },
    )
    .unwrap();
    assert_eq!(system(&legacy.resources.cold), 4 * GIB);
    assert_eq!(
        capyctl_config::effective::estimated_startup_host(&legacy, Some(8 * GIB)).unwrap(),
        Some(("system".into(), 8 * GIB * 18 / 5 + 4 * GIB))
    );
    let mut planned = legacy.clone();
    capyctl_config::effective::apply_planned_startup(&mut planned, Some(30 * GIB), Some(7 * GIB));
    assert_eq!(
        planned.resources.cold.allocations[0],
        declared.resources.cold.allocations[0]
    );
    assert_eq!(system(&planned.resources.cold), 7 * GIB);
    assert_eq!(planned.resources.ready, declared.resources.ready);
    assert_eq!(
        decode_effective_snapshot(&serde_json::to_string(&legacy).unwrap()).unwrap(),
        legacy
    );
}

// T54 T46: eager TP workers read whole files, not only each GPU's tensor
// slice. The host is charged once, with all workers and the per-rank floor.
#[test]
fn two_cards_charge_both_loaders_once_in_the_system_domain() {
    let (mut d, mut h) = fixture();
    d["residency"] = json!("restart_only");
    d["topology"] = json!({"tensor_parallel": 2});
    d["engine_config"]["vllm"] = json!({"safetensors_load_strategy": "eager"});
    d.as_object_mut().unwrap().remove("devices");
    h["resource_policy"]["domains"]["gpu1"] = h["resource_policy"]["domains"]["gpu0"].clone();
    h["resource_policy"]["domains"]["gpu1"]["device"] = json!("gpu1");
    h["resource_policy"]["devices"]["gpu1"] = json!({"domain": "gpu1", "sharing": "shared"});
    for gpu in ["gpu0", "gpu1"] {
        h["resource_policy"]["devices"][gpu]["product_name"] = json!("NVIDIA RTX A6000");
    }
    let e = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
    assert_eq!(e.resources.cold.allocations.len(), 3);
    assert_eq!(system(&e.resources.cold), 2 * (8 * GIB * 18 / 5) + 7 * GIB);
    assert_eq!(system(&e.resources.ready), 7 * GIB);
    assert_eq!(
        decode_effective_snapshot(&serde_json::to_string(&e).unwrap()).unwrap(),
        e
    );
}

// T54 T39: old snapshots remain valid. Only genuinely changed estimates
// change newly resolved fingerprints; ordinary declared peaks do not.
#[test]
fn upgrade_refreshes_only_unmeasured_changed_host_estimates() {
    let (mut d, h) = fixture();
    for strategy in ["eager", "lazy"] {
        d["engine_config"]["vllm"] = json!({"safetensors_load_strategy": strategy});
        for declared in [false, true] {
            if declared {
                d["engine_config"]["memory"]["startup"] = json!("27GiB");
            } else {
                d["engine_config"]["memory"]
                    .as_object_mut()
                    .unwrap()
                    .remove("startup");
            }
            let legacy = resolve_effective_with_checkpoint(
                &d,
                &h,
                CheckpointFacts {
                    legacy_discrete_host_startup: true,
                    ..facts(8 * GIB)
                },
            )
            .unwrap();
            let current = resolve_effective_with_checkpoint(&d, &h, facts(8 * GIB)).unwrap();
            let changed = !declared;
            assert_eq!(
                legacy.recipe_fingerprint != current.recipe_fingerprint,
                changed
            );
            assert_eq!(
                decode_effective_snapshot(&serde_json::to_string(&legacy).unwrap()).unwrap(),
                legacy
            );
            let refreshed =
                capyctl_config::effective::estimated_startup_host(&legacy, Some(8 * GIB)).unwrap();
            if declared {
                assert_eq!(refreshed, None);
            } else {
                assert_eq!(refreshed.unwrap().1, system(&current.resources.cold));
            }
        }
    }
}

// T54: an unknown loader size is not an authoritative flat host estimate.
#[test]
fn an_unsized_loader_has_no_host_estimate() {
    let (deployment, host) = fixture();
    let e =
        resolve_effective_with_checkpoint(&deployment, &host, CheckpointFacts::default()).unwrap();
    assert_eq!(
        capyctl_config::effective::estimated_startup_host(&e, None).unwrap(),
        None
    );
}
