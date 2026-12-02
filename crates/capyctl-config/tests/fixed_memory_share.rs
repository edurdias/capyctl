//! T52: CPU configuration evidence, not native engine qualification.
use capyctl_config::effective::{
    decode_effective_snapshot, deployment_command_fingerprint, resolve_effective_with_checkpoint,
    startup_measure, CheckpointFacts,
};
use capyctl_config::{parse_strict, ConfigKind};
use serde_json::{json, Value};

const GIB: i64 = 1 << 30;

fn fixture(engine: &str, discrete: bool) -> (Value, Value) {
    let all: Value = serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"] = json!({"context_length": 4096, "memory": {"share": 0.80}});
    host["runtime_profiles"]["local"]["engine"] = engine.into();
    host["runtime_profiles"]["local"]["args"] = json!([]);
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] = "secret://admin".into();
    host["resource_policy"]["domains"] = if discrete {
        json!({
            "system": {"memory": "distinct", "managed_limit": "32GiB", "free_reserve": "8GiB"},
            "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "30GiB", "free_reserve": "2GiB"}
        })
    } else {
        json!({"unified": {"memory": "unified", "managed_limit": "128GiB", "free_reserve": "16GiB"}})
    };
    host["resource_policy"]["devices"]["gpu0"]["domain"] =
        if discrete { "gpu0" } else { "unified" }.into();
    (deployment, host)
}

fn facts() -> CheckpointFacts {
    CheckpointFacts {
        weights_bytes: Some(4 * GIB),
        unified_total_bytes: Some(144 * GIB),
        ..Default::default()
    }
}

// T52: the physical-total ceiling, not startup availability, sizes admission.
#[test]
fn fixed_memory_share_charges_ceiling_and_keeps_native_capacity_unknown() {
    for engine in ["vllm", "sglang"] {
        for discrete in [false, true] {
            let (deployment, host) = fixture(engine, discrete);
            parse_strict(ConfigKind::Deployment, &deployment.to_string()).unwrap();
            let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
            let memory = effective.engine_config.memory();
            let share = memory.share.unwrap();
            assert_eq!(share.units, 8_000_000_000);
            assert_eq!(
                share.total_bytes,
                if discrete { 32 * GIB } else { 144 * GIB }
            );
            let ceiling = (i128::from(share.total_bytes) * 8 + 9) / 10;
            assert_eq!(i128::from(share.pool_bytes().unwrap()), ceiling);
            assert_eq!(
                memory.request_bytes,
                share.pool_bytes().unwrap() + if discrete { 0 } else { 8 * GIB }
            );
            // T52: the undeclared conservative charges remain unchanged.
            // At these weights, the unified request plus graph allowance is
            // larger than either loader placeholder; a card keeps its request.
            let overhead = 5 << 28;
            assert_eq!(
                effective.resources.ready.allocations[0].bytes,
                memory.request_bytes + overhead,
            );
            assert_eq!(
                effective.resources.cold.allocations[0].bytes,
                memory.request_bytes + overhead + if discrete { 0 } else { 5 << 28 },
            );
            assert!(startup_measure(&effective).is_some());
            let fit = capyctl_config::context_fit::fit_for_effective(&effective);
            assert_eq!(fit.tokens, Some(4096));
            assert!(fit.reason.unwrap().contains("unknown until startup"));
            let encoded = serde_json::to_string(&effective).unwrap();
            assert_eq!(decode_effective_snapshot(&encoded).unwrap(), effective);
            if discrete {
                assert!(effective
                    .clone()
                    .with_device_total(|_| Some(share.total_bytes + 1))
                    .is_err());
            }
            assert!(effective
                .with_device_total(|_| Some(share.total_bytes))
                .is_ok());
        }
    }
}

