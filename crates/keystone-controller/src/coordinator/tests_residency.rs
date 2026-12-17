//! W5: park, wake, preinitialize and idle policy driven by the real worker
//! against scripted engines that keep the W4 execution contract. A remote
//! binding answers a Restore with all four restore facts after its own fresh
//! probe; an embedded vLLM-shaped one answers each persisted step separately.
//! CPU only: nothing here qualifies an engine or a host.
use super::*;
use keystone_adapters::completion_probe::{CanaryEvidence, ProbeAnswer};
use keystone_adapters::decision_probe::DecisionAnswer;
use keystone_domain::completion::{EffectObservation, ExecutionIdentities, Milestone};
use keystone_store::ordinary_lifecycle::park::{IdlePolicy, WakeScope};
use keystone_store::wake_canary::WakeCanaryReference;
use std::sync::atomic::{AtomicI64, AtomicUsize};

/// How the scripted engine answers one residency action.
#[derive(Clone, Debug)]
enum Answer {
    Proven,
    Refused,
    Uncertain,
    BuildTimeout(Arc<Semaphore>, String),
    /// Never answers, as a reload or probe that hangs in the engine.
    Hang,
    /// The engine answers that the weight reload failed.
    ReloadFailed,
}

/// A remote (compound restore) or embedded (stepwise restore) engine.
struct Residency {
    gate: Arc<Gate>,
    compound: bool,
    clock: Arc<AtomicI64>,
    park: Mutex<Answer>,
    restore: Mutex<Answer>,
    /// How an embedded (stepwise) engine answers `ReloadWeights`.
    reload: Mutex<Answer>,
    /// (action, binding, generation, step id) of every call after Initialize.
    calls: Mutex<Vec<(RuntimeAction, String, i64, String)>>,
    /// Cleanups the scripted host carried out (the engine terminated).
    cleanups: AtomicUsize,
    /// What the host samples the engine's processes holding (none unless a
    /// test scripts it).
    residents: Mutex<Vec<keystone_domain::resources::ProcessResident>>,
    /// Owner decision 2026-10-09: what the engine answers the wake canary
    /// (generated text, or ADR 0030 §4's decision); `None` is an engine
    /// without one.
    canary: Mutex<Option<CanaryEvidence>>,
    /// The wake canary is asked but never answered.
    canary_hangs: std::sync::atomic::AtomicBool,
    /// The wake canary (or ADR 0035 §7's stall probe) is asked and fails.
    canary_fails: std::sync::atomic::AtomicBool,
    /// How long (test clock, ms) the engine takes to answer the wake canary.
    canary_takes: AtomicI64,
    /// (incarnation, generation) of every wake canary asked.
    canaries: Mutex<Vec<(String, i64)>>,
}

impl Residency {
    fn new(compound: bool, clock: Arc<AtomicI64>) -> Arc<Self> {
        Self::over(Gate::new(false), compound, clock)
    }
    /// ADR 0030: an engine whose Initialize is the Fake decision model,
    /// answering `/v1/systemone` with `response` and refusing chat.
    fn decision_model(response: serde_json::Value, clock: Arc<AtomicI64>) -> Arc<Self> {
        let fake = keystone_testkit::fake_engine::FakeEngine::with_lifecycle().with_decisions();
        fake.set_decision(response);
        Self::over(Gate::with_engine(false, fake), true, clock)
    }
    /// ADR 0036: an engine whose Initialize is the Fake embedding model,
    /// answering `/v1/embeddings` as `script` says and refusing chat and
    /// decisions.
    fn embedding_model(
        script: keystone_testkit::fake_engine::FakeEmbeddings,
        clock: Arc<AtomicI64>,
    ) -> Arc<Self> {
        let fake = keystone_testkit::fake_engine::FakeEngine::with_lifecycle().with_embeddings();
        fake.set_embeddings(script);
        Self::over(Gate::with_engine(false, fake), true, clock)
    }
    fn over(gate: Arc<Gate>, compound: bool, clock: Arc<AtomicI64>) -> Arc<Self> {
        gate.release.add_permits(64);
        Arc::new(Self {
            gate,
            compound,
            clock,
            park: Mutex::new(Answer::Proven),
            restore: Mutex::new(Answer::Proven),
            reload: Mutex::new(Answer::Proven),
            calls: Mutex::new(vec![]),
            cleanups: AtomicUsize::new(0),
            residents: Mutex::new(vec![]),
            canary: Mutex::new(None),
            canary_hangs: std::sync::atomic::AtomicBool::new(false),
            canary_fails: std::sync::atomic::AtomicBool::new(false),
            canary_takes: AtomicI64::new(0),
            canaries: Mutex::new(vec![]),
        })
    }
    fn actions(&self) -> Vec<RuntimeAction> {
        self.calls.lock().unwrap().iter().map(|c| c.0).collect()
    }
    fn generates(&self, tokens: &[u32]) {
        *self.canary.lock().unwrap() = Some(CanaryEvidence::Generated(ProbeAnswer {
            tokens: tokens.to_vec(),
            text: "Ready.".into(),
        }));
    }
    /// ADR 0030 §4: a decisions engine's answer to the fixed decision probe.
    fn decides(&self, choice: &str, billing: f64, shipping: f64, technical: f64) {
        *self.canary.lock().unwrap() = Some(CanaryEvidence::Decision(DecisionAnswer {
            choice: choice.into(),
            probabilities: vec![
                ("billing".into(), billing),
                ("shipping".into(), shipping),
                ("technical".into(), technical),
            ],
        }));
    }
    /// ADR 0036 §6: an embeddings engine's answer to the fixed embedding
    /// probe.
    fn embeds(&self, vector: &[f32]) {
        *self.canary.lock().unwrap() = Some(CanaryEvidence::Embedding(
            keystone_adapters::embedding_probe::EmbeddingAnswer {
                vector: vector.to_vec(),
            },
        ));
    }
}

fn extraction_model(clock: Arc<AtomicI64>) -> Arc<Residency> {
    let fake = keystone_testkit::FakeEngine::with_lifecycle().with_extractions(
        vec![keystone_config::extractions::FieldType::Number],
        serde_json::json!({"answers": {"amount_paid": {
            "type": "number", "value": 649, "guess": 649,
            "p_null": 0.01, "confidence": 0.99
        }}}),
    );
    let engine = Residency::over(Gate::with_engine(false, fake), true, clock);
    // A second probe cannot supply the first-readiness reference.
    engine.canary_fails.store(true, Ordering::SeqCst);
    engine
}

// T50 (ADR 0041 §§4–5): the answer that proved readiness must be durable
// before Initialize succeeds, even when a second extraction would fail.
#[tokio::test]
async fn extraction_readiness_persists_the_first_answer_without_a_second_probe() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = extraction_model(clock.clone());
    let w = residency_worker(
        owner,
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let (kind, version, declared, answer): (String, u32, String, String) = sql
        .query_row(
            "SELECT kind,probe_version,declared_field_types_json,answers_json
             FROM wake_canaries WHERE deployment_id=?1 AND instance_index=0",
            [&fence.deployment_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("a successful extraction launch already has its first answer");
    assert_eq!((kind.as_str(), version), ("extraction", 1));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&declared).unwrap(),
        serde_json::json!(["number"])
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&answer).unwrap()["amount_paid"]["guess"],
        649
    );
    assert!(
        engine.canaries.lock().unwrap().is_empty(),
        "no second probe"
    );
    assert_eq!(engine.gate.engine.extraction_requests(), 1);
    w.shutdown().await.unwrap();
}

