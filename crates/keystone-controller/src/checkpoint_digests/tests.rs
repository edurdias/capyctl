use super::*;
use crate::ownership::OwnedCoordinatorState;
use keystone_config::effective::DigestProvenance;
use keystone_domain::completion::{ExecutionIdentities, StepExecutionContext, TransitionToken};
use keystone_store::checkpoint_digests::DigestState;
use keystone_store::lifecycle::DeploymentFence;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    _state: tempfile::TempDir,
    models: tempfile::TempDir,
    owner: SharedCoordinatorState,
    fence: DeploymentFence,
}

/// An owned store with one accepted deployment whose checkpoint is a real
/// directory in a real model store.
fn fixture(edit: impl FnOnce(&mut Value)) -> Fixture {
    fixture_on(|deployment, _, _| edit(deployment))
}

/// [`fixture`], editing the deployment and host documents given the model store.
fn fixture_on(edit: impl FnOnce(&mut Value, &mut Value, &Path)) -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let source: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let models = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(models.path().join("toy")).unwrap();
    std::fs::write(models.path().join("toy/config.json"), "{}").unwrap();
    // SPEC §13.3 / T67: a complete local source holds a tokenizer file.
    std::fs::write(models.path().join("toy/tokenizer.json"), "{}").unwrap();
    std::fs::write(models.path().join("toy/model.safetensors"), "weights").unwrap();
    let mut host = source["host"].clone();
    host["model_store"]["path"] = json!(models.path());
    let mut deployment = source["deployment"].clone();
    deployment["model"]["path"] = json!("toy");
    edit(&mut deployment, &mut host, models.path());
    let state = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = Arc::new(Mutex::new(
        OwnedCoordinatorState::open(state.path()).unwrap(),
    ));
    let fence = {
        let o = owner.lock().unwrap();
        let session = o.session().clone();
        let policy =
            keystone_config::effective::resolve_effective(&source["deployment"], &source["host"])
                .unwrap()
                .host;
        o.store()
            .import_resource_policy(
                &session,
                &policy,
                &[keystone_domain::resources::MemoryObservation {
                    domain: "unified".into(),
                    capacity_bytes: 64 << 30,
                    available_bytes: 60 << 30,
                    sampled_at_ms: 1,
                    outside_processes: None,
                }],
                1,
            )
            .unwrap();
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                &session,
                "owner",
                "toy",
                &json!({"config": deployment}).to_string(),
                &host,
                1,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    Fixture {
        _state: state,
        models,
        owner,
        fence,
    }
}

fn record_of(f: &Fixture) -> keystone_store::checkpoint_digests::CheckpointDigest {
    f.owner
        .lock()
        .unwrap()
        .store()
        .checkpoint_digest(&f.fence.deployment_id, f.fence.revision)
        .unwrap()
        .unwrap()
}

struct Scripted {
    reachable: bool,
    answer: Result<Measured, MeasureError>,
    calls: AtomicUsize,
}
impl DigestSource for Scripted {
    fn reachable(&self, _: &str) -> bool {
        self.reachable
    }
    fn measure(&self, _: PendingDigest) -> MeasureFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.answer.clone();
        Box::pin(async move { answer })
    }
}

async fn run(supervisor: &Arc<CheckpointDigests>) {
    for task in supervisor.clone().pass() {
        task.await.unwrap();
    }
}

// T14 T34: the supervisor records what the host measured; an offline host is
// not asked; a refusal keeps the digest pending with its closed reason and
// backs off rather than asking again at once.
#[tokio::test]
async fn the_supervisor_records_measurements_and_backs_off_after_refusals() {
    let f = fixture(|_| {});
    let digest = format!("sha256:{}", "1".repeat(64));
    let offline = Arc::new(Scripted {
        reachable: false,
        answer: Err(MeasureError::Unavailable),
        calls: AtomicUsize::new(0),
    });
    run(&CheckpointDigests::new(f.owner.clone(), offline.clone())).await;
    assert_eq!(offline.calls.load(Ordering::SeqCst), 0);
    let refusing = Arc::new(Scripted {
        reachable: true,
        answer: Err(MeasureError::Refused("unsafe_file".into())),
        calls: AtomicUsize::new(0),
    });
    let supervisor = CheckpointDigests::new(f.owner.clone(), refusing.clone());
    run(&supervisor).await;
    run(&supervisor).await;
    assert_eq!(refusing.calls.load(Ordering::SeqCst), 1, "backed off");
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Pending);
    assert_eq!(record.diagnostic.as_deref(), Some("unsafe_file"));
    let measuring = Arc::new(Scripted {
        reachable: true,
        answer: Ok(Measured {
            other_weight_files_json: String::new(),
            excluded_weight_files_json: String::new(),
            excluded_weight_bytes: 0,
            digest: digest.clone(),
            weights_bytes: 7,
            state_slot_bytes: None,
            layout: None,
            provenance: DigestProvenance::Measured,
            tables: None,
            gguf: None,
            model_type: None,
            pool_basis: None,
        }),
        calls: AtomicUsize::new(0),
    });
    run(&CheckpointDigests::new(f.owner.clone(), measuring.clone())).await;
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Recorded);
    assert_eq!(record.digest.as_deref(), Some(digest.as_str()));
    // Nothing is pending any more.
    run(&CheckpointDigests::new(f.owner.clone(), measuring.clone())).await;
    assert_eq!(measuring.calls.load(Ordering::SeqCst), 1);
}

// T34 (ADR 0014 §7, amendment of 2026-10-08): a digest built from a download's
// verified hashes reaches Recorded like a measurement and keeps its
// provenance, which status shows; one the host says it trusted from a
// declaration the revision does not make is never recorded.
#[tokio::test]
async fn a_recorded_digest_keeps_where_it_came_from() {
    let f = fixture(|_| {});
    let digest = format!("sha256:{}", "1".repeat(64));
    let claiming = Arc::new(Scripted {
        reachable: true,
        answer: Ok(Measured {
            other_weight_files_json: String::new(),
            excluded_weight_files_json: String::new(),
            excluded_weight_bytes: 0,
            digest: digest.clone(),
            weights_bytes: 7,
            state_slot_bytes: None,
            layout: None,
            provenance: DigestProvenance::DeclaredTrusted,
            tables: None,
            gguf: None,
            model_type: None,
            pool_basis: None,
        }),
        calls: AtomicUsize::new(0),
    });
    run(&CheckpointDigests::new(f.owner.clone(), claiming.clone())).await;
    assert_eq!(claiming.calls.load(Ordering::SeqCst), 1);
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Pending, "no such declaration");
    assert_eq!(record.provenance, None);

    let fetched = Arc::new(Scripted {
        reachable: true,
        answer: Ok(Measured {
            other_weight_files_json: String::new(),
            excluded_weight_files_json: String::new(),
            excluded_weight_bytes: 0,
            digest: digest.clone(),
            weights_bytes: 7,
            state_slot_bytes: None,
            layout: None,
            provenance: DigestProvenance::Fetched,
            tables: None,
            gguf: None,
            model_type: None,
            pool_basis: None,
        }),
        calls: AtomicUsize::new(0),
    });
    run(&CheckpointDigests::new(f.owner.clone(), fetched)).await;
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Recorded);
    assert_eq!(record.provenance, Some(DigestProvenance::Fetched));
    assert_eq!(
        serde_json::to_value(&record).unwrap()["provenance"],
        "fetched"
    );
}

