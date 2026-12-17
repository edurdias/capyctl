use super::*;
use keystone_config::effective::{
    DevicePolicy, DomainPolicy, HostPolicy, PortRange, QueuePolicy, Sharing,
};
use std::collections::BTreeMap;

fn setup() -> crate::Store {
    let store = crate::Store::open_in_memory().unwrap();
    let host = HostPolicy {
        name: "host-a".into(),
        hardware_fingerprint: "hw".into(),
        environment_fingerprint: "env".into(),
        device_inventory_digest: None,
        model_store: "/models".into(),
        domains: BTreeMap::from([(
            "system".into(),
            DomainPolicy {
                managed_limit: 800,
                free_reserve: 200,
                host_kv_limit: None,
                parked_limit: None,
                memory: DomainMemory::Distinct,
                device: None,
            },
        )]),
        devices: BTreeMap::from([(
            "gpu0".into(),
            DevicePolicy {
                domain: "system".into(),
                sharing: Sharing::Shared,
                physical_gpu_uuid: None,
                product_name: None,
            },
        )]),
        max_parked: 2,
        observation_ttl_ms: 10_000,
        device_sharing: Sharing::Shared,
        endpoint_port_range: PortRange {
            start: 20_000,
            end: 20_100,
        },
        planner_max_states: 4096,
        queue: QueuePolicy {
            max_pending_per_deployment: 64,
            max_pending_total: 256,
            max_buffered_bytes_total: 64 << 20,
            request_deadline_ms: 600_000,
            admission_window_ms: 2000,
            stream_idle_ms: keystone_config::effective::DEFAULT_STREAM_IDLE_MS,
        },
        model_sources: Default::default(),
        parked_growth_limit: Default::default(),
        lmcache: Default::default(),
        retention: Default::default(),
    };
    let now = now_ms().unwrap();
    let observations = [MemoryObservation {
        domain: "system".into(),
        capacity_bytes: 1000,
        available_bytes: 1000,
        sampled_at_ms: now,
        outside_processes: None,
    }];
    let session = store.begin_coordinator_session().unwrap();
    store
        .import_resource_policy(&session, &host, &observations, now)
        .unwrap();
    store
        .record_engine_install_observations("host-a", &observations, 10_000, now)
        .unwrap();
    store
}

// T58: a real resource owner is visible to deployment admission, not a side ledger.
#[test]
fn t58_real_ledger_keeps_uncertain_builds_and_persistent_disk() {
    let store = setup();
    let before = store.resource_snapshot().unwrap().epoch;
    store
        .reserve_engine_install("host-a", "build-a", 300, 1000)
        .unwrap();
    let held = store.resource_snapshot().unwrap();
    assert_eq!(held.epoch, before + 1);
    assert_eq!(
        held.owners["engine-install:host-a:build-a"].allocations[0].bytes,
        300
    );
    store
        .reserve_engine_install("host-a", "build-a", 300, 1000)
        .unwrap();
    assert_eq!(store.resource_snapshot().unwrap().epoch, held.epoch);
    store
        .settle_engine_install("host-a", "build-a", false, 0)
        .unwrap();
    assert_eq!(store.resource_snapshot().unwrap(), held);
    assert_eq!(
        store.engine_install_charges("host-a").unwrap()[0].disk,
        1000
    );
    store
        .settle_engine_install("host-a", "build-a", true, 250)
        .unwrap();
    assert!(!store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key("engine-install:host-a:build-a"));
    assert_eq!(
        store.engine_install_charges("host-a").unwrap(),
        vec![EngineInstallCharge {
            operation_id: "build-a".into(),
            memory: 0,
            disk: 250,
        }]
    );
    store
        .settle_engine_install("host-a", "build-a", false, 0)
        .unwrap();
    assert_eq!(store.engine_install_charges("host-a").unwrap()[0].disk, 250);
    assert!(store
        .reserve_engine_install("host-a", "build-a", 300, 1000)
        .is_err());
    store
        .settle_engine_install("host-a", "build-a", true, 0)
        .unwrap();
    assert!(store.engine_install_charges("host-a").unwrap().is_empty());
}