// T50 (ADR 0041 §5, SPEC §6.1): an unwritable startup reference fails the
// launch, with dispatch closed; it is not silently deferred until a wake.
#[tokio::test]
async fn extraction_reference_storage_failure_fails_the_launch() {
    let (dir, owner, fence, observations) = setup().await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    sql.execute_batch(
        "CREATE TRIGGER refuse_extraction_reference BEFORE INSERT ON wake_canaries
         BEGIN SELECT RAISE(FAIL, 'injected extraction reference storage failure'); END;",
    )
    .unwrap();
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = extraction_model(clock.clone());
    let observed = clock.clone();
    let w = residency_worker_with(
        owner.clone(),
        observations,
        Arc::new(Mutex::new(engine)),
        clock,
        IdlePolicy::default(),
        Some(Arc::new(move |context: SettlementContext| {
            let at = observed.load(Ordering::SeqCst);
            Box::pin(async move {
                Ok(CleanupEvidence {
                    binding_id: context.binding_id,
                    incarnation: context.incarnation,
                    identities: context.identities,
                    observed_at_ms: at,
                    receipt: "scripted host verified failed extraction engine gone".into(),
                })
            })
        })),
    );
    let start = w.start(&fence, 100_000).unwrap();
    let status = start.wait(Duration::from_secs(30)).await.unwrap();
    assert_ne!(status, InitializeStatus::Completed, "{status:?}");
    assert!(!instance(&dir, &fence.deployment_id).1);
    assert_eq!(
        sql.query_row("SELECT COUNT(*) FROM wake_canaries", [], |r| r
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    until("the failed extraction launch is released", || {
        phase(&owner, &fence.deployment_id).is_none()
    })
    .await;
    let entries = owner
        .lock()
        .unwrap()
        .store()
        .journal_evidence(start.operation_id())
        .unwrap();
    assert!(
        entries.iter().any(
            |entry| entry.contains("could not persist the initial extraction canary reference")
        ),
        "the storage failure must have a clear reason: {entries:?}"
    );
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        None,
        "verified cleanup settled the failed launch"
    );
    w.shutdown().await.unwrap();
}

// T43 (ADR 0030 §3, SPEC §6.1): a decisions launch is ready only on a
// complete, well-formed answer to the fixed decision; a malformed one leaves
// the start unproven and dispatch closed. No chat probe is ever sent.
#[tokio::test]
async fn a_decisions_launch_is_ready_only_on_a_well_formed_decision() {
    use keystone_testkit::fake_engine::FakeEngine;
    let mut no_pick = FakeEngine::decision_answer("billing", [0.95, 0.02, 0.03]);
    no_pick["answers"]["route"]
        .as_object_mut()
        .unwrap()
        .remove("choice");
    let cases = [
        (
            FakeEngine::decision_answer("billing", [0.95, 0.02, 0.03]),
            true,
        ),
        // Not the option the state names: still a well-formed answer.
        (
            FakeEngine::decision_answer("shipping", [0.2, 0.7, 0.1]),
            true,
        ),
        (
            FakeEngine::decision_answer("billing", [0.95, 0.2, 0.03]),
            false,
        ),
        (
            FakeEngine::decision_answer("refunds", [0.95, 0.02, 0.03]),
            false,
        ),
        (no_pick, false),
        (serde_json::json!({"error": {"code": 400}}), false),
    ];
    for (response, well_formed) in cases {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::decision_model(response.clone(), clock.clone());
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock,
            IdlePolicy::default(),
        );
        let start = w.start(&fence, 100_000).unwrap();
        let status = start.wait(Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            status == InitializeStatus::Completed,
            well_formed,
            "{response}: {status:?}"
        );
        let (state, open, _, _) = instance(&dir, &fence.deployment_id);
        assert_eq!(open, well_formed, "{response}");
        assert_eq!(state == "ready", well_formed, "{response}");
        assert_eq!(engine.gate.engine.chat_requests(), 0);
        assert!(engine.gate.engine.decision_requests() >= 1);
        w.shutdown().await.unwrap();
    }
}

// T47 (ADR 0036 §5, SPEC §6.1): an embeddings launch is ready only on a
// complete, well-formed answer to the fixed embedding; a malformed one, one
// cut short or a zero vector leaves the start unproven and dispatch closed.
// No chat or decision probe is ever sent.
#[tokio::test]
async fn an_embeddings_launch_is_ready_only_on_a_well_formed_embedding() {
    use keystone_testkit::fake_engine::{EmbeddingFault, FakeEmbeddings};
    let cases = [
        (FakeEmbeddings::default(), true),
        (
            FakeEmbeddings {
                model_last: true,
                ..Default::default()
            },
            true,
        ),
        (
            FakeEmbeddings {
                fault: Some(EmbeddingFault::WrongCount),
                ..Default::default()
            },
            false,
        ),
        (
            FakeEmbeddings {
                fault: Some(EmbeddingFault::CutShort),
                ..Default::default()
            },
            false,
        ),
        (
            FakeEmbeddings {
                vector: vec![0.0, 0.0],
                ..Default::default()
            },
            false,
        ),
    ];
    for (script, well_formed) in cases {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::embedding_model(script.clone(), clock.clone());
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock,
            IdlePolicy::default(),
        );
        let start = w.start(&fence, 100_000).unwrap();
        let status = start.wait(Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            status == InitializeStatus::Completed,
            well_formed,
            "{script:?}: {status:?}"
        );
        let (state, open, _, _) = instance(&dir, &fence.deployment_id);
        assert_eq!(open, well_formed, "{script:?}");
        assert_eq!(state == "ready", well_formed, "{script:?}");
        assert_eq!(engine.gate.engine.chat_requests(), 0);
        assert_eq!(engine.gate.engine.decision_requests(), 0);
        assert!(engine.gate.engine.embedding_requests() >= 1);
        w.shutdown().await.unwrap();
    }
}

// T47 EM4 (ADR 0036 §§5, 6): the first launch records without comparing;
// every restart compares the retained reference before dispatch opens and
// records its operation-scoped verdict, including distance and tolerance.
#[tokio::test]
async fn an_embedding_restart_compares_before_ready_and_preserves_the_first_reference() {
    use keystone_testkit::fake_engine::FakeEmbeddings;
    use std::os::unix::fs::PermissionsExt;
    for (vector, passes) in [
        (vec![0.601, 0.799], true),
        (vec![0.8, 0.6], false),
        (vec![0.6, 0.8, 0.0], false),
    ] {
        let f = fixture::fixture();
        let fence = fixture::managed_edit(&f, "embedding-restart", |deployment, _| {
            deployment["api"] = serde_json::json!("embeddings");
        });
        let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("srv.sqlite3");
        f.sql
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner = Arc::new(Mutex::new(
            crate::ownership::OwnedCoordinatorState::open(dir.path()).unwrap(),
        ));
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::embedding_model(
            FakeEmbeddings {
                vector: vec![0.6, 0.8],
                ..Default::default()
            },
            clock.clone(),
        );
        engine.embeds(&[0.6, 0.8]);
        let slot = Arc::new(Mutex::new(engine.clone()));
        let settled = engine.clone();
        let settlement_clock = clock.clone();
        let w = residency_worker_with(
            owner.clone(),
            f.observations.clone(),
            slot.clone(),
            clock.clone(),
            IdlePolicy::default(),
            Some(Arc::new(move |context: SettlementContext| {
                let at = settlement_clock.load(Ordering::SeqCst);
                settled.cleanups.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    Ok(CleanupEvidence {
                        binding_id: context.binding_id,
                        incarnation: context.incarnation,
                        identities: context.identities,
                        observed_at_ms: at,
                        receipt: "scripted host proved the failed launch gone".into(),
                    })
                })
            })),
        );
        ready(&w, &fence).await;
        let baseline = embedding_reference(&owner, &dir, &engine, &fence.deployment_id);
        let generation = instance(&dir, &fence.deployment_id).2;
        let incarnation = engine.canaries.lock().unwrap()[0].0.clone();
        let events = owner
            .lock()
            .unwrap()
            .store()
            .events_after(None, 1000)
            .unwrap()
            .events;
        assert!(
            !events.iter().any(|e| e.kind == "embedding_canary_checked"),
            "a first launch has no baseline to compare"
        );
        let stop = w
            .commands()
            .administrative_stop(
                "operator",
                &fence.deployment_id,
                fence.revision,
                "stop",
                100_000,
            )
            .unwrap();
        until("the stop settled", || {
            operation(&owner, stop.operation_id()).0 == "succeeded"
        })
        .await;
        let reopened = keystone_store::Store::open(&path).unwrap();
        assert_eq!(
            reopened
                .wake_canary(&fence.deployment_id, 0, generation, &incarnation)
                .unwrap(),
            Some(WakeCanaryReference::Embedding(baseline.clone())),
            "the pre-stop reference survives a store reopen"
        );
        drop(reopened);

        let fresh = Residency::embedding_model(
            FakeEmbeddings {
                vector: vector.clone(),
                ..Default::default()
            },
            clock.clone(),
        );
        fresh.embeds(&vector);
        *slot.lock().unwrap() = fresh.clone();
        let start = w
            .commands()
            .start(
                "operator",
                &fence.deployment_id,
                fence.revision,
                "restart",
                100_000,
            )
            .unwrap();
        fresh.gate.entered().await;
        fresh.gate.release.add_permits(1);
        until("the restart settled", || {
            ["succeeded", "failed"].contains(&operation(&owner, start.operation_id()).0.as_str())
        })
        .await;
        assert_eq!(
            operation(&owner, start.operation_id()).0 == "succeeded",
            passes
        );
        let events = owner
            .lock()
            .unwrap()
            .store()
            .events_after(None, 1000)
            .unwrap()
            .events;
        let checked: Vec<_> = events
            .iter()
            .filter(|e| {
                e.kind == "embedding_canary_checked"
                    && e.operation_id.as_deref() == Some(start.operation_id())
            })
            .collect();
        assert_eq!(
            checked.len(),
            1,
            "a restart must persist its reference comparison"
        );
        let payload: serde_json::Value = serde_json::from_str(&checked[0].payload_json).unwrap();
        assert_eq!(payload["verdict"], if passes { "pass" } else { "fail" });
        assert_eq!(payload["instance_index"], 0);
        assert_eq!(payload["reference_generation"], generation);
        assert_eq!(payload["reference_incarnation"], incarnation);
        assert_eq!(payload["probe_kind"], "embedding");
        assert_eq!(payload["probe_version"], 1);
        assert_eq!(payload["reference_dimension"], 2);
        assert_eq!(payload["observed_dimension"], vector.len());
        assert_eq!(payload["tolerance"], baseline.tolerance);
        if vector.len() == 2 {
            let distance = ((f64::from(vector[0]) - f64::from(0.6f32)).powi(2)
                + (f64::from(vector[1]) - f64::from(0.8f32)).powi(2))
            .sqrt()
                / (f64::from(0.6f32).powi(2) + f64::from(0.8f32).powi(2)).sqrt();
            assert!((payload["relative_distance"].as_f64().unwrap() - distance).abs() < 1e-12);
        } else {
            assert!(
                payload["relative_distance"].is_null(),
                "different dimensions have no distance"
            );
        }
        let (state, open, _, _) = instance(&dir, &fence.deployment_id);
        if passes {
            assert_eq!((state.as_str(), open), ("ready", true));
            let ready = events
                .iter()
                .find(|e| {
                    e.kind == "ready_committed"
                        && e.operation_id.as_deref() == Some(start.operation_id())
                })
                .unwrap();
            assert!(checked[0].cursor.sequence < ready.cursor.sequence);
            assert_eq!(
                embedding_reference(&owner, &dir, &fresh, &fence.deployment_id),
                baseline
            );
        } else {
            assert_eq!((state.as_str(), open), ("stopped", false));
            assert_eq!(
                operation(&owner, start.operation_id()).1.as_deref(),
                Some("wake_mismatch")
            );
            assert_eq!(
                last_error(&dir, &fence.deployment_id).as_deref(),
                Some("wake_mismatch")
            );
            assert!(
                phase(&owner, &fence.deployment_id).is_none(),
                "released only after cleanup"
            );
            assert_eq!(engine.cleanups.load(Ordering::SeqCst), 2);
            assert!(!events.iter().any(|e| e.kind == "ready_committed"
                && e.operation_id.as_deref() == Some(start.operation_id())));
        }
        assert_eq!(fresh.gate.engine.chat_requests(), 0);
        assert_eq!(fresh.gate.engine.decision_requests(), 0);
        w.shutdown().await.unwrap();
    }
}

