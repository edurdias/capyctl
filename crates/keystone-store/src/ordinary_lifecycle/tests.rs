use super::*;
use crate::lifecycle::BindingDto;
use crate::Store;
use keystone_config::effective::{resolve_effective, Residency};
use keystone_domain::completion::ProcessIdentity;
use keystone_domain::resources::MemoryObservation;
use serde_json::{json, Value};

fn fixture() -> (Value, Value) {
    let value: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    (value["deployment"].clone(), value["host"].clone())
}

// T61 / ADR 0046: real command transactions, not native-engine qualification.
fn desktop_command_store() -> (Store, CoordinatorSession, String, i64) {
    let (config, host) = fixture();
    let effective = resolve_effective(&config, &host).unwrap();
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    store
        .import_resource_policy(
            &session,
            &effective.host,
            &[MemoryObservation {
                outside_processes: None,
                domain: "unified".into(),
                capacity_bytes: 64 << 30,
                available_bytes: 60 << 30,
                sampled_at_ms: 1,
            }],
            1,
        )
        .unwrap();
    let receipt = store
        .create_stopped_managed_configuration(
            &session,
            "principal",
            "create",
            &json!({"config":config}).to_string(),
            &host,
            10,
        )
        .unwrap();
    (store, session, receipt.deployment_id, receipt.revision)
}

// T61 / ADR 0046: joined commands retain their own durable actor identity.
#[test]
fn desktop_operation_actor_survives_missing_outcome_and_attributes_joined_commands() {
    let (store, session, deployment, revision) = desktop_command_store();
    let grants = ["01BX5ZZKBKACTAV9WEVGEMMVRZ", "01BX5ZZKBKACTAV9WEVGEMMVS0"];
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_desktop_outcome BEFORE INSERT ON management_events
             WHEN NEW.kind='desktop_action_accepted'
             BEGIN SELECT RAISE(ABORT,'injected outcome failure'); END;",
        )
        .unwrap();
    let mut operation: Option<String> = None;
    for (index, grant) in grants.iter().enumerate() {
        let principal = format!("desktop:{grant}");
        store
            .record_desktop_action(
                grant,
                "Panel",
                &deployment,
                None,
                "start",
                "start",
                "requested",
                None,
            )
            .unwrap();
        let receipt = store
            .accept_start_command(
                &session,
                &principal,
                &deployment,
                revision,
                "start",
                100,
                100_100,
            )
            .unwrap();
        assert_eq!(receipt.joined(), index != 0);
        if let Some(operation) = &operation {
            assert_eq!(receipt.operation_id(), operation.as_str());
        } else {
            operation = Some(receipt.operation_id().to_owned());
        }
        assert!(store
            .record_desktop_action(
                grant,
                "Panel",
                &deployment,
                None,
                "start",
                "start",
                "accepted",
                Some(receipt.operation_id()),
            )
            .is_err());
        let replay = store
            .accept_start_command(
                &session,
                &principal,
                &deployment,
                revision,
                "start",
                101,
                100_100,
            )
            .unwrap();
        assert_eq!(replay.operation_id(), receipt.operation_id());
    }
    let events = store.events_after(None, 100).unwrap().events;
    assert!(!events
        .iter()
        .any(|event| event.kind == "desktop_action_accepted"));
    let actors: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "operation_command_accepted")
        .collect();
    assert_eq!(actors.len(), 2, "replaying a receipt adds no actor event");
    for (event, grant) in actors.into_iter().zip(grants) {
        assert_eq!(event.operation_id, operation);
        assert_eq!(event.deployment_id.as_deref(), Some(deployment.as_str()));
        let payload: Value = serde_json::from_str(&event.payload_json).unwrap();
        assert_eq!(
            payload,
            json!({
                "version":"1",
                "principal_id":format!("desktop:{grant}"),
                "operation_id":operation,
                "deployment_id":deployment,
            })
        );
    }
}

// T61 / ADR 0046: a missing mandatory actor link accepts no effects.
#[test]
fn desktop_actor_append_failure_rolls_back_start_acceptance() {
    let (store, session, deployment, revision) = desktop_command_store();
    let principal = "desktop:01BX5ZZKBKACTAV9WEVGEMMVRZ";
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_actor BEFORE INSERT ON management_events
             WHEN NEW.kind='operation_command_accepted'
             BEGIN SELECT RAISE(ABORT,'injected actor failure'); END;",
        )
        .unwrap();
    assert!(store
        .accept_start_command(
            &session,
            principal,
            &deployment,
            revision,
            "start",
            100,
            100_100,
        )
        .is_err());
    for table in ["runtime_bindings", "lifecycle_runs", "lifecycle_steps"] {
        let count: i64 = store
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table} must roll back with the actor event");
    }
    let receipts: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM command_receipts WHERE principal_id=?1",
            [principal],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipts, 0);
    let desired: String = store
        .conn
        .query_row(
            "SELECT desired_state FROM deployment_instances WHERE deployment_id=?1",
            [&deployment],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(desired, "stopped");
    store.conn.execute_batch("DROP TRIGGER fail_actor").unwrap();
    let receipt = store
        .accept_start_command(
            &session,
            principal,
            &deployment,
            revision,
            "start",
            101,
            100_100,
        )
        .unwrap();
    assert!(
        !receipt.joined(),
        "the failed transaction accepted no earlier start"
    );
}

// T61 / ADR 0046: intent-only and completed operations remain attributable.
#[test]
fn desktop_recorded_stop_and_delete_commit_operation_actor_links() {
    let (store, session, deployment, revision) = desktop_command_store();
    let principal = "desktop:01BX5ZZKBKACTAV9WEVGEMMVRZ";
    let stop = store
        .accept_administrative_stop_command(
            &session,
            principal,
            &deployment,
            revision,
            "stop",
            100,
            100_100,
        )
        .unwrap();
    let deleted = store
        .accept_delete_command(
            &session,
            principal,
            &deployment,
            revision,
            "delete",
            101,
            100_100,
        )
        .unwrap();
    let events = store.events_after(None, 100).unwrap().events;
    for operation in [&stop.operation_id, &deleted.operation_id] {
        let event = events
            .iter()
            .find(|event| {
                event.kind == "operation_command_accepted"
                    && event.operation_id.as_ref() == Some(operation)
            })
            .expect("even an intent-only Stop must commit its actor link");
        let payload: Value = serde_json::from_str(&event.payload_json).unwrap();
        assert_eq!(payload["principal_id"], principal);
        assert_eq!(payload["operation_id"], operation.as_str());
    }
}

// T61 / ADR 0046: CPU fixtures exercise actor atomicity, not engine qualification.
fn assert_desktop_stop_actor(store: &Store, principal: &str, deployment: &str, operation: &str) {
    let events = store.events_after(None, 1000).unwrap().events;
    let actors: Vec<_> = events
        .iter()
        .filter(|event| {
            event.kind == "operation_command_accepted"
                && event.operation_id.as_deref() == Some(operation)
        })
        .collect();
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].deployment_id.as_deref(), Some(deployment));
    let payload: Value = serde_json::from_str(&actors[0].payload_json).unwrap();
    assert_eq!(
        payload,
        json!({
            "version": "1",
            "principal_id": principal,
            "operation_id": operation,
            "deployment_id": deployment,
        })
    );
    let (actor, receipt): (String, String) = store
        .conn
        .query_row(
            "SELECT principal_id,response_json FROM command_receipts WHERE operation_id=?1",
            [operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(actor, principal);
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["operation_id"], operation);
}

