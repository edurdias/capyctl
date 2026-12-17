use super::*;
use crate::lifecycle::DeploymentFence;
use crate::managed_configuration::ManagedConfigurationReceipt;
use crate::Store;
use serde_json::{json, Value};

const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const OTHER: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn setup() -> (Store, CoordinatorSession, Value, Value) {
    let value: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let (config, host) = (value["deployment"].clone(), value["host"].clone());
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let effective = keystone_config::effective::resolve_effective(&config, &host).unwrap();
    store
        .import_resource_policy(
            &session,
            &effective.host,
            &[keystone_domain::resources::MemoryObservation {
                outside_processes: None,
                domain: "unified".into(),
                capacity_bytes: 64 << 30,
                available_bytes: 60 << 30,
                sampled_at_ms: 1,
            }],
            1,
        )
        .unwrap();
    (store, session, config, host)
}

fn deploy(
    store: &Store,
    session: &CoordinatorSession,
    key: &str,
    config: &Value,
    host: &Value,
) -> ManagedConfigurationReceipt {
    store
        .create_stopped_managed_configuration(
            session,
            "p",
            key,
            &json!({"config": config}).to_string(),
            host,
            1,
        )
        .unwrap()
}

fn fence(receipt: &ManagedConfigurationReceipt) -> DeploymentFence {
    DeploymentFence {
        deployment_id: receipt.deployment_id.clone(),
        revision: receipt.revision,
        generation: receipt.generation,
    }
}

fn frozen_memory(store: &Store, receipt: &ManagedConfigurationReceipt) -> Value {
    let raw: String = store
        .conn
        .query_row(
            "SELECT effective_json FROM effective_revisions WHERE deployment_id=?1 AND revision=?2",
            params![receipt.deployment_id, receipt.revision],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str::<Value>(&raw).unwrap()["engine_config"]["memory"].clone()
}

// T14: every accepted revision starts pending and status says so; a declared
// memory request activates on first placement without waiting.
#[test]
fn an_accepted_revision_is_pending_until_a_host_measures_it() {
    let (store, session, config, host) = setup();
    let receipt = deploy(&store, &session, "k", &config, &host);
    let record = store
        .checkpoint_digest(&receipt.deployment_id, receipt.revision)
        .unwrap()
        .unwrap();
    assert_eq!(record.state, DigestState::Pending);
    assert!(!record.provisional);
    // `sha256:model` is a label, not a digest: it expects nothing.
    assert_eq!(record.expected, None);
    let status = store.snapshot().unwrap();
    let deployment = &status.deployments[0];
    assert_eq!(
        serde_json::to_value(deployment).unwrap()["checkpoint_digest"]["state"],
        "pending"
    );
    let pending = store.pending_checkpoint_digests().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].host_id, "lab");
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
    assert_eq!(
        store
            .record_checkpoint_digest(&session, &receipt.deployment_id, 1, "lab", DIGEST, 7, 2)
            .unwrap(),
        RecordOutcome::Recorded {
            digest: DIGEST.into(),
            weights_bytes: 7
        }
    );
    assert_eq!(
        store
            .recorded_checkpoint(&receipt.deployment_id, 1)
            .unwrap()
            .as_deref(),
        Some(DIGEST)
    );
    assert!(store.pending_checkpoint_digests().unwrap().is_empty());
    // T14, ADR 0028 §6: the measuring host's own row reads the same digest.
    assert_eq!(
        store.digests_for(&receipt.deployment_id, 1).unwrap(),
        std::collections::BTreeMap::from([("lab".to_owned(), DIGEST.to_owned())])
    );
    // A declared request is not rewritten: both sides keep resolving it
    // without weights, as the launch plan says.
    assert!(frozen_memory(&store, &receipt)
        .get("weights_bytes")
        .is_none_or(Value::is_null));
}

// T34: a declared digest is the expectation; once recorded, another host's
// different measurement is a mismatch that changes nothing recorded.
#[test]
fn a_declared_or_recorded_digest_refuses_any_other_measurement() {
    let (store, session, mut config, host) = setup();
    config["model"]["content_fingerprint"] = json!(DIGEST);
    let receipt = deploy(&store, &session, "declared", &config, &host);
    let id = &receipt.deployment_id;
    assert_eq!(
        store
            .checkpoint_digest(id, 1)
            .unwrap()
            .unwrap()
            .expected
            .as_deref(),
        Some(DIGEST)
    );
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", OTHER, 7, 2)
            .unwrap(),
        RecordOutcome::Mismatch
    );
    assert!(matches!(
        store.accept_start(&session, &fence(&receipt), 100, 100_100),
        Err(LifecycleError::CheckpointMismatch)
    ));
    assert_eq!(store.recorded_checkpoint(id, 1).unwrap(), None);

    let mut second = config.clone();
    second["name"] = json!("second");
    second["routes"] = json!(["second"]);
    let receipt = deploy(&store, &session, "second", &second, &host);
    let id = &receipt.deployment_id;
    let recorded = RecordOutcome::Recorded {
        digest: DIGEST.into(),
        weights_bytes: 7,
    };
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 2)
            .unwrap(),
        recorded
    );
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 3)
            .unwrap(),
        recorded
    );
    // ADR 0014 §7: only a host the revision resolved on may report for it. A
    // host outside that set is refused and changes nothing.
    assert!(matches!(
        store.record_checkpoint_digest(&session, id, 1, "other", OTHER, 7, 4),
        Err(CheckpointDigestError::UnresolvedHost)
    ));
    assert_eq!(
        store.recorded_checkpoint(id, 1).unwrap().as_deref(),
        Some(DIGEST)
    );
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
}