// T10 T47 (SPEC §6.3; ADR 0036 §§5–6): the mandatory pre-Ready
// embedding comparison remains Initialize work, so Stop must cancel it.
#[tokio::test]
async fn an_operator_stop_interrupts_the_embedding_readiness_comparison() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture::fixture();
    let fence = fixture::managed_edit(&f, "embedding-stop", |deployment, _| {
        deployment["api"] = serde_json::json!("embeddings");
    });
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    f.sql
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(
        crate::ownership::OwnedCoordinatorState::open(dir.path()).unwrap(),
    ));
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::embedding_model(Default::default(), clock.clone());
    engine.canary_hangs.store(true, Ordering::SeqCst);
    let w = residency_worker(
        owner.clone(),
        f.observations.clone(),
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    let _start = w.start(&fence, 100_000).unwrap();
    until("the embedding comparison started", || {
        !engine.canaries.lock().unwrap().is_empty()
    })
    .await;
    let stop = w
        .commands()
        .administrative_stop(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "stop-embedding-comparison",
            100_000,
        )
        .unwrap();
    until("the embedding loading stop settled", || {
        operation(&owner, stop.operation_id()).0 == "succeeded"
    })
    .await;
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(instance(&dir, &fence.deployment_id).0, "stopped");
    assert!(!instance(&dir, &fence.deployment_id).1);
    let events = owner
        .lock()
        .unwrap()
        .store()
        .events_after(None, 1000)
        .unwrap()
        .events;
    assert!(!events.iter().any(|event| event.kind == "ready_committed"));
    w.shutdown().await.unwrap();
}

#[async_trait::async_trait]
impl EngineAdapter for Residency {
    fn can_stop_initializing(&self) -> bool {
        true
    }
    async fn execute_persisted(
        &self,
        command: &RuntimeCommand,
    ) -> Result<EffectObservation, RuntimeError> {
        let c = &command.context;
        if command.action == RuntimeAction::Initialize {
            return self.gate.execute_persisted(command).await;
        }
        self.calls.lock().unwrap().push((
            command.action,
            c.binding_id.clone(),
            c.token.generation,
            c.token.step_id.clone(),
        ));
        let ExecutionIdentities::Retained(identities) = &c.identities else {
            return Err(RuntimeError::StaleRevision);
        };
        let answer = match command.action {
            RuntimeAction::Park => self.park.lock().unwrap().clone(),
            RuntimeAction::Restore => self.restore.lock().unwrap().clone(),
            RuntimeAction::ReloadWeights if !self.compound => self.reload.lock().unwrap().clone(),
            RuntimeAction::InvalidateCache | RuntimeAction::Probe if !self.compound => {
                Answer::Proven
            }
            _ => return Err(RuntimeError::Unsupported),
        };
        let facts = match (command.action, self.compound) {
            (RuntimeAction::Park, _) => vec![Milestone::MemoryReleased],
            (RuntimeAction::Restore, true) => vec![
                Milestone::AllocationsRestored,
                Milestone::WeightsUsable,
                Milestone::CacheValid,
                Milestone::ModelUsable,
            ],
            (RuntimeAction::Restore, false) => vec![Milestone::AllocationsRestored],
            (RuntimeAction::ReloadWeights, _) => vec![Milestone::WeightsUsable],
            (RuntimeAction::InvalidateCache, _) => vec![Milestone::CacheValid],
            (RuntimeAction::Probe, _) => vec![Milestone::ModelUsable],
            _ => return Err(RuntimeError::Unsupported),
        };
        match answer {
            Answer::Refused => Err(RuntimeError::Unsupported),
            Answer::Uncertain => Err(RuntimeError::Uncertain("scripted: outcome lost".into())),
            Answer::BuildTimeout(release, reason) => {
                release.acquire().await.unwrap().forget();
                Err(RuntimeError::Uncertain(reason))
            }
            Answer::Hang => std::future::pending().await,
            Answer::ReloadFailed => Err(RuntimeError::ReloadFailed(
                "scripted: reload_weights raised".into(),
            )),
            Answer::Proven => Ok(EffectObservation {
                token: c.token.clone(),
                binding_id: c.binding_id.clone(),
                incarnation: c.incarnation.clone(),
                identities: identities.clone(),
                observed_at_ms: self.clock.load(Ordering::SeqCst),
                receipt: format!("scripted {:?}", command.action),
                facts,
                kernel_builds: Vec::new(),
                extraction_probe: None,
                cache_salt_supported: false,
            }),
        }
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
    async fn wake_canary(
        &self,
        context: &keystone_domain::completion::StepExecutionContext,
        max_tokens: u32,
        _: Duration,
    ) -> Result<keystone_adapters::completion_probe::CanaryAnswer, RuntimeError> {
        // ADR 0035 §7: the stall probe of an instance on several GPUs is
        // the same probe, one token.
        assert!(
            [
                crate::wake_canary::CANARY_TOKENS,
                crate::group_stall::STALL_PROBE_TOKENS
            ]
            .contains(&max_tokens),
            "{max_tokens}"
        );
        self.canaries
            .lock()
            .unwrap()
            .push((context.incarnation.clone(), context.token.generation));
        if self.canary_hangs.load(Ordering::SeqCst) {
            return std::future::pending().await;
        }
        if self.canary_fails.load(Ordering::SeqCst) {
            return Err(RuntimeError::Uncertain("the engine did not answer".into()));
        }
        // The answer comes `canary_takes` later, and is observed then.
        let takes = self.canary_takes.load(Ordering::SeqCst);
        let observed_at_ms = self.clock.fetch_add(takes, Ordering::SeqCst) + takes;
        let answer = self
            .canary
            .lock()
            .unwrap()
            .clone()
            .ok_or(RuntimeError::Unsupported)?;
        Ok(keystone_adapters::completion_probe::CanaryAnswer {
            answer,
            observed_at_ms,
        })
    }
}

/// Observations sampled at the test clock, so they stay fresh as it moves,
/// with the residents the scripted host reports for its engine's processes.
struct Fresh {
    observations: Vec<MemoryObservation>,
    clock: Arc<AtomicI64>,
    engine: Arc<Residency>,
}
impl ServiceObservation for Fresh {
    fn observe(&self, _: String) -> ObservationFuture {
        let at = self.clock.load(Ordering::SeqCst);
        let values = self
            .observations
            .iter()
            .cloned()
            .map(|mut o| {
                o.sampled_at_ms = at;
                o
            })
            .collect();
        Box::pin(async move { Ok(values) })
    }
    fn observe_with_residents(&self, host: String) -> ResidentObservationFuture {
        let observed = self.observe(host);
        let residents = self.engine.residents.lock().unwrap().clone();
        Box::pin(async move { Ok((observed.await?, residents)) })
    }
}

/// A worker whose every binding is driven through `engine`, as a remote host
/// binding is: no local process tools, cleanup proven by the "host".
fn residency_worker(
    owner: SharedCoordinatorState,
    observations: Vec<MemoryObservation>,
    engine: Arc<Residency>,
    clock: Arc<AtomicI64>,
    idle: IdlePolicy,
) -> OwnedCoordinator {
    residency_worker_with(
        owner,
        observations,
        Arc::new(Mutex::new(engine)),
        clock,
        idle,
        None,
    )
}

/// As [`residency_worker`], each new launch bound to the engine `slot` holds
/// when it starts.
fn residency_worker_with(
    owner: SharedCoordinatorState,
    observations: Vec<MemoryObservation>,
    slot: Arc<Mutex<Arc<Residency>>>,
    clock: Arc<AtomicI64>,
    idle: IdlePolicy,
    settlement: Option<SettlementExecutor>,
) -> OwnedCoordinator {
    let now = clock.clone();
    let engine = slot.lock().unwrap().clone();
    OwnedCoordinator::spawn_with_execution_bindings(
        owner,
        Arc::new(Fresh {
            observations,
            clock: clock.clone(),
            engine: engine.clone(),
        }),
        Arc::new(move || Ok(now.load(Ordering::SeqCst))),
        CoordinatorOptions {
            retry_cooldown: Duration::from_millis(50),
            idle,
            ..Default::default()
        },
        Arc::new(move |_: &InitializeWork| {
            let observed = clock.clone();
            let bound = slot.lock().unwrap().clone();
            let terminated = bound.clone();
            let binding = ExecutionBinding::remote(
                bound,
                Arc::new(move |context: CleanupExecutionContext| {
                    let at = observed.load(Ordering::SeqCst);
                    terminated.cleanups.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        Ok(CleanupEvidence {
                            binding_id: context.binding_id,
                            incarnation: context.incarnation,
                            identities: context.identities,
                            observed_at_ms: at,
                            receipt: "scripted host observed the owned group gone".into(),
                        })
                    })
                }),
            );
            Ok(match &settlement {
                Some(settle) => binding.with_settlement(settle.clone()),
                None => binding,
            })
        }),
    )
    .unwrap()
}

