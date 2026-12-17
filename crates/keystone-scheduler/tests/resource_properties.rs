use keystone_domain::resources::*;
use keystone_scheduler::residency::*;
use proptest::prelude::*;

proptest! {
    #[test]
    fn replacing_owner_charges_peak_once(old in 0i64..50, peak in 50i64..100) {
        let f = |phase, bytes| PhaseFootprint { phase,
            allocations: vec![Allocation { domain: "system".into(), bytes, host_kv_bytes: 0 }],
            devices: vec![] };
        let state = LedgerSnapshot { epoch: 1, owners: [
            ("a".into(), f(ResourcePhase::Parked, old)),
        ].into() };
        let obs = [MemoryObservation { outside_processes: None, domain: "system".into(), capacity_bytes: 128,
            available_bytes: 128 - old, sampled_at_ms: 100 }];
        let limits = [MemoryLimit { domain: "system".into(), managed_bytes: peak,
            free_reserve_bytes: 12, reserve_absorbs_unmanaged: false, host_kv_bytes: None, parked_bytes: None }];
        let floors = [ResidentFloor { owner: "a".into(), domain: "system".into(),
            bytes: old, sampled_at_ms: 100 }];
        prop_assert_eq!(admit_phase(&state, "a", &f(ResourcePhase::Wake, peak),
            AdmissionContext::new(&obs, &limits, 101, 60, 4).with_resident_floors(&floors)), Ok(()));
        let too_large = f(ResourcePhase::Wake, peak + 1);
        prop_assert_eq!(admit_phase(&state, "a", &too_large,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)), Err(ResourceError::Insufficient));
    }
}

#[test]
fn categories_and_domains_do_not_create_capacity() {
    let f = |domain: &str, bytes, kv| PhaseFootprint {
        phase: ResourcePhase::Ready,
        allocations: vec![Allocation {
            domain: domain.into(),
            bytes,
            host_kv_bytes: kv,
        }],
        devices: vec![],
    };
    let state = LedgerSnapshot {
        epoch: 1,
        owners: [("a".into(), f("system", 40, 9))].into(),
    };
    let obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 88,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 12,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: Some(16),
        parked_bytes: None,
    }];
    for (next, error) in [
        (f("system", 40, 8), ResourceError::CategoryLimit),
        (f("unmapped-vram", 1, 0), ResourceError::UnknownDomain),
        (f("system", i64::MAX, 0), ResourceError::Invalid),
    ] {
        assert_eq!(
            admit_phase(
                &state,
                "b",
                &next,
                AdmissionContext::new(&obs, &limits, 101, 60, 4)
            ),
            Err(error)
        );
    }
}

#[test]
fn recipe_peaks_cover_each_adjacent_phase() {
    let f = |phase, bytes| PhaseFootprint {
        phase,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let mut recipe = RecipeFootprints {
        cold: f(ResourcePhase::Cold, 80),
        ready: f(ResourcePhase::Ready, 60),
        parking: f(ResourcePhase::Parking, 65),
        parked: f(ResourcePhase::Parked, 8),
        wake: f(ResourcePhase::Wake, 70),
    };
    assert_eq!(validate_recipe(&recipe), Ok(()));
    recipe.parking.allocations[0].bytes = 59;
    assert_eq!(validate_recipe(&recipe), Err(ResourceError::Invalid));
    recipe.parking.allocations[0].bytes = 65;
    recipe.wake.allocations[0].domain = "wrong-domain".into();
    assert_eq!(validate_recipe(&recipe), Err(ResourceError::Invalid));
}

// T26 T27, SPEC §7.3: start and wake completions write the Ready footprint
// without admission, so Ready may claim no device its peak phases lack. Found
// by the formal review (formal/CapyFormal/Completion.lean): a cold phase with
// no device and a Ready phase holding gpu0 exclusively put a second exclusive
// owner on a GPU. The rule is checked when a revision is written; the byte
// rules every stored recipe is read under do not change.
#[test]
fn recipe_peaks_cover_each_adjacent_phase_device_claims() {
    let claim = |sharing| DeviceClaim {
        device: "gpu0".into(),
        sharing,
    };
    let f = |phase, bytes, devices: Vec<DeviceClaim>| PhaseFootprint {
        phase,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices,
    };
    let ex = || vec![claim(Sharing::Exclusive)];
    let mut recipe = RecipeFootprints {
        cold: f(ResourcePhase::Cold, 80, ex()),
        ready: f(ResourcePhase::Ready, 60, ex()),
        parking: f(ResourcePhase::Parking, 65, ex()),
        parked: f(ResourcePhase::Parked, 8, vec![]),
        wake: f(ResourcePhase::Wake, 70, ex()),
    };
    assert_eq!(validate_device_coverage(&recipe), Ok(()));
    for drop in [0, 1, 2] {
        let mut broken = recipe.clone();
        match drop {
            0 => broken.cold.devices.clear(),
            1 => broken.parking.devices.clear(),
            _ => broken.wake.devices.clear(),
        }
        assert_eq!(
            validate_device_coverage(&broken),
            Err(ResourceError::Invalid)
        );
        assert_eq!(validate_recipe(&broken), Ok(()));
    }
    // A peak may hold a claim more strongly than Ready, never more weakly.
    recipe.ready.devices = vec![claim(Sharing::Shared)];
    assert_eq!(validate_device_coverage(&recipe), Ok(()));
    recipe.ready.devices = ex();
    recipe.cold.devices = vec![claim(Sharing::Shared)];
    assert_eq!(
        validate_device_coverage(&recipe),
        Err(ResourceError::Invalid)
    );
}

#[test]
fn parked_and_timestamp_limits_are_enforced() {
    let state = LedgerSnapshot {
        epoch: 1,
        owners: Default::default(),
    };
    let next = PhaseFootprint {
        phase: ResourcePhase::Parked,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 10,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let mut obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 128,
        sampled_at_ms: 100,
    }];
    let mut limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 12,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: Some(9),
    }];
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        Err(ResourceError::CategoryLimit)
    );
    limits[0].parked_bytes = Some(10);
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 0)
        ),
        Err(ResourceError::CategoryLimit)
    );
    obs[0].sampled_at_ms = 102;
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        Err(ResourceError::StaleObservation)
    );
}