// T52 / ADR 0014 A25: a card freezes a policy ceiling, not a one-time physical
// observation. Every launch records its fresh card total and retains the charge.
#[test]
fn discrete_fixed_share_retains_policy_ceiling_across_card_total_changes() {
    for engine in ["vllm", "sglang"] {
        for declared in [false, true] {
            let (mut deployment, host) = fixture(engine, true);
            if declared {
                deployment["engine_config"]["memory"]["startup"] = json!("16GiB");
            }
            let accepted = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
            for current in [32 * GIB, 32 * GIB - 233_472, 32 * GIB - 466_944] {
                let launch = accepted
                    .clone()
                    .with_device_total(|_| Some(current))
                    .unwrap();
                assert_eq!(
                    launch.engine_config.memory().share.unwrap().total_bytes,
                    32 * GIB
                );
                assert_eq!(
                    launch.engine_config.memory().device_total_bytes,
                    Some(current)
                );
                assert_eq!(launch.resources, accepted.resources);
                assert_eq!(launch.recipe_fingerprint, accepted.recipe_fingerprint);
            }
            assert!(accepted.clone().with_device_total(|_| None).is_err());
            assert!(accepted.with_device_total(|_| Some(32 * GIB + 1)).is_err());
        }
    }
}

// T52: integrated GPUs have no separate memory counter. The unified
// capacity is the domain's observation, not a fabricated per-card total.
#[test]
fn fixed_memory_share_unified_needs_no_device_memory_counter() {
    for engine in ["vllm", "sglang"] {
        let (deployment, host) = fixture(engine, false);
        let effective = resolve_effective_with_checkpoint(
            &deployment,
            &host,
            CheckpointFacts {
                unified_total_bytes: Some(121 * GIB),
                ..facts()
            },
        )
        .unwrap();
        assert_eq!(
            effective.engine_config.memory().share.unwrap().total_bytes,
            121 * GIB
        );
        assert_eq!(
            decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap(),
            effective,
        );
        let result = effective.with_device_total(|_| None);
        assert!(result.is_ok(), "{engine}: {}", result.unwrap_err());
    }
}

// T52: a configured memory budget cannot stand in for observed capacity.
#[test]
fn fixed_memory_share_unified_requires_observed_capacity() {
    for engine in ["vllm", "sglang"] {
        let (deployment, host) = fixture(engine, false);
        for capacity in [None, Some(0), Some(-1)] {
            let error = resolve_effective_with_checkpoint(
                &deployment,
                &host,
                CheckpointFacts {
                    unified_total_bytes: capacity,
                    ..facts()
                },
            )
            .unwrap_err();
            assert_eq!(error.path, "engine_config.memory.share");
            assert!(error.to_string().contains("positive total"), "{error}");
        }
        // A discrete card never substitutes host RAM for its own total.
        let (deployment, host) = fixture(engine, true);
        let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        assert!(effective.with_device_total(|_| None).is_err());
    }
}

// T52: neither shape is admitted with an undercharged managed budget.
#[test]
fn fixed_memory_share_refuses_managed_limit_on_discrete_and_unified() {
    for engine in ["vllm", "sglang"] {
        for discrete in [false, true] {
            let (mut deployment, host) = fixture(engine, discrete);
            deployment["engine_config"]["memory"]["share"] = json!(0.99);
            let error = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap_err();
            assert_eq!(error.path, "engine_config.memory.share");
            assert!(
                error.to_string().contains("managed memory limit"),
                "{error}"
            );
        }
    }
}

