use super::*;
use keystone_controller::ownership::OwnedCoordinatorState;
use std::os::unix::fs::PermissionsExt;

fn owner() -> (tempfile::TempDir, SharedCoordinatorState) {
    let temp = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = OwnedCoordinatorState::open(temp.path()).unwrap();
    (temp, Arc::new(Mutex::new(owner)))
}

fn inspections() -> (InspectionTasks, InspectionSpawner) {
    let tasks = InspectionTasks::new();
    let spawner = tasks.spawner();
    (tasks, spawner)
}

fn policy(owner: &SharedCoordinatorState) {
    use keystone_config::effective::{
        DevicePolicy, DomainPolicy, HostPolicy, PortRange, QueuePolicy, Sharing,
    };
    let host = HostPolicy {
        name: "host-a".into(),
        hardware_fingerprint: "hw".into(),
        environment_fingerprint: "env".into(),
        device_inventory_digest: None,
        model_store: "/home/me/models".into(),
        domains: std::collections::BTreeMap::from([(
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
        devices: std::collections::BTreeMap::from([(
            "gpu0".into(),
            DevicePolicy {
                domain: "system".into(),
                sharing: Sharing::Shared,
                physical_gpu_uuid: None,
                product_name: None,
            },
        )]),
        max_parked: 2,
        observation_ttl_ms: 10000,
        device_sharing: Sharing::Shared,
        endpoint_port_range: PortRange {
            start: 20000,
            end: 20100,
        },
        planner_max_states: 4096,
        queue: QueuePolicy {
            max_pending_per_deployment: 64,
            max_pending_total: 256,
            max_buffered_bytes_total: 64 << 20,
            request_deadline_ms: 600000,
            admission_window_ms: 2000,
            stream_idle_ms: 60000,
        },
        model_sources: Default::default(),
        parked_growth_limit: Default::default(),
        lmcache: Default::default(),
        retention: Default::default(),
    };
    let guard = owner.lock().unwrap();
    let now = keystone_protocol::now_unix_ms();
    guard
        .store()
        .import_resource_policy(
            guard.session(),
            &host,
            &[MemoryObservation {
                domain: "system".into(),
                capacity_bytes: 1000,
                available_bytes: 1000,
                sampled_at_ms: now,
                outside_processes: None,
            }],
            now,
        )
        .unwrap();
}

// T58 / ADR 0044 §4: lost and refused start replies retain the real owner until
// host evidence proves exit. A future host clock cannot poison sample freshness.
#[tokio::test]
async fn start_refusal_and_lost_reply_reconcile_without_replaying() {
    for code in [
        "outcome_unknown",
        "worker_admission_failed",
        "confirmation_stale",
        "confirmation_required",
    ] {
        let (_temp, owner) = owner();
        let (_inspection_tasks, inspections) = inspections();
        policy(&owner);
        let starts = Arc::new(Mutex::new(0));
        let count = starts.clone();
        let transport: Transport = Arc::new(move |request, _| {
            let count = count.clone();
            Box::pin(async move {
                match request["action"].as_str().unwrap() {
                    "resolve" => Ok(
                        json!({"operation_id":"build-a","spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                    ),
                    "capacity" => Ok(
                        json!({"sampled_at_ms":i64::MAX,"memory_total":1000,"memory_available":1000,"disk_available":10000}),
                    ),
                    "start" => {
                        *count.lock().unwrap() += 1;
                        Err(Failure {
                            code: code.into(),
                            message: "refused or lost".into(),
                        })
                    }
                    "status" => Ok(
                        json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0}),
                    ),
                    _ => panic!("unexpected request"),
                }
            })
        });
        assert!(execute(owner.clone(),"host-a".into(),
            json!({"action":"start","operation_id":"build-a","digest":"digest","confirm_name":"vllm"}),
            transport.clone(), &inspections).await.is_err());
        assert_eq!(
            owner
                .lock()
                .unwrap()
                .store()
                .engine_install_charges("host-a")
                .unwrap()[0]
                .memory,
            300
        );
        // The watchdog must settle without a later status/list/start request.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if owner
                    .lock()
                    .unwrap()
                    .store()
                    .engine_install_charges("host-a")
                    .unwrap()
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*starts.lock().unwrap(), 1);
    }
}
// T58 / ADR 0044 §4: wrong consent never reaches status, capacity or admission.
#[tokio::test]
async fn wrong_confirmation_does_not_inspect_or_burn_preview() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let transport: Transport = Arc::new(move |request, _| {
        recorded
            .lock()
            .unwrap()
            .push(request["action"].as_str().unwrap().to_owned());
        Box::pin(async move {
            assert_eq!(request["action"], "resolve");
            Ok(json!({"operation_id":"build-a", "spec":{"engine":"vllm"}}))
        })
    });
    let request =
        json!({"action":"start","operation_id":"build-a","digest":"digest","confirm_name":"typo"});
    let (a, b) = tokio::join!(
        execute(
            owner.clone(),
            "host-a".into(),
            request.clone(),
            transport.clone(),
            &inspections,
        ),
        execute(
            owner.clone(),
            "host-a".into(),
            request,
            transport,
            &inspections
        )
    );
    assert_eq!(a.unwrap_err().code, "confirmation_required");
    assert_eq!(b.unwrap_err().code, "confirmation_required");
    assert_eq!(*calls.lock().unwrap(), ["resolve", "resolve"]);
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .engine_install_charges("host-a")
        .unwrap()
        .is_empty());
}

// T57/T58 / ADR 0044 §§3–4: compare the submitted bytes to the real host
// preview before sampling capacity, charging an owner or abandoning the preview.
#[tokio::test]
async fn stale_inputs_take_precedence_over_insufficient_headroom() {
    use keystone_agent::host_admin::{RoleKind, Target};
    use sha2::{Digest, Sha256};

    let (temp, owner) = owner();
    policy(&owner);
    let (_tasks, inspections) = inspections();
    let target = Arc::new(Target {
        role_document: temp.path().join("role"),
        kind: RoleKind::Host,
        engines: temp.path().join("engines"),
        state_dir: temp.path().join("state"),
        socket: temp.path().join("socket"),
    });
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = samples.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let target = target.clone();
        let count = count.clone();
        Box::pin(async move {
            match request["action"].as_str().unwrap() {
                "capacity" => {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({"memory_total":1000,"memory_available":210,"disk_available":100}))
                }
                "upload" | "preview" | "resolve" => {
                    keystone_agent::engine_install::service::execute(
                        &target,
                        "host-a",
                        request,
                        &Default::default(),
                    )
                    .await
                    .map_err(|e| Failure {
                        code: e.code.into(),
                        message: e.message,
                    })
                }
                action => panic!("unexpected {action} on refused admission"),
            }
        })
    });
    let patch = b"--- a/message.txt\n+++ b/message.txt\n@@ -1 +1 @@\n-before\n+after\n";
    let patch_hash = hex::encode(Sha256::digest(patch));
    let files = json!([{"path":"change.diff","digest":patch_hash}]);
    let bytes = serde_json::to_vec(&json!({
        "schema_version":1,"kind":"engine_install","engine":"vllm",
        "platform":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH},
        "source":{"git":"https://example.invalid/fixture.git","commit":"a".repeat(40)},
        "patches":[{"path":"change.diff","sha256":patch_hash,"strip":1}],
        "build":{"backend":"cmake","cmake":{"build_type":"Release"},
            "tools":[{"name":"cmake","version":"3.27.0"}],"limits":{"memory":"64MiB","swap":"0GiB","cpus":1,
            "timeout":"5s","disk":"16MiB","processes":32}}
    })).unwrap();
    let original = hex::encode(Sha256::digest(&bytes));
    transport(json!({"action":"upload","digest":original,"offset":0,"hex":hex::encode(&bytes),"complete":true}), Default::default()).await.unwrap();
    transport(json!({"action":"upload","digest":patch_hash,"offset":0,"hex":hex::encode(patch),"complete":true}), Default::default()).await.unwrap();
    let plan = transport(
        json!({"action":"preview","spec_digest":original,"files":files}),
        Default::default(),
    )
    .await
    .unwrap();
    let digest = plan["digest"].as_str().unwrap();
    // A newline changes the file identity but not the parsed description.
    let changed = hex::encode(
        Sha256::new()
            .chain_update(bytes)
            .chain_update(b"\n")
            .finalize(),
    );
    for digest in [digest, digest.strip_prefix("sha256:").unwrap()] {
        for (spec, files) in [
            (&changed, files.clone()),
            (&original, json!([{"path":"change.diff","digest":changed}])),
            (&original, json!([])),
        ] {
            let error = execute(owner.clone(), "host-a".into(),
                json!({"action":"start","digest":digest,"confirm_name":"vllm","spec_digest":spec,"files":files}),
                transport.clone(), &inspections).await.unwrap_err();
            assert_eq!(error.code, "confirmation_stale");
        }
    }
    assert_eq!(samples.load(std::sync::atomic::Ordering::SeqCst), 0);
    let error = execute(owner.clone(), "host-a".into(),
        json!({"action":"start","digest":digest,"confirm_name":"vllm","spec_digest":original,"files":files}),
        transport, &inspections).await.unwrap_err();
    assert_eq!(error.code, "insufficient_memory_headroom");
    assert!(error.message.contains("requested 67108864 bytes"));
    assert!(error.message.contains("available 10 bytes"));
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .engine_install_charges("host-a")
        .unwrap()
        .is_empty());
}