// T34 (ADR 0014 §7, amendment of 2026-10-08): the embedded host trusts a
// local checkpoint's declared canonical digest only when its policy allows
// it; without the policy the declaration stays an expectation and the
// checkpoint is measured. Either way the same digest is recorded, with where
// it came from.
#[tokio::test]
async fn the_embedded_host_trusts_a_declared_digest_only_by_policy() {
    for trusted in [false, true] {
        let declared = {
            let models = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(models.path().join("toy")).unwrap();
            std::fs::write(models.path().join("toy/config.json"), "{}").unwrap();
            std::fs::write(models.path().join("toy/tokenizer.json"), "{}").unwrap();
            std::fs::write(models.path().join("toy/model.safetensors"), "weights").unwrap();
            CheckpointVerifier::in_memory()
                .measure(models.path(), &models.path().join("toy"))
                .unwrap()
                .manifest
                .digest
        };
        let f = fixture(|deployment| {
            deployment["model"]["content_fingerprint"] = json!(declared);
        });
        // `model.safetensors` (7 bytes) is a large file here.
        let checkpoints = Arc::new(CheckpointVerifier::in_memory().with_small_file_limit(2));
        checkpoints.set_declared_trust(trusted);
        run(&CheckpointDigests::new(
            f.owner.clone(),
            LocalDigests::new(checkpoints.clone()),
        ))
        .await;
        let record = record_of(&f);
        assert_eq!(record.state, DigestState::Recorded, "trusted: {trusted}");
        assert_eq!(record.digest.as_deref(), Some(declared.as_str()));
        if trusted {
            assert_eq!(record.provenance, Some(DigestProvenance::DeclaredTrusted));
            assert_eq!(
                checkpoints.bytes_hashed(),
                4,
                "only the small files were read"
            );
        } else {
            assert_eq!(record.provenance, Some(DigestProvenance::Measured));
            assert_eq!(checkpoints.bytes_hashed(), 4 + 7);
        }
    }
}

// T22: the embedded host measures with the same verifier a remote agent uses.
#[tokio::test]
async fn the_embedded_source_measures_the_local_checkpoint() {
    let f = fixture(|_| {});
    let checkpoints = Arc::new(CheckpointVerifier::in_memory());
    run(&CheckpointDigests::new(
        f.owner.clone(),
        LocalDigests::new(checkpoints.clone()),
    ))
    .await;
    let expected = checkpoints
        .measure(f.models.path(), &f.models.path().join("toy"))
        .unwrap()
        .manifest;
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Recorded);
    assert_eq!(record.digest, Some(expected.digest));
    assert_eq!(record.weights_bytes, Some(expected.weights_bytes));
}

// T14/T16: embedded sizing keeps no evidence; full measurement carries it.
#[tokio::test]
async fn embedded_measurement_preserves_other_weight_file_evidence() {
    let f = fixture_on(|_, _, models| {
        let model = models.join("toy");
        std::fs::write(
            model.join("model.safetensors.index.json"),
            r#"{"weight_map":{"weight":"model.safetensors"}}"#,
        )
        .unwrap();
        std::fs::write(model.join("original.safetensors"), "originals").unwrap();
    });
    let pending = f
        .owner
        .lock()
        .unwrap()
        .store()
        .pending_checkpoint_digests()
        .unwrap()
        .remove(0);
    let local = LocalDigests::new(Arc::new(CheckpointVerifier::in_memory()));
    let sized = local.size(pending.clone()).await.unwrap();
    let raw = measure_locally(
        Arc::new(CheckpointVerifier::in_memory()),
        &pending.effective,
    )
    .await
    .unwrap();
    assert_eq!(raw.1, 16);
    assert!(
        raw.8.is_empty(),
        "the launch gate does not request diagnostics"
    );
    let measured = local.measure(pending).await.unwrap();
    assert_eq!(sized.weights_bytes, 16);
    assert_eq!(measured.weights_bytes, 16);

    let files: Value = serde_json::from_str(&measured.other_weight_files_json).unwrap();
    assert_eq!(
        files,
        json!({"file_count":1,"total_bytes":9,"files":[{"path":"original.safetensors","bytes":9}]})
    );
}

// ADR 0014 §5 amendment A6 (found live 2026-10-02): the embedded host counts
// the draft model's weight files with the checkpoint's, when sizing and when
// measuring, so a speculative deployment is sized for both.
#[tokio::test]
async fn the_embedded_source_counts_the_draft_models_weights() {
    let f = fixture_on(|deployment, host, models| {
        // The drafter lives in the approved store beside the checkpoint.
        let drafter = models.join("drafter");
        std::fs::create_dir_all(&drafter).unwrap();
        std::fs::write(drafter.join("config.json"), "{}").unwrap();
        std::fs::write(drafter.join("model.safetensors"), "draft-weights").unwrap();
        let config = json!({"method": "dflash", "model": drafter, "num_speculative_tokens": 7});
        deployment["engine_config"]["accept_extra_args"] = json!(true);
        deployment["engine_config"]["extra_args"] =
            json!(["--speculative-config", config.to_string()]);
        let profile = &mut host["runtime_profiles"]["local"];
        profile["security"]["approved_options"] = json!(["--speculative-config"]);
        profile["security"]["approved_paths"] = json!([models]);
    });
    let checkpoints = Arc::new(CheckpointVerifier::in_memory());
    let target = checkpoints
        .measure(f.models.path(), &f.models.path().join("toy"))
        .unwrap()
        .manifest;
    let pending = f
        .owner
        .lock()
        .unwrap()
        .store()
        .pending_checkpoint_digests()
        .unwrap()
        .remove(0);
    let local = LocalDigests::new(checkpoints.clone());
    let sized = local.size(pending.clone()).await.unwrap();
    assert_eq!(sized.weights_bytes, target.weights_bytes + 13);
    let measured = local.measure(pending).await.unwrap();
    assert_eq!(
        measured.digest, target.digest,
        "the digest is the checkpoint's own"
    );
    assert_eq!(measured.weights_bytes, target.weights_bytes + 13);
}