// T61 / ADR 0046: the never-armed successor, not a recorded intent, owns the actor.
#[test]
fn desktop_never_armed_stop_commits_receipt_and_operation_actor() {
    let (store, session, deployment, revision) = desktop_command_store();
    let principal = "desktop:01BX5ZZKBKACTAV9WEVGEMMVRZ";
    let start = store
        .accept_start_command(
            &session,
            "owner",
            &deployment,
            revision,
            "start",
            100,
            100_100,
        )
        .unwrap();
    let stop = store
        .accept_administrative_stop_command(
            &session,
            principal,
            &deployment,
            revision,
            "stop-unarmed",
            101,
            100_101,
        )
        .unwrap();
    let kind: String = store
        .conn
        .query_row(
            "SELECT kind FROM operations WHERE id=?1",
            [&stop.operation_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kind, "ordinary_unarmed_stop");
    assert_ne!(stop.operation_id, start.operation_id());
    let pending = store.next_unarmed_stop(&session).unwrap().unwrap();
    assert_eq!(pending.operation_id, stop.operation_id);
    assert_desktop_stop_actor(&store, principal, &deployment, &stop.operation_id);
    let replay = store
        .ordinary_stop_command_receipt(
            &session,
            principal,
            &deployment,
            revision,
            "stop-unarmed",
            100_101,
        )
        .unwrap()
        .unwrap();
    assert_eq!(replay, stop);
}

// T61 / ADR 0046: a reissue carries the original desktop actor into its own receipt.
#[test]
fn desktop_expired_drain_stop_reissue_commits_receipt_and_operation_actor() {
    use crate::enrollment::{CertificateRecord, Redemption};

    let store = Store::open_in_memory().unwrap();
    let digest = "a".repeat(64);
    store
        .create_host_invitation(&digest, "lab", 1000, 1)
        .unwrap();
    let certificate = store
        .redeem_host_invitation(
            &Redemption {
                invitation_digest: digest.clone(),
                transaction_id: "enroll-test".into(),
                host_name: "lab".into(),
                key_digest: "b".repeat(64),
                csr_digest: "c".repeat(64),
            },
            2,
            |host_id| {
                Ok(CertificateRecord {
                    host_id: host_id.into(),
                    fingerprint: "d".repeat(64),
                    certificate_pem: "synthetic certificate".into(),
                    expires_unix: 1000,
                })
            },
        )
        .unwrap();
    let (config, mut host) = fixture();
    host["name"] = json!(certificate.host_id);
    let (store, session, fence, execution) = armed_ordinary_in(store, config, host);
    let now = execution.issued_at_ms + 5;
    let identities = vec![identity("api", 71)];
    store
        .record_owned_launch(
            &session,
            &execution.token.step_id,
            &OwnedLaunchReceipt {
                binding_id: execution.binding_id.clone(),
                incarnation: execution.incarnation.clone(),
                identities: identities.clone(),
                observed_at_ms: now,
                receipt: "owned launch observed".into(),
            },
            now,
        )
        .unwrap();
    store
        .complete_step(
            &session,
            &execution.token.step_id,
            &CompletionEvidence {
                token: execution.token.clone(),
                identities,
                observed_at_ms: now,
                control_receipt: Some("model list names the route".into()),
                milestones: vec![
                    keystone_domain::completion::Milestone::AllocationsRestored,
                    keystone_domain::completion::Milestone::WeightsUsable,
                    keystone_domain::completion::Milestone::CacheValid,
                    keystone_domain::completion::Milestone::ModelUsable,
                ],
            },
            now,
            store
                .observation_ttl_for_step(&execution.token.step_id)
                .unwrap(),
        )
        .unwrap();
    store
        .bind_remote_ingress(
            &execution.binding_id,
            &certificate.host_id,
            "http://127.0.0.1:8080",
        )
        .unwrap();
    let principal = "desktop:01BX5ZZKBKACTAV9WEVGEMMVRZ";
    let old = store
        .accept_administrative_stop_command(
            &session,
            principal,
            &fence.deployment_id,
            fence.revision,
            "drain",
            now + 1,
            now + 1001,
        )
        .unwrap();
    store
        .record_host_drain(
            &certificate.host_id,
            std::slice::from_ref(&old.operation_id),
            now + 1,
        )
        .unwrap();
    let reissued = store
        .reissue_expired_drain_stops(
            &session,
            &[certificate.host_id.clone()].into_iter().collect(),
            now + 1001,
        )
        .unwrap();
    assert_eq!(
        reissued.len(),
        1,
        "the expired planned drain Stop must be replaced"
    );
    let fresh = &reissued[0];
    assert_eq!(fresh.expired_operation_id, old.operation_id);
    assert_ne!(fresh.reissued_operation_id, old.operation_id);
    assert_eq!(fresh.deployment_id, fence.deployment_id);
    assert_eq!(fresh.deadline_ms, now + 2001);
    let old_state: (String, String) = store
        .conn
        .query_row(
            "SELECT state,error_code FROM operations WHERE id=?1",
            [&old.operation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(old_state, ("failed".into(), "expired".into()));
    let key = format!("drain-reissue:{}", old.operation_id);
    let receipt = store
        .ordinary_stop_command_receipt(
            &session,
            principal,
            &fence.deployment_id,
            fence.revision,
            &key,
            fresh.deadline_ms,
        )
        .unwrap()
        .unwrap();
    assert_eq!(receipt.operation_id, fresh.reissued_operation_id);
    assert_eq!(receipt.binding_id, old.binding_id);
    assert_desktop_stop_actor(
        &store,
        principal,
        &fence.deployment_id,
        &fresh.reissued_operation_id,
    );
}

/// ADR 0011 decision 1: a parking deployment is identified by its recipe and host,
/// exactly as a restart-only one is. It used to require a qualification catalog
/// entry, which no real engine could produce and which nothing read when parking.
#[test]
fn a_parking_deployment_gets_a_declared_identity() {
    let (config, mut host) = fixture();
    // `deep` does not need a distinct domain (ADR 0010 decision 5 only refuses
    // `host_backed` on a unified one), but a distinct domain keeps this fixture
    // unambiguous about which tier is under test.
    host["resource_policy"]["domains"]["unified"]["memory"] = json!("distinct");
    let effective = resolve_effective(&config, &host).unwrap();
    assert_eq!(effective.residency, Residency::Deep);

    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let observations = vec![MemoryObservation {
        outside_processes: None,
        domain: "unified".into(),
        capacity_bytes: 64 << 30,
        available_bytes: 60 << 30,
        sampled_at_ms: 1,
    }];
    store
        .import_resource_policy(&session, &effective.host, &observations, 1)
        .unwrap();
    let body = json!({"config": config}).to_string();
    let receipt = store
        .create_stopped_managed_configuration(&session, "principal", "key", &body, &host, 10)
        .unwrap();
    let fence = DeploymentFence {
        deployment_id: receipt.deployment_id.clone(),
        revision: receipt.revision,
        generation: receipt.generation,
    };

    // ADR 0011: there is no catalog to consult. A parking deployment gets its
    // binding from the ordinary path alone.
    store
        .accept_start(&session, &fence, 100, 100_100)
        .expect("a parking deployment must get a binding");

    let binding_json: String = store
        .conn
        .query_row(
            "SELECT binding_json FROM runtime_bindings WHERE deployment_id=?1",
            [&receipt.deployment_id],
            |r| r.get(0),
        )
        .unwrap();
    let binding: BindingDto = decode(&binding_json).unwrap();
    assert!(
        binding.identity_id.starts_with("declared:"),
        "expected a declared identity, got {}",
        binding.identity_id
    );
    // `DeclaredBindingV1::kind` is `&'static str`, so it is only ever serialized,
    // never deserialized back through the crate's `decode` helper (which requires
    // `DeserializeOwned`); read the payload as a `Value` instead to check the
    // residency it recorded.
    let descriptor: Value = serde_json::from_str(&binding.payload).unwrap();
    assert_eq!(descriptor["residency"], "deep");
}

pub(super) fn identity(role: &str, pid: u32) -> ProcessIdentity {
    ProcessIdentity {
        role: role.into(),
        pid,
        boot_id: "boot-1".into(),
        start_ticks: 1,
    }
}

/// An ordinary managed deployment, accepted and armed, ready for its owned
/// launch to be recorded. Mirrors `a_parking_deployment_gets_a_declared_identity`'s
/// setup one step further: through `arm_step` and `initialize_execution`.
pub(super) fn armed_ordinary() -> (
    Store,
    CoordinatorSession,
    DeploymentFence,
    StepExecutionContext,
) {
    let (config, host) = fixture();
    armed_ordinary_in(Store::open_in_memory().unwrap(), config, host)
}

fn armed_ordinary_in(
    store: Store,
    config: Value,
    host: Value,
) -> (
    Store,
    CoordinatorSession,
    DeploymentFence,
    StepExecutionContext,
) {
    let effective = resolve_effective(&config, &host).unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let observations = vec![MemoryObservation {
        outside_processes: None,
        domain: "unified".into(),
        capacity_bytes: 64 << 30,
        available_bytes: 60 << 30,
        sampled_at_ms: 1,
    }];
    store
        .import_resource_policy(&session, &effective.host, &observations, 1)
        .unwrap();
    let body = json!({"config": config}).to_string();
    let receipt = store
        .create_stopped_managed_configuration(&session, "principal", "key", &body, &host, 10)
        .unwrap();
    let fence = DeploymentFence {
        deployment_id: receipt.deployment_id.clone(),
        revision: receipt.revision,
        generation: receipt.generation,
    };
    let accepted = store.accept_start(&session, &fence, 100, 100_100).unwrap();
    let policy = store
        .resource_policy(&effective.host.name)
        .unwrap()
        .unwrap();
    let limits: Vec<_> = policy
        .controls
        .domains
        .iter()
        .map(|(domain, d)| MemoryLimit {
            domain: domain.clone(),
            managed_bytes: d.managed_limit,
            free_reserve_bytes: d.free_reserve,
            reserve_absorbs_unmanaged: d.memory == keystone_config::effective::DomainMemory::Device,
            host_kv_bytes: d.host_kv_limit,
            parked_bytes: d.parked_limit,
        })
        .collect();
    let context = AdmissionContext::new(
        &observations,
        &limits,
        100,
        policy.controls.observation_ttl_ms,
        policy.controls.max_parked as usize,
    );
    store
        .arm_step(&session, &accepted.step_id, context)
        .unwrap();
    let execution = store
        .initialize_execution(&session, &accepted.step_id)
        .unwrap();
    (store, session, fence, execution)
}

/// Spec §3: the durable launcher records the API identity before the engine runs.
/// Recording the completed launch must accept that, and only that, prior content.
// T15
#[test]
fn record_launch_accepts_the_api_identity_the_association_wrote() {
    let (store, session, fence, execution) = armed_ordinary();
    let api = identity("api", 10);
    let worker0 = identity("worker-0", 11);
    store
        .record_launch_identity(&session, &fence, &execution.binding_id, &api)
        .unwrap();
    let receipt = OwnedLaunchReceipt {
        binding_id: execution.binding_id.clone(),
        incarnation: execution.incarnation.clone(),
        identities: vec![api, worker0],
        observed_at_ms: execution.issued_at_ms,
        receipt: "vllm ready".into(),
    };
    store
        .record_owned_launch(
            &session,
            &execution.token.step_id,
            &receipt,
            execution.issued_at_ms,
        )
        .unwrap();
}

/// A binding holding a different identity than the receipt's API process is refused.
// T15
#[test]
fn record_launch_refuses_a_mismatched_prior_identity() {
    let (store, session, fence, execution) = armed_ordinary();
    store
        .record_launch_identity(
            &session,
            &fence,
            &execution.binding_id,
            &identity("api", 999),
        )
        .unwrap();
    let receipt = OwnedLaunchReceipt {
        binding_id: execution.binding_id.clone(),
        incarnation: execution.incarnation.clone(),
        identities: vec![identity("api", 7), identity("worker-0", 8)],
        observed_at_ms: execution.issued_at_ms,
        receipt: "vllm ready".into(),
    };
    assert!(matches!(
        store.record_owned_launch(
            &session,
            &execution.token.step_id,
            &receipt,
            execution.issued_at_ms
        ),
        Err(LifecycleError::Conflict)
    ));
}

/// Spec §4: a tensor-parallel launch has several workers. The store accepts api plus
/// worker-0..worker-N, and (ADR 0023 §6) the api process alone, as TensorFold
/// serves from one process; the engines with workers check them in their adapters.
// T16 T41
#[test]
fn canonical_members_accepts_many_workers_or_the_api_alone() {
    let api = identity("api", 10);
    let w0 = identity("worker-0", 11);
    let w1 = identity("worker-1", 12);
    assert!(canonical_members(&[api.clone(), w0.clone(), w1.clone()]).is_ok());
    assert_eq!(
        canonical_members(std::slice::from_ref(&api)).unwrap(),
        vec![api.clone()]
    );
    assert!(
        canonical_members(std::slice::from_ref(&w0)).is_err(),
        "a launch has an api"
    );
    assert!(
        canonical_members(&[api, identity("worker-1", 12)]).is_err(),
        "workers are contiguous from 0"
    );
}

/// ADR 0027: a launch records its helpers (processes its own processes did not
/// start directly) beside its workers. They are named apart, so a helper that
/// exited leaves a gap in their numbering and the set is still the launch's;
/// a group of an api and helpers alone, or a helper role without a number, is
/// not.
#[test]
fn canonical_members_accept_helpers_with_gaps_beside_the_workers() {
    let api = identity("api", 10);
    let w0 = identity("worker-0", 11);
    let h0 = identity("helper-0", 12);
    let h3 = identity("helper-3", 15);
    assert!(canonical_members(&[api.clone(), w0.clone(), h0.clone(), h3.clone()]).is_ok());
    assert!(
        canonical_members(&[api.clone(), w0.clone(), h3]).is_ok(),
        "helpers may be gone"
    );
    assert!(
        canonical_members(&[api.clone(), identity("helper-", 13), w0]).is_err(),
        "a helper role names its number"
    );
    assert!(
        canonical_members(&[api, h0]).is_err(),
        "helpers never stand in for the engine's workers"
    );
}

/// ADR 0035 §6: a launch on several GPUs records its rank processes that are
/// neither `api` nor a worker as `rank-N`, beside its workers and helpers;
/// a rank role without a number, or past 63, is not one.
// T46
#[test]
fn canonical_members_accept_rank_processes() {
    let api = identity("api", 10);
    let w0 = identity("worker-0", 11);
    let r0 = identity("rank-0", 12);
    let r1 = identity("rank-1", 13);
    let h0 = identity("helper-0", 14);
    assert!(canonical_members(&[api.clone(), w0.clone(), r0.clone(), r1.clone(), h0]).is_ok());
    assert!(canonical_members(&[api.clone(), w0.clone(), r1.clone()]).is_ok());
    assert!(canonical_members(&[api.clone(), w0.clone(), identity("rank-", 15)]).is_err());
    assert!(canonical_members(&[api, w0, identity("rank-64", 15)]).is_err());
}

fn llamacpp_placement_settings() -> Vec<(&'static str, Value)> {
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

fn llamacpp_stored_fixture() -> (Value, Value) {
    let (mut config, mut host) = fixture();
    config["residency"] = json!("restart_only");
    config["engine_config"]["context_length"] = json!(8192);
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("llamacpp");
    profile["build_fingerprint"] = json!("0.6.0+d812350");
    profile["args"] = json!([]);
    profile["security"]["deep_park"] = json!("disabled");
    (config, host)
}

fn llamacpp_stored_observations() -> Vec<MemoryObservation> {
    vec![MemoryObservation {
        outside_processes: None,
        domain: "unified".into(),
        capacity_bytes: 64 << 30,
        available_bytes: 60 << 30,
        sampled_at_ms: 100,
    }]
}

fn llamacpp_stored_gguf() -> keystone_domain::gguf::GgufFacts {
    use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvShape};

    GgufFacts {
        weights_bytes: 0,
        training_context: Some(32768),
        kv: GgufKv::Attention(GgufKvShape {
            layers: 32,
            k_values: 32 * 8 * 128,
            v_values: 32 * 8 * 128,
            v_values_padded: 32 * 8 * 128,
        }),
    }
}

fn measure_stored_llamacpp(
    store: &Store,
    session: &CoordinatorSession,
    deployment: &str,
    revision: i64,
    now: i64,
) {
    let digest = format!("sha256:{}", "a".repeat(64));
    assert!(matches!(
        store
            .record_checkpoint_measurement(
                session,
                deployment,
                revision,
                "lab",
                &digest,
                0,
                None,
                None,
                keystone_config::effective::DigestProvenance::Measured,
                None,
                Some(llamacpp_stored_gguf()),
                None,
                None,
                now,
            )
            .unwrap(),
        crate::checkpoint_digests::RecordOutcome::Recorded { .. }
    ));
}

/// ADR 0014 §7: reproduce state accepted before the upgrade without using
/// today's new-candidate parser to construct the historical placement.
fn freeze_accepted_llamacpp(
    store: &Store,
    session: &CoordinatorSession,
    host: &Value,
    name: &str,
    placement: &Value,
) -> (DeploymentFence, Value, EffectiveDeployment) {
    use keystone_config::effective::{resolve_effective_with_checkpoint, CheckpointFacts};

    let (mut config, _) = llamacpp_stored_fixture();
    config["name"] = json!(name);
    config["routes"] = json!([name]);
    let receipt = store
        .create_stopped_managed_configuration(
            session,
            "principal",
            name,
            &json!({"config": config}).to_string(),
            host,
            100,
        )
        .unwrap();
    measure_stored_llamacpp(
        store,
        session,
        &receipt.deployment_id,
        receipt.revision,
        100,
    );
    for (key, value) in placement.as_object().unwrap() {
        config["engine_config"][key] = value.clone();
    }
    if placement.get("extra_args").is_some() {
        config["engine_config"]["accept_extra_args"] = json!(true);
    }
    let effective = resolve_effective_with_checkpoint(
        &config,
        host,
        CheckpointFacts {
            weights_bytes: Some(0),
            gguf: Some(llamacpp_stored_gguf()),
            accepted_revision: true,
            ..CheckpointFacts::default()
        },
    )
    .unwrap();
    let frozen = serde_json::to_string(&effective).unwrap();
    store
        .conn
        .execute(
            "UPDATE effective_revisions SET effective_json=?2,fingerprint=?3 WHERE deployment_id=?1",
            params![receipt.deployment_id, frozen, effective.recipe_fingerprint],
        )
        .unwrap();
    assert_eq!(
        store
            .conn
            .execute(
                "UPDATE host_effective_revisions SET effective_json=?2,fingerprint=?3,source_json=?4 WHERE deployment_id=?1",
                params![receipt.deployment_id, frozen, effective.recipe_fingerprint, config.to_string()],
            )
            .unwrap(),
        1
    );
    store
        .conn
        .execute(
            "UPDATE managed_configuration_sources SET config_json=?2 WHERE deployment_id=?1",
            params![receipt.deployment_id, config.to_string()],
        )
        .unwrap();
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    crate::managed_configuration::reseal_migrated_receipt(
        &tx,
        &receipt.deployment_id,
        receipt.revision,
        &frozen,
        Some(&config),
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    (
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        },
        config,
        effective,
    )
}

// T42 T14 T10 T15 T24 T32 T33: ADR 0029 §9 and ADR 0014 §7 keep accepted
// placement with declared budgets readable, launchable and replaceable. SPEC
// §13.2 still requires verified cleanup; restart-only park stays Unsupported.
#[test]
fn accepted_llamacpp_placements_keep_source_start_stop_cleanup_and_replace() {
    use keystone_domain::completion::CleanupEvidence;

    for (name, placement) in llamacpp_placement_settings() {
        let (_, host) = llamacpp_stored_fixture();
        let policy = keystone_config::effective::normalize_host_policy(&host).unwrap();
        let store = Store::open_in_memory().unwrap();
        let session = store.begin_coordinator_session().unwrap();
        let observations = llamacpp_stored_observations();
        store
            .import_resource_policy(&session, &policy, &observations, 100)
            .unwrap();
        let (fence, mut config, frozen) =
            freeze_accepted_llamacpp(&store, &session, &host, name, &placement);
        let id = &fence.deployment_id;
        // ADR 0019 §7: exercise the stored per-device source as well as
        // canonical and per-host sources, not launch's fallback branch.
        store
            .conn
            .execute(
                "INSERT INTO host_device_effective_revisions(deployment_id,revision,host_id,device,effective_json,fingerprint,source_json)
                 SELECT deployment_id,revision,host_id,'gpu0',effective_json,fingerprint,source_json
                   FROM host_effective_revisions WHERE deployment_id=?1",
                [id],
            )
            .unwrap();
        for source in [
            store.managed_configuration_source(id, 1),
            store.host_configuration_source(id, 1, "lab"),
            store.launch_configuration_source(id, 1, "lab", Some("gpu0")),
        ] {
            assert_eq!(source.unwrap().unwrap(), config, "{name}");
        }
        let accepted = store
            .accept_scoped_start_command(
                &session,
                "principal",
                id,
                placement::StartScope::OnDemand,
                1,
                "start",
                100,
                100_100,
                None,
            )
            .unwrap();
        let work = store.next_initialize(&session).unwrap().unwrap();
        assert_eq!(work.effective(), &frozen, "{name}");
        assert_eq!(work.step_id(), accepted.step_id());
        let policy = store.resource_policy("lab").unwrap().unwrap();
        let limits: Vec<_> = policy
            .controls
            .domains
            .iter()
            .map(|(domain, d)| MemoryLimit {
                domain: domain.clone(),
                managed_bytes: d.managed_limit,
                free_reserve_bytes: d.free_reserve,
                reserve_absorbs_unmanaged: d.memory
                    == keystone_config::effective::DomainMemory::Device,
                host_kv_bytes: d.host_kv_limit,
                parked_bytes: d.parked_limit,
            })
            .collect();
        store
            .arm_step(
                &session,
                accepted.step_id(),
                AdmissionContext::new(&observations, &limits, 100, 2_000, 16),
            )
            .unwrap();
        let execution = store
            .initialize_execution(&session, accepted.step_id())
            .unwrap();
        let identities = vec![identity("api", 10)];
        store
            .record_owned_launch(
                &session,
                accepted.step_id(),
                &OwnedLaunchReceipt {
                    binding_id: execution.binding_id.clone(),
                    incarnation: execution.incarnation.clone(),
                    identities: identities.clone(),
                    observed_at_ms: 100,
                    receipt: "scripted llama.cpp ready".into(),
                },
                100,
            )
            .unwrap();
        store
            .complete_step(
                &session,
                accepted.step_id(),
                &CompletionEvidence {
                    token: execution.token.clone(),
                    identities: identities.clone(),
                    observed_at_ms: 100,
                    control_receipt: Some("scripted llama.cpp ready".into()),
                    milestones: park::ResidencyKind::Restore.facts().to_vec(),
                },
                100,
                2_000,
            )
            .unwrap();
        assert!(matches!(
            store.accept_park_command(&session, "principal", id, 1, "park", 101, 60_101),
            Err(LifecycleError::Unsupported)
        ));
        assert_eq!(store.instance_stop_window_ms(id, 0).unwrap(), Some(300_000));
        let stop = store
            .accept_administrative_stop_command(&session, "principal", id, 1, "stop", 102, 50_102)
            .unwrap();
        let (_, cleanup) = store
            .arm_ordinary_cleanup_with_context(&session, &stop.step_id, 103)
            .unwrap();
        assert_eq!(cleanup.unwrap().identities, identities, "{name}");
        store
            .complete_cleanup(
                &session,
                &stop.step_id,
                &CleanupEvidence {
                    binding_id: execution.binding_id,
                    incarnation: execution.incarnation,
                    identities,
                    observed_at_ms: 104,
                    receipt: "every recorded process gone".into(),
                },
                104,
                2_000,
            )
            .unwrap();
        assert!(
            store.resource_snapshot().unwrap().owners.is_empty(),
            "{name}"
        );

        // B1: changing only the context must not invalidate a prior placement.
        config["engine_config"]["context_length"] = json!(4096);
        let replacement = store
            .replace_stopped_managed_configuration(
                &session,
                "principal",
                "replace",
                id,
                &json!({"config": config, "expected_revision": 1}).to_string(),
                &host,
                105,
            )
            .unwrap();
        assert_eq!(replacement.revision, 2, "{name}");
        assert_eq!(
            store.managed_configuration_source(id, 2).unwrap().unwrap(),
            config,
            "{name}"
        );
        measure_stored_llamacpp(&store, &session, id, 2, 106);
        store
            .accept_scoped_start_command(
                &session,
                "principal",
                id,
                placement::StartScope::OnDemand,
                2,
                "replacement-start",
                107,
                100_107,
                None,
            )
            .unwrap();
        let historical: String = store
            .conn
            .query_row(
                "SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            decode_effective_snapshot(&historical).unwrap(),
            frozen,
            "{name}"
        );
    }
}

// T42 T26 T33: ADR 0019's generated-policy boot migration scans every
// non-deleted snapshot. One historical placement must not prevent standalone
// startup, resizing its source, or keeping an unrelated deployment usable.
#[test]
fn accepted_llamacpp_placements_do_not_block_standalone_policy_migration() {
    use crate::resource_policy::GeneratedPolicyMigration;

    let (_, mut host) = llamacpp_stored_fixture();
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let policy = keystone_config::effective::normalize_host_policy(&host).unwrap();
    let mut observations = llamacpp_stored_observations();
    store
        .import_resource_policy(&session, &policy, &observations, 100)
        .unwrap();
    let (unrelated, source, _) =
        freeze_accepted_llamacpp(&store, &session, &host, "unrelated", &json!({}));
    for (name, placement) in llamacpp_placement_settings() {
        freeze_accepted_llamacpp(&store, &session, &host, name, &placement);
    }
    let before = store.resource_snapshot().unwrap();
    assert_eq!(
        store
            .migrate_generated_resource_policy(&session, &policy, &observations, 100)
            .unwrap(),
        GeneratedPolicyMigration::NotNeeded
    );
    // Standalone runs this scan even when the generated shape is unchanged.
    assert!(store
        .deployments_resolved_elsewhere("lab")
        .unwrap()
        .is_empty());
    assert_eq!(store.resource_snapshot().unwrap(), before);

    host["resource_policy"]["domains"]["system"] =
        json!({"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB"});
    let next = keystone_config::effective::normalize_host_policy(&host).unwrap();
    observations.push(MemoryObservation {
        domain: "system".into(),
        ..observations[0].clone()
    });
    assert!(matches!(
        store
            .migrate_generated_resource_policy(&session, &next, &observations, 100)
            .unwrap(),
        GeneratedPolicyMigration::Migrated { revision: 2, .. }
    ));
    let stale = store.deployments_resolved_elsewhere("lab").unwrap();
    assert_eq!(stale.len(), 8);
    let targets = [crate::managed_configuration::HostTarget {
        host_id: "lab".into(),
        host_name: "lab".into(),
        scoped: false,
        trusted_host: host.clone(),
        observations: observations.clone(),
    }];
    for stale in stale {
        store
            .resize_managed_configuration_for_policy(
                &session,
                "principal",
                &format!("resize-{}", stale.name),
                &stale.deployment_id,
                stale.revision,
                &targets,
                101,
            )
            .unwrap();
        measure_stored_llamacpp(&store, &session, &stale.deployment_id, 2, 101);
    }
    assert!(store
        .deployments_resolved_elsewhere("lab")
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .managed_configuration_source(&unrelated.deployment_id, 2)
            .unwrap()
            .unwrap(),
        source
    );
    assert!(store.resource_snapshot().unwrap().owners.is_empty());
    store
        .accept_scoped_start_command(
            &session,
            "principal",
            &unrelated.deployment_id,
            placement::StartScope::OnDemand,
            2,
            "unrelated-start",
            102,
            100_102,
            None,
        )
        .unwrap();
}

// T42 T14 T10 T26 T33: ADR 0014 §7 retains a provisional snapshot after a
// failed measurement. ADR 0019's standalone boot scan must still read it, and
// SPEC §6.3 permits stopping it without inventing launch or cleanup evidence.
#[test]
fn accepted_llamacpp_placements_pending_without_a_budget_keep_migration_and_stop() {
    use keystone_config::effective::{resolve_effective_with_checkpoint, CheckpointFacts};
    use keystone_domain::gguf::GgufFacts;

    for failed_measurement in [false, true] {
        let (mut config, mut host) = llamacpp_stored_fixture();
        config.as_object_mut().unwrap().remove("resources");
        config["engine_config"]
            .as_object_mut()
            .unwrap()
            .remove("memory");
        let store = Store::open_in_memory().unwrap();
        let session = store.begin_coordinator_session().unwrap();
        let policy = keystone_config::effective::normalize_host_policy(&host).unwrap();
        let mut observations = llamacpp_stored_observations();
        store
            .import_resource_policy(&session, &policy, &observations, 100)
            .unwrap();
        // Accept the ordinary pending-header fixture, then freeze the
        // placement its previous server accepted under the old rules.
        let receipt = store
            .create_stopped_managed_configuration(
                &session,
                "principal",
                "provisional",
                &json!({"config": config}).to_string(),
                &host,
                100,
            )
            .unwrap();
        config["engine_config"]["extra_args"] = json!(["--no-kv-offload"]);
        config["engine_config"]["accept_extra_args"] = json!(true);
        let frozen = resolve_effective_with_checkpoint(
            &config,
            &host,
            CheckpointFacts {
                weights_bytes: Some(0),
                gguf: Some(GgufFacts::PENDING),
                accepted_revision: true,
                ..CheckpointFacts::default()
            },
        )
        .unwrap();
        let raw = serde_json::to_string(&frozen).unwrap();
        let id = &receipt.deployment_id;
        store
            .conn
            .execute(
                "UPDATE effective_revisions SET effective_json=?2,fingerprint=?3 WHERE deployment_id=?1",
                params![id, raw, frozen.recipe_fingerprint],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE host_effective_revisions SET effective_json=?2,fingerprint=?3,source_json=?4 WHERE deployment_id=?1",
                params![id, raw, frozen.recipe_fingerprint, config.to_string()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE managed_configuration_sources SET config_json=?2 WHERE deployment_id=?1",
                params![id, config.to_string()],
            )
            .unwrap();
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
        crate::managed_configuration::reseal_migrated_receipt(
            &tx,
            id,
            1,
            &raw,
            Some(&config),
            None,
        )
        .unwrap();
        tx.commit().unwrap();
        if failed_measurement {
            // The old no-budget placement can fail sizing without making
            // its still-current pending-header snapshot corrupt.
            assert_eq!(
                store
                    .record_checkpoint_measurement(
                        &session,
                        id,
                        1,
                        "lab",
                        &format!("sha256:{}", "a".repeat(64)),
                        0,
                        None,
                        None,
                        keystone_config::effective::DigestProvenance::Measured,
                        None,
                        Some(llamacpp_stored_gguf()),
                        None,
                        None,
                        101,
                    )
                    .unwrap(),
                crate::checkpoint_digests::RecordOutcome::Unusable
            );
            assert!(matches!(
                store.check_start_materialization(id, 1),
                Err(LifecycleError::CheckpointUnusableConfig(_))
            ));
        } else {
            assert!(matches!(
                store.check_start_materialization(id, 1),
                Err(LifecycleError::CheckpointDigestPending)
            ));
        }
        let activation = store.accept_scoped_start_command(
            &session,
            "principal",
            id,
            placement::StartScope::OnDemand,
            1,
            "provisional-start",
            102,
            100_102,
            None,
        );
        if failed_measurement {
            assert!(matches!(
                activation,
                Err(LifecycleError::CheckpointUnusableConfig(_))
            ));
        } else {
            assert!(matches!(
                activation,
                Err(LifecycleError::CheckpointDigestPending)
            ));
        }
        for source in [
            store.managed_configuration_source(id, 1),
            store.host_configuration_source(id, 1, "lab"),
        ] {
            assert_eq!(source.unwrap().unwrap(), config);
        }
        assert_eq!(
            store
                .migrate_generated_resource_policy(&session, &policy, &observations, 102)
                .unwrap(),
            crate::resource_policy::GeneratedPolicyMigration::NotNeeded
        );
        assert!(store
            .deployments_resolved_elsewhere("lab")
            .unwrap()
            .is_empty());
        host["resource_policy"]["domains"]["system"] =
            json!({"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB"});
        let changed = keystone_config::effective::normalize_host_policy(&host).unwrap();
        observations.push(MemoryObservation {
            domain: "system".into(),
            ..observations[0].clone()
        });
        assert!(matches!(
            store
                .migrate_generated_resource_policy(&session, &changed, &observations, 102)
                .unwrap(),
            crate::resource_policy::GeneratedPolicyMigration::Migrated { revision: 2, .. }
        ));
        let stale = store.deployments_resolved_elsewhere("lab").unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].deployment_id, *id);
        assert_eq!(stale[0].config.as_ref(), Some(&config));
        // Policy migration is trusted accepted-state maintenance, not a
        // blanket exemption for an ordinary user replacement.
        assert!(matches!(
            store.replace_stopped_managed_configuration(
                &session,
                "principal",
                "ordinary-replace",
                id,
                &json!({"config": config, "expected_revision": 1}).to_string(),
                &host,
                103,
            ),
            Err(crate::managed_configuration::ManagedConfigurationError::Rejected(error))
                if error.code == keystone_config::ConfigErrorCode::LlamacppSplitMemoryUnsupported
        ));
        store
            .accept_administrative_stop_command(&session, "principal", id, 1, "stop", 103, 50_103)
            .unwrap();
        let state: (String, bool) = store
            .conn
            .query_row(
                "SELECT desired_state,admin_stopped FROM deployments WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, ("stopped".into(), true));
        assert!(store.resource_snapshot().unwrap().owners.is_empty());
        let retained: String = store
            .conn
            .query_row(
                "SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, raw);
        assert_eq!(decode_effective_snapshot(&retained).unwrap(), frozen);
        let targets = [crate::managed_configuration::HostTarget {
            host_id: "lab".into(),
            host_name: "lab".into(),
            scoped: false,
            trusted_host: host.clone(),
            observations: observations.clone(),
        }];
        let resized = store
            .resize_managed_configuration_for_policy(
                &session,
                "principal",
                "policy-resize",
                id,
                1,
                &targets,
                104,
            )
            .unwrap();
        assert_eq!(resized.revision, 2);
        assert_eq!(
            store.managed_configuration_source(id, 2).unwrap().as_ref(),
            Some(&config)
        );
        assert!(store
            .deployments_resolved_elsewhere("lab")
            .unwrap()
            .is_empty());
        let checkpoint = store.checkpoint_digest(id, 2).unwrap().unwrap();
        assert_eq!(
            checkpoint.state,
            crate::checkpoint_digests::DigestState::Pending
        );
        assert!(checkpoint.provisional);
        assert!(matches!(
            store.accept_scoped_start_command(
                &session,
                "principal",
                id,
                placement::StartScope::OnDemand,
                2,
                "resized-provisional-start",
                105,
                100_105,
                None,
            ),
            Err(LifecycleError::CheckpointDigestPending)
        ));
        assert!(store.resource_snapshot().unwrap().owners.is_empty());
    }
}

// T42 T14 T26: SPEC §7.2 and ADR 0029 §9. A layout that keeps its weights on
// the card keeps the whole-model discrete bound, with both the whole-model
// budget and custom-engine remedies in the stored message. Issue #337: a
// declared GPU and RAM budget with CPU weight offload holds the 17 GiB
// checkpoint in the two together. First measurement then records it, unless
// the KV cache is calculable and the remaining budget cannot hold it, which
// is refused by name.
#[test]
fn accepted_llamacpp_placements_with_declared_budget_keep_measurement_refusal_code() {
    const GIB: i64 = 1 << 30;

    for (name, placement, kv_only) in [
        (
            "cpu-tensor",
            json!({"extra_args": ["--override-tensor", "blk\\..*=CPU"], "accept_extra_args": true}),
            false,
        ),
        (
            "gpu-layers-positive",
            json!({"llamacpp": {"n_gpu_layers": 20}}),
            false,
        ),
        (
            "gpu-layers-kv-only",
            json!({"llamacpp": {"n_gpu_layers": 20}}),
            true,
        ),
    ] {
        let (mut config, mut host) = llamacpp_stored_fixture();
        host["resource_policy"]["domains"] = json!({
            "system": {"memory": "distinct", "managed_limit": "32GiB", "free_reserve": "8GiB"},
            "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "7GiB", "free_reserve": "1GiB"}
        });
        host["resource_policy"]["devices"]["gpu0"]["domain"] = json!("gpu0");
        config["resources"] = json!({"gpu": "7GiB", "ram": "12GiB"});
        config["engine_config"] = json!({"context_length": 8192});
        for (key, value) in placement.as_object().unwrap() {
            config["engine_config"][key] = value.clone();
        }
        if kv_only {
            config.as_object_mut().unwrap().remove("resources");
            config["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
        }
        let policy = keystone_config::effective::normalize_host_policy(&host).unwrap();
        let observations = [
            MemoryObservation {
                outside_processes: None,
                domain: "system".into(),
                capacity_bytes: 64 * GIB,
                available_bytes: 60 * GIB,
                sampled_at_ms: 100,
            },
            MemoryObservation {
                outside_processes: None,
                domain: "gpu0".into(),
                capacity_bytes: 8 * GIB,
                available_bytes: 8 * GIB,
                sampled_at_ms: 100,
            },
        ];
        let store = Store::open_in_memory().unwrap();
        let session = store.begin_coordinator_session().unwrap();
        store
            .import_resource_policy(&session, &policy, &observations, 100)
            .unwrap();
        let receipt = store
            .create_stopped_managed_configuration(
                &session,
                "principal",
                name,
                &json!({"config": config}).to_string(),
                &host,
                100,
            )
            .unwrap();
        let id = &receipt.deployment_id;
        assert!(store.checkpoint_digest(id, 1).unwrap().unwrap().provisional);
        let mut gguf = llamacpp_stored_gguf();
        gguf.weights_bytes = 17 * GIB;
        let outcome = store
            .record_checkpoint_measurement(
                &session,
                id,
                1,
                "lab",
                &format!("sha256:{}", "a".repeat(64)),
                17 * GIB,
                None,
                None,
                keystone_config::effective::DigestProvenance::Measured,
                None,
                Some(gguf),
                None,
                None,
                101,
            )
            .unwrap();
        if name == "gpu-layers-positive" {
            // Issue #337: 17 GiB of weights fit the declared 7 GiB of GPU and
            // 12 GiB of RAM together, and no KV cache bound is calculable.
            assert!(
                matches!(
                    outcome,
                    crate::checkpoint_digests::RecordOutcome::Recorded { weights_bytes, .. }
                        if weights_bytes == 17 * GIB
                ),
                "{name}: {outcome:?}"
            );
            continue;
        }
        assert_eq!(
            outcome,
            crate::checkpoint_digests::RecordOutcome::Unusable,
            "{name}"
        );
        let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
        assert_eq!(
            record.state,
            crate::checkpoint_digests::DigestState::Unusable
        );
        let diagnostic = record.diagnostic.unwrap();
        let expected: &[&str] = if kv_only {
            &[
                "Raise the GPU budget so it holds the whole model",
                "whole model",
                "keystone engine add --custom",
                "resources.gpu",
                "resources.ram",
            ]
        } else {
            &[
                "unsupported combination at `resources`",
                "4294967296-byte KV cache",
                "the declared budget leaves 2147483648 bytes for it",
            ]
        };
        for expected in expected {
            assert!(diagnostic.contains(expected), "{name}: {diagnostic}");
        }
        if kv_only {
            assert!(
                diagnostic.starts_with("insufficient_device_memory:"),
                "{diagnostic}"
            );
        }
        match store.accept_scoped_start_command(
            &session,
            "principal",
            id,
            placement::StartScope::OnDemand,
            1,
            "start-unusable",
            102,
            100_102,
            None,
        ) {
            Err(LifecycleError::CheckpointUnusable(reason)) if kv_only => {
                assert_eq!(reason, diagnostic, "{name}");
            }
            Err(LifecycleError::CheckpointUnusableConfig(reason)) if !kv_only => {
                assert_eq!(reason, diagnostic, "{name}");
            }
            other => panic!("{name}: expected measured configuration refusal, got {other:?}"),
        }
        assert!(store.resource_snapshot().unwrap().owners.is_empty());
    }
}

// T42 T26 T27 T33: SPEC §7.3 still validates a newly written policy revision.
// Preserving an accepted placement is not permission to copy a stronger Ready
// device claim into the ledger than Cold's admission checked.
#[test]
fn accepted_llamacpp_placements_policy_resize_keeps_new_device_coverage_rule() {
    use keystone_config::effective::{resolve_effective_with_checkpoint, CheckpointFacts};

    let (_, mut host) = llamacpp_stored_fixture();
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let policy = keystone_config::effective::normalize_host_policy(&host).unwrap();
    let mut observations = llamacpp_stored_observations();
    store
        .import_resource_policy(&session, &policy, &observations, 100)
        .unwrap();
    let (fence, mut config, _) = freeze_accepted_llamacpp(
        &store,
        &session,
        &host,
        "legacy-device-coverage",
        &json!({"extra_args": ["--no-kv-offload"]}),
    );
    // This revision predates the device-coverage rule: Ready still claims
    // gpu0, but Cold does not. Accepted snapshot decoding must retain it.
    config["resources"]["cold"]["devices"] = json!([]);
    let historical = resolve_effective_with_checkpoint(
        &config,
        &host,
        CheckpointFacts {
            weights_bytes: Some(0),
            gguf: Some(llamacpp_stored_gguf()),
            accepted_revision: true,
            ..CheckpointFacts::default()
        },
    )
    .unwrap();
    let raw = serde_json::to_string(&historical).unwrap();
    let id = &fence.deployment_id;
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "UPDATE effective_revisions SET effective_json=?2,fingerprint=?3 WHERE deployment_id=?1",
        params![id, raw, historical.recipe_fingerprint],
    )
    .unwrap();
    tx.execute(
        "UPDATE host_effective_revisions SET effective_json=?2,fingerprint=?3,source_json=?4 WHERE deployment_id=?1",
        params![id, raw, historical.recipe_fingerprint, config.to_string()],
    )
    .unwrap();
    tx.execute(
        "UPDATE managed_configuration_sources SET config_json=?2 WHERE deployment_id=?1",
        params![id, config.to_string()],
    )
    .unwrap();
    crate::managed_configuration::reseal_migrated_receipt(&tx, id, 1, &raw, Some(&config), None)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(decode_effective_snapshot(&raw).unwrap(), historical);

    host["resource_policy"]["domains"]["system"] =
        json!({"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB"});
    let changed = keystone_config::effective::normalize_host_policy(&host).unwrap();
    observations.push(MemoryObservation {
        domain: "system".into(),
        ..observations[0].clone()
    });
    assert!(matches!(
        store
            .migrate_generated_resource_policy(&session, &changed, &observations, 101)
            .unwrap(),
        crate::resource_policy::GeneratedPolicyMigration::Migrated { revision: 2, .. }
    ));
    let targets = [crate::managed_configuration::HostTarget {
        host_id: "lab".into(),
        host_name: "lab".into(),
        scoped: false,
        trusted_host: host,
        observations,
    }];
    match store.resize_managed_configuration_for_policy(
        &session,
        "principal",
        "policy-resize",
        id,
        1,
        &targets,
        102,
    ) {
        Err(crate::managed_configuration::ManagedConfigurationError::Rejected(error)) => {
            assert_eq!(
                error.code,
                keystone_config::ConfigErrorCode::UnsupportedCombination
            );
            assert_eq!(error.path, "resources.devices");
            assert!(
                error.detail.contains("does not claim as strongly"),
                "{error}"
            );
        }
        other => panic!("expected new revision device-coverage refusal, got {other:?}"),
    }
    assert_eq!(store.current_revision(id).unwrap(), Some(1));
    assert_eq!(
        store.deployments_resolved_elsewhere("lab").unwrap().len(),
        1
    );
    assert!(store.resource_snapshot().unwrap().owners.is_empty());
}

#[test]
fn unarmed_stop_rejects_undispatched_group_plan_owned_by_another_operation() {
    let (store, session, deployment, revision) = desktop_command_store();
    let principal = "desktop:01BX5ZZKBKACTAV9WEVGEMMVRZ";
    let start = store
        .accept_start_command(
            &session,
            principal,
            &deployment,
            revision,
            "start",
            100,
            100_100,
        )
        .unwrap();
    let gen = start.generation();
    let start_op = start.operation_id();
    let foreign_op = ulid::Ulid::new().to_string();
    let owner0 = crate::groups::member_owner_id(&deployment, 0, 0);
    let owner1 = crate::groups::member_owner_id(&deployment, 0, 1);
    let footprint =
        r#"{"version":1,"phase":"cold","allocations":[["host-a/system",1024,0]],"devices":[]}"#;

    // Seed an active, undispatched group plan at the predecessor's generation
    // whose resource grants belong to a different operation (`foreign_op`),
    // while the predecessor operation itself has zero grants.
    let foreign_req0 =
        serde_json::to_string(&(&deployment, &foreign_op, revision, gen, 1u64, footprint)).unwrap();
    let foreign_req1 =
        serde_json::to_string(&(&deployment, &foreign_op, revision, gen, 2u64, footprint)).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO operations(id,deployment_id,kind,state) VALUES(?1,?2,'initialize','running')",
            params![foreign_op, deployment],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO group_plans(deployment_id,instance_index,generation,plan_json,rendezvous_host,rendezvous_port,state)
             VALUES(?1,0,?2,'{}','host-a',25000,'active')",
            params![deployment, gen],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO group_members(deployment_id,instance_index,generation,rank,host_id,owner_id,state,dispatched)
             VALUES(?1,0,?2,0,'host-a',?3,'reserved',0),(?1,0,?2,1,'host-b',?4,'reserved',0)",
            params![deployment, gen, owner0, owner1],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO resource_owners(owner_id,footprint_json,deployment_id,instance_index,member_rank)
             VALUES(?1,?2,?3,0,0),(?4,?2,?3,0,1)",
            params![owner0, footprint, deployment, owner1],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO resource_grants(id,deployment_id,operation_id,request_json,committed_epoch)
             VALUES('g-foreign-0',?1,?2,?3,10),('g-foreign-1',?1,?2,?4,11)",
            params![deployment, foreign_op, foreign_req0, foreign_req1],
        )
        .unwrap();

    // Unarmed Stop acceptance MUST refuse because another operation owns the
    // active undispatched plan's grants.
    let refused = store.accept_administrative_stop_command(
        &session,
        principal,
        &deployment,
        revision,
        "stop-foreign",
        101,
        100_101,
    );
    assert!(
        matches!(refused, Err(LifecycleError::Conflict)),
        "expected Conflict when another operation owns the active plan's grants, got {refused:?}"
    );

    // Reassign both grants to the predecessor Initialize operation: now the
    // predecessor owns every member's grant and unarmed Stop accepts and
    // settles the undispatched plan cleanly.
    let owned_req0 =
        serde_json::to_string(&(&deployment, start_op, revision, gen, 1u64, footprint)).unwrap();
    let owned_req1 =
        serde_json::to_string(&(&deployment, start_op, revision, gen, 2u64, footprint)).unwrap();
    store
        .conn
        .execute(
            "UPDATE resource_grants SET operation_id=?1, request_json=?2 WHERE id='g-foreign-0'",
            params![start_op, owned_req0],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE resource_grants SET operation_id=?1, request_json=?2 WHERE id='g-foreign-1'",
            params![start_op, owned_req1],
        )
        .unwrap();

    let stop = store
        .accept_administrative_stop_command(
            &session,
            principal,
            &deployment,
            revision,
            "stop-owned",
            102,
            100_102,
        )
        .unwrap();
    assert!(store
        .complete_unarmed_stop(&session, &stop.step_id)
        .unwrap());
    assert!(store.resource_snapshot().unwrap().owners.is_empty());
}