// T58: distinguish a full filesystem from an unusable accounting sample.
#[tokio::test]
async fn disk_shortage_is_a_capacity_refusal_but_invalid_samples_are_not() {
    let (_temp, owner) = owner();
    policy(&owner);
    let (_tasks, inspections) = inspections();
    for available in [1000, 1001] {
        let transport: Transport = Arc::new(move |request, _| {
            Box::pin(async move {
                match request["action"].as_str().unwrap() {
                    "resolve" => Ok(
                        json!({"operation_id":"build-a","spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                    ),
                    "capacity" => Ok(
                        json!({"memory_total":1000,"memory_available":available,"disk_available":900}),
                    ),
                    action => panic!("unexpected {action} on refused admission"),
                }
            })
        });
        let error = execute(
            owner.clone(),
            "host-a".into(),
            json!({"action":"start","digest":"digest","confirm_name":"vllm"}),
            transport,
            &inspections,
        )
        .await
        .unwrap_err();
        if available == 1000 {
            assert_eq!(error.code, "insufficient_disk_headroom");
            assert!(error.message.contains("requested 1000 bytes"));
            assert!(error.message.contains("available 900 bytes"));
        } else {
            assert_eq!(error.code, "engine_install_accounting");
        }
    }
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .engine_install_charges("host-a")
        .unwrap()
        .is_empty());
}

// T58: the host's live headroom check can refuse after store admission. Neither
// a reservation nor a status poll may consume the consent in that case.
#[tokio::test]
async fn host_headroom_refusal_preserves_exact_preview_for_retry() {
    let (_temp, owner) = owner();
    policy(&owner);
    let (_tasks, inspections) = inspections();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport: Transport = Arc::new(move |request, _| {
        let attempts = attempts.clone();
        let abandoned = abandoned.clone();
        Box::pin(async move {
            use std::sync::atomic::Ordering::SeqCst;
            match request["action"].as_str().unwrap() {
                "resolve" => Ok(
                    json!({"operation_id":"build-a","spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                ),
                "capacity" => {
                    Ok(json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}))
                }
                "start" => match attempts.fetch_add(1, SeqCst) {
                    0 => Err(Failure {
                        code: "insufficient_memory_headroom".into(),
                        message: "requested 300 bytes, available 10 bytes".into(),
                    }),
                    1 => Err(Failure {
                        code: "insufficient_disk_headroom".into(),
                        message: "requested 1000 bytes, available 100 bytes".into(),
                    }),
                    _ => {
                        assert!(
                            !abandoned.load(SeqCst),
                            "watcher consumed a refused preview"
                        );
                        Ok(json!({"operation_id":"build-a","state":"running","charged":true}))
                    }
                },
                "status" => {
                    abandoned.store(true, SeqCst);
                    Ok(
                        json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0}),
                    )
                }
                _ => panic!("unexpected request"),
            }
        })
    });
    let request = json!({"action":"start","digest":"same","confirm_name":"vllm"});
    let confirm = || {
        execute(
            owner.clone(),
            "host-a".into(),
            request.clone(),
            transport.clone(),
            &inspections,
        )
    };
    for code in ["insufficient_memory_headroom", "insufficient_disk_headroom"] {
        assert_eq!(confirm().await.unwrap_err().code, code);
        let guard = owner.lock().unwrap();
        assert!(guard
            .store()
            .engine_install_charges("host-a")
            .unwrap()
            .is_empty());
        assert!(guard.store().resource_snapshot().unwrap().owners.is_empty());
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(confirm().await.unwrap()["state"], "running");
}

// T58 / ADR 0044 §5: a canonical host reply clears a legacy bare-digest claim;
// lost status retains the publication fence.
#[tokio::test]
async fn resume_reconciles_legacy_bare_claim_but_retains_lost_reply() {
    for lost in [false, true] {
        let (_temp, owner) = owner();
        let (_inspection_tasks, inspections) = inspections();
        let digest = "a".repeat(64);
        owner
            .lock()
            .unwrap()
            .store()
            .claim_engine_uninstall(
                "host-a",
                "build-a",
                std::path::Path::new("/home/me/installs/build-a"),
                &digest,
            )
            .unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let stored_digest = digest.clone();
        let transport: Transport = Arc::new(move |request, _| {
            recorded.lock().unwrap().push(request.clone());
            Box::pin(async move {
                assert_eq!(request["action"], "reconcile_uninstall");
                assert_eq!(request["digest"], "a".repeat(64));
                if lost {
                    return Err(failure("lost reply"));
                }
                Ok(
                    json!({"operation_id":"build-a", "state":"retained", "charged":false,
                    "disk_bytes":42, "uninstall_pending":false,"digest":format!("sha256:{}", "a".repeat(64))}),
                )
            })
        });
        resume(owner.clone(), "host-a".into(), transport, &inspections)
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            owner
                .lock()
                .unwrap()
                .store()
                .pending_engine_uninstalls("host-a")
                .unwrap()
                .is_empty(),
            !lost
        );
        assert_eq!(
            owner
                .lock()
                .unwrap()
                .store()
                .pending_engine_uninstall_digest("host-a", "build-a")
                .unwrap(),
            lost.then_some(stored_digest)
        );
    }
}

// T58: only explicit terminal charged:false evidence settles; a running status
// and an unknown removal outcome cannot clear a durable removal fence.
#[tokio::test]
async fn uncertain_status_retains_fence_and_tombstone_finishes_it() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall(
            "host-a",
            "build-a",
            std::path::Path::new("/home/me/installs/build-a"),
            "remove-digest",
        )
        .unwrap();
    settle(owner.clone(), "host-a".into(), json!({"operation_id":"build-a", "state":"installed", "charged":false,"uninstall_pending":false}), &inspections).await.unwrap();
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .pending_engine_uninstalls("host-a")
            .unwrap(),
        ["build-a"]
    );
    settle(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a", "state":"uninstalled", "charged":false,"disk_bytes":0}),
        &inspections,
    )
    .await
    .unwrap();
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .pending_engine_uninstalls("host-a")
        .unwrap()
        .is_empty());
    let document = json!({"runtime_profiles":{"stale":{"executable":"/home/me/installs/build-a/venv/bin/python3"}}});
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .record_engine_install_profiles("host-a", &document)
        .is_err());
}