// T52: no byte-grant precedence, unsupported family, implicit context or raw flag.
#[test]
fn fixed_memory_share_conflicts_and_validation_are_explicit() {
    for engine in ["vllm", "sglang"] {
        let (deployment, host) = fixture(engine, false);
        for field in ["request", "kv_cache"] {
            let mut bad = deployment.clone();
            bad["engine_config"]["memory"][field] = "1GiB".into();
            assert!(resolve_effective_with_checkpoint(&bad, &host, facts())
                .unwrap_err()
                .to_string()
                .contains("cannot combine"));
        }
        let mut bad = deployment.clone();
        bad["engine_config"]
            .as_object_mut()
            .unwrap()
            .remove("context_length");
        assert!(resolve_effective_with_checkpoint(&bad, &host, facts())
            .unwrap_err()
            .to_string()
            .contains("require engine_config.context_length"));
        for share in [
            json!(0),
            json!(1),
            json!(-0.2),
            json!(0.12345678901),
            json!(0.8000000000000001),
            json!("0.8"),
        ] {
            let mut bad = deployment.clone();
            bad["engine_config"]["memory"]["share"] = share;
            assert!(resolve_effective_with_checkpoint(&bad, &host, facts()).is_err());
        }
        let mut bad = deployment.clone();
        let legacy: Value =
            serde_json::from_str(include_str!("fixtures/f2-deployment.json")).unwrap();
        bad["resources"] = legacy["deployment"]["resources"].clone();
        assert!(resolve_effective_with_checkpoint(&bad, &host, facts())
            .unwrap_err()
            .to_string()
            .contains("cannot combine"));
        let mut bad = deployment.clone();
        let flag = if engine == "vllm" {
            "--gpu-memory-utilization"
        } else {
            "--mem-fraction-static"
        };
        bad["engine_config"]["accept_extra_args"] = true.into();
        bad["engine_config"]["extra_args"] = json!([flag, "0.8"]);
        let error = resolve_effective_with_checkpoint(&bad, &host, facts()).unwrap_err();
        assert_eq!(error.path, "engine_config.extra_args");
        assert!(error.to_string().contains("memory.share"));
    }
    for engine in ["tensorfold", "llamacpp", "tensorrt-llm", "custom"] {
        let (mut deployment, mut host) = fixture("vllm", false);
        host["runtime_profiles"]["local"]["engine"] = engine.into();
        deployment["residency"] = "restart_only".into();
        let error = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap_err();
        assert!(
            error.to_string().contains("only vLLM and SGLang"),
            "{engine}: {error}"
        );
    }
}

// T52: explicit share changes are part of both declared and effective identity.
#[test]
fn fixed_memory_share_changes_fingerprints() {
    let (mut deployment, host) = fixture("vllm", false);
    let first = deployment_command_fingerprint(&deployment, 300_000).unwrap();
    let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
    deployment["engine_config"]["memory"]["share"] = json!(0.79);
    assert_ne!(
        first,
        deployment_command_fingerprint(&deployment, 300_000).unwrap()
    );
    assert_ne!(
        effective.recipe_fingerprint,
        resolve_effective_with_checkpoint(&deployment, &host, facts())
            .unwrap()
            .recipe_fingerprint
    );
}

// T52: the real admission check uses the fixed-share charge on both domains,
// not a smaller grant recomputed from the currently available memory.
#[test]
fn fixed_memory_share_refuses_insufficient_available_memory() {
    use capyctl_domain::resources::*;
    use capyctl_scheduler::residency::{admit_phase, AdmissionContext};
    for engine in ["vllm", "sglang"] {
        for discrete in [false, true] {
            let (deployment, host) = fixture(engine, discrete);
            let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
            let next = PhaseFootprint {
                phase: ResourcePhase::Cold,
                allocations: effective
                    .resources
                    .cold
                    .allocations
                    .iter()
                    .map(|a| Allocation {
                        domain: a.domain.clone(),
                        bytes: a.bytes,
                        host_kv_bytes: a.host_kv_bytes,
                    })
                    .collect(),
                devices: vec![],
            };
            let limits: Vec<_> = effective
                .host
                .domains
                .iter()
                .map(|(name, policy)| MemoryLimit {
                    domain: name.clone(),
                    managed_bytes: policy.managed_limit,
                    free_reserve_bytes: policy.free_reserve,
                    reserve_absorbs_unmanaged: discrete && name == "gpu0",
                    host_kv_bytes: None,
                    parked_bytes: None,
                })
                .collect();
            let target = if discrete { "gpu0" } else { "unified" };
            let charge = next
                .allocations
                .iter()
                .find(|a| a.domain == target)
                .unwrap()
                .bytes;
            let observations: Vec<_> = limits
                .iter()
                .map(|limit| MemoryObservation {
                    domain: limit.domain.clone(),
                    capacity_bytes: limit.managed_bytes + limit.free_reserve_bytes,
                    available_bytes: if limit.domain == target {
                        charge - 1
                    } else {
                        limit.managed_bytes + limit.free_reserve_bytes
                    },
                    sampled_at_ms: 1000,
                    outside_processes: None,
                })
                .collect();
            let result = admit_phase(
                &LedgerSnapshot {
                    epoch: 0,
                    owners: Default::default(),
                },
                "candidate",
                &next,
                AdmissionContext::new(&observations, &limits, 1000, 2000, 16),
            );
            assert!(
                matches!(result, Err(ResourceError::InsufficientAvailable(_))),
                "{result:?}"
            );
        }
    }
}