/// (observed state, dispatch open, generation, host) of instance 0.
fn instance(dir: &tempfile::TempDir, deployment: &str) -> (String, bool, i64, Option<String>) {
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    sql.query_row(
        "SELECT observed_state,dispatch_enabled=1,generation,host_id FROM deployment_instances WHERE deployment_id=?1 AND instance_index=0",
        [deployment],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

fn operation(owner: &SharedCoordinatorState, id: &str) -> (String, Option<String>) {
    let o = owner.lock().unwrap();
    let row = o.store().get_operation(id).unwrap().unwrap();
    (
        match row.state {
            keystone_store::deployments::OpState::Pending => "pending",
            keystone_store::deployments::OpState::Running => "running",
            keystone_store::deployments::OpState::Succeeded => "succeeded",
            keystone_store::deployments::OpState::Failed => "failed",
        }
        .to_string(),
        row.error_code,
    )
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn phase(owner: &SharedCoordinatorState, deployment: &str) -> Option<ResourcePhase> {
    let o = owner.lock().unwrap();
    o.store()
        .resource_snapshot()
        .unwrap()
        .owners
        .get(deployment)
        .map(|f| f.phase)
}

async fn ready(worker: &OwnedCoordinator, fence: &DeploymentFence) {
    let start = worker.start(fence, 100_000).unwrap();
    assert_eq!(
        start.wait(Duration::from_secs(30)).await.unwrap(),
        InitializeStatus::Completed
    );
}

// T16 T15 (ADR 0013 §4 sticky parked placement): park, then two simultaneous
// on-demand requests join one restore of the same launch on the same host,
// under the same generation, and dispatch reopens only on the restore's
// usable-model evidence.
#[tokio::test]
async fn a_remote_park_and_on_demand_wake_restore_the_same_launch_in_place() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let (_, open, generation, host) = instance(&dir, &fence.deployment_id);
    assert!(open);
    let park = w
        .commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park",
            100_000,
        )
        .unwrap();
    until("parked", || {
        instance(&dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    assert_eq!(operation(&owner, &park.operation_id).0, "succeeded");
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        Some(ResourcePhase::Parked)
    );
    assert!(
        !instance(&dir, &fence.deployment_id).1,
        "a parked instance never dispatches"
    );

    let port = crate::coordinator_port::CoordinatorLifecycle::new(w.commands());
    use crate::port::LifecyclePort;
    let (first, second) = tokio::join!(
        port.auto_activate(&fence.deployment_id),
        port.auto_activate(&fence.deployment_id)
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(first.operation_id, second.operation_id, "T15: one restore");
    assert_eq!(
        port.wait_terminal(&first).await.unwrap(),
        keystone_domain::LifecycleState::Ready
    );
    let (state, open, now_generation, now_host) = instance(&dir, &fence.deployment_id);
    assert_eq!((state.as_str(), open), ("ready", true));
    assert_eq!(now_generation, generation, "the same incarnation woke");
    assert_eq!(now_host, host, "a parked instance wakes on its own host");
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        Some(ResourcePhase::Ready)
    );
    let calls = engine.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().map(|c| c.0).collect::<Vec<_>>(),
        [RuntimeAction::Park, RuntimeAction::Restore]
    );
    assert!(calls.iter().all(|c| c.1 == calls[0].1 && c.2 == generation));
    w.shutdown().await.unwrap();
}

// T20 (W4 hand-off): a wake refused before any effect leaves the instance
// parked with its parked reservation; nothing is retried by itself.
#[tokio::test]
async fn a_refused_wake_leaves_the_instance_parked() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    *engine.restore.lock().unwrap() = Answer::Refused;
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    w.commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park",
            100_000,
        )
        .unwrap();
    until("parked", || {
        instance(&dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    let wake = w
        .commands()
        .wake(
            "router",
            &fence.deployment_id,
            WakeScope::OnDemand,
            fence.revision,
            "wake",
            100_000,
        )
        .unwrap()
        .unwrap();
    until("refused", || {
        operation(&owner, &wake.operation_id).0 == "failed"
    })
    .await;
    assert_eq!(
        operation(&owner, &wake.operation_id).1.as_deref(),
        Some("restore_refused")
    );
    assert_eq!(instance(&dir, &fence.deployment_id).0, "parked");
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        Some(ResourcePhase::Parked)
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        engine.actions(),
        [RuntimeAction::Park, RuntimeAction::Restore]
    );
    w.shutdown().await.unwrap();
}

// T20: a park refused before any effect settles at once; the launch serves
// again and its reservation returns to Ready.
#[tokio::test]
async fn a_refused_park_returns_the_launch_to_service() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    *engine.park.lock().unwrap() = Answer::Refused;
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let park = w
        .commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park",
            100_000,
        )
        .unwrap();
    until("refused", || {
        operation(&owner, &park.operation_id).0 == "failed"
    })
    .await;
    assert_eq!(
        operation(&owner, &park.operation_id).1.as_deref(),
        Some("park_refused")
    );
    let (state, open, _, _) = instance(&dir, &fence.deployment_id);
    assert_eq!((state.as_str(), open), ("ready", true));
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        Some(ResourcePhase::Ready)
    );
    w.shutdown().await.unwrap();
}

// T20 T22 (found live 2026-10-14): an embedded park refused before any effect
// names the closed reason the engine gave (a saver observation that never
// enrolled), not only that the engine is not quiescent.
#[test]
fn an_unobserved_engine_park_refusal_says_it_is_not_enrolled() {
    use keystone_adapters::traits::Unproven;
    let not = |unproven| {
        Ok(Quiescence {
            quiescent: false,
            unproven,
        })
    };
    assert_eq!(
        super::super::quiescence_refusal(not(Some(Unproven::ObservationNotEnrolled))).as_deref(),
        Some("the engine's saver observation is not enrolled")
    );
    assert_eq!(
        super::super::quiescence_refusal(not(None)).as_deref(),
        Some("the engine is not quiescent")
    );
    assert_eq!(
        super::super::quiescence_refusal(Ok(Quiescence {
            quiescent: true,
            unproven: None,
        })),
        None
    );
    assert_eq!(
        super::super::quiescence_refusal(Err(AdapterError::UnsupportedCapability)),
        None
    );
}

// T20, AGENTS.md: an uncertain park keeps the peak reservation and the claim,
// is never sent again, and only an operator stop's gone evidence releases it.
#[tokio::test]
async fn an_uncertain_park_keeps_accounting_until_a_stop_proves_it_gone() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    *engine.park.lock().unwrap() = Answer::Uncertain;
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let park = w
        .commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park",
            100_000,
        )
        .unwrap();
    let port = crate::coordinator_port::CoordinatorLifecycle::new(w.commands());
    use crate::port::LifecyclePort;
    let handle = crate::operations::OperationHandle {
        operation_id: keystone_domain::OperationId(park.operation_id.clone()),
        deployment_id: fence.deployment_id.clone(),
    };
    assert!(matches!(
        port.wait_terminal(&handle).await,
        Err(crate::fault::LifecycleFault::Uncertain(_))
    ));
    assert_eq!(
        phase(&owner, &fence.deployment_id),
        Some(ResourcePhase::Parking)
    );
    assert!(!instance(&dir, &fence.deployment_id).1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.actions(), [RuntimeAction::Park], "never repeated");
    let stop = w
        .commands()
        .administrative_stop(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "stop",
            100_000,
        )
        .unwrap();
    until("released", || phase(&owner, &fence.deployment_id).is_none()).await;
    assert_eq!(instance(&dir, &fence.deployment_id).0, "stopped");
    assert_eq!(operation(&owner, stop.operation_id()).0, "succeeded");
    assert_eq!(
        operation(&owner, &park.operation_id),
        ("failed".into(), Some("resolved_by_owned_cleanup".into()))
    );
    w.shutdown().await.unwrap();
}