#[test]
fn spare_system_memory_cannot_cover_a_full_discrete_gpu() {
    let state = LedgerSnapshot {
        epoch: 0,
        owners: Default::default(),
    };
    let next = PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![
            Allocation {
                domain: "system".into(),
                bytes: 5,
                host_kv_bytes: 0,
            },
            Allocation {
                domain: "gpu-memory:0".into(),
                bytes: 50,
                host_kv_bytes: 0,
            },
        ],
        devices: vec![],
    };
    let obs = [
        MemoryObservation {
            outside_processes: None,
            domain: "system".into(),
            capacity_bytes: 128,
            available_bytes: 128,
            sampled_at_ms: 100,
        },
        MemoryObservation {
            outside_processes: None,
            domain: "gpu-memory:0".into(),
            capacity_bytes: 48,
            available_bytes: 48,
            sampled_at_ms: 100,
        },
    ];
    let limits = [
        MemoryLimit {
            domain: "system".into(),
            managed_bytes: 96,
            free_reserve_bytes: 12,
            reserve_absorbs_unmanaged: false,
            host_kv_bytes: None,
            parked_bytes: None,
        },
        MemoryLimit {
            domain: "gpu-memory:0".into(),
            managed_bytes: 40,
            free_reserve_bytes: 4,
            reserve_absorbs_unmanaged: false,
            host_kv_bytes: None,
            parked_bytes: None,
        },
    ];
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        Err(ResourceError::Insufficient)
    );
}

// T23 T26 (#456, #457, SPEC §7.2, §14; found live on a 16 GiB card with
// 64 GiB of RAM): a park the parked limit refuses names the domain, the need,
// the limit and the setting with the value that holds it, as capacity_blocked
// does; an enrolled host's ledger key is shown as its local domain, a card's
// derived limit names no setting, and the host-KV limit reads the same way.
#[test]
fn a_category_refusal_names_the_limit_and_its_setting() {
    const GIB: i64 = 1 << 30;
    let parked = |domain: &str, bytes, kv| PhaseFootprint {
        phase: ResourcePhase::Parked,
        allocations: vec![Allocation {
            domain: domain.into(),
            bytes,
            host_kv_bytes: kv,
        }],
        devices: vec![],
    };
    let limit = |domain: &str, parked: Option<i64>, host_kv: Option<i64>| MemoryLimit {
        domain: domain.into(),
        managed_bytes: 41 * GIB,
        free_reserve_bytes: 8 * GIB,
        reserve_absorbs_unmanaged: domain.ends_with("gpu0"),
        host_kv_bytes: host_kv,
        parked_bytes: parked,
    };
    let empty = LedgerSnapshot {
        epoch: 1,
        owners: Default::default(),
    };
    let obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 64 * GIB,
        available_bytes: 60 * GIB,
        sampled_at_ms: 100,
    }];
    let limits = [limit("system", Some(16_438_000_000), None)];
    let next = parked("system", 26_296_000_000, 0);
    assert_eq!(
        admit_phase(
            &empty,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        Err(ResourceError::CategoryLimit)
    );
    assert_eq!(
        category_shortfall(&empty, "a", &next, &limits)
            .unwrap()
            .to_string(),
        "needs 24.5 GiB of system memory parked, above its whole 15.3 GiB parked limit \
         (raise host.resource_policy.memory.system.parked_limit to at least 25078MiB)"
    );

    let scoped = "host/26:lab/domain/system";
    let other = LedgerSnapshot {
        epoch: 1,
        owners: [("b".into(), parked(scoped, 2 * GIB, 0))].into(),
    };
    assert_eq!(
        category_shortfall(
            &other,
            "a",
            &parked(scoped, 7 * GIB, 0),
            &[limit(scoped, Some(8 * GIB), None)]
        )
        .unwrap()
        .to_string(),
        "needs 7.0 GiB of system memory parked, 6.0 GiB free of its 8.0 GiB parked limit \
         (raise the host's resource_policy.domains.system.parked_limit to at least 9216MiB)"
    );

    assert_eq!(
        category_shortfall(
            &empty,
            "a",
            &parked("gpu0", 3 * GIB, 0),
            &[limit("gpu0", Some(2 * GIB), None)]
        )
        .unwrap()
        .to_string(),
        "needs 3.0 GiB of gpu0 memory parked, above its whole 2.0 GiB parked limit \
         (a card's parked limit is derived from the card and is not settable)"
    );

    let mut ready = parked("system", 10 * GIB, 5 * GIB);
    ready.phase = ResourcePhase::Ready;
    assert_eq!(
        category_shortfall(
            &empty,
            "a",
            &ready,
            &[limit("system", Some(GIB), Some(4 * GIB))]
        )
        .unwrap()
        .to_string(),
        "needs 5.0 GiB of system memory as host KV, above its whole 4.0 GiB host-KV limit \
         (raise host.resource_policy.memory.system.host_kv_limit to at least 5120MiB)"
    );
    // The parked count limit is no byte limit.
    assert_eq!(
        category_shortfall(&empty, "a", &next, &[limit("system", None, None)]),
        None
    );
}