// T52: all supported decimal places survive normalization and snapshot decode;
// no floating multiplication is allowed to round a different number into them.
#[test]
fn fixed_memory_share_preserves_ten_decimal_places() {
    for (fraction, units) in [
        (0.8123456789, 8_123_456_789),
        (0.1234567891, 1_234_567_891),
        (0.8000000001, 8_000_000_001),
    ] {
        let (mut deployment, host) = fixture("vllm", false);
        deployment["engine_config"]["memory"]["share"] = json!(fraction);
        let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        assert_eq!(effective.engine_config.memory().share.unwrap().units, units);
        assert_eq!(
            decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap(),
            effective
        );
    }
}

// T52 / ADR 0014 A25: a declared measured peak replaces the conservative
// estimate in both cold and Ready, for both native engines.
#[test]
fn declared_fixed_share_peaks_charge_the_published_unified_shapes() {
    use capyctl_config::effective::{
        startup_budget, StartupProvenance, ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES,
    };
    for engine in ["vllm", "sglang"] {
        for (share, peak, weights, limit, admitted) in [
            (0.78, 94_572_367_872_i64, 75_010_188_240_i64, 101, true),
            (0.80, 109_369_610_240, 19_518_796_488, 101, false),
            (0.80, 109_369_610_240, 19_518_796_488, 107, true),
        ] {
            let (mut deployment, mut host) = fixture(engine, false);
            deployment["engine_config"]["memory"] =
                json!({"share": share, "startup": format!("{peak}B")});
            host["resource_policy"]["domains"]["unified"]["managed_limit"] =
                json!(format!("{limit}GiB"));
            let resolved = resolve_effective_with_checkpoint(
                &deployment,
                &host,
                CheckpointFacts {
                    weights_bytes: Some(weights),
                    unified_total_bytes: Some(121 * GIB),
                    ..Default::default()
                },
            );
            if !admitted {
                let error = resolved.unwrap_err();
                assert!(
                    error.to_string().contains("managed memory limit"),
                    "{error}"
                );
                continue;
            }
            let effective = resolved.unwrap();
            let charge = peak + ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
            assert_eq!(effective.resources.cold.allocations[0].bytes, charge);
            assert_eq!(effective.resources.ready.allocations[0].bytes, charge);
            assert_eq!(effective.engine_config.memory().request_bytes, peak);
            assert_eq!(effective.engine_config.memory().margin_bytes, 0);
            assert_eq!(
                startup_budget(&effective).provenance,
                StartupProvenance::Declared
            );
            assert!(startup_measure(&effective).is_none());
            assert_eq!(
                decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap(),
                effective,
            );
        }
    }
}

// T52: the declaration is the card's peak on discrete memory. Host RAM keeps
// its separate reservation; a smaller peak does not remove the weights copy.
#[test]
fn declared_fixed_share_peak_replaces_only_the_discrete_card_estimate() {
    use capyctl_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
    for engine in ["vllm", "sglang"] {
        let (mut deployment, host) = fixture(engine, true);
        let conservative = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        deployment["engine_config"]["memory"]["startup"] = json!("16GiB");
        let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        for (declared, original) in [
            (&effective.resources.cold, &conservative.resources.cold),
            (&effective.resources.ready, &conservative.resources.ready),
        ] {
            assert_eq!(
                declared.allocations[0].bytes,
                16 * GIB + ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES,
            );
            assert_eq!(declared.allocations[1], original.allocations[1]);
        }
        let error = effective
            .clone()
            .with_device_total(|_| Some(15 * GIB))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("fixed_share_startup_exceeds_capacity"),
            "{error}"
        );
        assert_eq!(
            decode_effective_snapshot(&serde_json::to_string(&effective).unwrap()).unwrap(),
            effective,
        );
    }
}

