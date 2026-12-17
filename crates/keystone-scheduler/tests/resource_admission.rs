use keystone_domain::resources::{
    Allocation, AvailableShortfall, DeviceClaim, LedgerSnapshot, MemoryLimit, MemoryObservation,
    PhaseFootprint, ResidentFloor, ResourcePhase, Sharing,
};
use keystone_scheduler::residency::*;

/// SPEC §7.2: the free-memory refusal on `domain` with its figures:
/// available, the candidate's charge, other starts not yet resident, the free
/// reserve to keep and the shortfall.
fn short(
    domain: &str,
    device: bool,
    [available, charge, pending, reserve, short]: [i64; 5],
) -> Result<(), ResourceError> {
    Err(ResourceError::InsufficientAvailable(Box::new(
        AvailableShortfall {
            outside_processes: None,
            domain: domain.into(),
            device,
            available_bytes: available,
            charge_bytes: charge,
            pending_bytes: pending,
            free_reserve_bytes: reserve,
            short_bytes: short,
        },
    )))
}

#[test]
fn shared_claims_can_overlap() {
    let shared = DeviceClaim {
        device: "gpu:0".into(),
        sharing: Sharing::Shared,
    };
    let exclusive = DeviceClaim {
        device: "gpu:0".into(),
        sharing: Sharing::Exclusive,
    };
    assert!(!claims_conflict(
        std::slice::from_ref(&shared),
        std::slice::from_ref(&shared)
    ));
    assert!(claims_conflict(
        std::slice::from_ref(&shared),
        std::slice::from_ref(&exclusive)
    ));
    assert!(claims_conflict(&[exclusive], &[shared]));
}

#[test]
fn admission_enforces_device_claim_conflicts() {
    let footprint = |owner_sharing| PhaseFootprint {
        phase: ResourcePhase::Ready,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 10,
            host_kv_bytes: 0,
        }],
        devices: vec![DeviceClaim {
            device: "gpu:0".into(),
            sharing: owner_sharing,
        }],
    };
    let observations = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 100,
        available_bytes: 90,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 100,
        free_reserve_bytes: 0,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let context = || AdmissionContext::new(&observations, &limits, 101, 60, 4);

    let exclusive_snapshot = LedgerSnapshot {
        epoch: 0,
        owners: [("existing".into(), footprint(Sharing::Exclusive))].into(),
    };
    for candidate_sharing in [Sharing::Shared, Sharing::Exclusive] {
        assert_eq!(
            admit_phase(
                &exclusive_snapshot,
                "candidate",
                &footprint(candidate_sharing),
                context(),
            ),
            Err(ResourceError::DeviceConflict)
        );
    }

    let shared_snapshot = LedgerSnapshot {
        epoch: 0,
        owners: [("existing".into(), footprint(Sharing::Shared))].into(),
    };
    assert_eq!(
        admit_phase(
            &shared_snapshot,
            "candidate",
            &footprint(Sharing::Shared),
            context(),
        ),
        Ok(())
    );
}