#[tokio::test] // T58: fresh host consent continues under the original removal claim.
async fn interrupted_uninstall_retains_accounting_until_resumed_removal_finishes() {
    let (_temp, owner) = owner();
    let (_tasks, inspections) = inspections();
    policy(&owner);
    let id = "build-a";
    let directory = PathBuf::from("/installs/build-a");
    let first = "a".repeat(64);
    let fresh = "b".repeat(64);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":id,"limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    settle(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":id,"state":"installed","charged":false,"disk_bytes":42}),
        &inspections,
    )
    .await
    .unwrap();
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall("host-a", id, &directory, &first)
        .unwrap();
    let host_claim = format!("sha256:{first}");
    let new_digest = fresh.clone();
    let transport: Transport = Arc::new(move |r, _| {
        let response = match r["action"].as_str().unwrap() {
            "status" | "reconcile_uninstall" => {
                json!({"operation_id":id,"state":"outcome_unknown","uninstall_pending":true,"charged":true})
            }
            "resolve" => json!({"directory":directory, "uninstall_claim":host_claim}),
            "uninstall_preview" => json!({"operation_id":id,"digest":new_digest,"entry_count":2}),
            "uninstall" => {
                assert_eq!(r["digest"], new_digest);
                json!({"operation_id":id,"state":"uninstalled","charged":false,"disk_bytes":0})
            }
            _ => panic!("unexpected request"),
        };
        Box::pin(async move { Ok(response) })
    });
    // An old build completion must not lower the disk charge mid-removal.
    settle(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":id,"state":"installed","charged":false,"disk_bytes":0}),
        &inspections,
    )
    .await
    .unwrap();
    let request = |body| {
        execute(
            owner.clone(),
            "host-a".into(),
            body,
            transport.clone(),
            &inspections,
        )
    };
    let preview = request(json!({"action":"uninstall_preview","operation_id":id}))
        .await
        .unwrap();
    assert_eq!(preview["digest"], fresh);
    {
        let guard = owner.lock().unwrap();
        assert_eq!(
            guard
                .store()
                .pending_engine_uninstall_digest("host-a", id)
                .unwrap()
                .as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            guard.store().engine_install_charges("host-a").unwrap()[0].disk,
            42
        );
    }
    request(json!({"action":"uninstall","operation_id":id,"digest":fresh,"confirm_name":id}))
        .await
        .unwrap();
    let guard = owner.lock().unwrap();
    assert!(guard
        .store()
        .pending_engine_uninstalls("host-a")
        .unwrap()
        .is_empty());
    assert!(guard
        .store()
        .engine_install_charges("host-a")
        .unwrap()
        .is_empty());
}