// T14 (P2): a memory request derived from the weights is accepted
// provisional, waits for the digest, and is then resolved exactly with the
// measured weights; the frozen revision and its receipt stay valid.
#[test]
fn a_derived_memory_request_waits_for_the_digest_then_resolves_exactly() {
    let (store, session, mut config, host) = setup();
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({"memory": {"kv_cache": "4GiB"}});
    let receipt = deploy(&store, &session, "derived", &config, &host);
    let id = &receipt.deployment_id;
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    assert!(record.provisional);
    assert!(matches!(
        store.accept_start(&session, &fence(&receipt), 100, 100_100),
        Err(LifecycleError::CheckpointDigestPending)
    ));
    let weights: i64 = 2 << 30;
    store
        .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, weights, 2)
        .unwrap();
    let memory = frozen_memory(&store, &receipt);
    assert_eq!(memory["weights_bytes"], json!(weights));
    assert_eq!(
        memory["request_bytes"],
        json!(weights + (4 << 30) + keystone_config::effective::SGLANG_OVERHEAD_MARGIN_BYTES)
    );
    assert!(!store.checkpoint_digest(id, 1).unwrap().unwrap().provisional);
    // The retried deploy is the same command and the same receipt.
    assert_eq!(deploy(&store, &session, "derived", &config, &host), receipt);
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
}

// T14 (ADR 0014 amendment A16): the hybrid state slot a host measures beside
// the weights is recorded with the digest, and a provisional SGLang revision
// is re-resolved with it, so its derived request holds the state (of the
// hybrid default of 8 running requests, 41 slots). Once
// recorded, another slot is a mismatch; an older host naming none is not.
#[test]
fn the_state_slot_is_recorded_and_sizes_a_derived_request() {
    let (store, session, mut config, mut host) = setup();
    host["runtime_profiles"]["local"]["engine"] = json!("sglang");
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
        json!("secret://admin-key");
    host["runtime_profiles"]["local"]["args"] = json!([]);
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({"memory": {"kv_cache": "4GiB"}});
    let receipt = deploy(&store, &session, "hybrid", &config, &host);
    let id = &receipt.deployment_id;
    let (weights, slot): (i64, i64) = (2 << 30, 10 << 20);
    assert!(matches!(
        store.record_checkpoint_measurement(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            weights,
            Some(0),
            None,
            DigestProvenance::Measured,
            None,
            None,
            None,
            None,
            2
        ),
        Err(CheckpointDigestError::Invalid)
    ));
    store
        .record_checkpoint_measurement(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            weights,
            Some(slot),
            None,
            DigestProvenance::Measured,
            None,
            None,
            None,
            None,
            2,
        )
        .unwrap();
    let memory = frozen_memory(&store, &receipt);
    assert_eq!(memory["state_slot_bytes"], json!(slot));
    assert_eq!(memory["state_bytes"], json!(41 * slot));
    assert_eq!(
        memory["request_bytes"],
        json!(
            weights
                + (4 << 30)
                + keystone_config::effective::SGLANG_OVERHEAD_MARGIN_BYTES
                + 41 * slot
        )
    );
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    assert_eq!(record.state_slot_bytes, Some(slot));
    assert_eq!(
        store
            .record_checkpoint_measurement(
                &session,
                id,
                1,
                "lab",
                DIGEST,
                weights,
                Some(slot + 1),
                None,
                DigestProvenance::Measured,
                None,
                None,
                None,
                None,
                3
            )
            .unwrap(),
        RecordOutcome::Mismatch
    );
    assert!(matches!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, weights, 3)
            .unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
}

// T03 (ADR 0014 amendment A20, owner decision 2026-10-09): the tables a host
// measures beside the weights re-resolve a provisional SGLang revision whose
// arguments keep them on disk: its memory holds the rest of the weights and
// SGLang's cache of the tables, recorded beside the whole checkpoint.
// Tables larger than the weights are refused.
#[test]
fn measured_tables_size_an_engine_that_keeps_them_on_disk() {
    let (store, session, mut config, mut host) = setup();
    host["runtime_profiles"]["local"]["engine"] = json!("sglang");
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
        json!("secret://admin-key");
    host["runtime_profiles"]["local"]["args"] = json!([]);
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({
        "memory": {"kv_cache": "4GiB"},
        "accept_extra_args": true,
        "extra_args": ["--ple-offload-backend", "file"],
    });
    let receipt = deploy(&store, &session, "tables", &config, &host);
    let id = &receipt.deployment_id;
    let weights: i64 = 20 << 30;
    let tables = keystone_domain::disk_tables::CheckpointTables {
        bytes: 12 << 30,
        count: 1,
        sharded_bytes: 12 << 30,
        resident_largest_layer_bytes: 1 << 30,
    };
    let too_large = keystone_domain::disk_tables::CheckpointTables {
        bytes: weights + 1,
        sharded_bytes: 0,
        ..tables
    };
    assert!(matches!(
        store.record_checkpoint_measurement(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            weights,
            None,
            None,
            DigestProvenance::Measured,
            Some(too_large),
            None,
            None,
            None,
            2
        ),
        Err(CheckpointDigestError::Invalid)
    ));
    store
        .record_checkpoint_measurement(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            weights,
            None,
            None,
            DigestProvenance::Measured,
            Some(tables),
            None,
            None,
            None,
            2,
        )
        .unwrap();
    let memory = frozen_memory(&store, &receipt);
    let cache = keystone_domain::disk_tables::SGLANG_TABLE_CACHE_BYTES;
    assert_eq!(memory["weights_bytes"], json!(weights - (12 << 30) + cache));
    assert_eq!(
        memory["disk_tables"]["checkpoint_weights_bytes"],
        json!(weights)
    );
    assert_eq!(
        memory["disk_tables"]["tables"]["bytes"],
        json!(12_i64 << 30)
    );
    assert_eq!(memory["disk_tables"]["cache_bytes"], json!(cache));
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
}