// SPEC §9.1 (embedded vLLM): a restore runs weight wake, reload, KV wake and
// a fresh model probe, one persisted step each, before dispatch reopens.
#[tokio::test]
async fn an_embedded_restore_runs_each_step_and_probes_before_serving() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(false, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    w.commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park",
            100_000,
        )
        .unwrap();
    until("parked", || {
        instance(&dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    w.commands()
        .wake(
            "operator",
            &fence.deployment_id,
            WakeScope::All,
            fence.revision,
            "wake",
            100_000,
        )
        .unwrap()
        .unwrap();
    until("ready", || {
        instance(&dir, &fence.deployment_id).0 == "ready"
    })
    .await;
    assert!(instance(&dir, &fence.deployment_id).1);
    assert_eq!(
        engine.actions(),
        [
            RuntimeAction::Park,
            RuntimeAction::Restore,
            RuntimeAction::ReloadWeights,
            RuntimeAction::InvalidateCache,
            RuntimeAction::Probe
        ]
    );
    // Each persisted step is its own call, never a repeat of another.
    let steps: std::collections::BTreeSet<String> = engine
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.3.clone())
        .collect();
    assert_eq!(steps.len(), 5);
    w.shutdown().await.unwrap();
}

// T26 (SPEC §6.5): preinitialize runs start, verify (Ready) and park, and
// succeeds only when the instance is parked.
#[tokio::test]
async fn preinitialize_starts_verifies_and_parks() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    let receipt = w
        .commands()
        .preinitialize(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "pre",
            100_000,
        )
        .unwrap();
    until("preinitialized", || {
        operation(&owner, &receipt.operation_id).0 == "succeeded"
    })
    .await;
    assert_eq!(instance(&dir, &fence.deployment_id).0, "parked");
    assert_eq!(
        *engine.gate.calls.lock().unwrap(),
        [RuntimeAction::Initialize]
    );
    assert_eq!(engine.actions(), [RuntimeAction::Park]);
    w.shutdown().await.unwrap();
}

// T33 (SPEC §6.5): the controller owns idle policy. Ready-idle parks,
// parked-idle stops, and both leave on-demand activation enabled.
#[tokio::test]
async fn idle_timers_park_then_stop_and_keep_on_demand_activation() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock.clone(),
        IdlePolicy {
            ready_idle_ms: Some(10_000),
            parked_idle_ms: Some(20_000),
        },
    );
    ready(&w, &fence).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(
        instance(&dir, &fence.deployment_id).0,
        "ready",
        "not idle yet"
    );
    clock.store(13_000, Ordering::SeqCst);
    until("idle park", || {
        instance(&dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    clock.store(40_000, Ordering::SeqCst);
    until("idle stop", || {
        phase(&owner, &fence.deployment_id).is_none()
    })
    .await;
    assert_eq!(instance(&dir, &fence.deployment_id).0, "stopped");
    let admin: bool = {
        let o = owner.lock().unwrap();
        o.store().is_admin_stopped(&fence.deployment_id).unwrap()
    };
    assert!(!admin, "an idle stop leaves on-demand activation enabled");
    w.shutdown().await.unwrap();
}

/// As `setup`, with one deployment whose resources Keystone derives, so a
/// park's measured residue is recorded for its launch (ADR 0014 amendments
/// A13, A19).
async fn derived_setup() -> (
    tempfile::TempDir,
    SharedCoordinatorState,
    DeploymentFence,
    Vec<MemoryObservation>,
) {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture::fixture();
    let fence = fixture::managed_edit(&f, "grows", |deployment, _| {
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["engine_config"]["memory"] =
            serde_json::json!({"request": "8GiB", "kv_cache": "4GiB"});
    });
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    f.sql
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(
        crate::ownership::OwnedCoordinatorState::open(dir.path()).unwrap(),
    ));
    (dir, owner, fence, f.observations.clone())
}

/// The deployment's parked-charge growth, as status reports it.
fn growth(owner: &SharedCoordinatorState, deployment: &str) -> serde_json::Value {
    let o = owner.lock().unwrap();
    let snapshot = o.store().snapshot().unwrap();
    let d = snapshot
        .deployments
        .iter()
        .find(|d| d.id == deployment)
        .unwrap();
    serde_json::to_value(&d.parked).unwrap()["growth"][0].clone()
}

// T16 T20 (ADR 0014 amendment A19; found live 2026-10-09 on host A, vLLM
// 0.30.0 deep): the launch's parked charge grows on every park (3, 5.5, then
// 7 GiB against a 3 GiB first charge), so its fourth `park deployment` is a
// stop. Live, that stop's every read failed as corrupt (the park's receipt
// named it too), so the worker halted with it queued and the engine running.
// Now it runs as any stop does: the engine is terminated once, the instance
// is released on the host's gone evidence and reads stopped, the worker keeps
// running, and an operator's Stop afterwards is accepted.
#[tokio::test]
async fn a_park_the_growth_bound_turns_into_a_stop_runs_the_stop() {
    const GIB: i64 = 1 << 30;
    let (dir, owner, fence, observations) = derived_setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(false, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let generation = instance(&dir, &fence.deployment_id).2;
    // What the parked engine's two processes hold after each park (testkit
    // FakeEngine identities).
    let hold = |bytes: i64| {
        *engine.residents.lock().unwrap() = [(71, 100, bytes - GIB / 2), (72, 101, GIB / 2)]
            .into_iter()
            .map(
                |(pid, start_ticks, bytes)| keystone_domain::resources::ProcessResident {
                    pid,
                    boot_id: "fake-lifecycle-boot".into(),
                    start_ticks,
                    bytes,
                    device_bytes: bytes,
                    host_bytes: 0,
                    per_device: Vec::new(),
                },
            )
            .collect();
    };
    for (n, (bytes, state)) in [
        (3 * GIB, "within_limit"),
        (11 * GIB / 2, "within_limit"),
        (7 * GIB, "past_limit"),
    ]
    .into_iter()
    .enumerate()
    {
        hold(bytes);
        w.commands()
            .park(
                "operator",
                &fence.deployment_id,
                fence.revision,
                &format!("park-{n}"),
                100_000,
            )
            .unwrap();
        until("parked and measured", || {
            instance(&dir, &fence.deployment_id).0 == "parked"
                && growth(&owner, &fence.deployment_id)["last_bytes"] == bytes
        })
        .await;
        assert_eq!(growth(&owner, &fence.deployment_id)["state"], state);
        w.commands()
            .wake(
                "router",
                &fence.deployment_id,
                WakeScope::OnDemand,
                fence.revision,
                &format!("wake-{n}"),
                100_000,
            )
            .unwrap()
            .unwrap();
        until("woken", || {
            instance(&dir, &fence.deployment_id).0 == "ready"
        })
        .await;
    }
    assert_eq!(instance(&dir, &fence.deployment_id).2, generation);

    let stop = w
        .commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "park-3",
            100_000,
        )
        .unwrap();
    assert_eq!(growth(&owner, &fence.deployment_id)["state"], "stopped");
    assert_eq!(
        growth(&owner, &fence.deployment_id)["stop_operation_id"],
        stop.operation_id.as_str()
    );
    until("the growth stop settled", || {
        operation(&owner, &stop.operation_id).0 == "succeeded"
    })
    .await;
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1, "terminated once");
    assert_eq!(instance(&dir, &fence.deployment_id).0, "stopped");
    assert_eq!(phase(&owner, &fence.deployment_id), None, "released");
    let parks = engine
        .actions()
        .into_iter()
        .filter(|a| *a == RuntimeAction::Park)
        .count();
    assert_eq!(parks, 3, "the fourth park was never sent");
    assert!(
        matches!(w.status(), WorkerStatus::Running),
        "{:?}",
        w.status()
    );

    // Live, the operator's Stop was refused (`lifecycle_conflict`) behind the
    // stop that never ran. Now it is accepted and recorded, with nothing left
    // to terminate.
    let operator = w
        .commands()
        .administrative_stop(
            "operator",
            &fence.deployment_id,
            fence.revision,
            "stop",
            100_000,
        )
        .unwrap();
    until("operator stop settled", || {
        operation(&owner, operator.operation_id()).0 == "succeeded"
    })
    .await;
    assert!(owner
        .lock()
        .unwrap()
        .store()
        .is_admin_stopped(&fence.deployment_id)
        .unwrap());
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(instance(&dir, &fence.deployment_id).0, "stopped");
    assert_eq!(phase(&owner, &fence.deployment_id), None);
    w.shutdown().await.unwrap();
}

/// The instance's recorded `last_error`.
fn last_error(dir: &tempfile::TempDir, deployment: &str) -> Option<String> {
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    sql.query_row(
        "SELECT last_error FROM deployment_instances WHERE deployment_id=?1 AND instance_index=0",
        [deployment],
        |r| r.get(0),
    )
    .unwrap()
}

/// The wake canary reference of instance 0's current launch.
fn reference(
    owner: &SharedCoordinatorState,
    dir: &tempfile::TempDir,
    engine: &Residency,
    deployment: &str,
) -> Option<WakeCanaryReference> {
    let generation = instance(dir, deployment).2;
    let incarnation = engine
        .canaries
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|c| c.1 == generation)
        .map(|c| c.0.clone())?;
    let o = owner.lock().unwrap();
    o.store()
        .wake_canary(deployment, 0, generation, &incarnation)
        .unwrap()
}

/// The token ids a completion reference records.
fn tokens(reference: WakeCanaryReference) -> Vec<u32> {
    match reference {
        WakeCanaryReference::Completion(reference) => reference.tokens,
        WakeCanaryReference::Decision(_) => panic!("a decision reference"),
        WakeCanaryReference::Embedding(_) => panic!("an embedding reference"),
        WakeCanaryReference::Extraction(_) => panic!("an extraction reference"),
    }
}