/// Sizes first, then hashes: the sizing is recorded while the full digest has
/// not answered yet.
struct SizedFirst {
    owner: SharedCoordinatorState,
    deployment: String,
    revision: i64,
    seen_during_measure: Mutex<Option<Option<i64>>>,
}
impl DigestSource for SizedFirst {
    fn reachable(&self, _: &str) -> bool {
        true
    }
    fn size(&self, _: PendingDigest) -> SizeFuture {
        Box::pin(async {
            Ok(SizedCheckpoint {
                weights_bytes: 7,
                model_type: None,
                pool_basis: None,
            })
        })
    }
    fn measure(&self, _: PendingDigest) -> MeasureFuture {
        // What a start accepted now would see: the sized weights, digest pending.
        let pending = self
            .owner
            .lock()
            .unwrap()
            .store()
            .pending_checkpoint_digests()
            .unwrap()
            .into_iter()
            .find(|p| p.deployment_id == self.deployment && p.revision == self.revision)
            .map(|p| p.weights_bytes);
        *self.seen_during_measure.lock().unwrap() = pending;
        Box::pin(async { Err(MeasureError::Unavailable) })
    }
}

// T29 T34, owner decision 2026-09-23 (solo first start): the supervisor sizes
// a pending checkpoint (a stat walk) before hashing it, and records the
// weights at once, so a first start's startup estimate uses them long before
// the digest exists. The embedded source sizes with the same confined walk.
#[tokio::test]
async fn the_supervisor_records_sized_weights_before_the_digest() {
    let f = fixture(|_| {});
    let source = Arc::new(SizedFirst {
        owner: f.owner.clone(),
        deployment: f.fence.deployment_id.clone(),
        revision: f.fence.revision,
        seen_during_measure: Mutex::new(None),
    });
    run(&CheckpointDigests::new(f.owner.clone(), source.clone())).await;
    assert_eq!(*source.seen_during_measure.lock().unwrap(), Some(Some(7)));
    assert_eq!(record_of(&f).state, DigestState::Pending);

    let checkpoints = Arc::new(CheckpointVerifier::in_memory());
    let pending = f
        .owner
        .lock()
        .unwrap()
        .store()
        .pending_checkpoint_digests()
        .unwrap()
        .remove(0);
    let sized = LocalDigests::new(checkpoints.clone())
        .size(pending)
        .await
        .unwrap();
    let expected = checkpoints
        .measure(f.models.path(), &f.models.path().join("toy"))
        .unwrap()
        .manifest;
    assert_eq!(sized.weights_bytes, expected.weights_bytes);
}

/// Counts the engine calls a gate lets through.
#[derive(Default)]
struct Counting(AtomicUsize);
#[async_trait::async_trait]
impl EngineAdapter for Counting {
    async fn execute_persisted(
        &self,
        _: &RuntimeCommand,
    ) -> Result<EffectObservation, RuntimeError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(RuntimeError::Unsupported)
    }
    async fn inspect(&self, _: &MemberRef) -> Result<EngineState, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn render_plan(&self, _: &PlanInput) -> Result<RenderedCommand, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn check_readiness(&self, _: &MemberRef) -> Result<Readiness, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn prepare_park(&self, _: &MemberRef) -> Result<Quiescence, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn park(&self, _: &MemberRef, _: ParkLevel) -> Result<ParkOutcome, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn restore(&self, _: &MemberRef) -> Result<RestoreOutcome, AdapterError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AdapterError::UnsupportedCapability)
    }
    async fn reload_weights(&self, _: &MemberRef) -> Result<ReloadOutcome, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn observe_work(&self, _: &MemberRef) -> Result<WorkObservation, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn cancel_work(
        &self,
        _: &MemberRef,
        _: &RequestRef,
        _: bool,
    ) -> Result<CancellationOutcome, AdapterError> {
        Err(AdapterError::UnsupportedCapability)
    }
    async fn engine_quiescent(&self, _: &MemberRef, _: i64) -> bool {
        true
    }
}

// T17: the gate does not hide the engine's quiescence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gate_forwards_engine_quiescence() {
    let f = fixture(|_| {});
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let gate = CheckpointGate::new(
        Arc::new(Counting::default()),
        f.owner.clone(),
        Arc::new(CheckpointVerifier::in_memory()),
        &work,
    );
    let member = MemberRef {
        deployment_id: "d".into(),
        member_id: "b".into(),
    };
    assert!(gate.engine_quiescent(&member, 0).await);
}

fn step(f: &Fixture, action: RuntimeAction) -> RuntimeCommand {
    RuntimeCommand {
        action,
        context: StepExecutionContext {
            token: TransitionToken {
                deployment_id: f.fence.deployment_id.clone(),
                revision: f.fence.revision,
                generation: f.fence.generation,
                operation_id: "operation".into(),
                step_id: "step".into(),
            },
            binding_id: "binding".into(),
            incarnation: "incarnation".into(),
            issued_at_ms: 1,
            deadline_ms: 2,
            identities: ExecutionIdentities::OwnedLaunch,
            completion_target: None,
            grant_id: None,
            launch_settings: None,
        },
    }
}

// T34 T22: the embedded launch records the digest on first placement, then
// refuses a checkpoint changed under it, before the engine is asked anything,
// at launch and at wake alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_verifies_before_initialize_and_restore() {
    let f = fixture(|_| {});
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::new(
        inner.clone(),
        f.owner.clone(),
        Arc::new(CheckpointVerifier::in_memory()),
        &work,
    );
    let _ = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await;
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        1,
        "a verified launch proceeds"
    );
    assert_eq!(record_of(&f).state, DigestState::Recorded);
    let member = MemberRef {
        deployment_id: f.fence.deployment_id.clone(),
        member_id: "binding".into(),
    };
    let _ = gate.restore(&member).await;
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        2,
        "a verified wake proceeds"
    );
    std::fs::write(f.models.path().join("toy/model.safetensors"), "swapped").unwrap();
    let refused = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, RuntimeError::Uncertain(ref text) if text.contains("recorded digest"))
    );
    // Found live 2026-10-04: the reason names the closed code, so status and
    // `--wait` attach the hint that says what model.content_fingerprint holds.
    let RuntimeError::Uncertain(text) = &refused else {
        unreachable!()
    };
    assert_eq!(
        keystone_domain::diagnostics::classify(None, text),
        Some("checkpoint_mismatch"),
        "{text}"
    );
    assert!(gate
        .execute_persisted(&step(&f, RuntimeAction::Restore))
        .await
        .is_err());
    assert!(gate.restore(&member).await.is_err());
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        2,
        "nothing reached the engine"
    );
}