/// Each host row of one revision: host, outcome, diagnostic.
fn host_rows(store: &Store, id: &str) -> Vec<(String, String, Option<String>)> {
    store
        .conn
        .prepare("SELECT host_id,outcome,diagnostic FROM host_effective_revisions WHERE deployment_id=?1 AND revision=1 ORDER BY host_id")
        .unwrap()
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

// T14 (P2): measured weights that leave no KV cache in a declared request make the
// revision unusable; it never starts. The digest matched, so the start is
// refused with the resolution's own reason, never `checkpoint_mismatch`, and
// the host the revision resolved on is refused for it too.
#[test]
fn weights_that_do_not_fit_a_declared_request_make_the_revision_unusable() {
    let (store, session, mut config, host) = setup();
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({"memory": {"request": "10GiB"}});
    let receipt = deploy(&store, &session, "tight", &config, &host);
    let id = &receipt.deployment_id;
    assert_eq!(host_rows(&store, id)[0].1, "resolved");
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 4 << 30, 2)
            .unwrap(),
        RecordOutcome::Unusable
    );
    let original = store.checkpoint_digest(id, 1).unwrap().unwrap();
    for invalid in [
        "not json",
        r#"{"file_count":1,"total_bytes":1,"files":[{"path":"bad\n.bin","bytes":1}]}"#,
    ] {
        store
            .note_checkpoint_other_weights(&session, id, 1, "lab", DIGEST, invalid)
            .unwrap();
        assert_eq!(store.checkpoint_digest(id, 1).unwrap().unwrap(), original);
    }
    // T14/T16: append at most three other files and source-file guidance.
    let files = r#"{"file_count":4,"total_bytes":1110,"files":[{"path":"original.safetensors","bytes":900},{"path":"draft/model.bin","bytes":80},{"path":"alternate.pt","bytes":70}]}"#;
    store
        .note_checkpoint_other_weights(&session, id, 1, "lab", DIGEST, files)
        .unwrap();
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    assert_eq!(record.state, DigestState::Unusable);
    let diagnostic = record.diagnostic.unwrap();
    assert!(diagnostic.contains("engine_config.memory"), "{diagnostic}");
    assert!(
        diagnostic.contains("original.safetensors (900 bytes)"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("draft/model.bin (80 bytes)"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("alternate.pt"), "{diagnostic}");
    assert!(
        !diagnostic.contains("model.source.huggingface.files"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("may or may not be loaded"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("Remove the copies the engine does not load from the model directory"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("\"Selecting model source files\" in the configuration guide (docs/operations/configuration.md)"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("across the whole source (4 files, 1110 bytes)"));
    assert!(diagnostic.contains("largest:"));
    assert!(
        diagnostic.find("Selecting model source files").unwrap()
            < diagnostic.find("Remove the copies").unwrap()
    );
    assert!(!diagnostic.contains("https://"));
    assert!(!diagnostic.contains("excluded"), "{diagnostic}");
    assert!(diagnostic.len() <= 2048);
    assert!(
        !diagnostic.contains("replace the configuration"),
        "{diagnostic}"
    );
    match store.accept_start(&session, &fence(&receipt), 100, 100_100) {
        Err(LifecycleError::CheckpointUnusableConfig(reason)) => assert_eq!(reason, diagnostic),
        other => panic!("expected the configuration reason, got {other:?}"),
    }
    assert_eq!(
        host_rows(&store, id),
        vec![(
            "lab".to_owned(),
            "refused".to_owned(),
            Some("does_not_resolve".to_owned())
        )]
    );
}

#[test]
fn other_weight_evidence_is_bounded_and_untrusted() {
    let valid = json!({"file_count":4,"total_bytes":100,"files":[
        {"path":"small.bin","bytes":1},{"path":"large.bin","bytes":50}
    ]});
    let parsed = super::parse_other_weight_files(&valid.to_string()).unwrap();
    let source = keystone_config::model_source::ModelSource::Local { path: "toy".into() };
    let reason =
        super::sizing_refusal_hint("derived KV cache is not positive".into(), &parsed, &source);
    assert!(reason.find("large.bin").unwrap() < reason.find("small.bin").unwrap());
    let unrelated = "weights plus the KV cache exceed the memory request";
    assert_eq!(
        super::sizing_refusal_hint(unrelated.into(), &parsed, &source),
        unrelated
    );
    let long = format!("derived KV cache is not positive {}", "é".repeat(1500));
    let bounded = super::sizing_refusal_hint(long, &parsed, &source);
    assert!(bounded.len() <= 2048);
    assert!(bounded.contains("large.bin"));
    assert!(bounded.contains("docs/operations/configuration.md"));
    for path in [
        "../escape.bin",
        "/absolute.bin",
        "a/./b.bin",
        "a//b.bin",
        "control\n.bin",
        "control\t.bin",
        "a\\b.bin",
        "right\u{202e}left.bin",
        "é.bin",
        "https:evil.bin",
        "space name.bin",
    ] {
        let mut invalid = valid.clone();
        invalid["files"][0]["path"] = json!(path);
        assert!(
            super::parse_other_weight_files(&invalid.to_string()).is_none(),
            "{path:?}"
        );
    }
    let mut invalid = valid.clone();
    invalid["files"][0]["path"] = json!("é".repeat(129));
    assert!(super::parse_other_weight_files(&invalid.to_string()).is_none());
    invalid["files"] = json!(vec![json!({"path":"a","bytes":1}); 4]);
    assert!(super::parse_other_weight_files(&invalid.to_string()).is_none());
    assert!(super::parse_other_weight_files(&" ".repeat(4097)).is_none());
    let allowed = json!({"file_count":1,"total_bytes":1,"files":[
        {"path":"aZ09._-/+=@/model.bin","bytes":1}
    ]});
    assert!(super::parse_other_weight_files(&allowed.to_string()).is_some());
    let empty =
        super::parse_other_weight_files(r#"{"file_count":0,"total_bytes":0,"files":[]}"#).unwrap();
    let long = format!("derived KV cache is not positive {}", "é".repeat(1500));
    assert_eq!(
        super::sizing_refusal_hint(long.clone(), &empty, &source),
        long
    );
}

#[test]
fn empty_other_weight_evidence_returns_before_opening_a_transaction() {
    let (store, session, _, _) = setup();
    let _transaction = store.conn.unchecked_transaction().unwrap();
    store
        .note_checkpoint_other_weights(
            &session,
            "not-a-deployment",
            1,
            "lab",
            DIGEST,
            r#"{"file_count":0,"total_bytes":0,"files":[]}"#,
        )
        .unwrap();
}

#[test]
fn http_source_refusal_does_not_recommend_huggingface_files() {
    let (store, session, mut config, mut host) = setup();
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({"memory":{"request":"10GiB"}});
    config["model"].as_object_mut().unwrap().remove("path");
    config["model"]["source"] = json!({"http": {
        "url": "https://models.example.test/model.tar",
        "sha256": "a".repeat(64),
        "archive": "tar"
    }});
    host["model_sources"] = json!({"http":"allowed","max_bytes":"100GiB"});
    let receipt = deploy(&store, &session, "http-source", &config, &host);
    let id = &receipt.deployment_id;
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 4 << 30, 2)
            .unwrap(),
        RecordOutcome::Unusable
    );
    store
        .note_checkpoint_other_weights(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            r#"{"file_count":1,"total_bytes":900,"files":[{"path":"original.bin","bytes":900}]}"#,
        )
        .unwrap();
    let reason = store
        .checkpoint_digest(id, 1)
        .unwrap()
        .unwrap()
        .diagnostic
        .unwrap();
    assert!(reason.contains("Remove the copies the engine does not load from the model directory"));
    assert!(reason.contains("or adjust the memory limits"));
    assert!(!reason.contains("model.source.huggingface.files"));
    assert!(reason.contains("across the whole source (1 files, 900 bytes)"));
}

#[test]
fn disk_table_refusal_names_resident_instance_weights_not_whole_checkpoint_bytes() {
    let (store, session, mut config, mut host) = setup();
    host["runtime_profiles"]["local"]["engine"] = json!("sglang");
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
        json!("secret://admin-key");
    host["runtime_profiles"]["local"]["args"] = json!([]);
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({
        "memory": {"request": "10GiB"},
        "accept_extra_args": true,
        "extra_args": ["--ple-offload-backend", "file"],
    });
    let receipt = deploy(&store, &session, "tight-tables", &config, &host);
    let id = &receipt.deployment_id;
    let tables = keystone_domain::disk_tables::CheckpointTables {
        bytes: 12 << 30,
        count: 1,
        sharded_bytes: 12 << 30,
        resident_largest_layer_bytes: 1 << 30,
    };
    assert_eq!(
        store
            .record_checkpoint_measurement(
                &session,
                id,
                1,
                "lab",
                DIGEST,
                20 << 30,
                None,
                None,
                DigestProvenance::Measured,
                Some(tables),
                None,
                None,
                None,
                2,
            )
            .unwrap(),
        RecordOutcome::Unusable
    );
    store
        .note_checkpoint_other_weights(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            r#"{"file_count":1,"total_bytes":12884901888,"files":[{"path":"original.bin","bytes":12884901888}]}"#,
        )
        .unwrap();
    let reason = store
        .checkpoint_digest(id, 1)
        .unwrap()
        .unwrap()
        .diagnostic
        .unwrap();
    let resident_weights = (8_i64 << 30) + keystone_domain::disk_tables::SGLANG_TABLE_CACHE_BYTES;
    assert!(
        reason.contains(&format!("weight_bytes={resident_weights}")),
        "{reason}"
    );
    assert!(!reason.contains("weight_bytes=21474836480"), "{reason}");
    assert!(!reason.contains("counted_weight_bytes"), "{reason}");
    assert!(
        reason.contains("across the whole source (1 files, 12884901888 bytes)"),
        "{reason}"
    );
}

fn device_rows(store: &Store, id: &str) -> i64 {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM host_device_effective_revisions WHERE deployment_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

// T14 T26 (found live on the 16 GB discrete-GPU laptop host with 0.1.1, vLLM
// 0.29, an 8B FP8 checkpoint of 10,605,572,552 bytes, a device domain
// managing 15,797,762,136 bytes, a declared `memory.request`): once
// measured, the revision was unusable with a generic diagnostic, every start
// answered `checkpoint_mismatch` for a digest that matched, and the host row
// still read `resolved`. (0.1.1 sized a declared device request with the
// 8 GiB family margin; since 0.1.2 its margin is the weights x 0.10, so 12 GiB
// resolves and 10 GiB does not.) The start is refused with the reason the
// re-resolution met, and the host and each of its GPUs are refused for the
// revision in the same transaction.
#[test]
fn a_declared_request_the_measured_weights_do_not_resolve_names_its_reason() {
    const WEIGHTS: i64 = 10_605_572_552;
    let value: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let (mut config, mut host) = (value["deployment"].clone(), value["host"].clone());
    let gpu = json!({"memory": "device", "managed_limit": "15797762136B",
                     "free_reserve": "1GiB", "parked_limit": "2GiB"});
    let (mut gpu0, mut gpu1) = (gpu.clone(), gpu);
    gpu0["device"] = json!("gpu0");
    gpu1["device"] = json!("gpu1");
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB",
                   "parked_limit": "16GiB", "host_kv_limit": "4GiB"},
        "gpu0": gpu0, "gpu1": gpu1
    });
    host["resource_policy"]["devices"] = json!({
        "gpu0": {"domain": "gpu0", "sharing": "shared"},
        "gpu1": {"domain": "gpu1", "sharing": "shared"}
    });
    host["runtime_profiles"]["local"]["args"] = json!([]);
    for field in ["resources", "devices"] {
        config.as_object_mut().unwrap().remove(field);
    }
    config["residency"] = json!("deep");
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let mut sized = config.clone();
    sized["engine_config"] = json!({"memory": {"request": "10GiB", "kv_cache": "2GiB"}});
    let effective = keystone_config::effective::resolve_effective(&sized, &host).unwrap();
    // Each card's 16,376 MiB.
    let observation = |domain: &str, bytes: i64| keystone_domain::resources::MemoryObservation {
        outside_processes: None,
        domain: domain.into(),
        capacity_bytes: bytes,
        available_bytes: bytes,
        sampled_at_ms: 1,
    };
    store
        .import_resource_policy(
            &session,
            &effective.host,
            &[
                observation("gpu0", 16_376 << 20),
                observation("gpu1", 16_376 << 20),
                observation("system", 64 << 30),
            ],
            1,
        )
        .unwrap();
    let deploy_with = |name: &str, request: &str| {
        let mut config = config.clone();
        config["name"] = json!(name);
        config["routes"] = json!([name]);
        config["engine_config"] = json!({"memory": {"request": request}, "context_length": 16384});
        let receipt = deploy(&store, &session, name, &config, &host);
        let record = store
            .checkpoint_digest(&receipt.deployment_id, 1)
            .unwrap()
            .unwrap();
        assert!(record.provisional);
        assert_eq!(device_rows(&store, &receipt.deployment_id), 2);
        receipt
    };
    let fits = deploy_with("fits", "12GiB");
    assert!(matches!(
        store
            .record_checkpoint_digest(&session, &fits.deployment_id, 1, "lab", DIGEST, WEIGHTS, 2)
            .unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    let short = deploy_with("short", "10GiB");
    let id = &short.deployment_id;
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, WEIGHTS, 2)
            .unwrap(),
        RecordOutcome::Unusable
    );
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    assert_eq!(record.state, DigestState::Unusable);
    let diagnostic = record.diagnostic.unwrap();
    assert_eq!(
        diagnostic,
        "unsupported combination at `engine_config.memory.kv_cache`: the derived KV cache \
         (request_bytes=10737418240 minus weight_bytes=10605572552 minus \
         margin_bytes=1060557250) is not positive (derived_kv_cache_bytes=-928711562)"
    );
    assert!(diagnostic.chars().count() <= 512, "{diagnostic}");
    match store.accept_start(&session, &fence(&short), 100, 100_100) {
        Err(LifecycleError::CheckpointUnusableConfig(reason)) => assert_eq!(reason, diagnostic),
        other => panic!("expected the configuration reason, got {other:?}"),
    }
    assert_eq!(
        host_rows(&store, id),
        vec![(
            "lab".to_owned(),
            "refused".to_owned(),
            Some("does_not_resolve".to_owned())
        )]
    );
    assert_eq!(device_rows(&store, id), 0);
    // A later report from the measuring host changes nothing.
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, WEIGHTS, 3)
            .unwrap(),
        RecordOutcome::Unusable
    );
}