async fn park_and_wake(
    w: &OwnedCoordinator,
    dir: &tempfile::TempDir,
    fence: &DeploymentFence,
) -> String {
    w.commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            &ulid::Ulid::new().to_string(),
            100_000,
        )
        .unwrap();
    until("parked", || {
        instance(dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    w.commands()
        .wake(
            "operator",
            &fence.deployment_id,
            WakeScope::All,
            fence.revision,
            &ulid::Ulid::new().to_string(),
            100_000,
        )
        .unwrap()
        .unwrap()
        .operation_id
}

// T20 (owner decision 2026-10-09): the first readiness records the canary
// reference; a wake whose canary matches it completes and serves.
#[tokio::test]
async fn a_matching_wake_canary_completes_the_wake() {
    for compound in [true, false] {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::new(compound, clock.clone());
        engine.generates(&[1, 2, 3]);
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock,
            IdlePolicy::default(),
        );
        ready(&w, &fence).await;
        assert_eq!(
            reference(&owner, &dir, &engine, &fence.deployment_id).map(tokens),
            Some(vec![1, 2, 3])
        );
        for _ in 0..3 {
            let wake = park_and_wake(&w, &dir, &fence).await;
            until("woken", || operation(&owner, &wake).0 == "succeeded").await;
            let (state, open, _, _) = instance(&dir, &fence.deployment_id);
            assert_eq!((state.as_str(), open), ("ready", true));
        }
        assert_eq!(
            engine.canaries.lock().unwrap().len(),
            4,
            "readiness and three wakes"
        );
        assert_eq!(last_error(&dir, &fence.deployment_id), None);
        w.shutdown().await.unwrap();
    }
}

// T20 (owner decision 2026-10-09): a wake whose canary differs fails with
// `wake_mismatch`, is never completed, and the instance is stopped on the
// host's gone evidence, its status naming the code.
#[tokio::test]
async fn a_differing_wake_canary_fails_the_wake_and_stops_the_instance() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    engine.generates(&[1, 2, 3]);
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let generation = instance(&dir, &fence.deployment_id).2;
    engine.generates(&[9, 9, 9]);
    let wake = park_and_wake(&w, &dir, &fence).await;
    until("released", || phase(&owner, &fence.deployment_id).is_none()).await;
    let (state, open, now_generation, _) = instance(&dir, &fence.deployment_id);
    assert!(!open);
    assert_eq!(state, "stopped");
    assert!(
        now_generation > generation,
        "the stop drew a new generation"
    );
    assert_eq!(
        last_error(&dir, &fence.deployment_id).as_deref(),
        Some("wake_mismatch")
    );
    assert_ne!(operation(&owner, &wake).0, "succeeded");
    w.shutdown().await.unwrap();
}

/// A launch made ready with `first` setting its first canary answer, then
/// parked and woken once with `wake` setting the wake's: the wake's operation.
async fn decide_then_wake(
    first: impl Fn(&Residency),
    wake: impl Fn(&Residency),
) -> (
    tempfile::TempDir,
    SharedCoordinatorState,
    DeploymentFence,
    Arc<Residency>,
    OwnedCoordinator,
    String,
) {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    first(&engine);
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    wake(&engine);
    let operation = park_and_wake(&w, &dir, &fence).await;
    (dir, owner, fence, engine, w, operation)
}

// T43 T20 (ADR 0030 §4): the first readiness records the decision probe's
// answer with its version and rule; a wake that picks the same option with
// every probability within 0.05 of it completes and serves.
#[tokio::test]
async fn a_decision_canary_within_tolerance_completes_the_wake() {
    let (dir, owner, fence, engine, w, wake) = decide_then_wake(
        |engine| engine.decides("billing", 0.95, 0.02, 0.03),
        |engine| engine.decides("billing", 0.91, 0.05, 0.04),
    )
    .await;
    until("woken", || operation(&owner, &wake).0 == "succeeded").await;
    let (state, open, _, _) = instance(&dir, &fence.deployment_id);
    assert_eq!((state.as_str(), open), ("ready", true));
    assert_eq!(last_error(&dir, &fence.deployment_id), None);
    let Some(WakeCanaryReference::Decision(recorded)) =
        reference(&owner, &dir, &engine, &fence.deployment_id)
    else {
        panic!("no decision reference");
    };
    assert_eq!(recorded.choice, "billing");
    assert_eq!(
        recorded.probe_version,
        keystone_adapters::decision_probe::VERSION
    );
    assert_eq!(recorded.tolerance, crate::wake_canary::DECISION_TOLERANCE);
    assert_eq!(recorded.probabilities[0], ("billing".to_owned(), 0.95));
    w.shutdown().await.unwrap();
}

// T43 T20 (ADR 0030 §4): a wake that picks another option, or moves any
// probability by more than 0.05, fails `wake_mismatch` and the instance is
// stopped, as a differing chat canary is.
#[tokio::test]
async fn a_changed_pick_or_a_moved_probability_fails_the_wake() {
    let changes: [fn(&Residency); 2] = [
        |engine| engine.decides("technical", 0.30, 0.10, 0.60),
        |engine| engine.decides("billing", 0.89, 0.08, 0.03),
    ];
    for change in changes {
        let (dir, owner, fence, _engine, w, wake) =
            decide_then_wake(|engine| engine.decides("billing", 0.95, 0.02, 0.03), change).await;
        until("released", || phase(&owner, &fence.deployment_id).is_none()).await;
        let (state, open, _, _) = instance(&dir, &fence.deployment_id);
        assert_eq!((state.as_str(), open), ("stopped", false));
        assert_eq!(
            last_error(&dir, &fence.deployment_id).as_deref(),
            Some("wake_mismatch")
        );
        assert_ne!(operation(&owner, &wake).0, "succeeded");
        w.shutdown().await.unwrap();
    }
}

// T43 (ADR 0030 §4): a chat reference is never compared with a decision
// answer: the wake finds no usable reference, and the launch's recorded
// reference stays the one it recorded.
#[tokio::test]
async fn a_chat_reference_is_never_compared_with_a_decision_answer() {
    let (dir, owner, fence, engine, w, wake) = decide_then_wake(
        |engine| engine.generates(&[1, 2, 3]),
        |engine| engine.decides("shipping", 0.1, 0.8, 0.1),
    )
    .await;
    until("woken", || operation(&owner, &wake).0 == "succeeded").await;
    assert_eq!(last_error(&dir, &fence.deployment_id), None);
    assert_eq!(
        reference(&owner, &dir, &engine, &fence.deployment_id).map(tokens),
        Some(vec![1, 2, 3])
    );
    w.shutdown().await.unwrap();
}

/// The embedding reference a launch's readiness recorded.
fn embedding_reference(
    owner: &SharedCoordinatorState,
    dir: &tempfile::TempDir,
    engine: &Residency,
    deployment_id: &str,
) -> keystone_store::wake_canary::StoredEmbeddingCanary {
    let Some(WakeCanaryReference::Embedding(recorded)) =
        reference(owner, dir, engine, deployment_id)
    else {
        panic!("no embedding reference");
    };
    recorded
}

// T47 T20 (ADR 0036 §§6, 7.2): the first readiness records the embedding
// probe's vector with its dimension, kind, version and tolerance; the canary
// runs after every wake, before the woken instance serves, and a vector
// within the relative distance of it completes the wake, on a remote
// (compound) and an embedded (stepwise) restore alike.
#[tokio::test]
async fn an_embedding_canary_within_tolerance_completes_every_wake() {
    for compound in [true, false] {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::new(compound, clock.clone());
        engine.embeds(&[0.6, 0.8, 0.0, 0.0]);
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock,
            IdlePolicy::default(),
        );
        ready(&w, &fence).await;
        let recorded = embedding_reference(&owner, &dir, &engine, &fence.deployment_id);
        assert_eq!(
            (
                recorded.probe_kind.as_str(),
                recorded.probe_version,
                recorded.dimension,
                recorded.vector.clone(),
                recorded.tolerance,
            ),
            (
                keystone_adapters::embedding_probe::KIND,
                keystone_adapters::embedding_probe::VERSION,
                4,
                vec![0.6, 0.8, 0.0, 0.0],
                crate::wake_canary::EMBEDDING_TOLERANCE,
            )
        );
        // A vector that moved a little (relative distance about 0.0014).
        engine.embeds(&[0.601, 0.799, 0.0, 0.0]);
        for _ in 0..3 {
            let wake = park_and_wake(&w, &dir, &fence).await;
            until("woken", || operation(&owner, &wake).0 == "succeeded").await;
            let (state, open, _, _) = instance(&dir, &fence.deployment_id);
            assert_eq!((state.as_str(), open), ("ready", true));
        }
        assert_eq!(
            engine.canaries.lock().unwrap().len(),
            4,
            "readiness and three wakes"
        );
        assert_eq!(last_error(&dir, &fence.deployment_id), None);
        // The reference is the first readiness's, never a wake's.
        assert_eq!(
            embedding_reference(&owner, &dir, &engine, &fence.deployment_id).vector,
            [0.6, 0.8, 0.0, 0.0]
        );
        w.shutdown().await.unwrap();
    }
}