// T67 T34 (SPEC §13.3, issue #371): the standalone role's embedded host
// refuses a vLLM or SGLang launch whose local source lacks a tokenizer or a
// config file, with the closed code a host agent refuses it with, before the
// engine is asked anything. The reason classifies to its operator hint and
// names no path. A local vLLM override must supply the missing file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_refuses_an_incomplete_local_source_by_name() {
    for (missing, code, passthrough) in [
        (
            "tokenizer.json",
            "source_incomplete:tokenizer",
            "--tokenizer",
        ),
        (
            "config.json",
            "source_incomplete:config",
            "--hf-config-path",
        ),
    ] {
        for override_has_file in [None, Some(false), Some(true)] {
            let f = fixture_on(|_, host, models| {
                std::fs::remove_file(models.join("toy").join(missing)).unwrap();
                if let Some(has_file) = override_has_file {
                    let alternate = models.join("alternate");
                    if has_file {
                        std::fs::create_dir(&alternate).unwrap();
                        std::fs::write(alternate.join(missing), "{}").unwrap();
                    }
                    host["runtime_profiles"]["local"]["args"] =
                        json!(["--max-model-len", "4096", passthrough, alternate]);
                }
            });
            let work = {
                let o = f.owner.lock().unwrap();
                o.store()
                    .accept_start(o.session(), &f.fence, 100, 100_100)
                    .unwrap();
                o.store().next_initialize(o.session()).unwrap().unwrap()
            };
            let inner = Arc::new(Counting::default());
            let gate = CheckpointGate::new(
                inner.clone(),
                f.owner.clone(),
                Arc::new(CheckpointVerifier::in_memory()),
                &work,
            );
            let launched = gate
                .execute_persisted(&step(&f, RuntimeAction::Initialize))
                .await;
            if override_has_file == Some(true) {
                assert_eq!(inner.0.load(Ordering::SeqCst), 1, "{passthrough}");
                continue;
            }
            let refused = launched.unwrap_err();
            assert_eq!(refused, RuntimeError::Refused(code.into()));
            assert_eq!(inner.0.load(Ordering::SeqCst), 0, "nothing was started");
            let text = refused.to_string();
            assert_eq!(
                keystone_domain::diagnostics::classify(Some("launch_failed"), &text),
                Some(code),
                "{text}"
            );
            assert!(!text.contains(f.models.path().to_str().unwrap()), "{text}");
        }
    }
}

// T34 T22 (ADR 0014 amendment A6, ADR 0029 §8, §9; found by review): a
// llama.cpp draft model lies outside the checkpoint and its digest, so the
// embedded gate compares the GGUF facts it measures with those the revision
// was sized with, as a remote host does: a draft grown after the revision was
// recorded refuses Initialize before the engine is asked anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_refuses_a_grown_draft_model() {
    let f = fixture_on(|deployment, host, models| {
        std::fs::write(models.join("toy/toy-Q4_K_M.gguf"), "GGUF").unwrap();
        let drafts = models.join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        std::fs::write(drafts.join("d.gguf"), "GGUF-draft").unwrap();
        let profile = &mut host["runtime_profiles"]["local"];
        profile["engine"] = json!("llamacpp");
        profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
        profile["build_fingerprint"] = json!("0.6.0+d812350");
        profile["args"] = json!([]);
        profile["security"]["deep_park"] = json!("disabled");
        profile["security"]["approved_options"] = json!(["--model-draft"]);
        profile["security"]["approved_paths"] = json!([drafts]);
        deployment["residency"] = json!("restart_only");
        deployment["engine_config"] = json!({"context_length": 8192,
            "accept_extra_args": true, "extra_args": ["--model-draft", drafts.join("d.gguf")]});
    });
    let checkpoints = Arc::new(CheckpointVerifier::in_memory());
    run(&CheckpointDigests::new(
        f.owner.clone(),
        LocalDigests::new(checkpoints.clone()),
    ))
    .await;
    assert_eq!(record_of(&f).state, DigestState::Recorded);
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let sized = work.effective().engine_config.memory().gguf.unwrap().facts;
    assert_eq!(
        sized.weights_bytes,
        4 + 10,
        "the draft counts with the model"
    );
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::new(inner.clone(), f.owner.clone(), checkpoints, &work);
    let _ = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await;
    assert_eq!(inner.0.load(Ordering::SeqCst), 1, "unchanged, it launches");
    std::fs::write(f.models.path().join("drafts/d.gguf"), "GGUF-larger-draft").unwrap();
    let refused = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await
        .unwrap_err();
    let RuntimeError::Uncertain(text) = &refused else {
        panic!("{refused:?}")
    };
    assert_eq!(
        keystone_domain::diagnostics::classify(None, text),
        Some("checkpoint_mismatch"),
        "{text}"
    );
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        1,
        "nothing reached the engine"
    );
}