// T58: deployment and build commitments compete atomically; no eviction.
#[test]
fn t58_build_admission_counts_existing_deployment_and_install_owners() {
    let store = setup();
    store.conn.execute("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('deployment','deployment','model','stopped',0,0,1,1)", []).unwrap();
    let footprint = PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 600,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    };
    store.conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id) VALUES('deployment',?1,'deployment')", [encode(&footprint).unwrap()]).unwrap();
    assert!(matches!(
        store.reserve_engine_install("host-a", "too-big", 201, 100),
        Err(EngineInstallStoreError::InsufficientMemory {
            requested: 201,
            available: 200
        })
    ));
    store
        .reserve_engine_install("host-a", "fits", 200, 100)
        .unwrap();
    assert!(matches!(
        store.reserve_engine_install("host-a", "extra", 1, 100),
        Err(EngineInstallStoreError::Busy)
    ));
    assert!(store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key("deployment"));
}

// T58: no stale observation fallback and no disk release on worker uncertainty.
#[test]
fn t58_fresh_observations_and_disk_commitments_are_required() {
    let store = setup();
    store
        .conn
        .execute("UPDATE engine_install_observations SET sampled_at_ms=0", [])
        .unwrap();
    assert!(matches!(
        store.reserve_engine_install("host-a", "stale", 1, 1),
        Err(EngineInstallStoreError::ObservationUnavailable)
    ));
    let now = now_ms().unwrap();
    store
        .record_engine_install_observations(
            "host-a",
            &[MemoryObservation {
                domain: "system".into(),
                capacity_bytes: 1000,
                available_bytes: 1000,
                sampled_at_ms: now,
                outside_processes: None,
            }],
            1000,
            now,
        )
        .unwrap();
    store
        .reserve_engine_install("host-a", "disk", 1, 900)
        .unwrap();
    store
        .settle_engine_install("host-a", "disk", false, 0)
        .unwrap();
    assert!(matches!(
        store.reserve_engine_install("host-a", "disk-full", 1, 101),
        Err(EngineInstallStoreError::Busy)
    ));
    store
        .settle_engine_install("host-a", "disk", true, 900)
        .unwrap();
    assert!(matches!(
        store.reserve_engine_install("host-a", "disk-full", 1, 101),
        Err(EngineInstallStoreError::InsufficientDisk {
            requested: 101,
            available: 100
        })
    ));
}

// T58: real stored publication + frozen binding ownership survive profile removal.
#[test]
fn t58_usage_reads_registered_profiles_and_retained_uncertain_bindings() {
    let store = setup();
    let directory = Path::new("/home/me/installs/build-a");
    let profile = serde_json::json!({"executable":"/home/me/installs/build-a/venv/bin/python3",
        "install_receipt":{"operation_id":"build-a","directory":directory}});
    store
        .record_engine_install_profiles(
            "host-a",
            &serde_json::json!({"runtime_profiles":{"registered":profile}}),
        )
        .unwrap();
    let usage = store
        .engine_install_usage("host-a", "build-a", directory)
        .unwrap();
    assert_eq!(usage.registered_profiles, ["registered"]);
    assert!(usage.running_processes.is_empty());
    store.conn.execute("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('deployment','deployment','model','stopped',0,0,1,1)", []).unwrap();
    let effective = serde_json::json!({"host":{"name":"host-a"},"profile":profile});
    store
        .conn
        .execute(
            "INSERT INTO effective_revisions VALUES('deployment',1,?1,'fingerprint')",
            [effective.to_string()],
        )
        .unwrap();
    store.conn.execute("INSERT INTO runtime_bindings(id,deployment_id,revision,incarnation,ownership,binding_json,identities_json,state) VALUES('binding','deployment',1,'incarnation','managed','{}','[{\"pid\":123}]','uncertain')", []).unwrap();
    store
        .record_engine_install_profiles("host-a", &serde_json::json!({"runtime_profiles":{}}))
        .unwrap();
    let usage = store
        .engine_install_usage("host-a", "build-a", directory)
        .unwrap();
    assert!(usage.registered_profiles.is_empty());
    assert_eq!(usage.retained_bindings, ["binding"]);
    assert_eq!(usage.running_processes, ["binding:binding:uncertain"]);
    assert_eq!(
        store
            .engine_install_usage("other-host", "build-a", directory)
            .unwrap(),
        EngineInstallUsage::default()
    );
    store
        .conn
        .execute(
            "UPDATE runtime_bindings SET state='released' WHERE id='binding'",
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .engine_install_usage("host-a", "build-a", directory)
            .unwrap(),
        EngineInstallUsage::default()
    );
}