// T58: definitive uninstall refusals release the claim, transport uncertainty
// retains it, and a verified removal leaves the deleted directory fenced.
#[tokio::test]
async fn uninstall_transport_outcomes_control_fences() {
    for outcome in [
        "installation_in_use",
        "confirmation_stale",
        "installation_busy",
        "usage_unavailable",
        "invalid_engine_install",
        "outcome_unknown",
        "removed",
    ] {
        let (_temp, owner) = owner();
        let (_inspection_tasks, inspections) = inspections();
        let transport: Transport = Arc::new(move |request, _| {
            Box::pin(async move {
                match request["action"].as_str().unwrap() {
                    "status" => Ok(json!({"operation_id":"build-a","state":"installed",
                    "directory":"/home/me/installs/build-a","charged":false,"disk_bytes":42})),
                    "resolve" => Ok(json!({"directory":"/home/me/installs/build-a"})),
                    "uninstall_preview" => Ok(json!({"digest":"a".repeat(64)})),
                    "uninstall" if outcome == "removed" => Ok(json!({"operation_id":"build-a",
                    "state":"uninstalled","charged":false,"disk_bytes":0})),
                    "uninstall" => Err(Failure {
                        code: outcome.into(),
                        message: "scripted refusal".into(),
                    }),
                    "reconcile_uninstall" if outcome == "outcome_unknown" => {
                        Err(failure("still disconnected"))
                    }
                    "reconcile_uninstall" => Ok(
                        json!({"operation_id":"build-a","digest":format!("sha256:{}", "a".repeat(64)),
                    "state":"retained","charged":false,"disk_bytes":42,"uninstall_pending":false}),
                    ),
                    _ => panic!("unexpected request"),
                }
            })
        });
        let result = execute(owner.clone(),"host-a".into(),json!({
            "action":"uninstall","operation_id":"build-a","digest":"a".repeat(64),"confirm_name":"build-a"
        }),transport, &inspections).await;
        assert_eq!(result.is_ok(), outcome == "removed");
        let guard = owner.lock().unwrap();
        assert_eq!(
            guard
                .store()
                .pending_engine_uninstalls("host-a")
                .unwrap()
                .is_empty(),
            outcome != "outcome_unknown"
        );
        let document = json!({"runtime_profiles":{"installed":{"executable":"/home/me/installs/build-a/venv/bin/python3"}}});
        assert_eq!(
            guard
                .store()
                .engine_install_document_fenced("host-a", &document)
                .unwrap(),
            matches!(outcome, "outcome_unknown" | "removed")
        );
    }
}

// T58: duplicate starts share one durable owner; a different preview cannot
// stack a reservation while that host's original build remains charged.
#[tokio::test]
async fn duplicate_start_and_repreview_do_not_stack_charges() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    policy(&owner);
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dispatched = starts.clone();
    let transport: Transport = Arc::new(move |request, _| {
        if request["action"] == "start" {
            dispatched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async move {
            match request["action"].as_str().unwrap() {
                "resolve" => Ok(
                    json!({"operation_id":request["digest"],"spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                ),
                "capacity" => {
                    Ok(json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}))
                }
                "start" | "status" => Ok(
                    json!({"operation_id":"build-a","state":"running","charged":true,"disk_bytes":10}),
                ),
                _ => panic!("unexpected request"),
            }
        })
    });
    let request = json!({"action":"start","digest":"build-a","confirm_name":"vllm"});
    let (a, b) = tokio::join!(
        execute(
            owner.clone(),
            "host-a".into(),
            request.clone(),
            transport.clone(),
            &inspections,
        ),
        execute(
            owner.clone(),
            "host-a".into(),
            request,
            transport.clone(),
            &inspections
        )
    );
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"start","digest":"build-b","confirm_name":"vllm"}),
        transport,
        &inspections,
    )
    .await
    .is_err());
    let guard = owner.lock().unwrap();
    let charges = guard.store().engine_install_charges("host-a").unwrap();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].memory, 300);
    assert_eq!(guard.store().resource_snapshot().unwrap().owners.len(), 1);
}

// T58: the durable-owner watchdog settles authoritative no-job abandonment,
// without issuing a second execution request.
#[tokio::test]
async fn watchdog_releases_abandoned_build() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    policy(&owner);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a","limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    let transport: Transport = Arc::new(move |request, _| {
        Box::pin(async move {
            assert_eq!(request["action"], "status");
            Ok(json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0}))
        })
    });
    resume(owner.clone(), "host-a".into(), transport, &inspections)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if owner
                .lock()
                .unwrap()
                .store()
                .engine_install_charges("host-a")
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .is_empty());
}