// T26 (discrete GPU design §11): found live on the 16 GB discrete-GPU laptop
// host. A minimal deployment whose request, derived from the measured
// weights, is larger than the card was accepted provisionally, turned
// unusable once measured, and every start answered `checkpoint_mismatch`
// (exit 2) instead of `insufficient_device_memory` (exit 4). The refusal the
// re-resolution met is kept and a start is refused with it.
#[test]
fn a_derived_request_larger_than_the_card_refuses_the_start_with_its_code() {
    let value: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let (mut config, mut host) = (value["deployment"].clone(), value["host"].clone());
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "24GiB", "free_reserve": "8GiB",
                   "parked_limit": "16GiB", "host_kv_limit": "4GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                 "free_reserve": "1536MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    config.as_object_mut().unwrap().remove("resources");
    config["residency"] = json!("deep");
    config["engine_config"] = json!({"memory": {"kv_cache": "12GiB"}});
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    // The host policy, from a resolvable deployment on the same host.
    let mut sized = config.clone();
    sized["engine_config"] = json!({"memory": {"request": "10GiB", "kv_cache": "2GiB"}});
    let effective = keystone_config::effective::resolve_effective(&sized, &host).unwrap();
    let observation = |domain: &str, gib: i64| keystone_domain::resources::MemoryObservation {
        outside_processes: None,
        domain: domain.into(),
        capacity_bytes: gib << 30,
        available_bytes: gib << 30,
        sampled_at_ms: 1,
    };
    store
        .import_resource_policy(
            &session,
            &effective.host,
            &[observation("gpu0", 16), observation("system", 64)],
            1,
        )
        .unwrap();
    let receipt = deploy(&store, &session, "big", &config, &host);
    let id = &receipt.deployment_id;
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 8 << 30, 2)
            .unwrap(),
        RecordOutcome::Unusable
    );
    let diagnostic = store
        .checkpoint_digest(id, 1)
        .unwrap()
        .unwrap()
        .diagnostic
        .unwrap();
    assert!(
        diagnostic.starts_with("insufficient_device_memory:"),
        "{diagnostic}"
    );
    match store.accept_start(&session, &fence(&receipt), 100, 100_100) {
        Err(LifecycleError::CheckpointUnusable(reason)) => {
            assert!(
                reason.starts_with("insufficient_device_memory:"),
                "{reason}"
            )
        }
        other => panic!("expected the device refusal, got {other:?}"),
    }
    // MG14: the public start command places before accepting a launch.
    // A measurement that refused every host must still return its diagnostic,
    // not the generic capacity refusal of an empty candidate set.
    for scope in [
        crate::ordinary_lifecycle::placement::StartScope::All,
        crate::ordinary_lifecycle::placement::StartScope::Instance(0),
        crate::ordinary_lifecycle::placement::StartScope::OnDemand,
    ] {
        match store.accept_scoped_start_command(
            &session,
            "admin",
            id,
            scope,
            1,
            "start-big",
            100,
            100_100,
            None,
        ) {
            Err(LifecycleError::CheckpointUnusable(reason)) => {
                assert_eq!(reason, diagnostic);
            }
            other => panic!("expected the measured device refusal for {scope:?}, got {other:?}"),
        }
    }
}