// T47 T20 (ADR 0036 §6): a wake whose vector has another dimension, or lies
// beyond the tolerance, fails `wake_mismatch` and the instance is stopped,
// as a differing chat canary is.
#[tokio::test]
async fn a_changed_dimension_or_a_distant_vector_fails_the_wake() {
    let changes: [fn(&Residency); 2] = [
        |engine| engine.embeds(&[0.6, 0.8, 0.0]),
        |engine| engine.embeds(&[0.8, 0.6, 0.0, 0.0]),
    ];
    for change in changes {
        let (dir, owner, fence, _engine, w, wake) =
            decide_then_wake(|engine| engine.embeds(&[0.6, 0.8, 0.0, 0.0]), change).await;
        until("released", || phase(&owner, &fence.deployment_id).is_none()).await;
        let (state, open, _, _) = instance(&dir, &fence.deployment_id);
        assert_eq!((state.as_str(), open), ("stopped", false));
        assert_eq!(
            last_error(&dir, &fence.deployment_id).as_deref(),
            Some("wake_mismatch")
        );
        assert_ne!(operation(&owner, &wake).0, "succeeded");
        w.shutdown().await.unwrap();
    }
}

// T47 (ADR 0036 §6): a reference of another kind is never compared with an
// embedding answer: the wake finds no usable reference, and the launch's
// recorded reference stays the one it recorded.
#[tokio::test]
async fn a_decision_reference_is_never_compared_with_an_embedding_answer() {
    let (dir, owner, fence, engine, w, wake) = decide_then_wake(
        |engine| engine.decides("billing", 0.95, 0.02, 0.03),
        |engine| engine.embeds(&[0.6, 0.8]),
    )
    .await;
    until("woken", || operation(&owner, &wake).0 == "succeeded").await;
    assert_eq!(last_error(&dir, &fence.deployment_id), None);
    assert!(matches!(
        reference(&owner, &dir, &engine, &fence.deployment_id),
        Some(WakeCanaryReference::Decision(_))
    ));
    w.shutdown().await.unwrap();
}

// T20 (owner decision 2026-10-09): a new launch records its own reference;
// the earlier launch's answer never judges it.
#[tokio::test]
async fn a_new_launch_records_a_new_reference() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    engine.generates(&[1, 2, 3]);
    let slot = Arc::new(Mutex::new(engine.clone()));
    let w = residency_worker_with(
        owner.clone(),
        observations,
        slot.clone(),
        clock.clone(),
        IdlePolicy::default(),
        None,
    );
    ready(&w, &fence).await;
    let stop = w.stop("owner", &fence, "stop", 100_000).unwrap();
    let next = DeploymentFence {
        generation: stop.receipt().generation,
        ..fence.clone()
    };
    until("stopped", || phase(&owner, &fence.deployment_id).is_none()).await;
    // The next launch's engine generates something else.
    let engine = Residency::new(true, clock.clone());
    engine.generates(&[4, 5]);
    *slot.lock().unwrap() = engine.clone();
    ready(&w, &next).await;
    assert_eq!(
        reference(&owner, &dir, &engine, &fence.deployment_id).map(tokens),
        Some(vec![4, 5])
    );
    let wake = park_and_wake(&w, &dir, &next).await;
    until("woken", || operation(&owner, &wake).0 == "succeeded").await;
    w.shutdown().await.unwrap();
}

// T20 (owner decision 2026-10-09; ADR 0028 note of 2026-10-16): a wake whose
// canary is answered only after the host's observation TTL has passed since
// the restore's evidence completes and serves, on evidence observed with the
// canary's answer, for a remote (compound) and a stepwise restore alike.
// Failed before the change: the restore's own evidence, observed before the
// canary, was committed after it, stale; the store refused it and the wake
// ended `wake_uncertain` and stopped the instance.
#[tokio::test]
async fn a_wake_whose_canary_outlasts_the_observation_ttl_completes() {
    for compound in [true, false] {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::new(compound, clock.clone());
        engine.generates(&[1, 2, 3]);
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock,
            IdlePolicy::default(),
        );
        ready(&w, &fence).await;
        // The fixture's own host, `lab`.
        let ttl = {
            let o = owner.lock().unwrap();
            o.store()
                .resource_policy("lab")
                .unwrap()
                .expect("the host's policy")
                .controls
                .observation_ttl_ms
        };
        engine.canary_takes.store(ttl + 1_000, Ordering::SeqCst);
        for _ in 0..2 {
            let wake = park_and_wake(&w, &dir, &fence).await;
            until("the wake concluded", || {
                operation(&owner, &wake).0 == "succeeded"
                    || last_error(&dir, &fence.deployment_id).is_some()
            })
            .await;
            assert_eq!(
                last_error(&dir, &fence.deployment_id),
                None,
                "compound {compound}"
            );
            until("woken", || operation(&owner, &wake).0 == "succeeded").await;
            let (state, open, _, _) = instance(&dir, &fence.deployment_id);
            assert_eq!(
                (state.as_str(), open),
                ("ready", true),
                "compound {compound}"
            );
        }
        w.shutdown().await.unwrap();
    }
}

/// Park, then wake with a deadline half a second past the frozen test clock,
/// so the restore's own bound is half a second of real time.
async fn park_and_wake_bounded(
    w: &OwnedCoordinator,
    dir: &tempfile::TempDir,
    fence: &DeploymentFence,
    clock: &AtomicI64,
) -> String {
    w.commands()
        .park(
            "operator",
            &fence.deployment_id,
            fence.revision,
            &ulid::Ulid::new().to_string(),
            100_000,
        )
        .unwrap();
    until("parked", || {
        instance(dir, &fence.deployment_id).0 == "parked"
    })
    .await;
    w.commands()
        .wake(
            "operator",
            &fence.deployment_id,
            WakeScope::All,
            fence.revision,
            &ulid::Ulid::new().to_string(),
            clock.load(Ordering::SeqCst) + 500,
        )
        .unwrap()
        .unwrap()
        .operation_id
}

// T10 T20: both compound sleeping residency and stepwise deep-park reload
// are interruptible without waiting for the reload or wake canary to answer.
#[tokio::test]
async fn an_operator_stop_interrupts_every_waking_residency() {
    for (compound, canary) in [(true, false), (false, false), (false, true)] {
        let (dir, owner, fence, observations) = setup().await;
        let clock = Arc::new(AtomicI64::new(1900));
        let engine = Residency::new(compound, clock.clone());
        engine.generates(&[1, 2, 3]);
        let w = residency_worker(
            owner.clone(),
            observations,
            engine.clone(),
            clock.clone(),
            IdlePolicy::default(),
        );
        ready(&w, &fence).await;
        if canary {
            engine.canary_hangs.store(true, Ordering::SeqCst);
        } else if compound {
            *engine.restore.lock().unwrap() = Answer::Hang;
        } else {
            *engine.reload.lock().unwrap() = Answer::Hang;
        }
        // Keep the wake deadline beyond the hang detector, so an ordinary
        // wake timeout cannot satisfy the Stop assertions.
        park_and_wake(&w, &dir, &fence).await;
        until("the wake is executing", || {
            if canary {
                engine.canaries.lock().unwrap().len() >= 2
            } else {
                engine.actions().contains(&if compound {
                    RuntimeAction::Restore
                } else {
                    RuntimeAction::ReloadWeights
                })
            }
        })
        .await;
        w.commands()
            .administrative_stop(
                "owner",
                &fence.deployment_id,
                fence.revision,
                "stop-waking",
                100_000,
            )
            .expect("a wake must accept Stop");
        until("stopped", || {
            instance(&dir, &fence.deployment_id).0 == "stopped"
        })
        .await;
        assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1);
        assert!(!instance(&dir, &fence.deployment_id).1);
        assert_eq!(last_error(&dir, &fence.deployment_id), None);
        w.shutdown().await.unwrap();
    }
}

/// T20 (found live 2026-10-15): a wake `script` makes fail or hang ends in
/// an ordinary stop under the engine-exit principal: the instance is released
/// only on the host's gone evidence, reads stopped with `code` as its last
/// error, and the next on-demand request starts it fresh on a new engine.
async fn a_failed_wake_is_stopped_and_starts_fresh(
    compound: bool,
    script: impl FnOnce(&Residency),
    code: &str,
) {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(compound, clock.clone());
    let slot = Arc::new(Mutex::new(engine.clone()));
    let w = residency_worker_with(
        owner.clone(),
        observations,
        slot.clone(),
        clock.clone(),
        IdlePolicy::default(),
        None,
    );
    ready(&w, &fence).await;
    let generation = instance(&dir, &fence.deployment_id).2;
    script(&engine);
    let wake = park_and_wake_bounded(&w, &dir, &fence, &clock).await;
    // Before the fix the wake stayed uncertain, charged and closed for good.
    until("released", || phase(&owner, &fence.deployment_id).is_none()).await;
    let (state, open, now_generation, _) = instance(&dir, &fence.deployment_id);
    assert_eq!((state.as_str(), open), ("stopped", false));
    assert!(
        now_generation > generation,
        "the stop drew a new generation"
    );
    assert_eq!(
        last_error(&dir, &fence.deployment_id).as_deref(),
        Some(code)
    );
    assert_ne!(operation(&owner, &wake).0, "succeeded");
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1, "terminated once");
    // The next request starts a fresh launch, which serves.
    let fresh = Residency::new(compound, clock.clone());
    *slot.lock().unwrap() = fresh.clone();
    let port = crate::coordinator_port::CoordinatorLifecycle::new(w.commands());
    use crate::port::LifecyclePort;
    let activation = port.auto_activate(&fence.deployment_id).await.unwrap();
    assert_eq!(
        port.wait_terminal(&activation).await.unwrap(),
        keystone_domain::LifecycleState::Ready
    );
    let (state, open, fresh_generation, _) = instance(&dir, &fence.deployment_id);
    assert_eq!((state.as_str(), open), ("ready", true));
    assert_eq!(
        fresh_generation, now_generation,
        "the fresh launch runs at the generation the stop drew"
    );
    assert_eq!(
        *fresh.gate.calls.lock().unwrap(),
        [RuntimeAction::Initialize]
    );
    assert!(fresh.actions().is_empty(), "nothing parked or woken");
    w.shutdown().await.unwrap();
}