// T58: path-boundary matching catches manual adds without attaching provenance.
#[test]
fn t58_usage_matches_manual_paths_not_similar_prefixes() {
    let store = setup();
    store
        .record_engine_install_profiles(
            "host-a",
            &serde_json::json!({"runtime_profiles":{
                "manual":{"executable":"/installs/a/venv/bin/vllm"},
                "other":{"executable":"/installs/ab/venv/bin/vllm"}
            }}),
        )
        .unwrap();
    assert_eq!(
        store
            .engine_install_usage("host-a", "a", Path::new("/installs/a"))
            .unwrap()
            .registered_profiles,
        ["manual"]
    );
}

// T58: the uninstall claim closes the usage-check/new-registration race durably.
#[test]
fn t58_uninstall_claim_fences_publication_and_frozen_revisions() {
    let store = setup();
    let directory = Path::new("/home/me/installs/build-a");
    let document = serde_json::json!({"runtime_profiles":{"installed":{
        "executable":"/home/me/installs/build-a/prefix/bin/llama-server"
    }}});
    store
        .record_engine_install_profiles("host-a", &document)
        .unwrap();
    let blocked = store
        .claim_engine_uninstall("host-a", "build-a", directory, "remove-digest")
        .unwrap();
    assert_eq!(blocked.registered_profiles, ["installed"]);
    let count: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM engine_install_uninstall_claims",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    store
        .record_engine_install_profiles("host-a", &serde_json::json!({}))
        .unwrap();
    assert_eq!(
        store
            .claim_engine_uninstall("host-a", "build-a", directory, "remove-digest")
            .unwrap(),
        EngineInstallUsage::default()
    );
    assert!(store
        .record_engine_install_profiles("host-a", &document)
        .is_err());
    store
        .finish_engine_uninstall("host-a", "build-a", false)
        .unwrap();
    assert!(store
        .record_engine_install_profiles("host-a", &document)
        .is_err());
    store.conn.execute("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('deployment','deployment','model','stopped',0,0,1,1)", []).unwrap();
    let effective = serde_json::json!({"host":{"name":"host-a"},"profile":document["runtime_profiles"]["installed"]});
    store
        .conn
        .execute(
            "INSERT INTO effective_revisions VALUES('deployment',1,?1,'fingerprint')",
            [effective.to_string()],
        )
        .unwrap();
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred).unwrap();
    assert!(!binding_available(&tx, "host-a", "deployment", 1).unwrap());
    assert!(binding_available(&tx, "other-host", "deployment", 1).unwrap());
    tx.commit().unwrap();
    store
        .finish_engine_uninstall("host-a", "build-a", true)
        .unwrap();
    assert!(store
        .record_engine_install_profiles("host-a", &document)
        .is_err());
}

// T58 / ADR 0044 §5: verified refusal restores publication and binding admission,
// whereas confirmed removal cannot be reopened by a delayed refusal.
#[test]
fn t58_refused_uninstall_releases_only_pending_fences() {
    let store = setup();
    let directory = Path::new("/home/me/installs/build-a");
    let document = serde_json::json!({
        "runtime_profiles":{"installed":{"executable":"/home/me/installs/build-a/venv/bin/python3"}}
    });
    store
        .claim_engine_uninstall("host-a", "build-a", directory, "remove-digest")
        .unwrap();
    assert!(store
        .record_engine_install_profiles("host-a", &document)
        .is_err());
    store
        .release_engine_uninstall("host-a", "build-a", "remove-digest")
        .unwrap();
    store
        .claim_engine_uninstall("host-a", "build-a", directory, "fresh-digest")
        .unwrap();
    store
        .release_engine_uninstall("host-a", "build-a", "remove-digest")
        .unwrap();
    assert_eq!(
        store
            .pending_engine_uninstall_digest("host-a", "build-a")
            .unwrap()
            .as_deref(),
        Some("fresh-digest")
    );
    store
        .release_engine_uninstall("host-a", "build-a", "fresh-digest")
        .unwrap();
    assert!(store
        .pending_engine_uninstalls("host-a")
        .unwrap()
        .is_empty());
    store
        .record_engine_install_profiles("host-a", &document)
        .unwrap();
    store
        .record_engine_install_profiles("host-a", &serde_json::json!({}))
        .unwrap();
    store
        .claim_engine_uninstall("host-a", "build-a", directory, "remove-digest")
        .unwrap();
    store
        .finish_engine_uninstall("host-a", "build-a", true)
        .unwrap();
    store
        .release_engine_uninstall("host-a", "build-a", "remove-digest")
        .unwrap();
    assert!(store
        .record_engine_install_profiles("host-a", &document)
        .is_err());
}