// T33, owner decision 2026-09-22: a revision accepted before WE3 has no
// digest row; it starts, and its first placement records the digest.
#[test]
fn a_revision_accepted_before_we3_records_on_first_placement() {
    let (store, session, config, host) = setup();
    let receipt = deploy(&store, &session, "legacy", &config, &host);
    let id = &receipt.deployment_id;
    store
        .conn
        .execute("DELETE FROM checkpoint_digests", [])
        .unwrap();
    assert!(store.checkpoint_digest(id, 1).unwrap().is_none());
    assert!(store.pending_checkpoint_digests().unwrap().is_empty());
    assert!(store.snapshot().unwrap().deployments[0]
        .checkpoint_digest
        .is_none());
    store
        .accept_start(&session, &fence(&receipt), 100, 100_100)
        .unwrap();
    store
        .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 2)
        .unwrap();
    assert_eq!(
        store.recorded_checkpoint(id, 1).unwrap().as_deref(),
        Some(DIGEST)
    );
}

// T34 T37: refusal diagnostics are closed categories; writes are session-fenced.
#[test]
fn refusals_keep_only_closed_categories_and_writes_are_fenced() {
    let (store, session, config, host) = setup();
    let receipt = deploy(&store, &session, "k", &config, &host);
    let id = &receipt.deployment_id;
    store
        .note_checkpoint_digest_refusal(&session, id, 1, "unsafe_file", 2)
        .unwrap();
    assert_eq!(
        store
            .checkpoint_digest(id, 1)
            .unwrap()
            .unwrap()
            .diagnostic
            .as_deref(),
        Some("unsafe_file")
    );
    assert!(matches!(
        store.note_checkpoint_digest_refusal(&session, id, 1, "/srv/models/toy", 2),
        Err(CheckpointDigestError::Invalid)
    ));
    for (digest, weights) in [("sha256:model", 1), (DIGEST, -1)] {
        assert!(matches!(
            store.record_checkpoint_digest(&session, id, 1, "lab", digest, weights, 2),
            Err(CheckpointDigestError::Invalid)
        ));
    }
    let newer = store.begin_coordinator_session().unwrap();
    assert!(matches!(
        store.record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 2),
        Err(CheckpointDigestError::StaleSession)
    ));
    store
        .record_checkpoint_digest(&newer, id, 1, "lab", DIGEST, 7, 2)
        .unwrap();
}

