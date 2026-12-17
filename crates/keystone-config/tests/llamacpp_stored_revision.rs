//! T42 T14 T33 (ADR 0029 §9; ADR 0014 §7): an accepted revision keeps
//! its declared placement and budget across an upgrade. CPU evidence only.
use keystone_config::effective::{
    decode_effective_snapshot, resolve_effective_with_checkpoint, resolve_snapshot_with_checkpoint,
    CheckpointFacts,
};
use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvShape};
use serde_json::{json, Value};

fn placement_settings() -> Vec<(&'static str, Value)> {
    vec![
        ("cpu-moe", json!({"extra_args": ["--cpu-moe"]})),
        ("no-kv-offload", json!({"extra_args": ["--no-kv-offload"]})),
        (
            "cpu-tensor",
            json!({"extra_args": ["--override-tensor", "blk\\..*=CPU"]}),
        ),
        ("n-cpu-moe", json!({"extra_args": ["--n-cpu-moe", "2"]})),
        ("n-cpu-ffn", json!({"extra_args": ["--n-cpu-ffn", "2"]})),
        ("gpu-layers-zero", json!({"llamacpp": {"n_gpu_layers": 0}})),
        (
            "gpu-layers-positive",
            json!({"llamacpp": {"n_gpu_layers": 20}}),
        ),
    ]
}

fn fixture(discrete: bool) -> (Value, Value) {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let (mut deployment, mut host) = (fixture["deployment"].clone(), fixture["host"].clone());
    deployment["residency"] = json!("restart_only");
    deployment["engine_config"] = json!({"context_length": 4096});
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("llamacpp");
    profile["build_fingerprint"] = json!("0.6.0+d812350");
    profile["args"] = json!([]);
    profile["security"]["deep_park"] = json!("disabled");
    if discrete {
        host["resource_policy"]["domains"] = json!({
            "system": {"memory": "distinct", "managed_limit": "32GiB", "free_reserve": "8GiB"},
            "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "32GiB", "free_reserve": "1GiB"}
        });
        host["resource_policy"]["devices"]["gpu0"]["domain"] = json!("gpu0");
    }
    (deployment, host)
}

fn accepted_facts() -> CheckpointFacts {
    CheckpointFacts {
        weights_bytes: Some(0),
        gguf: Some(GgufFacts {
            weights_bytes: 0,
            training_context: Some(32768),
            kv: GgufKv::Attention(GgufKvShape {
                layers: 32,
                k_values: 32 * 8 * 128,
                v_values: 32 * 8 * 128,
                v_values_padded: 32 * 8 * 128,
            }),
        }),
        // Build historical accepted state, not a new candidate that can hide
        // a decoder regression behind an acceptance-time refusal.
        accepted_revision: true,
        ..CheckpointFacts::default()
    }
}

// T42 T14 T33: ADR 0014 §7 freezes accepted rules; ADR 0029 §9 permits
// placement with any declared budget, on unified and discrete domains alike.
#[test]
fn accepted_llamacpp_placement_snapshots_keep_each_declared_budget() {
    for discrete in [false, true] {
        for budget in ["resources", "request", "kv_cache"] {
            for (name, placement) in placement_settings() {
                let (mut deployment, host) = fixture(discrete);
                deployment.as_object_mut().unwrap().remove("resources");
                if budget == "resources" {
                    deployment["resources"] = json!({"gpu": "12GiB", "ram": "4GiB"});
                } else {
                    let bytes = if budget == "request" { "12GiB" } else { "8GiB" };
                    deployment["engine_config"]["memory"] = json!({budget: bytes});
                }
                for (key, value) in placement.as_object().unwrap() {
                    deployment["engine_config"][key] = value.clone();
                }
                if placement.get("extra_args").is_some() {
                    deployment["engine_config"]["accept_extra_args"] = json!(true);
                }
                let frozen =
                    resolve_effective_with_checkpoint(&deployment, &host, accepted_facts())
                        .unwrap_or_else(|error| {
                            panic!("{name}/{budget}/discrete={discrete}: {error}")
                        });
                let text = serde_json::to_string(&frozen).unwrap();
                assert_eq!(
                    decode_effective_snapshot(&text).unwrap_or_else(|error| panic!(
                        "{name}/{budget}/discrete={discrete}: {error}"
                    )),
                    frozen,
                    "{name}/{budget}/discrete={discrete}"
                );
                // ADR 0014 §7: refreshing an already measured accepted
                // revision is not a new provisional admission.
                assert_eq!(
                    resolve_snapshot_with_checkpoint(&text, accepted_facts())
                        .unwrap_or_else(|error| panic!("{name}/{budget}/refresh: {error}")),
                    frozen,
                    "{name}/{budget}/refresh/discrete={discrete}"
                );
            }
        }
    }
}

// T42 T14 T33: ADR 0014 §7 also preserves provisional revisions accepted
// before checkpoint measurement, even though new no-budget placement is refused.
#[test]
fn accepted_pending_llamacpp_placement_snapshots_need_no_new_budget() {
    for discrete in [false, true] {
        for (name, placement) in placement_settings() {
            let (mut deployment, host) = fixture(discrete);
            deployment.as_object_mut().unwrap().remove("resources");
            for (key, value) in placement.as_object().unwrap() {
                deployment["engine_config"][key] = value.clone();
            }
            if placement.get("extra_args").is_some() {
                deployment["engine_config"]["accept_extra_args"] = json!(true);
            }
            let frozen = resolve_effective_with_checkpoint(
                &deployment,
                &host,
                CheckpointFacts {
                    weights_bytes: Some(0),
                    gguf: Some(GgufFacts::PENDING),
                    accepted_revision: true,
                    ..CheckpointFacts::default()
                },
            )
            .unwrap_or_else(|error| panic!("{name}/pending/discrete={discrete}: {error}"));
            let text = serde_json::to_string(&frozen).unwrap();
            assert_eq!(
                decode_effective_snapshot(&text)
                    .unwrap_or_else(|error| panic!("{name}/pending/discrete={discrete}: {error}")),
                frozen,
                "{name}/pending/discrete={discrete}"
            );
        }
    }
}