// T58: pre-S4 completed jobs do not invent a reservation or release other owners.
#[test]
fn t58_settling_unreserved_legacy_job_is_neutral() {
    let store = setup();
    let before = store.resource_snapshot().unwrap();
    store
        .settle_engine_install("host-a", "legacy", false, 100)
        .unwrap();
    store
        .settle_engine_install("host-a", "legacy", true, 0)
        .unwrap();
    assert_eq!(store.resource_snapshot().unwrap(), before);
    assert!(store.engine_install_charges("host-a").unwrap().is_empty());
}

// T58: v67 preserves ordinary/member owners while introducing installer identity.
#[test]
fn t58_migration_preserves_existing_ledger_owners() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    crate::migrations::apply_through(&conn, 64).unwrap();
    conn.execute("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('deployment','deployment','model','stopped',0,0,1,1)",[]).unwrap();
    let footprint = encode(&PhaseFootprint {
        phase: ResourcePhase::Cold,
        allocations: vec![Allocation {
            domain: "system".into(),
            bytes: 10,
            host_kv_bytes: 0,
        }],
        devices: vec![],
    })
    .unwrap();
    conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index,member_rank) VALUES('deployment',?1,'deployment',0,NULL),('deployment:deployment/instance:1/member:0',?1,'deployment',1,0)",[&footprint]).unwrap();
    crate::migrations::apply(&conn).unwrap();
    let snapshot = read_snapshot(&conn).unwrap();
    assert_eq!(snapshot.owners.len(), 2);
    assert_eq!(snapshot.owners["deployment"].allocations[0].bytes, 10);
    assert_eq!(
        snapshot.owners["deployment:deployment/instance:1/member:0"].allocations[0].bytes,
        10
    );
    assert!(conn.execute("INSERT INTO resource_owners(owner_id,footprint_json,deployment_id) VALUES('arbitrary',?1,'deployment')",[&footprint]).is_err());
}

// T58: a lost uninstall acknowledgement remains fenced across store restart.
#[test]
fn t58_pending_uninstall_survives_restart_and_keeps_removed_path_fenced() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.db");
    let store = crate::Store::open(&path).unwrap();
    let digest = "a".repeat(64);
    store
        .claim_engine_uninstall("host-a", "build-a", Path::new("/installs/build-a"), &digest)
        .unwrap();
    drop(store);
    let store = crate::Store::open(&path).unwrap();
    // A retry through the canonical public form is the same consent. Do not
    // replace its retained spelling: conditional release uses that exact value.
    store
        .claim_engine_uninstall(
            "host-a",
            "build-a",
            Path::new("/installs/build-a"),
            &format!("sha256:{digest}"),
        )
        .unwrap();
    assert_eq!(
        store
            .pending_engine_uninstall_digest("host-a", "build-a")
            .unwrap()
            .as_deref(),
        Some(digest.as_str())
    );
    assert_eq!(
        store.pending_engine_uninstalls("host-a").unwrap(),
        ["build-a"]
    );
    store
        .finish_engine_uninstall("host-a", "build-a", false)
        .unwrap();
    assert_eq!(
        store.pending_engine_uninstalls("host-a").unwrap(),
        ["build-a"]
    );
    store
        .finish_engine_uninstall("host-a", "build-a", true)
        .unwrap();
    assert!(store
        .pending_engine_uninstalls("host-a")
        .unwrap()
        .is_empty());
    assert!(store
        .record_engine_install_profiles(
            "host-a",
            &serde_json::json!({
                "runtime_profiles":{"stale":{"executable":"/installs/build-a/venv/bin/python3"}}
            })
        )
        .is_err());
}