// T58: consent racing a correct start cannot release the correct request's
// memory owner or consume its immutable operation.
#[tokio::test]
async fn correct_and_wrong_confirmation_race_keeps_running_owner() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    policy(&owner);
    let starts = Arc::new(Mutex::new(0));
    let count = starts.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let count = count.clone();
        Box::pin(async move {
            match request["action"].as_str().unwrap() {
                "resolve" => Ok(
                    json!({"operation_id":"build-a","spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                ),
                "capacity" => {
                    Ok(json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}))
                }
                "start" => {
                    assert_eq!(request["confirm_name"], "vllm");
                    *count.lock().unwrap() += 1;
                    Ok(
                        json!({"operation_id":"build-a","state":"running","charged":true,"disk_bytes":10}),
                    )
                }
                _ => panic!("wrong consent must not inspect or cancel the running operation"),
            }
        })
    });
    let correct = json!({"action":"start","digest":"digest","confirm_name":"vllm"});
    let wrong = json!({"action":"start","digest":"digest","confirm_name":"typo"});
    let (a, b) = tokio::join!(
        execute(
            owner.clone(),
            "host-a".into(),
            correct,
            transport.clone(),
            &inspections
        ),
        execute(
            owner.clone(),
            "host-a".into(),
            wrong,
            transport,
            &inspections
        )
    );
    assert!(a.is_ok());
    assert_eq!(b.unwrap_err().code, "confirmation_required");
    assert_eq!(*starts.lock().unwrap(), 1);
    let guard = owner.lock().unwrap();
    assert_eq!(
        guard.store().engine_install_charges("host-a").unwrap()[0].memory,
        300
    );
    assert!(guard
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key("engine-install:host-a:build-a"));
}

// T58: cancellation after admission but before dispatch is a host-verified
// abandonment. A later start cannot recreate the cancelled operation.
#[tokio::test]
async fn cancel_before_start_closes_operation_without_replay() {
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    policy(&owner);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a","limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    let abandoned = Arc::new(Mutex::new(false));
    let state = abandoned.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let state = state.clone();
        Box::pin(async move {
            match request["action"].as_str().unwrap() {
                "resolve" => Ok(
                    json!({"operation_id":"build-a","spec":{"engine":"vllm"},"limits":{"memory":300,"disk":1000}}),
                ),
                "cancel" => {
                    *state.lock().unwrap() = true;
                    Ok(
                        json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0}),
                    )
                }
                "status" => {
                    assert!(*state.lock().unwrap());
                    Ok(
                        json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0}),
                    )
                }
                _ => panic!("cancelled operation must never dispatch start"),
            }
        })
    });
    execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"cancel","operation_id":"build-a"}),
        transport.clone(),
        &inspections,
    )
    .await
    .unwrap();
    let status = execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"start","digest":"digest","confirm_name":"vllm"}),
        transport,
        &inspections,
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "cancelled");
    assert!(*abandoned.lock().unwrap());
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .engine_install_charges("host-a")
        .unwrap()
        .is_empty());
}

// T58: the actual coordinator/database is reopened after admission-before-send.
// A disconnected/restarting host retains the owner, then authoritative host
// abandonment releases it without any start being sent by recovery.
#[tokio::test]
async fn reopened_server_retains_charge_until_host_restart_resolves_it() {
    let (temp, owner) = owner();
    let (inspection_tasks, inspections) = inspections();
    policy(&owner);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a","limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    inspection_tasks.join(Duration::from_secs(1)).await;
    drop(inspections);
    drop(owner);
    let owner = Arc::new(Mutex::new(
        OwnedCoordinatorState::open(temp.path()).unwrap(),
    ));
    let (_inspection_tasks, inspections) = self::inspections();
    let online = Arc::new(Mutex::new(false));
    let state = online.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let state = state.clone();
        Box::pin(async move {
            assert_eq!(request["action"], "status");
            if !*state.lock().unwrap() {
                return Err(Failure {
                    code: "outcome_unknown".into(),
                    message: "host restarting".into(),
                });
            }
            Ok(
                json!({"operation_id":"build-a","state":"cancelled","charged":false,"disk_bytes":0,"error":"never_started"}),
            )
        })
    });
    execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"status","operation_id":"build-a"}),
        transport.clone(),
        &inspections,
    )
    .await
    .unwrap_err();
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .engine_install_charges("host-a")
            .unwrap()[0]
            .memory,
        300
    );
    resume(owner.clone(), "host-a".into(), transport, &inspections)
        .await
        .unwrap();
    *online.lock().unwrap() = true;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if owner
                .lock()
                .unwrap()
                .store()
                .engine_install_charges("host-a")
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .is_empty());
}