// Issue #474 (ADR 0008, ADR 0029 §9): a declared local `model.draft` on
// llama.cpp counts its draft GGUF weight bytes during sizing and measurement
// without needing approved_options or approved_paths, and the launch gate
// refuses Initialize with `checkpoint_mismatch` when the draft's measured GGUF
// weight size changes (same-length content hashing of external local drafters
// is outside ADR 0008's checkpoint digest scope).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_counts_declared_llamacpp_draft_weights_and_refuses_grown_draft() {
    let f = fixture_on(|deployment, host, models| {
        std::fs::write(models.join("toy/toy-Q4_K_M.gguf"), "GGUF").unwrap();
        let drafts = models.join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        std::fs::write(drafts.join("d.gguf"), "GGUF-draft").unwrap();
        let profile = &mut host["runtime_profiles"]["local"];
        profile["engine"] = json!("llamacpp");
        profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
        profile["build_fingerprint"] = json!("1.1.0+test");
        profile["args"] = json!([]);
        profile["security"]["deep_park"] = json!("disabled");
        deployment["residency"] = json!("restart_only");
        deployment["model"]["draft"] = json!({"type": "local", "path": "drafts"});
        deployment["engine_config"] = json!({
            "context_length": 8192,
            "memory": {"kv_cache": "1GiB"},
        });
    });
    let checkpoints = Arc::new(CheckpointVerifier::in_memory());
    run(&CheckpointDigests::new(
        f.owner.clone(),
        LocalDigests::new(checkpoints.clone()),
    ))
    .await;
    assert_eq!(record_of(&f).state, DigestState::Recorded);
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let sized = work.effective().engine_config.memory().gguf.unwrap().facts;
    assert_eq!(
        sized.weights_bytes,
        4 + 10,
        "declared model.draft GGUF bytes count with the target model"
    );
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::new(inner.clone(), f.owner.clone(), checkpoints, &work);
    let _ = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await;
    assert_eq!(inner.0.load(Ordering::SeqCst), 1, "unchanged, it launches");
    std::fs::write(f.models.path().join("drafts/d.gguf"), "GGUF-larger-draft").unwrap();
    let refused = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await
        .unwrap_err();
    let RuntimeError::Uncertain(text) = &refused else {
        panic!("{refused:?}")
    };
    assert_eq!(
        keystone_domain::diagnostics::classify(None, text),
        Some("checkpoint_mismatch"),
        "{text}"
    );
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        1,
        "nothing reached the engine"
    );
}

/// #226: the checkpoint files a gate advised to drop from the page cache;
/// `fail` makes every advice fail.
#[derive(Default)]
struct Advised {
    fail: bool,
    files: Mutex<Vec<String>>,
}

impl keystone_agent::page_cache::PageCacheAdvice for Advised {
    fn dont_need(&self, path: &str, _: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
        self.files.lock().unwrap().push(path.to_owned());
        if self.fail {
            return Err(std::io::Error::from_raw_os_error(5)); // EIO
        }
        Ok(())
    }
}

/// #226: an embedded gate over `f`'s first Initialize that advises through
/// `advised`, with the engine calls it lets through.
fn advised_gate(f: &Fixture, advised: Arc<Advised>) -> (Arc<CheckpointGate>, Arc<Counting>) {
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::with_page_cache_advice(
        inner.clone(),
        f.owner.clone(),
        Arc::new(CheckpointVerifier::in_memory()),
        &work,
        advised,
    );
    (gate, inner)
}

// #226 (SPEC §7.2): on unified memory the embedded gate gives back the page
// cache of every file of the checkpoint after it verified it, before the
// engine is asked to start one. A parked engine's wake keeps its context and
// is left alone; a restart-parked deployment's wake starts a new engine and
// gives it back too. An advice that fails stops nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_drops_the_checkpoint_page_cache_before_an_engine_starts() {
    for (residency, fail) in [("deep", false), ("restart_only", false), ("deep", true)] {
        let f = fixture(|deployment| deployment["residency"] = json!(residency));
        let toy = f.models.path().join("toy");
        std::fs::create_dir_all(toy.join("nested")).unwrap();
        std::fs::write(toy.join("nested/vocab.txt"), "a b c").unwrap();
        std::fs::write(toy.join(".download.lock"), "").unwrap();
        let advised = Arc::new(Advised {
            fail,
            ..Default::default()
        });
        let (gate, inner) = advised_gate(&f, advised.clone());
        let case = format!("{residency}, failing: {fail}");
        let _ = gate
            .execute_persisted(&step(&f, RuntimeAction::Initialize))
            .await;
        assert_eq!(inner.0.load(Ordering::SeqCst), 1, "{case}");
        let files = [
            "config.json",
            "model.safetensors",
            "nested/vocab.txt",
            "tokenizer.json",
        ];
        assert_eq!(*advised.files.lock().unwrap(), files, "{case}");
        let _ = gate
            .execute_persisted(&step(&f, RuntimeAction::Restore))
            .await;
        assert_eq!(inner.0.load(Ordering::SeqCst), 2, "{case}");
        let restarted = if residency == "restart_only" { 2 } else { 1 };
        assert_eq!(
            advised.files.lock().unwrap().len(),
            files.len() * restarted,
            "{case}"
        );
    }
}

// T26 (#226, ADR 0019): on memory distinct from the GPU's the embedded gate
// leaves the page cache alone. The store keeps one policy per fixture, so the
// gate's resolved domain is turned `distinct` in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_leaves_the_page_cache_alone_on_distinct_memory() {
    let f = fixture(|_| {});
    let advised = Arc::new(Advised::default());
    let (mut gate, inner) = advised_gate(&f, advised.clone());
    Arc::get_mut(&mut gate)
        .unwrap()
        .effective
        .host
        .domains
        .get_mut("unified")
        .unwrap()
        .memory = keystone_config::effective::DomainMemory::Distinct;
    let _ = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await;
    assert_eq!(inner.0.load(Ordering::SeqCst), 1);
    assert!(advised.files.lock().unwrap().is_empty());
}

// T37, ADR 0014 §7: a checkpoint that cannot be measured says why; only a
// measured difference is a digest mismatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmeasurable_checkpoint_names_its_reason_not_a_mismatch() {
    let f = fixture(|_| {});
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("config.json"), "{}").unwrap();
    let config = f.models.path().join("toy/config.json");
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(outside.path().join("config.json"), &config).unwrap();
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::new(
        inner.clone(),
        f.owner.clone(),
        Arc::new(CheckpointVerifier::in_memory()),
        &work,
    );
    let refused = gate
        .execute_persisted(&step(&f, RuntimeAction::Initialize))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, RuntimeError::Uncertain(text)
            if text == "the checkpoint could not be measured (unsafe_file)"),
        "{refused:?}"
    );
    assert_eq!(
        inner.0.load(Ordering::SeqCst),
        0,
        "nothing reached the engine"
    );
}

// T37, ADR 0014 §7: a host that refuses to measure a first placement passes
// its reason through; other failures keep the unrecorded text.
#[tokio::test]
async fn a_refused_first_placement_measurement_names_its_reason() {
    let f = fixture(|_| {});
    let refused = first_placement_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async { Err::<Measured, _>(MeasureError::Refused("unsafe_file".into())) },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, RuntimeError::Uncertain(text)
            if text == "the checkpoint could not be measured (unsafe_file)"),
        "{refused:?}"
    );
    let unmeasured = first_placement_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async { Err::<Measured, _>(MeasureError::Unavailable) },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&unmeasured, RuntimeError::Uncertain(text)
            if text == "the checkpoint digest was not recorded before launch"),
        "{unmeasured:?}"
    );
}