// T20 (found live 2026-10-15): an embedded vLLM wake whose weight reload
// never returns outlives the restore's deadline and is stopped.
#[tokio::test]
async fn a_wake_whose_reload_never_returns_is_stopped_and_starts_fresh() {
    a_failed_wake_is_stopped_and_starts_fresh(
        false,
        |engine| *engine.reload.lock().unwrap() = Answer::Hang,
        "wake_uncertain",
    )
    .await;
}

// T20 (found live 2026-10-15): an embedded vLLM wake whose engine answers
// that the weight reload failed fails `wake_reload_failed` and is stopped.
#[tokio::test]
async fn a_wake_whose_reload_fails_is_stopped_and_starts_fresh() {
    a_failed_wake_is_stopped_and_starts_fresh(
        false,
        |engine| *engine.reload.lock().unwrap() = Answer::ReloadFailed,
        "wake_reload_failed",
    )
    .await;
}

// T20 (found live 2026-10-15): a wake whose canary is never answered ends at
// the restore's deadline and is stopped.
#[tokio::test]
async fn a_wake_whose_canary_never_answers_is_stopped_and_starts_fresh() {
    a_failed_wake_is_stopped_and_starts_fresh(
        true,
        |engine| {
            engine.generates(&[1, 2, 3]);
            engine.canary_hangs.store(true, Ordering::SeqCst);
        },
        "wake_uncertain",
    )
    .await;
}

// T20 (found live 2026-10-15): a remote wake whose outcome is unknown is
// stopped too, instead of staying uncertain until an operator stops it.
#[tokio::test]
async fn an_uncertain_wake_is_stopped_and_starts_fresh() {
    a_failed_wake_is_stopped_and_starts_fresh(
        true,
        |engine| *engine.restore.lock().unwrap() = Answer::Uncertain,
        "wake_uncertain",
    )
    .await;
}

// T08 T20: a real worker wake failure keeps the wake uncertainty contract,
// while status recognizes the build diagnostic inside its journal wrapper.
#[tokio::test]
async fn a_kernel_build_timeout_during_wake_has_a_status_hint() {
    use keystone_domain::diagnostics::{operator_hint, KERNEL_BUILD_TIMEOUT};
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock.clone(),
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let release = Arc::new(Semaphore::new(0));
    let reason = kernel_build_timeout_reason().await;
    *engine.restore.lock().unwrap() = Answer::BuildTimeout(release.clone(), reason);
    let wake = park_and_wake_bounded(&w, &dir, &fence, &clock).await;
    // Saturated command-observer capacity temporarily refuses the owed Stop,
    // leaving the actual wake journal as the latest status until capacity returns.
    let permits = w
        .shared
        .observers
        .clone()
        .try_acquire_many_owned(u32::try_from(w.shared.options.max_observers).unwrap())
        .unwrap();
    release.add_permits(1);
    until("wake uncertainty journaled", || {
        owner
            .lock()
            .unwrap()
            .store()
            .journal_evidence(&wake)
            .unwrap()
            .iter()
            .any(|entry| entry.contains("wake outcome unknown"))
    })
    .await;
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot
        .deployments
        .iter()
        .find(|deployment| deployment.id == fence.deployment_id)
        .unwrap();
    let operation = deployment.latest_operation.as_ref().unwrap();
    assert_eq!(operation.id, wake);
    assert_eq!(operation.error_code, None);
    assert_eq!(operation.hint, operator_hint(KERNEL_BUILD_TIMEOUT));
    let reason = operation.reason.as_deref().unwrap();
    assert!(
        reason
            .starts_with("instance 0 wake outcome unknown (wake_uncertain: kernel_build_timeout:"),
        "{reason}"
    );
    assert_eq!(
        last_error(&dir, &fence.deployment_id).as_deref(),
        Some("wake_uncertain")
    );
    assert!(phase(&owner, &fence.deployment_id).is_some());
    assert!(!instance(&dir, &fence.deployment_id).1);
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 0);
    drop(permits);
    w.shared.wake.notify_one();
    until("wake cleanup released", || {
        phase(&owner, &fence.deployment_id).is_none()
    })
    .await;
    assert_eq!(engine.cleanups.load(Ordering::SeqCst), 1);
    w.shutdown().await.unwrap();
}

// T20 (owner decision 2026-10-09): a controller restart between the first
// readiness and a wake keeps the reference: a fresh coordinator over the same
// store still fails a differing wake.
#[tokio::test]
async fn a_controller_restart_keeps_the_reference() {
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    engine.generates(&[1, 2, 3]);
    let w = residency_worker(
        owner.clone(),
        observations.clone(),
        engine.clone(),
        clock.clone(),
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let recorded = reference(&owner, &dir, &engine, &fence.deployment_id).unwrap();
    w.shutdown().await.unwrap();
    // The store, reopened from disk, still holds it.
    let generation = instance(&dir, &fence.deployment_id).2;
    let incarnation = engine.canaries.lock().unwrap()[0].0.clone();
    let reopened = keystone_store::Store::open(&dir.path().join("srv.sqlite3")).unwrap();
    assert_eq!(
        reopened
            .wake_canary(&fence.deployment_id, 0, generation, &incarnation)
            .unwrap(),
        Some(recorded)
    );
}

// T46 T31 (ADR 0035 §7, ADR 0028 §11): a stall reported for an instance on
// several GPUs of one host is probed once through its own endpoint (its
// retained runtime's one-token probe). A passing probe stops nothing; a
// failing one fails it `tp_stalled` (status only), closes its dispatch and
// stops it, and the stop it owes is not owed again once accepted. A stall
// reported for an instance on one GPU is never probed.
#[tokio::test]
async fn a_stalled_instance_on_several_gpus_fails_tp_stalled_only_when_its_probe_fails() {
    use crate::group_stall::{report, StallOutcome};
    let (dir, owner, fence, observations) = setup().await;
    let clock = Arc::new(AtomicI64::new(1900));
    let engine = Residency::new(true, clock.clone());
    let w = residency_worker(
        owner.clone(),
        observations,
        engine.clone(),
        clock,
        IdlePolicy::default(),
    );
    ready(&w, &fence).await;
    let id = fence.deployment_id.clone();
    let (_, open, generation, _) = instance(&dir, &id);
    assert!(open);
    // N = 1: no stall rule. (Its first readiness asked the wake canary.)
    until("the readiness canary", || {
        engine.canaries.lock().unwrap().len() == 1
    })
    .await;
    let asked = 1;
    assert_eq!(
        report(&w.commands(), &id, 0, generation).await,
        StallOutcome::Ignored
    );
    assert_eq!(engine.canaries.lock().unwrap().len(), asked, "never probed");

    // The instance runs on two GPUs of its host.
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    sql.execute(
        "UPDATE deployment_instances SET device_json='[{\"id\":\"gpu0\"},{\"id\":\"gpu1\"}]'
          WHERE deployment_id=?1 AND instance_index=0",
        [&id],
    )
    .unwrap();
    // The router reads it as watched for stalls.
    let serving = owner
        .lock()
        .unwrap()
        .store()
        .serving_instances(&id)
        .unwrap();
    assert_eq!(serving[0].local_tensor_parallel, 2);
    // The probe answers: the request was slow; nothing is stopped.
    engine.generates(&[7]);
    assert_eq!(
        report(&w.commands(), &id, 0, generation).await,
        StallOutcome::Healthy
    );
    assert_eq!(engine.canaries.lock().unwrap().len(), asked + 1);
    assert!(instance(&dir, &id).1, "dispatch stays open");
    // A stale generation is ignored.
    assert_eq!(
        report(&w.commands(), &id, 0, generation + 1).await,
        StallOutcome::Ignored
    );

    // The probe fails too: tp_stalled, dispatch closed, the instance stopped.
    engine
        .canary_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        report(&w.commands(), &id, 0, generation).await,
        StallOutcome::Stopped
    );
    let (status, journaled): (Option<String>, i64) = sql
        .query_row(
            "SELECT last_error,(SELECT COUNT(*) FROM journal_entries WHERE state='tp_stalled')
               FROM deployment_instances WHERE deployment_id=?1 AND instance_index=0",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((status.as_deref(), journaled), (Some("tp_stalled"), 1));
    // The stop was accepted: the instance settles stopped on its host's
    // gone evidence, and nothing more is owed.
    until("the stalled instance stopped", || {
        instance(&dir, &id).0 != "ready"
    })
    .await;
    assert!(!instance(&dir, &id).1);
    until("the stop settled", || {
        engine.cleanups.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
    {
        let o = owner.lock().unwrap();
        assert!(o
            .store()
            .tp_stall_stops_due(o.session())
            .unwrap()
            .is_empty());
    }
    // A repeated report names no Ready launch any more.
    assert_eq!(
        report(&w.commands(), &id, 0, generation).await,
        StallOutcome::Ignored
    );
    w.shutdown().await.unwrap();
}