#[test]
fn aggregate_resident_floors_cannot_exceed_observed_usage() {
    let footprint = |bytes| PhaseFootprint {
        phase: ResourcePhase::Ready,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let snapshot = LedgerSnapshot {
        epoch: 0,
        owners: [("a".into(), footprint(40)), ("b".into(), footprint(40))].into(),
    };
    let observations = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 100,
        available_bytes: 30,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 100,
        free_reserve_bytes: 0,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let floors = |a, b| {
        [("a", a), ("b", b)].map(|(owner, bytes)| ResidentFloor {
            owner: owner.into(),
            domain: "system".into(),
            bytes,
            sampled_at_ms: 100,
        })
    };
    let candidate = footprint(0);

    let boundary = floors(35, 35);
    assert_eq!(
        admit_phase(
            &snapshot,
            "candidate",
            &candidate,
            AdmissionContext::new(&observations, &limits, 101, 60, 4)
                .with_resident_floors(&boundary),
        ),
        Ok(())
    );

    let inconsistent = floors(36, 35);
    assert_eq!(
        admit_phase(
            &snapshot,
            "candidate",
            &candidate,
            AdmissionContext::new(&observations, &limits, 101, 60, 4)
                .with_resident_floors(&inconsistent),
        ),
        Err(ResourceError::Invalid)
    );
}

#[test]
fn invalid_and_duplicate_allocations_are_rejected() {
    let a = Allocation {
        domain: "system".into(),
        bytes: 10,
        host_kv_bytes: 11,
    };
    let mut f = PhaseFootprint {
        phase: ResourcePhase::Ready,
        allocations: vec![a],
        devices: vec![],
    };
    assert_eq!(validate_footprint(&f), Err(ResourceError::Invalid));
    f.allocations[0].host_kv_bytes = 0;
    f.allocations.push(f.allocations[0].clone());
    assert_eq!(validate_footprint(&f), Err(ResourceError::Invalid));
    f.allocations.pop();
    f.allocations[0].bytes = -1;
    assert_eq!(validate_footprint(&f), Err(ResourceError::Invalid));
}

#[test]
fn wake_replaces_parked_residue() {
    let footprint = |phase, bytes| PhaseFootprint {
        phase,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let snapshot = LedgerSnapshot {
        epoch: 7,
        owners: [
            ("a".into(), footprint(ResourcePhase::Ready, 50)),
            ("b".into(), footprint(ResourcePhase::Parked, 10)),
        ]
        .into(),
    };
    let observations = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 60,
        sampled_at_ms: 1_000,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 12,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let floors = [("a", 50), ("b", 10)].map(|(owner, bytes)| ResidentFloor {
        owner: owner.into(),
        domain: "system".into(),
        bytes,
        sampled_at_ms: 1_000,
    });
    assert_eq!(
        admit_phase(
            &snapshot,
            "b",
            &footprint(ResourcePhase::Wake, 46),
            AdmissionContext::new(&observations, &limits, 1_001, 2_000, 4)
                .with_resident_floors(&floors)
        ),
        Ok(())
    );
    assert_eq!(
        admit_phase(
            &snapshot,
            "b",
            &footprint(ResourcePhase::Wake, 47),
            AdmissionContext::new(&observations, &limits, 1_001, 2_000, 4)
                .with_resident_floors(&floors)
        ),
        Err(ResourceError::Insufficient)
    );
}

#[test]
fn reservation_slack_is_not_physical_credit() {
    let f = |phase, bytes| PhaseFootprint {
        phase,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let state = LedgerSnapshot {
        epoch: 1,
        owners: [("a".into(), f(ResourcePhase::Parked, 48))].into(),
    };
    let obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 32,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 16,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let floors = [ResidentFloor {
        owner: "a".into(),
        domain: "system".into(),
        bytes: 8,
        sampled_at_ms: 100,
    }];
    // T29: 32 available; the candidate's own charge (48, or 40 beyond the
    // 8-byte floor) leaves less than the 16 reserve; another's charge not yet
    // resident counts against it too.
    for (context, own, pending) in [
        (AdmissionContext::new(&obs, &limits, 101, 60, 4), 48, 48),
        (
            AdmissionContext::new(&obs, &limits, 101, 60, 4).with_resident_floors(&floors),
            40,
            40,
        ),
    ] {
        assert_eq!(
            admit_phase(&state, "a", &f(ResourcePhase::Wake, 48), context),
            short("system", false, [32, own, 0, 16, own - 16])
        );
        assert_eq!(
            admit_phase(&state, "b", &f(ResourcePhase::Cold, 1), context),
            short("system", false, [32, 1, pending, 16, pending - 15])
        );
    }
    for bad in [
        ResidentFloor {
            sampled_at_ms: 99,
            ..floors[0].clone()
        },
        ResidentFloor {
            bytes: 49,
            ..floors[0].clone()
        },
        ResidentFloor {
            bytes: -1,
            ..floors[0].clone()
        },
    ] {
        assert_eq!(
            admit_phase(
                &state,
                "a",
                &f(ResourcePhase::Wake, 48),
                AdmissionContext::new(&obs, &limits, 101, 60, 4).with_resident_floors(&[bad])
            ),
            Err(ResourceError::Invalid)
        );
    }
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &f(ResourcePhase::Wake, 48),
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
                .with_resident_floors(&[floors[0].clone(), floors[0].clone()])
        ),
        Err(ResourceError::Invalid)
    );
}

#[test]
fn installed_capacity_is_not_available_memory() {
    let next = PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 30,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let snapshot = LedgerSnapshot {
        epoch: 0,
        owners: Default::default(),
    };
    let mut obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 20,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 12,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    // T29 (found live 2026-10-09): within the managed limit, refused on the
    // memory available now, with the figures: 20 available, 30 needed, 12
    // reserve to keep, 22 short.
    assert_eq!(
        admit_phase(
            &snapshot,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        short("system", false, [20, 30, 0, 12, 22])
    );
    obs[0].sampled_at_ms = 0;
    assert_eq!(
        admit_phase(
            &snapshot,
            "a",
            &next,
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        Err(ResourceError::StaleObservation)
    );
}

#[test]
fn two_proposals_cannot_spend_one_epoch() {
    let snapshot = LedgerSnapshot {
        epoch: 4,
        owners: Default::default(),
    };
    let next = PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 60,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 128,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 12,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let a = propose_phase(
        &snapshot,
        "a",
        &next,
        AdmissionContext::new(&obs, &limits, 101, 60, 4),
    )
    .unwrap();
    let b = propose_phase(
        &snapshot,
        "b",
        &next,
        AdmissionContext::new(&obs, &limits, 101, 60, 4),
    )
    .unwrap();
    let updated = apply_proposal_to_snapshot(&snapshot, &a, 102).unwrap();
    assert_eq!(
        apply_proposal_to_snapshot(&updated, &b, 102),
        Err(ResourceError::StaleEpoch)
    );
    assert_eq!(
        apply_proposal_to_snapshot(&snapshot, &a, 161),
        Err(ResourceError::StaleObservation)
    );
}

// T16 T26: found live on the 16 GB discrete-GPU laptop host. After a
// host_backed park, host RAM sat below the system domain's free reserve, and
// a wake of another model (which releases its own host copy there) was held
// until its deadline. A domain on which the candidate adds nothing beyond
// what its own processes hold is not judged on free memory: refusing it
// cannot restore the reserve. The managed limit still applies.
#[test]
fn a_domain_the_candidate_adds_nothing_to_is_not_judged_on_free_memory() {
    let f = |phase, bytes| PhaseFootprint {
        phase,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let state = LedgerSnapshot {
        epoch: 1,
        owners: [
            ("a".into(), f(ResourcePhase::Parked, 20)),
            ("b".into(), f(ResourcePhase::Parked, 30)),
        ]
        .into(),
    };
    // 10 free, below the 16 reserve.
    let obs = [MemoryObservation {
        outside_processes: None,
        domain: "system".into(),
        capacity_bytes: 128,
        available_bytes: 10,
        sampled_at_ms: 100,
    }];
    let limits = [MemoryLimit {
        domain: "system".into(),
        managed_bytes: 96,
        free_reserve_bytes: 16,
        reserve_absorbs_unmanaged: false,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let floors = [ResidentFloor {
        owner: "a".into(),
        domain: "system".into(),
        bytes: 20,
        sampled_at_ms: 100,
    }];
    let context = AdmissionContext::new(&obs, &limits, 101, 60, 4).with_resident_floors(&floors);
    assert_eq!(
        admit_phase(&state, "a", &f(ResourcePhase::Wake, 12), context),
        Ok(())
    );
    // One byte beyond its own floor is judged as before: 10 available, 1
    // more for it and b's 30 not yet resident, 16 to keep.
    assert_eq!(
        admit_phase(&state, "a", &f(ResourcePhase::Wake, 21), context),
        short("system", false, [10, 1, 30, 16, 37])
    );
    // Without the floor it is judged as before.
    assert_eq!(
        admit_phase(
            &state,
            "a",
            &f(ResourcePhase::Wake, 12),
            AdmissionContext::new(&obs, &limits, 101, 60, 4)
        ),
        short("system", false, [10, 12, 30, 16, 48])
    );
    // The managed limit still applies: 30 + 67 > 96.
    assert_eq!(
        admit_phase(&state, "a", &f(ResourcePhase::Wake, 67), context),
        Err(ResourceError::Insufficient)
    );
}

// T26 (ADR 0019 §2, found live on a 16 GB laptop GPU, 2026-10-03): on a device
// domain the free reserve absorbs memory nothing accounts for (the driver's own
// reservation, a display server). A deployment charged up to the managed limit
// starts on an idle card; memory beyond the reserve still refuses it.
#[test]
fn a_device_reserve_absorbs_unaccounted_memory() {
    const MIB: i64 = 1 << 20;
    let cold = |bytes| PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "gpu0".into(),
            bytes,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let limit = |absorbs| MemoryLimit {
        domain: "gpu0".into(),
        managed_bytes: 15066 * MIB,
        free_reserve_bytes: 1310 * MIB,
        reserve_absorbs_unmanaged: absorbs,
        host_kv_bytes: None,
        parked_bytes: None,
    };
    let observed = |available| {
        [MemoryObservation {
            outside_processes: None,
            domain: "gpu0".into(),
            capacity_bytes: 16376 * MIB,
            available_bytes: available,
            sampled_at_ms: 100,
        }]
    };
    let empty = LedgerSnapshot {
        epoch: 0,
        owners: Default::default(),
    };
    let admit = |absorbs, available, bytes| {
        let limits = [limit(absorbs)];
        let observations = observed(available);
        admit_phase(
            &empty,
            "candidate",
            &cold(bytes),
            AdmissionContext::new(&observations, &limits, 101, 60, 4),
        )
    };
    // The idle card: 460 MiB held by the driver and a display server.
    let idle = 15916 * MIB;
    // 14.48 GiB: FrogNano-4B's derived request plus the CUDA context charge.
    let charged = 14828 * MIB;
    assert_eq!(
        admit(false, idle, charged),
        short("gpu0", false, [idle, charged, 0, 1310 * MIB, 222 * MIB])
    );
    assert_eq!(admit(true, idle, charged), Ok(()));
    // Exactly the managed limit fits; beyond it the ledger refuses.
    assert_eq!(admit(true, idle, 15066 * MIB), Ok(()));
    assert_eq!(
        admit(true, idle, 15067 * MIB),
        Err(ResourceError::Insufficient)
    );
    // Another program holding 2 GiB more than the reserve absorbs: the card
    // must still physically hold the charge.
    let busy = idle - 2048 * MIB;
    assert_eq!(
        admit(true, busy, charged),
        short("gpu0", true, [busy, charged, 0, 0, charged - busy])
    );
    assert_eq!(admit(true, busy, busy), Ok(()));
    assert_eq!(
        admit(true, busy, busy + 1),
        short("gpu0", true, [busy, busy + 1, 0, 0, 1])
    );
}

// T26: memory Keystone's own engines are sampled holding is not absorbed; the
// reserve stays free beside them.
#[test]
fn a_device_reserve_does_not_absorb_attributed_engine_memory() {
    const MIB: i64 = 1 << 20;
    let limit = MemoryLimit {
        domain: "gpu0".into(),
        managed_bytes: 15066 * MIB,
        free_reserve_bytes: 1310 * MIB,
        reserve_absorbs_unmanaged: true,
        host_kv_bytes: None,
        parked_bytes: None,
    };
    // 460 MiB unaccounted plus 6 GiB an engine holds.
    let capacity = 16376 * MIB;
    let available = capacity - 460 * MIB - 6144 * MIB;
    assert_eq!(
        limit.required_free(capacity, available, 6144 * MIB),
        850 * MIB
    );
    // Unattributed, the engine's memory lowers the requirement to the physical fit.
    assert_eq!(limit.required_free(capacity, available, 0), 0);
    // Host memory keeps its whole reserve.
    let host = MemoryLimit {
        reserve_absorbs_unmanaged: false,
        ..limit
    };
    assert_eq!(host.required_free(capacity, available, 0), 1310 * MIB);
}

// T26, T29: ADR 0035 §8 / SPEC §7.2: outside GPU holders are explanation,
// never resident credit, and only an observed-free refusal names them.
#[test]
fn outside_holders_enrich_only_observed_free_refusals() {
    use keystone_domain::resources::{OutsideProcess, OutsideProcesses};

    let snapshot = LedgerSnapshot {
        epoch: 0,
        owners: Default::default(),
    };
    let mut observations = [MemoryObservation {
        domain: "gpu0".into(),
        capacity_bytes: 16 << 30,
        available_bytes: 8 << 30,
        sampled_at_ms: 100,
        outside_processes: Some(OutsideProcesses {
            complete: false,
            processes: vec![OutsideProcess {
                pid: 42,
                name: Some("python".into()),
                bytes: 8 << 30,
                keystone_state_dir: Some("/srv/other".into()),
                other_keystone: true,
            }],
            remainder: None,
        }),
    }];
    let mut limits = [MemoryLimit {
        domain: "gpu0".into(),
        managed_bytes: 14 << 30,
        free_reserve_bytes: 2 << 30,
        reserve_absorbs_unmanaged: true,
        host_kv_bytes: None,
        parked_bytes: None,
    }];
    let next = PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "gpu0".into(),
            bytes: 10 << 30,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    let error = admit_phase(
        &snapshot,
        "candidate",
        &next,
        AdmissionContext::new(&observations, &limits, 101, 60, 4),
    )
    .unwrap_err();
    let ResourceError::InsufficientAvailable(shortfall) = &error else {
        panic!("expected observed-free refusal: {error:?}");
    };
    assert_eq!(
        shortfall.outside_processes,
        observations[0].outside_processes
    );
    let reason = error.to_string();
    assert!(
        reason.starts_with("insufficient_device_memory:"),
        "{reason}"
    );
    assert!(
        reason.contains("PID 42 python (8.0 GiB; another Keystone, state dir /srv/other)"),
        "{reason}"
    );
    // The same holder does not explain a managed-policy limit.
    limits[0].managed_bytes = 9 << 30;
    assert_eq!(
        admit_phase(
            &snapshot,
            "candidate",
            &next,
            AdmissionContext::new(&observations, &limits, 101, 60, 4)
        ),
        Err(ResourceError::Insufficient)
    );
    limits[0].managed_bytes = 14 << 30;
    observations[0].outside_processes = None;
    let without_holders = admit_phase(
        &snapshot,
        "candidate",
        &next,
        AdmissionContext::new(&observations, &limits, 101, 60, 4),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        reason.split_once("; outside GPU processes:").unwrap().0,
        without_holders
    );
    // Diagnostic holder bytes cannot prevent a charge that physically fits.
    observations[0].outside_processes = shortfall.outside_processes.clone();
    observations[0].available_bytes = 16 << 30;
    assert_eq!(
        admit_phase(
            &snapshot,
            "candidate",
            &next,
            AdmissionContext::new(&observations, &limits, 101, 60, 4)
        ),
        Ok(())
    );
}