/// Remove the revision's digest row, as for a revision accepted before WE3
/// (schema v20), whose launches were parked without any digest.
fn make_legacy(f: &Fixture) {
    let sql = rusqlite::Connection::open(f._state.path().join("srv.sqlite3")).unwrap();
    sql.execute(
        "DELETE FROM checkpoint_digests WHERE deployment_id=?1 AND revision=?2",
        rusqlite::params![f.fence.deployment_id, f.fence.revision],
    )
    .unwrap();
    assert!(f
        .owner
        .lock()
        .unwrap()
        .store()
        .checkpoint_digest(&f.fence.deployment_id, f.fence.revision)
        .unwrap()
        .is_none());
}

/// A declared canonical content fingerprint the fixture's checkpoint does not
/// measure to.
fn declared_other(deployment: &mut Value) {
    deployment["model"]["content_fingerprint"] = json!(format!("sha256:{}", "9".repeat(64)));
}

// T14 T15 T33: owner decision 5. Waking a launch parked before digests
// existed first measures its checkpoint on the host and records the digest
// under the same validation as a first placement, then wakes with it. A
// recorded digest is carried without measuring again.
#[tokio::test]
async fn a_legacy_wake_measures_and_records_the_digest_first() {
    let f = fixture(|_| {});
    make_legacy(&f);
    let digest = format!("sha256:{}", "2".repeat(64));
    let calls = AtomicUsize::new(0);
    let measure = || {
        calls.fetch_add(1, Ordering::SeqCst);
        let digest = digest.clone();
        async move {
            Ok(Measured {
                other_weight_files_json: String::new(),
                excluded_weight_files_json: String::new(),
                excluded_weight_bytes: 0,
                digest,
                weights_bytes: 7,
                state_slot_bytes: None,
                layout: None,
                provenance: DigestProvenance::Measured,
                tables: None,
                gguf: None,
                model_type: None,
                pool_basis: None,
            })
        }
    };
    let woken = wake_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        measure,
    )
    .await
    .unwrap();
    assert_eq!(woken, digest);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let record = record_of(&f);
    assert_eq!(record.state, DigestState::Recorded);
    assert_eq!(record.digest.as_deref(), Some(digest.as_str()));
    // Recorded now: the next wake carries it without asking the host.
    let again = wake_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async { Err::<Measured, _>(MeasureError::Unavailable) },
    )
    .await
    .unwrap();
    assert_eq!(again, digest);
}

// T14 T15: a measurement that is not the declared canonical fingerprint is a
// mismatch: the wake is refused with `checkpoint_mismatch` before anything is
// sent, and the launch stays parked. A host that cannot measure refuses the
// wake without effect and leaves the digest unrecorded.
#[tokio::test]
async fn a_legacy_wake_is_refused_on_mismatch_or_without_a_measurement() {
    let f = fixture(declared_other);
    make_legacy(&f);
    let unmeasured = wake_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async { Err::<Measured, _>(MeasureError::Unavailable) },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(unmeasured, RuntimeError::Unsupported),
        "{unmeasured:?}"
    );
    let refused = wake_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async {
            Ok(Measured {
                other_weight_files_json: String::new(),
                excluded_weight_files_json: String::new(),
                excluded_weight_bytes: 0,
                digest: format!("sha256:{}", "2".repeat(64)),
                weights_bytes: 7,
                state_slot_bytes: None,
                layout: None,
                provenance: DigestProvenance::Measured,
                tables: None,
                gguf: None,
                model_type: None,
                pool_basis: None,
            })
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, RuntimeError::Refused(ref reason) if reason == "checkpoint_mismatch"),
        "{refused:?}"
    );
    assert_eq!(record_of(&f).state, DigestState::Mismatch);
}