// ADR 0014 §7, SPEC §8: a digest is a host's measurement of the checkpoint the
// revision was resolved with there. A report from a host the revision did not
// resolve on (a stale, misrouted or foreign report) records nothing, not even
// on a pending revision, and cannot turn it into a mismatch.
// T14 T23
#[test]
fn a_digest_from_a_host_the_revision_did_not_resolve_on_is_refused() {
    let (store, session, config, host) = setup();
    let receipt = deploy(&store, &session, "k", &config, &host);
    let id = &receipt.deployment_id;
    for digest in [DIGEST, OTHER] {
        assert!(matches!(
            store.record_checkpoint_digest(&session, id, 1, "stranger", digest, 7, 2),
            Err(CheckpointDigestError::UnresolvedHost)
        ));
    }
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    assert_eq!(record.state, DigestState::Pending);
    assert_eq!(record.host_id, "lab");
    // The revision's own host still records it.
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 3)
            .unwrap(),
        RecordOutcome::Recorded {
            digest: DIGEST.into(),
            weights_bytes: 7
        }
    );
}

// T34 (ADR 0014 §7, amendment of 2026-10-08): a recorded digest keeps where
// its file hashes came from, and status reads it. A host can only trust a
// declaration the revision makes: `declared_trusted` for any other digest,
// or for a revision that declares none, records nothing.
#[test]
fn a_recorded_digest_keeps_its_provenance() {
    let (store, session, mut config, host) = setup();
    let plain = deploy(&store, &session, "plain", &config, &host);
    config["model"]["content_fingerprint"] = json!(DIGEST);
    config["name"] = json!("declared");
    config["routes"] = json!(["declared"]);
    let declared = deploy(&store, &session, "declared", &config, &host);
    let record = |id: &str, digest: &str, provenance| {
        store.record_checkpoint_measurement(
            &session, id, 1, "lab", digest, 7, None, None, provenance, None, None, None, None, 2,
        )
    };
    for (id, digest) in [
        (&plain.deployment_id, DIGEST),
        (&declared.deployment_id, OTHER),
    ] {
        assert!(matches!(
            record(id, digest, DigestProvenance::DeclaredTrusted),
            Err(CheckpointDigestError::Invalid)
        ));
        let pending = store.checkpoint_digest(id, 1).unwrap().unwrap();
        assert_eq!(pending.state, DigestState::Pending);
        assert_eq!(pending.provenance, None);
    }
    assert!(matches!(
        record(
            &declared.deployment_id,
            DIGEST,
            DigestProvenance::DeclaredTrusted
        )
        .unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    assert!(matches!(
        record(&plain.deployment_id, DIGEST, DigestProvenance::Fetched).unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    for (id, provenance) in [
        (&declared.deployment_id, DigestProvenance::DeclaredTrusted),
        (&plain.deployment_id, DigestProvenance::Fetched),
    ] {
        let recorded = store.checkpoint_digest(id, 1).unwrap().unwrap();
        assert_eq!(recorded.state, DigestState::Recorded);
        assert_eq!(recorded.provenance, Some(provenance));
    }
    let snapshot = store.snapshot().unwrap();
    let shown = serde_json::to_value(&snapshot).unwrap().to_string();
    assert!(
        shown.contains("\"provenance\":\"declared_trusted\""),
        "{shown}"
    );
    assert!(shown.contains("\"provenance\":\"fetched\""), "{shown}");
}

// T45 (ADR 0034 §4): B and C a host reports with its sizing and with its
// digest are recorded and read back; a host from before ADR 0034 reports
// none and the revision has no basis (NULL), until the same measurement
// names one. A recorded basis is never replaced, and a basis naming zero
// records nothing.
#[test]
fn a_reported_pool_basis_is_recorded_with_the_sizing_and_the_digest() {
    use keystone_config::lmcache::PoolBasis;
    let (store, session, mut config, host) = setup();
    let sized = deploy(&store, &session, "sized", &config, &host);
    config["name"] = json!("older");
    config["routes"] = json!(["older"]);
    let older = deploy(&store, &session, "older", &config, &host);
    let basis = |bytes_per_token, context_tokens| PoolBasis {
        bytes_per_token,
        context_tokens,
    };
    let read = |id: &str| recorded_pool_basis(&store.conn, id, 1).unwrap();
    let measure = |id: &str, pool_basis, now_ms| {
        store.record_checkpoint_measurement(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            7,
            None,
            None,
            DigestProvenance::Measured,
            None,
            None,
            Some("qwen3"),
            pool_basis,
            now_ms,
        )
    };
    let id = &sized.deployment_id;
    assert_eq!(read(id), None);
    for zero in [basis(0, 8192), basis(147_456, 0)] {
        assert!(matches!(
            store.record_checkpoint_weights(&session, id, 1, "lab", 7, None, Some(zero), 2),
            Err(CheckpointDigestError::Invalid)
        ));
        assert!(matches!(
            measure(id, Some(zero), 2),
            Err(CheckpointDigestError::Invalid)
        ));
    }
    assert_eq!(read(id), None);
    // While the digest is pending, the sizing's basis.
    assert!(store
        .record_checkpoint_weights(
            &session,
            id,
            1,
            "lab",
            7,
            Some("qwen3"),
            Some(basis(147_456, 8192)),
            2
        )
        .unwrap());
    assert_eq!(read(id), Some(basis(147_456, 8192)));
    // Once recorded, the digest's own.
    assert!(matches!(
        measure(id, Some(basis(147_456, 32_768)), 3).unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    assert_eq!(read(id), Some(basis(147_456, 32_768)));
    // The same measurement again never replaces a recorded basis.
    assert!(matches!(
        measure(id, Some(basis(1, 1)), 4).unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    assert_eq!(read(id), Some(basis(147_456, 32_768)));

    // A host from before ADR 0034: sized and recorded without a basis.
    let id = &older.deployment_id;
    assert!(store
        .record_checkpoint_weights(&session, id, 1, "lab", 7, Some("qwen3"), None, 2)
        .unwrap());
    assert_eq!(read(id), None);
    assert!(matches!(
        measure(id, None, 3).unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    assert_eq!(read(id), None);
    let columns: (Option<i64>, Option<i64>) = store
        .conn
        .query_row(
            "SELECT kv_bytes_per_token,pool_context_tokens FROM checkpoint_digests WHERE deployment_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(columns, (None, None));
    // The same measurement from an upgraded host fills it in.
    assert!(matches!(
        measure(id, Some(basis(147_456, 8192)), 4).unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    assert_eq!(read(id), Some(basis(147_456, 8192)));
}

// T14/T16 (#332): the reported layout is explained, never silently reduced.
#[test]
fn issue_332_layout_refusal_names_instance_weight_bytes_and_whole_source_files() {
    let (store, session, mut config, mut host) = setup();
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"] = json!({"memory":{"request":"32GiB"}});
    config["model"].as_object_mut().unwrap().remove("path");
    config["model"]["source"] = json!({"huggingface": {
        "repo": "org/model", "revision": "a".repeat(40)
    }});
    host["model_sources"] = json!({"huggingface":"allowed","max_bytes":"100GiB"});
    let receipt = deploy(&store, &session, "indexed-source", &config, &host);
    let id = &receipt.deployment_id;
    assert_eq!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 41_273_504_288, 2)
            .unwrap(),
        RecordOutcome::Unusable,
    );
    let report = json!({"file_count":2,"total_bytes":27_512_187_384u64,"files":[
        {"path":"original/model.safetensors","bytes":13_761_300_984u64},
        {"path":"metal/model.bin","bytes":13_750_886_400u64},
    ]});
    store
        .note_checkpoint_other_weights(&session, id, 1, "lab", DIGEST, &report.to_string())
        .unwrap();
    let reason = store
        .checkpoint_digest(id, 1)
        .unwrap()
        .unwrap()
        .diagnostic
        .unwrap();
    for text in [
        "request_bytes=34359738368",
        "weight_bytes=41273504288",
        "margin_bytes=",
        "derived_kv_cache_bytes=",
        "outside root index across the whole source (2 files, 27512187384 bytes)",
        "original/model.safetensors (13761300984 bytes)",
        "metal/model.bin (13750886400 bytes)",
        "If the engine does not load them",
        "model.source.huggingface.files",
        "\"Selecting model source files\" in the configuration guide (docs/operations/configuration.md)",
    ] {
        assert!(reason.contains(text), "{text}: {reason}");
    }
    assert!(!reason.contains("excluded"));
    assert!(!reason.contains("counted_weight_bytes"));
    assert!(
        reason.find("Selecting model source files").unwrap()
            < reason.find("If the engine").unwrap()
    );
    assert!(!reason.contains("https://"));
    assert!(reason.len() <= 2048);
}

#[test]
fn excluded_weight_files_are_recorded_and_surfaced_in_status() {
    let (store, session, config, host) = setup();
    let receipt = deploy(&store, &session, "excluded-copy", &config, &host);
    let id = &receipt.deployment_id;
    assert!(matches!(
        store
            .record_checkpoint_digest(&session, id, 1, "lab", DIGEST, 7, 2)
            .unwrap(),
        RecordOutcome::Recorded { .. }
    ));
    let excluded = json!({
        "file_count": 1,
        "total_bytes": 1234,
        "files": [{"path": "original/model.safetensors", "bytes": 1234}]
    });
    // A measurement of another checkpoint (same host, different digest) must
    // not attach its file names to the recorded one.
    let other_digest = format!("sha256:{}", "b".repeat(64));
    assert_ne!(other_digest, DIGEST);
    store
        .note_checkpoint_excluded_weights(
            &session,
            id,
            1,
            "lab",
            &other_digest,
            &json!({
                "file_count": 1,
                "total_bytes": 9,
                "files": [{"path": "elsewhere/other.safetensors", "bytes": 9}]
            })
            .to_string(),
        )
        .unwrap();
    assert!(store
        .checkpoint_digest(id, 1)
        .unwrap()
        .unwrap()
        .excluded_weight_files
        .is_none());
    store
        .note_checkpoint_excluded_weights(&session, id, 1, "lab", DIGEST, &excluded.to_string())
        .unwrap();
    let record = store.checkpoint_digest(id, 1).unwrap().unwrap();
    let surfaced = record
        .excluded_weight_files
        .expect("excluded files surfaced");
    assert_eq!(surfaced.file_count, 1);
    assert_eq!(surfaced.total_bytes, 1234);
    assert_eq!(surfaced.files.len(), 1);
    assert_eq!(surfaced.files[0].path, "original/model.safetensors");
    assert_eq!(surfaced.files[0].bytes, 1234);
}

// #332: re-measuring a revision that was recorded before narrowing existed
// holds the full pre-narrowing weight total (narrowed + excluded_weight_bytes).
// Accept that count via the explicit byte field without relying on the optional
// JSON list, preserve the recorded weight count, and still refuse other counts.
#[test]
fn record_checkpoint_measurement_accepts_pre_narrowing_total_and_rejects_other_totals() {
    let (store, session, config, host) = setup();
    let created = deploy(&store, &session, "legacy", &config, &host);
    let id = &created.deployment_id;
    let narrowed = 100_i64;
    let excluded = 40_u64;
    let pre_narrowing = narrowed + excluded as i64;
    // Simulate a revision recorded before narrowing existed (full weight count).
    assert_eq!(
        store
            .record_checkpoint_measurement(
                &session,
                id,
                1,
                "lab",
                DIGEST,
                pre_narrowing,
                None,
                None,
                DigestProvenance::Measured,
                None,
                None,
                None,
                None,
                1,
            )
            .unwrap(),
        RecordOutcome::Recorded {
            digest: DIGEST.into(),
            weights_bytes: pre_narrowing,
        }
    );
    // Re-measurement after upgrade reports narrowed weights + excluded_weight_bytes.
    assert_eq!(
        store
            .record_checkpoint_measurement_with_excluded(
                &session,
                id,
                1,
                "lab",
                DIGEST,
                narrowed,
                excluded,
                None,
                None,
                DigestProvenance::Measured,
                None,
                None,
                None,
                None,
                2,
            )
            .unwrap(),
        RecordOutcome::Recorded {
            digest: DIGEST.into(),
            weights_bytes: pre_narrowing,
        }
    );
    // Any other weight total or missing excluded byte count is still a mismatch.
    for (w, ex) in [
        (narrowed, 0),
        (narrowed, excluded + 1),
        (narrowed + 1, excluded),
    ] {
        assert_eq!(
            store
                .record_checkpoint_measurement_with_excluded(
                    &session,
                    id,
                    1,
                    "lab",
                    DIGEST,
                    w,
                    ex,
                    None,
                    None,
                    DigestProvenance::Measured,
                    None,
                    None,
                    None,
                    None,
                    3,
                )
                .unwrap(),
            RecordOutcome::Mismatch,
            "w={w} ex={ex}"
        );
    }
    // Overflowing excluded_weight_bytes is rejected as invalid.
    assert!(matches!(
        store.record_checkpoint_measurement_with_excluded(
            &session,
            id,
            1,
            "lab",
            DIGEST,
            narrowed,
            u64::MAX,
            None,
            None,
            DigestProvenance::Measured,
            None,
            None,
            None,
            None,
            4,
        ),
        Err(CheckpointDigestError::Invalid)
    ));
}