// T58: uncertain member ownership with missing configuration cannot prove idle.
#[test]
fn t58_usage_retains_uncertain_group_members() {
    let store = setup();
    store.conn.execute("INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version) VALUES('deployment','deployment','model','stopped',0,0,1,1)", []).unwrap();
    store.conn.execute("INSERT INTO group_plans(deployment_id,instance_index,generation,plan_json,rendezvous_host,rendezvous_port,state) VALUES('deployment',0,1,'{}','host-a',20000,'active')",[]).unwrap();
    store.conn.execute("INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state,dispatched) VALUES('deployment',0,1,0,'host-a','deployment:deployment/instance:0/member:0','uncertain',1)",[]).unwrap();
    let usage = store
        .engine_install_usage("host-a", "build-a", Path::new("/installs/build-a"))
        .unwrap();
    assert_eq!(usage.retained_bindings, ["group:deployment:0:0"]);
    assert_eq!(usage.running_processes, ["group:deployment:0:0:uncertain"]);
}

// T58 / ADR 0044 §4: queued, active and unresolved Initialize all block admission.
#[test]
fn installation_waits_for_initialization_on_the_same_host_only() {
    let store = setup();
    store.conn.execute_batch(
        "INSERT INTO deployments(id,name,kind,desired_state,admission_enabled,suspended,current_generation,schema_version)
         VALUES('starting','starting','model','running',1,0,1,1);
         INSERT INTO effective_revisions VALUES('starting',1,'{\"host\":{\"name\":\"host-a\"}}','fp');
         INSERT INTO operations(id,deployment_id,kind,state) VALUES('start-op','starting','initialize','running');
         INSERT INTO lifecycle_runs(operation_id,deployment_id,revision,generation,session_id,action,state,deadline_ms,plan_json)
         VALUES('start-op','starting',1,1,'session','activate','queued',9999999999999,'{}');",
    ).unwrap();
    let before = store.resource_snapshot().unwrap();
    for state in ["queued", "running", "uncertain"] {
        store
            .conn
            .execute("UPDATE lifecycle_runs SET state=?1", [state])
            .unwrap();
        assert!(
            matches!(
                store.reserve_engine_install("host-a", "build-a", 100, 100),
                Err(EngineInstallStoreError::Initializing)
            ),
            "{state} initialization must refuse installation"
        );
        assert_eq!(store.resource_snapshot().unwrap(), before);
        assert!(store.engine_install_charges("host-a").unwrap().is_empty());
    }
    store
        .conn
        .execute(
            "UPDATE effective_revisions SET effective_json='{\"host\":{\"name\":\"other-host\"}}'",
            [],
        )
        .unwrap();
    store
        .reserve_engine_install("host-a", "build-a", 100, 100)
        .unwrap();
    store
        .settle_engine_install("host-a", "build-a", true, 0)
        .unwrap();
    store
        .conn
        .execute_batch(
            "UPDATE effective_revisions SET effective_json='{\"host\":{\"name\":\"host-a\"}}';
         UPDATE lifecycle_runs SET state='succeeded';",
        )
        .unwrap();
    store
        .reserve_engine_install("host-a", "build-b", 100, 100)
        .unwrap();
}

// T58: held-out profiles in the authenticated raw document still protect bytes.
#[test]
fn uninstall_usage_includes_release_filtered_raw_profiles() {
    let store = setup();
    store.conn.execute_batch(
        "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('host-a','host','digest',0);
         INSERT INTO raw_host_publications VALUES('host-a','{\"runtime_profiles\":{\"held\":{\"engine\":\"tensorrt-llm\",\"executable\":\"/home/me/installs/build-a/prefix/bin/engine\"}}}','fp');",
    ).unwrap();
    let usage = store
        .engine_install_usage("host-a", "build-a", Path::new("/home/me/installs/build-a"))
        .unwrap();
    assert_eq!(usage.registered_profiles, ["held"]);
}