// T14 T15 T33: a first placement whose checkpoint does not measure to the
// declared canonical fingerprint is refused with `checkpoint_mismatch` before
// the launch is sent, not reported as uncertain ownership (M48 soak,
// 2026-09-24). A matching measurement is recorded and launched with; a host
// that cannot measure leaves the digest unrecorded and the launch uncertain.
#[tokio::test]
async fn a_first_placement_mismatch_is_refused_as_checkpoint_mismatch() {
    let f = fixture(declared_other);
    let refused = first_placement_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async {
            Ok(Measured {
                other_weight_files_json: String::new(),
                excluded_weight_files_json: String::new(),
                excluded_weight_bytes: 0,
                digest: format!("sha256:{}", "2".repeat(64)),
                weights_bytes: 7,
                state_slot_bytes: None,
                layout: None,
                provenance: DigestProvenance::Measured,
                tables: None,
                gguf: None,
                model_type: None,
                pool_basis: None,
            })
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, RuntimeError::Refused(ref reason) if reason == "checkpoint_mismatch"),
        "{refused:?}"
    );
    assert_eq!(record_of(&f).state, DigestState::Mismatch);

    let f = fixture(|_| {});
    let unmeasured = first_placement_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || async { Err::<Measured, _>(MeasureError::Unavailable) },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(unmeasured, RuntimeError::Uncertain(_)),
        "{unmeasured:?}"
    );
    assert_ne!(record_of(&f).state, DigestState::Recorded);
    let digest = format!("sha256:{}", "2".repeat(64));
    let placed = first_placement_digest(
        &f.owner,
        &f.fence.deployment_id,
        f.fence.revision,
        "lab",
        || {
            let digest = digest.clone();
            async move {
                Ok(Measured {
                    other_weight_files_json: String::new(),
                    excluded_weight_files_json: String::new(),
                    excluded_weight_bytes: 0,
                    digest,
                    weights_bytes: 7,
                    state_slot_bytes: None,
                    layout: None,
                    provenance: DigestProvenance::Measured,
                    tables: None,
                    gguf: None,
                    model_type: None,
                    pool_basis: None,
                })
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(placed, digest);
    assert_eq!(record_of(&f).state, DigestState::Recorded);
}

// T14 T15 T33: the embedded gate wakes a legacy launch after measuring and
// recording its digest, and refuses a mismatching one with
// `checkpoint_mismatch` before the engine is asked anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedded_gate_wakes_a_legacy_launch_only_on_a_recorded_match() {
    for (edit, matches) in [
        (None, true),
        (Some(declared_other as fn(&mut Value)), false),
    ] {
        let f = fixture(|deployment| {
            if let Some(edit) = edit {
                edit(deployment)
            }
        });
        let work = {
            let o = f.owner.lock().unwrap();
            o.store()
                .accept_start(o.session(), &f.fence, 100, 100_100)
                .unwrap();
            o.store().next_initialize(o.session()).unwrap().unwrap()
        };
        make_legacy(&f);
        let inner = Arc::new(Counting::default());
        let gate = CheckpointGate::new(
            inner.clone(),
            f.owner.clone(),
            Arc::new(CheckpointVerifier::in_memory()),
            &work,
        );
        let woken = gate
            .execute_persisted(&step(&f, RuntimeAction::Restore))
            .await;
        if matches {
            assert_eq!(inner.0.load(Ordering::SeqCst), 1, "the wake proceeds");
            assert_eq!(record_of(&f).state, DigestState::Recorded);
        } else {
            assert!(
                matches!(woken, Err(RuntimeError::Refused(ref reason)) if reason == "checkpoint_mismatch"),
                "{woken:?}"
            );
            assert_eq!(
                inner.0.load(Ordering::SeqCst),
                0,
                "nothing reached the engine"
            );
            assert_eq!(record_of(&f).state, DigestState::Mismatch);
        }
    }
}

/// A host that never finishes a measurement, and says when one was dropped.
struct Hanging {
    started: tokio::sync::Semaphore,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}
impl DigestSource for Hanging {
    fn reachable(&self, _: &str) -> bool {
        true
    }
    fn measure(&self, _: PendingDigest) -> MeasureFuture {
        struct Flag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        self.started.add_permits(1);
        let flag = Flag(self.dropped.clone());
        Box::pin(async move {
            let _flag = flag;
            std::future::pending().await
        })
    }
}

// ADR 0014 §7 (review finding 15): a measurement belongs to its supervisor.
// Aborting the supervisor (role shutdown) aborts the measurement, which then
// no longer holds the owned coordinator state; the digest stays pending.
// T34
#[tokio::test]
async fn an_aborted_supervisor_aborts_its_measurements() {
    let f = fixture(|_| {});
    let source = Arc::new(Hanging {
        started: tokio::sync::Semaphore::new(0),
        dropped: Default::default(),
    });
    let handle = CheckpointDigests::new(f.owner.clone(), source.clone()).spawn();
    tokio::time::timeout(Duration::from_secs(10), source.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    handle.abort();
    let _ = handle.await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !source.dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the measurement outlived its supervisor");
    assert_eq!(record_of(&f).state, DigestState::Pending);
}

// T45 (ADR 0034 §4): a remote host's sizing and digest evidence carry B and
// C of an automatic LMCache pool to the store; an older host's (both zero)
// carries none.
#[test]
fn remote_evidence_carries_the_pool_basis_it_names() {
    let basis = keystone_config::lmcache::PoolBasis {
        bytes_per_token: 147_456,
        context_tokens: 32_768,
    };
    let result = |state: &str, bytes: u64, tokens: u64| pb::MemberExecutionResult {
        checkpoint: Some(pb::CheckpointDigestEvidence {
            state: state.into(),
            digest: format!("sha256:{}", "1".repeat(64)),
            weights_bytes: 7,
            total_bytes: 7,
            provenance: "measured".into(),
            kv_bytes_per_token: bytes,
            pool_context_tokens: tokens,

            other_weight_files_json: if state == "sized" {
                String::new()
            } else {
                r#"{"file_count":1,"total_bytes":9,"files":[{"path":"original.safetensors","bytes":9}]}"#.into()
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let measured = measured_from(&result("computed", 147_456, 32_768)).unwrap();
    assert_eq!(measured.pool_basis, Some(basis));
    let sized = sized_from(&result("sized", 147_456, 32_768)).unwrap();
    assert_eq!(sized.pool_basis, Some(basis));
    assert!(measured
        .other_weight_files_json
        .contains("original.safetensors"));
    assert_eq!(
        measured_from(&result("computed", 0, 0)).unwrap().pool_basis,
        None
    );
    assert_eq!(sized_from(&result("sized", 0, 0)).unwrap().pool_basis, None);
}

#[test]
fn oversized_remote_diagnostic_does_not_discard_the_measurement() {
    let result = pb::MemberExecutionResult {
        checkpoint: Some(pb::CheckpointDigestEvidence {
            state: "computed".into(),
            digest: format!("sha256:{}", "1".repeat(64)),
            weights_bytes: 7,
            provenance: "measured".into(),
            other_weight_files_json: " ".repeat(4097),
            ..Default::default()
        }),
        ..Default::default()
    };
    let measured = measured_from(&result).unwrap();
    assert_eq!(measured.weights_bytes, 7);
    assert!(measured.other_weight_files_json.is_empty());
}

#[test]
fn recording_an_unusable_measurement_preserves_the_source_aware_hint() {
    let f = fixture(|deployment| {
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["engine_config"] = json!({"memory":{"request":"10GiB"}});
    });
    let measured = Measured {
        digest: format!("sha256:{}", "1".repeat(64)),
        weights_bytes: 4 << 30,
        state_slot_bytes: None,
        layout: None,
        provenance: DigestProvenance::Measured,
        tables: None,
        gguf: None,
        model_type: None,
        pool_basis: None,
        other_weight_files_json:
            r#"{"file_count":1,"total_bytes":900,"files":[{"path":"original.bin","bytes":900}]}"#
                .into(),
        excluded_weight_files_json: String::new(),
        excluded_weight_bytes: 0,
    };
    assert_eq!(
        record(
            &f.owner,
            &f.fence.deployment_id,
            f.fence.revision,
            "lab",
            &measured,
        )
        .unwrap(),
        RecordOutcome::Unusable
    );
    let reason = record_of(&f).diagnostic.unwrap();
    assert!(reason.contains("weight_bytes=4294967296"), "{reason}");
    assert!(
        reason.contains("across the whole source (1 files, 900 bytes)"),
        "{reason}"
    );
    assert!(
        reason.contains("largest: original.bin (900 bytes)"),
        "{reason}"
    );
    assert!(
        reason.contains("Remove the copies the engine does not load"),
        "{reason}"
    );
    assert!(
        !reason.contains("model.source.huggingface.files"),
        "{reason}"
    );
}

// #332: a later measurement with the recorded digest and another weight size
// is a mismatch, and must not replace the excluded files of the record.
#[test]
fn a_mismatching_measurement_keeps_the_recorded_excluded_files() {
    let f = fixture(|_| {});
    let measured = |weights_bytes: i64, path: &str| Measured {
        digest: format!("sha256:{}", "1".repeat(64)),
        weights_bytes,
        state_slot_bytes: None,
        layout: None,
        provenance: DigestProvenance::Measured,
        tables: None,
        gguf: None,
        model_type: None,
        pool_basis: None,
        other_weight_files_json: String::new(),
        excluded_weight_files_json: format!(
            r#"{{"file_count":1,"total_bytes":900,"files":[{{"path":"{path}","bytes":900}}]}}"#
        ),
        excluded_weight_bytes: 0,
    };
    let record_one = |measured: &Measured| {
        record(
            &f.owner,
            &f.fence.deployment_id,
            f.fence.revision,
            "lab",
            measured,
        )
        .unwrap()
    };
    assert!(matches!(
        record_one(&measured(7, "original/model.safetensors")),
        RecordOutcome::Recorded { .. }
    ));
    assert_eq!(
        record_one(&measured(8, "elsewhere/other.safetensors")),
        RecordOutcome::Mismatch
    );
    let excluded = record_of(&f).excluded_weight_files.unwrap();
    assert_eq!(excluded.files.len(), 1);
    assert_eq!(excluded.files[0].path, "original/model.safetensors");
}

fn minimal_safetensors(tensor: &str, dtype: &str, shape: &[usize], payload: &[u8]) -> Vec<u8> {
    let header = json!({
        tensor: {
            "dtype": dtype,
            "shape": shape,
            "data_offsets": [0, payload.len()],
        }
    })
    .to_string();
    let mut out = Vec::with_capacity(8 + header.len() + payload.len());
    out.extend_from_slice(&(header.len() as u64).to_le_bytes());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(payload);
    out
}

// #332: when a checkpoint holds enough long-named proven copies that the
// optional excluded_weight_files_json diagnostic exceeds 4096 bytes and is
// dropped, re-measuring a revision recorded before narrowing still succeeds
// via the explicit excluded_weight_bytes count (both locally and over the
// wire), and the embedded launch gate still admits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_narrowing_record_survives_remeasurement_when_excluded_json_exceeds_4096_bytes() {
    let shard = minimal_safetensors("w", "F16", &[2], &[1, 2, 3, 4]);
    let copy_count = 25_usize;
    let f = fixture_on(|_, _, models| {
        let dir = models.join("toy");
        std::fs::remove_file(dir.join("model.safetensors")).unwrap();
        std::fs::write(dir.join("model-00001-of-00001.safetensors"), &shard).unwrap();
        std::fs::write(
            dir.join("model.safetensors.index.json"),
            json!({
                "metadata": {"total_size": shard.len()},
                "weight_map": {"w": "model-00001-of-00001.safetensors"}
            })
            .to_string(),
        )
        .unwrap();
        let copies_dir =
            dir.join("alt_copies_with_a_very_long_subdirectory_name_for_overflow_check");
        std::fs::create_dir_all(&copies_dir).unwrap();
        for i in 0..copy_count {
            let name = format!(
                "proven_duplicate_weight_shard_with_long_name_exceeding_four_kilobytes_listing_cap_{i:02}_{}.safetensors",
                "x".repeat(90)
            );
            std::fs::write(copies_dir.join(name), &shard).unwrap();
        }
    });
    let pending = {
        let o = f.owner.lock().unwrap();
        o.store()
            .pending_checkpoint_digests()
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    };
    let local = LocalDigests::new(Arc::new(CheckpointVerifier::in_memory()));
    let measured = local.measure(pending).await.unwrap();
    let expected_excluded = (copy_count * shard.len()) as u64;
    assert_eq!(measured.weights_bytes, shard.len() as i64);
    assert_eq!(measured.excluded_weight_bytes, expected_excluded);
    assert!(
        measured.excluded_weight_files_json.is_empty(),
        "expected JSON over 4096 bytes to be omitted"
    );

    // Record the pre-narrowing full weight count (indexed shard + all copies).
    let pre_narrowing_total = shard.len() as i64 + expected_excluded as i64;
    {
        let o = f.owner.lock().unwrap();
        assert_eq!(
            o.store()
                .record_checkpoint_measurement(
                    o.session(),
                    &f.fence.deployment_id,
                    f.fence.revision,
                    "lab",
                    &measured.digest,
                    pre_narrowing_total,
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
                digest: measured.digest.clone(),
                weights_bytes: pre_narrowing_total,
            }
        );
    }

    // Re-measuring with the narrowed result + excluded_weight_bytes matches
    // the pre-narrowing record even though excluded_weight_files_json is empty.
    assert_eq!(
        record(
            &f.owner,
            &f.fence.deployment_id,
            f.fence.revision,
            "lab",
            &measured,
        )
        .unwrap(),
        RecordOutcome::Recorded {
            digest: measured.digest.clone(),
            weights_bytes: pre_narrowing_total,
        }
    );
    assert!(record_of(&f).excluded_weight_files.is_none());

    // The same measurement over the wire (measured_from) carries excluded_weight_bytes.
    let wire = pb::MemberExecutionResult {
        checkpoint: Some(pb::CheckpointDigestEvidence {
            state: "computed".into(),
            digest: measured.digest.clone(),
            weights_bytes: measured.weights_bytes,
            file_count: (copy_count + 3) as u64,
            total_bytes: pre_narrowing_total as u64 + 1024,
            provenance: "measured".into(),
            excluded_weight_files_json: String::new(),
            excluded_weight_bytes: expected_excluded,
            ..Default::default()
        }),
        ..Default::default()
    };
    let from_wire = measured_from(&wire).unwrap();
    assert_eq!(from_wire.excluded_weight_bytes, expected_excluded);
    assert_eq!(
        record(
            &f.owner,
            &f.fence.deployment_id,
            f.fence.revision,
            "lab",
            &from_wire,
        )
        .unwrap(),
        RecordOutcome::Recorded {
            digest: measured.digest.clone(),
            weights_bytes: pre_narrowing_total,
        }
    );

    // And the embedded launch gate still admits the pre-narrowing revision.
    let work = {
        let o = f.owner.lock().unwrap();
        o.store()
            .accept_start(o.session(), &f.fence, 100, 100_100)
            .unwrap();
        o.store().next_initialize(o.session()).unwrap().unwrap()
    };
    let inner = Arc::new(Counting::default());
    let gate = CheckpointGate::new(
        inner,
        f.owner.clone(),
        Arc::new(CheckpointVerifier::in_memory()),
        &work,
    );
    assert!(
        gate.check().await.is_ok(),
        "pre-narrowing revision admitted"
    );
}