// T58 / ADR 0044 §5: a lost removal can still be queued at the host.
// Reconciliation revokes that precise consent before restoring publication;
// its late delivery cannot remove bytes, but fresh consent can.
#[tokio::test]
async fn reconciled_lost_removal_revokes_queued_consent_and_allows_fresh_preview() {
    #[derive(Default)]
    struct Host {
        queued: bool,
        revoked: BTreeSet<String>,
        removed: bool,
    }
    let (_temp, owner) = owner();
    let (_inspection_tasks, inspections) = inspections();
    let host = Arc::new(Mutex::new(Host::default()));
    let state = host.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let state = state.clone();
        Box::pin(async move {
            let mut host = state.lock().unwrap();
            match request["action"].as_str().unwrap() {
                "status" => Ok(
                    json!({"operation_id":"build-a","state":if host.removed {"uninstalled"} else {"installed"},
                    "directory":"/home/me/installs/build-a","charged":false,"disk_bytes":42,"uninstall_pending":false}),
                ),
                "resolve" => Ok(json!({"directory":"/home/me/installs/build-a"})),
                "uninstall_preview" => Ok(json!({"digest":format!("sha256:{}", "b".repeat(64))})),
                "reconcile_uninstall" => {
                    let digest = keystone_config::engine_install::normalize_confirmation_digest(
                        request["digest"].as_str().unwrap(),
                    )
                    .unwrap()
                    .into_owned();
                    host.revoked.insert(digest.clone());
                    Ok(
                        json!({"operation_id":"build-a","digest":digest,"state":"retained",
                        "charged":false,"disk_bytes":42,"uninstall_pending":false}),
                    )
                }
                "uninstall" => {
                    let digest = keystone_config::engine_install::normalize_confirmation_digest(
                        request["digest"].as_str().unwrap(),
                    )
                    .unwrap();
                    if host.revoked.contains(digest.as_ref()) {
                        return Err(Failure {
                            code: "confirmation_stale".into(),
                            message: "consent revoked".into(),
                        });
                    }
                    if !host.queued {
                        host.queued = true;
                        return Err(Failure {
                            code: "outcome_unknown".into(),
                            message: "queued reply lost".into(),
                        });
                    }
                    assert_eq!(digest, format!("sha256:{}", "b".repeat(64)));
                    host.removed = true;
                    Ok(
                        json!({"operation_id":"build-a","state":"uninstalled","charged":false,"disk_bytes":0}),
                    )
                }
                _ => panic!("unexpected request"),
            }
        })
    });
    let queued = json!({"action":"uninstall","operation_id":"build-a","digest":"a".repeat(64),"confirm_name":"build-a"});
    assert_eq!(
        execute(
            owner.clone(),
            "host-a".into(),
            queued.clone(),
            transport.clone(),
            &inspections,
        )
        .await
        .unwrap_err()
        .code,
        "outcome_unknown"
    );
    let document = json!({"runtime_profiles":{"installed":{"executable":"/home/me/installs/build-a/venv/bin/python3"}}});
    assert!(!owner
        .lock()
        .unwrap()
        .store()
        .engine_install_document_fenced("host-a", &document)
        .unwrap());
    // Deliver the exact original host request only after the server has settled.
    assert_eq!(
        transport(queued, EngineInstallUsage::default())
            .await
            .unwrap_err()
            .code,
        "confirmation_stale"
    );
    assert!(!host.lock().unwrap().removed);
    let preview = execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"uninstall_preview","operation_id":"build-a"}),
        transport.clone(),
        &inspections,
    )
    .await
    .unwrap();
    let result = execute(owner.clone(),"host-a".into(),json!({
        "action":"uninstall","operation_id":"build-a","digest":preview["digest"],"confirm_name":"build-a"
    }),transport, &inspections).await.unwrap();
    assert_eq!(result["state"], "uninstalled");
    assert!(host.lock().unwrap().removed);
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .engine_install_document_fenced("host-a", &document)
        .unwrap());
}

// T58 / SPEC §4.3 / ADR 0044 §§4–5: stopping inspectors releases their
// owned-state clones, not uncertain charges, removal fences or host workers.
#[tokio::test]
async fn shutdown_joins_unsettled_watchers_without_cancelling_installation() {
    let (temp, owner) = owner();
    let (inspection_tasks, inspections) = inspections();
    policy(&owner);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a","limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall(
            "host-a",
            "build-a",
            std::path::Path::new("/home/me/installs/build-a"),
            "remove-digest",
        )
        .unwrap();
    let transport: Transport = Arc::new(|request, _| {
        Box::pin(async move {
            assert!(matches!(
                request["action"].as_str(),
                Some("status" | "reconcile_uninstall")
            ));
            Err(failure("host disconnected"))
        })
    });
    resume(owner.clone(), "host-a".into(), transport, &inspections)
        .await
        .unwrap();
    assert_eq!(inspection_tasks.join(Duration::from_secs(1)).await, 0);
    assert_eq!(Arc::strong_count(&owner), 1);
    drop(owner);
    let reopened = OwnedCoordinatorState::open(temp.path()).unwrap();
    assert_eq!(
        reopened.store().engine_install_charges("host-a").unwrap()[0].memory,
        300
    );
    assert_eq!(
        reopened
            .store()
            .pending_engine_uninstalls("host-a")
            .unwrap(),
        ["build-a"]
    );
}

// T58 / ADR 0044 §4: a stalled resume is aborted and joined, never translated
// into an installation cancellation request.
#[tokio::test]
async fn shutdown_joins_resume_stalled_on_host_reply() {
    let (temp, owner) = owner();
    let (inspection_tasks, inspections) = inspections();
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall(
            "host-a",
            "build-a",
            std::path::Path::new("/home/me/installs/build-a"),
            "remove-digest",
        )
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let observed = entered.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let entered = entered.clone();
        Box::pin(async move {
            assert_eq!(request["action"], "reconcile_uninstall");
            entered.notify_one();
            std::future::pending().await
        })
    });
    let resumed_owner = owner.clone();
    let resumed_inspections = inspections.clone();
    inspections.spawn(async move {
        let _ = resume(
            resumed_owner,
            "host-a".into(),
            transport,
            &resumed_inspections,
        )
        .await;
    });
    tokio::time::timeout(Duration::from_secs(1), observed.notified())
        .await
        .unwrap();
    assert!(inspection_tasks.join(Duration::ZERO).await > 0);
    assert_eq!(Arc::strong_count(&owner), 1);
    drop(owner);
    OwnedCoordinatorState::open(temp.path()).unwrap();
}