// T52: a measured statement must hold the checkpoint and fit its memory domain.
#[test]
fn declared_fixed_share_peak_sanity_refusals_are_named() {
    for engine in ["vllm", "sglang"] {
        for discrete in [false, true] {
            let (mut deployment, host) = fixture(engine, discrete);
            for (peak, reason) in [
                (3 * GIB, "fixed_share_startup_below_weights"),
                (
                    if discrete { 33 * GIB } else { 145 * GIB },
                    "fixed_share_startup_exceeds_capacity",
                ),
            ] {
                deployment["engine_config"]["memory"]["startup"] = json!(format!("{peak}B"));
                let error =
                    resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap_err();
                assert_eq!(error.path, "engine_config.memory.startup");
                assert!(error.to_string().contains(reason), "{error}");
            }
            // Equality with the measured weights is sane; it promises no KV room.
            deployment["engine_config"]["memory"]["startup"] = json!("4GiB");
            let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
            assert_eq!(effective.engine_config.memory().request_bytes, 4 * GIB);
        }
    }
}

// T52: changing a declared peak changes both identities, and removing it
// restores the conservative configuration rather than retaining the charge.
#[test]
fn declared_fixed_share_peak_changes_fingerprints() {
    for engine in ["vllm", "sglang"] {
        let (mut deployment, host) = fixture(engine, false);
        let conservative = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        let original = deployment_command_fingerprint(&deployment, 300_000).unwrap();
        deployment["engine_config"]["memory"]["startup"] = json!("80GiB");
        let first = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
        let first_command = deployment_command_fingerprint(&deployment, 300_000).unwrap();
        assert_ne!(original, first_command);
        assert_ne!(conservative.recipe_fingerprint, first.recipe_fingerprint);
        deployment["engine_config"]["memory"]["startup"] = json!("81GiB");
        assert_ne!(
            first_command,
            deployment_command_fingerprint(&deployment, 300_000).unwrap(),
        );
        assert_ne!(
            first.recipe_fingerprint,
            resolve_effective_with_checkpoint(&deployment, &host, facts())
                .unwrap()
                .recipe_fingerprint,
        );
        deployment["engine_config"]["memory"]
            .as_object_mut()
            .unwrap()
            .remove("startup");
        assert_eq!(
            resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap(),
            conservative,
        );
        assert_eq!(
            deployment_command_fingerprint(&deployment, 300_000).unwrap(),
            original
        );
    }
}

// T52 T54: transported measurements cannot replace a declared card/pool
// peak. A discrete card's independent host RAM still uses the planned budget.
#[test]
fn planned_startup_does_not_replace_a_declared_fixed_share_peak() {
    use capyctl_config::effective::apply_planned_startup;
    for engine in ["vllm", "sglang"] {
        for discrete in [false, true] {
            let (mut deployment, host) = fixture(engine, discrete);
            deployment["engine_config"]["memory"]["startup"] = json!("16GiB");
            let effective = resolve_effective_with_checkpoint(&deployment, &host, facts()).unwrap();
            for measured in [12 * GIB, 24 * GIB] {
                let mut planned = effective.clone();
                apply_planned_startup(&mut planned, Some(measured), Some(20 * GIB));
                if discrete {
                    assert_eq!(
                        planned.resources.cold.allocations[0],
                        effective.resources.cold.allocations[0]
                    );
                    assert_eq!(planned.resources.cold.allocations[1].bytes, 20 * GIB);
                    assert_eq!(planned.resources.ready, effective.resources.ready);
                } else {
                    assert_eq!(planned.resources, effective.resources);
                }
            }
        }
    }
}