// T58 / ADR 0044 §4: a lock waiter owns no transaction. Shutdown must join it
// while the mutex remains held, preserving both the charge and removal fence.
#[tokio::test]
async fn shutdown_cancels_ledger_lock_wait_without_settling_charge() {
    let (temp, owner) = owner();
    let (inspection_tasks, inspections) = inspections();
    policy(&owner);
    admit(
        owner.clone(),
        "host-a".into(),
        json!({"operation_id":"build-a","limits":{"memory":300,"disk":1000}}),
        json!({"memory_total":1000,"memory_available":1000,"disk_available":10000}),
        &inspections,
    )
    .await
    .unwrap();
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall(
            "host-a",
            "build-a",
            std::path::Path::new("/home/me/installs/build-a"),
            "remove-digest",
        )
        .unwrap();
    let locked_owner = owner.clone();
    let (locked, lock_observed) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = locked_owner.lock().unwrap();
        locked.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).unwrap();
    });
    lock_observed.await.unwrap();
    let waiting_owner = owner.clone();
    let waiting = inspections.clone();
    inspections.spawn(async move {
        let _ = settle(
            waiting_owner,
            "host-a".into(),
            json!({"job":{
                "operation_id":"build-a","state":"uninstalled",
                "charged":false,"disk_bytes":0
            }}),
            &waiting,
        )
        .await;
    });
    // Let the blocking settlement start waiting for the held mutex.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let shutdown = tokio::time::timeout(
        Duration::from_millis(250),
        inspection_tasks.join(Duration::from_millis(25)),
    )
    .await;
    // Release only after observing the deadline result, including on failure.
    release.send(()).unwrap();
    holder.join().unwrap();
    shutdown.expect("a mutex waiter must not outlive the shutdown bound");
    assert_eq!(Arc::strong_count(&owner), 1);
    drop(owner);
    let reopened = OwnedCoordinatorState::open(temp.path()).unwrap();
    let charges = reopened.store().engine_install_charges("host-a").unwrap();
    assert_eq!(charges[0].memory, 300);
    assert_eq!(charges[0].disk, 1000);
    assert!(!reopened
        .store()
        .engine_install_verified_end("host-a", "build-a")
        .unwrap());
    assert_eq!(
        reopened
            .store()
            .pending_engine_uninstalls("host-a")
            .unwrap(),
        ["build-a"]
    );
}

// T58 / ADR 0015 invariant 6: aborting an inspector cannot detach its blocking
// ledger job. Shutdown returns only after that job releases its owned-state clone.
#[tokio::test]
async fn shutdown_waits_for_in_flight_blocking_ledger_work() {
    let (temp, owner) = owner();
    let (inspection_tasks, inspections) = inspections();
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let blocked_owner = owner.clone();
    let blocked_inspections = inspections.clone();
    inspections.spawn(async move {
        let _ = blocked_inspections
            .blocking(blocked_owner, move |owner| {
                entered.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(3)).unwrap();
                owner.store().engine_install_charges("host-a").unwrap()
            })
            .await;
    });
    tokio::time::timeout(Duration::from_secs(1), observed)
        .await
        .unwrap()
        .unwrap();
    let mut cancelled = inspections.cancel.clone();
    let shutdown = tokio::spawn(inspection_tasks.join(Duration::ZERO));
    tokio::time::timeout(Duration::from_secs(1), cancelled.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(!shutdown.is_finished());
    release.send(()).unwrap();
    shutdown.await.unwrap();
    assert_eq!(Arc::strong_count(&owner), 1);
    drop(owner);
    OwnedCoordinatorState::open(temp.path()).unwrap();
}

// T58: an offline recovery pass must not turn its retained fence into retry consent.
#[tokio::test]
async fn unresolved_recovery_keeps_removal_retries_fenced_without_blocking_reads() {
    let (_temp, owner) = owner();
    let (_tasks, inspections) = inspections();
    policy(&owner);
    let digest = format!("sha256:{}", "a".repeat(64));
    owner
        .lock()
        .unwrap()
        .store()
        .claim_engine_uninstall(
            "host-a",
            "remove-a",
            std::path::Path::new("/home/me/installs/remove-a"),
            &digest,
        )
        .unwrap();
    let deletions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let removed = deletions.clone();
    let transport: Transport = Arc::new(move |request, _| {
        let removed = removed.clone();
        Box::pin(async move {
            match request["action"].as_str().unwrap() {
                "reconcile_uninstall" => Err(failure("host disconnected")),
                "status" => Ok(
                    json!({"operation_id":"remove-a","state":"failed","charged":false,"disk_bytes":0}),
                ),
                "resolve" => {
                    Ok(json!({"operation_id":"remove-a","directory":"/home/me/installs/remove-a"}))
                }
                "list" => Ok(json!({"installations":[]})),
                "uninstall" => {
                    removed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({"operation_id":"remove-a","state":"uninstalled","charged":false}))
                }
                _ => panic!("unexpected installer request"),
            }
        })
    });
    resume(
        owner.clone(),
        "host-a".into(),
        transport.clone(),
        &inspections,
    )
    .await
    .unwrap();
    let result = execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"uninstall","operation_id":"remove-a","digest":digest,"confirm_name":"remove-a"}),
        transport.clone(),
        &inspections,
    )
    .await
    .unwrap_err();
    assert_eq!(result.code, "installation_busy");
    assert_eq!(deletions.load(std::sync::atomic::Ordering::SeqCst), 0);
    let listed = execute(
        owner.clone(),
        "host-a".into(),
        json!({"action":"list"}),
        transport,
        &inspections,
    )
    .await
    .unwrap();
    assert_eq!(listed["installations"], json!([]));
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store()
            .pending_engine_uninstalls("host-a")
            .unwrap(),
        ["remove-a"]
    );
}

#[tokio::test]
async fn initial_recovery_retries_a_failed_scan_and_opens_admission_without_restart() {
    let (_temp, owner) = owner();
    let (_tasks, inspections) = inspections();
    let gate = Arc::new(RecoveryGate::default());
    assert!(gate.begin());
    let failed = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let running = gate.clone();
    let scan_failed = failed.clone();
    let scan_release = release.clone();
    let scanned = attempts.clone();
    let tracked = inspections.clone();
    inspections.spawn(async move {
        running
            .recover(&tracked, || async {
                if scanned.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    scan_failed.notify_one();
                    return Err(failure("transient saved-state read failure"));
                }
                scan_release.notified().await;
                let transport: Transport =
                    Arc::new(|_, _| panic!("an empty ledger has no host work"));
                resume(owner.clone(), "host-a".into(), transport, &tracked).await
            })
            .await;
    });
    failed.notified().await;
    let mutation = json!({"action":"preview"});
    let refusal = gate.admit(&mutation, &inspections).unwrap_err();
    assert_eq!(refusal.code, "installation_busy");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.admit(&mutation, &inspections).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the next healthy scan must reopen admission without a role restart");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn shutdown_interrupts_initial_recovery_backoff_and_releases_ownership() {
    let (temp, owner) = owner();
    let (tasks, inspections) = inspections();
    let gate = Arc::new(RecoveryGate::default());
    assert!(gate.begin());
    let failed = Arc::new(tokio::sync::Notify::new());
    let announced = failed.clone();
    let tracked = inspections.clone();
    let held_owner = owner.clone();
    inspections.spawn(async move {
        let _held_owner = held_owner;
        gate.recover(&tracked, || async {
            announced.notify_one();
            Err(failure("saved-state read failure"))
        })
        .await;
    });
    failed.notified().await;
    assert_eq!(tasks.join(Duration::from_millis(50)).await, 0);
    drop(owner);
    OwnedCoordinatorState::open(temp.path()).unwrap();
}

#[tokio::test]
async fn pending_removal_does_not_settle_memory_or_disk_reservations() {
    let (_temp, owner) = owner();
    let (_tasks, inspections) = inspections();
    policy(&owner);
    let digest = format!("sha256:{}", "a".repeat(64));
    let before = {
        let owner = owner.lock().unwrap();
        let now = keystone_protocol::now_unix_ms();
        owner
            .store()
            .record_engine_install_observations(
                "host-a",
                &[MemoryObservation {
                    domain: "system".into(),
                    capacity_bytes: 1000,
                    available_bytes: 1000,
                    sampled_at_ms: now,
                    outside_processes: None,
                }],
                10000,
                now,
            )
            .unwrap();
        owner
            .store()
            .reserve_engine_install("host-a", "held", 300, 1000)
            .unwrap();
        owner
            .store()
            .claim_engine_uninstall(
                "host-a",
                "held",
                std::path::Path::new("/home/me/install"),
                &digest,
            )
            .unwrap();
        owner.store().engine_install_charges("host-a").unwrap()
    };
    let confirmed = digest.clone();
    let transport: Transport = Arc::new(move |_, _| {
        let digest = confirmed.clone();
        Box::pin(async move {
            Ok(
                json!({"operation_id":"held","host_id":"host-a","digest":digest,
                "state":"pending","charged":true,"uninstall_pending":true}),
            )
        })
    });
    assert!(!reconcile_removal(
        owner.clone(),
        "host-a".into(),
        "held".into(),
        transport,
        &inspections
    )
    .await
    .unwrap());
    let owner = owner.lock().unwrap();
    assert_eq!(
        owner.store().engine_install_charges("host-a").unwrap(),
        before
    );
    assert_eq!(
        owner
            .store()
            .pending_engine_uninstall_digest("host-a", "held")
            .unwrap(),
        Some(digest)
    );
}

#[tokio::test] // T58 / ADR 0044 §4: policy migration reconciles exited charges and retains live ones.
async fn reconcile_charged_once_settles_exited_build_and_retains_live_build() {
    let (_temp, owner) = owner();
    let (_tasks, inspections) = inspections();
    policy(&owner);
    {
        let owner = owner.lock().unwrap();
        let now = keystone_protocol::now_unix_ms();
        owner
            .store()
            .record_engine_install_observations(
                "host-a",
                &[MemoryObservation {
                    domain: "system".into(),
                    capacity_bytes: 1000,
                    available_bytes: 1000,
                    sampled_at_ms: now,
                    outside_processes: None,
                }],
                10000,
                now,
            )
            .unwrap();
        owner
            .store()
            .reserve_engine_install("host-a", "exited-build", 200, 100)
            .unwrap();
    }
    let transport: Transport = Arc::new(|request, _| {
        Box::pin(async move {
            let op = request["operation_id"].as_str().unwrap_or_default();
            if op == "exited-build" {
                Ok(json!({
                    "operation_id": "exited-build",
                    "host_id": "host-a",
                    "state": "failed",
                    "charged": false,
                    "error": "worker_exit_reconciled"
                }))
            } else {
                Ok(json!({
                    "operation_id": "live-build",
                    "host_id": "host-a",
                    "state": "outcome_unknown",
                    "charged": true,
                    "error": "worker_ownership_unknown"
                }))
            }
        })
    });
    reconcile_charged_once(
        owner.clone(),
        "host-a".into(),
        transport.clone(),
        &inspections,
    )
    .await;
    {
        let owner = owner.lock().unwrap();
        assert!(owner
            .store()
            .engine_install_charges("host-a")
            .unwrap()
            .is_empty());
        owner
            .store()
            .reserve_engine_install("host-a", "live-build", 200, 100)
            .unwrap();
    }
    reconcile_charged_once(owner.clone(), "host-a".into(), transport, &inspections).await;
    let owner = owner.lock().unwrap();
    let charges = owner.store().engine_install_charges("host-a").unwrap();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].operation_id, "live-build");
    assert_eq!(charges[0].memory, 200);
}
