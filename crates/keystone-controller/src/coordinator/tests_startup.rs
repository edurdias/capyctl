//! Owner decision 2026-09-23: the startup memory budget and the per-host
//! activation gate (ADR 0015 implementation note).
//!
//! These drive the real scheduler over scripted engines and a scripted
//! availability source. Nothing here runs or qualifies a native engine, and
//! the peaks are the script's, not measurements of any model.
use super::*;

/// The engine's CUDA context and graphs, charged beside the request on every
/// host shape (re-review parity rule).
const OVERHEAD: i64 = keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
/// ADR 0014 amendment A8: the first start's graph allowance in a placeholder.
const GRAPHS: i64 = keystone_config::effective::STARTUP_GRAPH_ALLOWANCE_BYTES;
use keystone_domain::resources::PhaseFootprint;
use std::sync::atomic::AtomicI64;

const GIB: i64 = 1 << 30;

// T14 T40 / SPEC §§8.1, 17: reusable evidence needs recorded content, not
// the fake model's label. Zero scripted weight bytes preserve these fixtures'
// existing request/layout budgets; this is not native qualification.
fn record_startup_fixture_content(owner: &SharedCoordinatorState, fence: &DeploymentFence) {
    record_startup_fixture_weights(owner, fence, 0);
}

fn record_startup_fixture_weights(
    owner: &SharedCoordinatorState,
    fence: &DeploymentFence,
    weights: i64,
) {
    let o = owner.lock().unwrap();
    let host = o
        .store()
        .checkpoint_digest(&fence.deployment_id, fence.revision)
        .unwrap()
        .unwrap()
        .host_id;
    o.store()
        .record_checkpoint_digest(
            o.session(),
            &fence.deployment_id,
            fence.revision,
            &host,
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            weights,
            1700,
        )
        .unwrap();
}

fn startup_worker(
    owner: SharedCoordinatorState,
    observations: Arc<dyn ServiceObservation>,
    gates: BTreeMap<String, Arc<Gate>>,
    options: CoordinatorOptions,
) -> OwnedCoordinator {
    OwnedCoordinator::spawn(
        owner,
        observations,
        Arc::new(|| Ok(1900)),
        options,
        Arc::new(move |work| match gates.get(&work.fence().deployment_id) {
            Some(gate) => Ok(test_driver(gate.clone())),
            None => Err(CoordinatorError::Service(
                "no scripted engine for this deployment".into(),
            )),
        }),
    )
    .unwrap()
}

/// Set the host's managed limit on its one memory domain.
fn managed_limit(owner: &SharedCoordinatorState, observations: &[MemoryObservation], bytes: i64) {
    let o = owner.lock().unwrap();
    let mut controls = o.store().resource_policy("lab").unwrap().unwrap().controls;
    controls.domains.get_mut("unified").unwrap().managed_limit = bytes;
    o.store()
        .update_resource_policy(
            o.session(),
            "owner",
            "lab",
            1,
            "startup-budget",
            &controls,
            observations,
            1800,
        )
        .unwrap();
}

fn footprint(owner: &SharedCoordinatorState, deployment: &str) -> Option<PhaseFootprint> {
    owner
        .lock()
        .unwrap()
        .store()
        .resource_snapshot()
        .unwrap()
        .owners
        .get(deployment)
        .cloned()
}

fn step_state(sql: &rusqlite::Connection, deployment: &str) -> String {
    sql.query_row(
        "SELECT s.state FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
          WHERE s.deployment_id=?1 AND o.kind='initialize' ORDER BY s.rowid DESC LIMIT 1",
        [deployment],
        |r| r.get(0),
    )
    .unwrap()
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

// T68: an old frozen engine is inspectable but is not a launch authority.
#[tokio::test]
async fn t68_a_saved_revision_is_refused_without_disabling_other_engines() {
    let (dir, owner, available, observations) = setup().await;
    let held = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let host = source["input"]["host"].clone();
        let mut deployment = source["input"]["deployment"].clone();
        deployment["name"] = serde_json::json!("historical-trt");
        deployment["routes"] = serde_json::json!(["historical-trt"]);
        deployment["residency"] = serde_json::json!("restart_only");
        deployment["engine_config"] = serde_json::json!({"memory":{"kv_cache":"4GiB"}});
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "historical-trt",
                &serde_json::json!({"config":deployment}).to_string(),
                &host,
                1700,
            )
            .unwrap();
        // Simulate the rows an earlier binary wrote. The current registration
        // and resolver must not be able to create this kind.
        let path = dir.path().join("srv.sqlite3");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute("UPDATE effective_revisions SET effective_json=json_set(effective_json,'$.profile.engine','tensorrt-llm','$.engine_config.engine','tensorrt-llm') WHERE deployment_id=?1", [&receipt.deployment_id]).unwrap();
        drop(db);
        let reopened = keystone_store::Store::open(&path).unwrap();
        assert_eq!(
            reopened
                .effective_configuration(&receipt.deployment_id)
                .unwrap()
                .unwrap()
                .effective["profile"]["engine"],
            "tensorrt-llm"
        );
        let snapshot = reopened.snapshot().unwrap();
        let listed = snapshot
            .deployments
            .iter()
            .find(|d| d.id == receipt.deployment_id)
            .unwrap();
        assert_eq!(listed.notes, ["TensorRT-LLM is not supported; remove this profile with `keystone engine remove local`"]);
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    let healthy = Gate::new(false);
    healthy.release.add_permits(1);
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = built.clone();
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        Arc::new(Observations(observations)),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions::default(),
        Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(test_driver(healthy.clone()))
        }),
    )
    .unwrap();
    let refusal = w
        .start(&held, 60_000)
        .err()
        .expect("removed engine must not start")
        .to_string();
    assert!(
        refusal.contains("engine_unavailable_in_release:tensorrt_llm"),
        "{refusal}"
    );
    assert!(
        refusal.contains("keystone engine remove local"),
        "{refusal}"
    );
    assert_eq!(built.load(Ordering::SeqCst), 0);
    assert!(footprint(&owner, &held.deployment_id).is_none());
    assert_eq!(
        w.start(&available, 60_000)
            .unwrap()
            .wait(Duration::from_secs(10))
            .await
            .unwrap(),
        InitializeStatus::Completed
    );
    assert_eq!(built.load(Ordering::SeqCst), 1);
    // Older revisions did not keep per-host sources. A family selector in
    // the submitted config is not proof of the registration's name.
    let db = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    db.execute(
        "UPDATE host_effective_revisions SET source_json=NULL WHERE deployment_id=?1",
        [&held.deployment_id],
    )
    .unwrap();
    db.execute("UPDATE managed_configuration_sources SET config_json=json_set(json_remove(config_json,'$.runtime_profile'),'$.engine','tensorrt-llm') WHERE deployment_id=?1", [&held.deployment_id]).unwrap();
    let refusal = w.start(&held, 60_000).err().unwrap().to_string();
    assert!(refusal.contains("keystone engine list"), "{refusal}");
    assert!(!refusal.contains("keystone engine remove"), "{refusal}");
    w.shutdown().await.unwrap();
}

/// T26 T27: the fixture's deployments reserve a 10 GiB startup peak (their
/// declared cold phase) and 8 GiB once Ready. With a 19 GiB limit both peaks
/// do not fit together, but one peak beside the other's steady footprint
/// does: the second start waits, planned and never sent, until the first
/// reaches Ready, and then starts. Nothing fails, and each reservation drops
/// to its steady footprint at Ready.
// T24 T26 T27 T29
#[tokio::test]
async fn two_starts_whose_startup_peaks_do_not_fit_together_serialize() {
    let (dir, owner, fence, observations) = setup().await;
    let other = fixture::owned_source().await.other.clone();
    managed_limit(&owner, &observations, 19 * GIB);
    let (a, b) = (Gate::new(false), Gate::new(false));
    b.release.add_permits(1);
    let w = startup_worker(
        owner.clone(),
        Arc::new(Observations(observations)),
        BTreeMap::from([
            (fence.deployment_id.clone(), a.clone()),
            (other.deployment_id.clone(), b.clone()),
        ]),
        CoordinatorOptions::default(),
    );
    let first = w.start(&fence, 60_000).unwrap();
    a.entered().await;
    assert_eq!(
        footprint(&owner, &fence.deployment_id).unwrap().phase,
        ResourcePhase::Cold
    );
    assert_eq!(
        footprint(&owner, &fence.deployment_id).unwrap().allocations[0].bytes,
        10 * GIB
    );
    let second = w.start(&other, 60_000).unwrap();
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    // Several passes go by: the second start stays planned and unsent.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        b.calls.lock().unwrap().is_empty(),
        "the second start was sent"
    );
    assert_eq!(step_state(&sql, &other.deployment_id), "planned");
    assert!(footprint(&owner, &other.deployment_id).is_none());
    assert_eq!(w.status(), WorkerStatus::Running);
    // Status shows the reservation the queued start will hold, and why.
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let queued = snapshot
        .deployments
        .iter()
        .find(|d| d.id == other.deployment_id)
        .unwrap();
    let startup = queued.instances[0].startup.as_ref().unwrap();
    assert_eq!(startup.bytes, 10 * GIB);
    assert_eq!(
        serde_json::to_value(startup).unwrap()["provenance"],
        "resources"
    );
    // The first reaches Ready and drops to its steady footprint; the second
    // then starts and reaches Ready beside it.
    a.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    assert_eq!(
        second.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    assert_eq!(*b.calls.lock().unwrap(), vec![RuntimeAction::Initialize]);
    for deployment in [&fence.deployment_id, &other.deployment_id] {
        let held = footprint(&owner, deployment).unwrap();
        assert_eq!(held.phase, ResourcePhase::Ready);
        assert_eq!(held.allocations[0].bytes, 8 * GIB);
    }
    assert_eq!(w.status(), WorkerStatus::Running);
    w.shutdown().await.unwrap();
}

/// T24 T26: placement judges a start's peak against the steady footprints of
/// launches still starting. A start command for a second deployment while the
/// first loads is accepted (queued), not refused for capacity, and runs once
/// the first reaches Ready.
// T24 T26 T29
#[tokio::test]
async fn a_start_command_is_placed_and_queued_behind_a_loading_peak() {
    let (dir, owner, fence, observations) = setup().await;
    let other = fixture::owned_source().await.other.clone();
    managed_limit(&owner, &observations, 19 * GIB);
    let (a, b) = (Gate::new(false), Gate::new(false));
    b.release.add_permits(1);
    let w = startup_worker(
        owner.clone(),
        Arc::new(Observations(observations)),
        BTreeMap::from([
            (fence.deployment_id.clone(), a.clone()),
            (other.deployment_id.clone(), b.clone()),
        ]),
        CoordinatorOptions::default(),
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "start-a",
            60_000,
        )
        .unwrap();
    a.entered().await;
    w.commands()
        .start(
            "owner",
            &other.deployment_id,
            other.revision,
            "start-b",
            60_000,
        )
        .expect("the second start is accepted while the first loads");
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(b.calls.lock().unwrap().is_empty());
    assert_eq!(step_state(&sql, &other.deployment_id), "planned");
    a.release.add_permits(1);
    until("both to reach Ready", || {
        [&fence.deployment_id, &other.deployment_id]
            .iter()
            .all(|d| footprint(&owner, d).is_some_and(|f| f.phase == ResourcePhase::Ready))
    })
    .await;
    assert_eq!(w.status(), WorkerStatus::Running);
    w.shutdown().await.unwrap();
}

/// T26 T27: with room for both startup peaks, two starts on one host load at
/// the same time; the gate holds nothing.
// T26 T27
#[tokio::test]
async fn two_starts_whose_startup_peaks_fit_together_run_concurrently() {
    let (_dir, owner, fence, observations) = setup().await;
    let other = fixture::owned_source().await.other.clone();
    managed_limit(&owner, &observations, 21 * GIB);
    let (a, b) = (Gate::new(false), Gate::new(false));
    let w = startup_worker(
        owner.clone(),
        Arc::new(Observations(observations)),
        BTreeMap::from([
            (fence.deployment_id.clone(), a.clone()),
            (other.deployment_id.clone(), b.clone()),
        ]),
        CoordinatorOptions::default(),
    );
    let first = w.start(&fence, 60_000).unwrap();
    let second = w.start(&other, 60_000).unwrap();
    a.entered().await;
    b.entered().await;
    assert!(a.active.load(Ordering::SeqCst) && b.active.load(Ordering::SeqCst));
    for deployment in [&fence.deployment_id, &other.deployment_id] {
        assert_eq!(
            footprint(&owner, deployment).unwrap().phase,
            ResourcePhase::Cold
        );
    }
    a.release.add_permits(1);
    b.release.add_permits(1);
    for start in [first, second] {
        assert_eq!(
            start.wait(Duration::from_secs(10)).await.unwrap(),
            InitializeStatus::Completed
        );
    }
    w.shutdown().await.unwrap();
}

/// Found live 2026-09-23 (matrix M08): SGLang profiles device-wide free memory
/// while it loads, so another launch allocating on the same host at that time
/// makes it refuse to start. With room for both peaks, a start beside an
/// SGLang start still waits, planned and unsent, until the first is Ready.
// T26 T27
#[tokio::test]
async fn a_start_beside_a_loading_sglang_launch_waits_even_when_peaks_fit() {
    let (dir, owner, _, observations) = setup().await;
    let other = fixture::owned_source().await.other.clone();
    // An SGLang deployment on the same host, from the SGLang golden revision;
    // nothing here runs an engine, the scripted drivers ignore the family.
    let fence = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-sglang-golden.json"
        ))
        .unwrap();
        let vllm: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        // The fixture host's own document, with an SGLang profile beside its vLLM one.
        let mut host = vllm["input"]["host"].clone();
        host["runtime_profiles"]["sgl"] =
            source["input"]["host"]["runtime_profiles"]["local"].clone();
        let mut deployment = source["input"]["deployment"].clone();
        deployment["name"] = serde_json::json!("sglang-loading");
        deployment["routes"] = serde_json::json!(["sglang-loading"]);
        deployment["runtime_profile"] = serde_json::json!("sgl");
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "sglang-loading",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    // Room for both startup peaks at once: only the SGLang rule holds the second.
    managed_limit(&owner, &observations, 21 * GIB);
    let (a, b) = (Gate::new(false), Gate::new(false));
    b.release.add_permits(1);
    let w = startup_worker(
        owner.clone(),
        Arc::new(Observations(observations)),
        BTreeMap::from([
            (fence.deployment_id.clone(), a.clone()),
            (other.deployment_id.clone(), b.clone()),
        ]),
        CoordinatorOptions::default(),
    );
    let first = w.start(&fence, 60_000).unwrap();
    a.entered().await;
    let second = w.start(&other, 60_000).unwrap();
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        b.calls.lock().unwrap().is_empty(),
        "the start beside a loading SGLang launch was sent"
    );
    assert_eq!(step_state(&sql, &other.deployment_id), "planned");
    a.release.add_permits(1);
    for start in [first, second] {
        assert_eq!(
            start.wait(Duration::from_secs(10)).await.unwrap(),
            InitializeStatus::Completed
        );
    }
    assert_eq!(*b.calls.lock().unwrap(), vec![RuntimeAction::Initialize]);
    w.shutdown().await.unwrap();
}

/// A host whose published availability the test scripts. Each observation is
/// sampled a millisecond after the last, never past the service clock.
struct ScriptedAvailability {
    domains: Vec<MemoryObservation>,
    available: Arc<AtomicI64>,
    sampled: AtomicI64,
}
impl ServiceObservation for ScriptedAvailability {
    fn observe(&self, _: String) -> ObservationFuture {
        let at = self.sampled.fetch_add(1, Ordering::SeqCst).min(1899);
        let available = self.available.load(Ordering::SeqCst);
        let values = self
            .domains
            .iter()
            .map(|o| MemoryObservation {
                available_bytes: available,
                sampled_at_ms: at,
                ..o.clone()
            })
            .collect();
        Box::pin(async move { Ok(values) })
    }
}

/// Waits until `host` has published `samples` more readings, so the value
/// the test scripted was read however slowly the runner schedules the
/// startup sampler.
async fn until_sampled(host: &ScriptedAvailability, samples: i64) {
    let from = host.sampled.load(Ordering::SeqCst);
    until(
        "the startup sampler to read the scripted availability",
        || host.sampled.load(Ordering::SeqCst) >= from + samples,
    )
    .await;
}

/// T29: a deployment with a derived memory request and no declared startup
/// peak reserves the placeholder (its request, while its weights are unknown)
/// on its first run. The run's peak drop in published availability is recorded
/// for the revision on its host; the next start reserves that measured peak as
/// its cold phase, status says it was measured, and at Ready the reservation
/// drops to the steady request. Owner decision 2026-10-07 (found live: an
/// SGLang deployment kept showing its 55.2 GiB placeholder after a 29.7 GiB
/// peak was measured): the deployment's STARTUP figure is what admission
/// reserves for its next start, the measured peak, as soon as it is recorded.
// T29 T26 T14
#[tokio::test]
async fn a_measured_startup_peak_is_recorded_and_reused() {
    let (dir, owner, _, observations) = setup().await;
    let fence = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("measured");
        deployment["routes"] = serde_json::json!(["measured"]);
        deployment["engine_config"]["memory"] =
            serde_json::json!({"request": "8GiB", "kv_cache": "4GiB"});
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "measured",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    record_startup_fixture_content(&owner, &fence);
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    // One scripted engine per launch: the first run, then the second.
    let (gate, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), gate.clone()]));
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations.clone(),
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        scripted.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    // The placeholder: weights unknown, so the startup peak is the request
    // and the graph allowance.
    assert_eq!(
        footprint(&owner, &fence.deployment_id).unwrap().allocations[0].bytes,
        8 * GIB + GRAPHS + OVERHEAD
    );
    // The engine's load drops availability by 12 GiB, then it settles.
    available.store(baseline - 12 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    available.store(baseline - 8 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let peak = |sql: &rusqlite::Connection| -> Option<i64> {
        sql.query_row(
            "SELECT peak_bytes FROM startup_measurements WHERE deployment_id=?1 AND revision=?2",
            rusqlite::params![fence.deployment_id, fence.revision],
            |r| r.get(0),
        )
        .ok()
    };
    until("the measured peak", || peak(&sql).is_some()).await;
    assert_eq!(peak(&sql), Some(12 * GIB));
    let held = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Ready);
    assert_eq!(held.allocations[0].bytes, 8 * GIB + OVERHEAD);
    let deployment_startup = |owner: &SharedCoordinatorState| {
        let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
        let status = snapshot
            .deployments
            .iter()
            .find(|d| d.id == fence.deployment_id)
            .unwrap()
            .clone();
        serde_json::to_value(status.startup.as_ref().unwrap()).unwrap()
    };
    let measured = deployment_startup(&owner);
    assert_eq!(measured["provenance"], "measured", "{measured}");
    assert_eq!(measured["bytes"], 12 * GIB, "{measured}");

    // Stop, then start again through placement: the measured peak is reused.
    available.store(baseline, Ordering::SeqCst);
    let stop = w.stop("owner", &fence, "stop-measured", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "start-measured-again",
            60_000,
        )
        .unwrap();
    again.entered().await;
    let held = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(held.allocations[0].bytes, 12 * GIB);
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let status = snapshot
        .deployments
        .iter()
        .find(|d| d.id == fence.deployment_id)
        .unwrap();
    let instance = serde_json::to_value(status.instances[0].startup.as_ref().unwrap()).unwrap();
    assert_eq!(instance["bytes"], 12 * GIB);
    assert_eq!(instance["provenance"], "measured");
    let deployment = serde_json::to_value(status.startup.as_ref().unwrap()).unwrap();
    assert_eq!(deployment["provenance"], "measured");
    assert_eq!(deployment["bytes"], 12 * GIB);
    assert_eq!(deployment["measured"][0]["peak_bytes"], 12 * GIB);
    again.release.add_permits(1);
    until("the second start to reach Ready", || {
        footprint(&owner, &fence.deployment_id)
            .is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    assert_eq!(
        footprint(&owner, &fence.deployment_id).unwrap().allocations[0].bytes,
        8 * GIB + OVERHEAD
    );
    assert_eq!(w.status(), WorkerStatus::Running);
    w.shutdown().await.unwrap();
}

/// ADR 0014 amendment A12: availability sampled while the engine reported a
/// kernel build (its compilers' memory, on a unified host) is not part of the
/// startup peak. Samples before and after the build are, so the recorded peak
/// is the engine's own, and the next start is not refused for capacity.
// T29
#[tokio::test]
async fn a_peak_sampled_during_a_kernel_build_is_not_recorded() {
    let (dir, owner, _, observations) = setup().await;
    let fence = measured_deployment(&owner, "building");
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let gate = Gate::new(false);
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations.clone(),
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = startup_worker(
        owner.clone(),
        scripted.clone(),
        BTreeMap::from([(fence.deployment_id.clone(), gate.clone())]),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
    );
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    // Loading the weights drops availability by 6 GiB.
    available.store(baseline - 6 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    // The compilers take 40 GiB more while the build runs. The sample taken
    // just before the build began may already read it, so the build is
    // reported from that sample on (the watcher's poll brackets a build).
    let from = scripted.sampled.load(Ordering::SeqCst) - 1;
    available.store(baseline - 46 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    // The build ends; graphs and the KV cache bring the engine to 12 GiB.
    available.store(baseline - 12 * GIB, Ordering::SeqCst);
    let ended = scripted.sampled.load(Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    available.store(baseline - 8 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    *gate.builds.lock().unwrap() = vec![keystone_domain::completion::KernelBuild {
        from_ms: from,
        until_ms: ended,
    }];
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let peak = || -> Option<i64> {
        sql.query_row(
            "SELECT peak_bytes FROM startup_measurements WHERE deployment_id=?1 AND revision=?2",
            rusqlite::params![fence.deployment_id, fence.revision],
            |r| r.get(0),
        )
        .ok()
    };
    until("the measured peak", || peak().is_some()).await;
    assert_eq!(peak(), Some(12 * GIB));
    w.shutdown().await.unwrap();
}

/// ADR 0014 amendment A12: a start whose every sample fell inside a kernel
/// build measured nothing of its own, so it records no peak and the next
/// start keeps the placeholder.
// T29
#[tokio::test]
async fn a_start_that_built_kernels_throughout_records_no_peak() {
    let (dir, owner, _, observations) = setup().await;
    let fence = measured_deployment(&owner, "always-building");
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let gate = Gate::new(false);
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations.clone(),
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = startup_worker(
        owner.clone(),
        scripted.clone(),
        BTreeMap::from([(fence.deployment_id.clone(), gate.clone())]),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
    );
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    available.store(baseline - 46 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    *gate.builds.lock().unwrap() = vec![keystone_domain::completion::KernelBuild {
        from_ms: 0,
        until_ms: i64::MAX,
    }];
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    // The step is complete; give a recording every chance to land.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let measured: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM startup_measurements WHERE deployment_id=?1",
            [&fence.deployment_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(measured, 0);
    w.shutdown().await.unwrap();
}

/// A stopped deployment whose memory request is derived and whose startup
/// peak is the measurable placeholder (no declared `resources:` block).
fn measured_deployment(owner: &SharedCoordinatorState, name: &str) -> DeploymentFence {
    let o = owner.lock().unwrap();
    let source: serde_json::Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut host = source["input"]["host"].clone();
    host["runtime_profiles"]["local"]["build_fingerprint"] =
        serde_json::json!("qualification-fake-v1");
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
        serde_json::json!("secret://another-admin");
    let mut deployment = source["input"]["deployment"].clone();
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["name"] = serde_json::json!(name);
    deployment["routes"] = serde_json::json!([name]);
    deployment["engine_config"]["memory"] =
        serde_json::json!({"request": "8GiB", "kv_cache": "4GiB"});
    let receipt = o
        .store()
        .create_stopped_managed_configuration(
            o.session(),
            "owner",
            name,
            &serde_json::json!({ "config": deployment }).to_string(),
            &host,
            1700,
        )
        .unwrap();
    DeploymentFence {
        deployment_id: receipt.deployment_id,
        revision: receipt.revision,
        generation: receipt.generation,
    }
}

/// T29: a peak measured while another task ran on the same host cannot be
/// attributed to one launch, so none is recorded.
// T29
#[tokio::test]
async fn a_contended_startup_records_no_peak() {
    let (dir, owner, fence, observations) = setup().await;
    let other = fixture::owned_source().await.other.clone();
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let (a, b) = (Gate::new(false), Gate::new(false));
    let w = startup_worker(
        owner.clone(),
        Arc::new(ScriptedAvailability {
            domains: observations.clone(),
            available: available.clone(),
            sampled: AtomicI64::new(1000),
        }),
        BTreeMap::from([
            (fence.deployment_id.clone(), a.clone()),
            (other.deployment_id.clone(), b.clone()),
        ]),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
    );
    let first = w.start(&fence, 60_000).unwrap();
    let second = w.start(&other, 60_000).unwrap();
    a.entered().await;
    b.entered().await;
    available.store(baseline - 12 * GIB, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.release.add_permits(1);
    b.release.add_permits(1);
    for start in [first, second] {
        assert_eq!(
            start.wait(Duration::from_secs(10)).await.unwrap(),
            InitializeStatus::Completed
        );
    }
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let recorded: i64 = sql
        .query_row("SELECT COUNT(*) FROM startup_measurements", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(recorded, 0);
    w.shutdown().await.unwrap();
}

/// Owner decision 2026-09-23 (solo first start): an unmeasured model whose
/// placeholder startup estimate exceeds the host's managed limit, while its
/// steady request fits, starts only when no other engine holds a charge on
/// the host, and reserves the whole managed limit until Ready. Beside another
/// engine an explicit start is refused `startup_requires_empty_host`. The solo
/// run is uncontended by construction, so its peak is recorded, and the next
/// start reserves that measured peak like any other start: beside another
/// engine it is an ordinary capacity decision.
// T26 T27 T29
#[tokio::test]
async fn an_unmeasured_model_above_the_managed_limit_starts_alone_and_is_measured() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    let (dir, owner, fence, observations) = setup().await;
    // Weights 20 GiB, KV 4 GiB: request 20 + 4 + 8 (margin) = 32 GiB; the
    // parking deployment's undeclared loader is `eager` (ADR 0014 amendment
    // A21, note of 2026-10-15), so the placeholder peak is 20 + min(20 × 2.6,
    // 32) + 8 = 60 GiB (amendment A22's capped eager load), above the 36 GiB
    // limit.
    managed_limit(&owner, &observations, 36 * GIB);
    let big = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        host["resource_policy"]["domains"]["unified"]["managed_limit"] = serde_json::json!("36GiB");
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("big");
        deployment["routes"] = serde_json::json!(["big"]);
        deployment["engine_config"]["memory"] = serde_json::json!({"kv_cache": "4GiB"});
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "big",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap();
        o.store()
            .record_checkpoint_digest(
                o.session(),
                &receipt.deployment_id,
                receipt.revision,
                "lab",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                20 * GIB,
                1700,
            )
            .unwrap();
        receipt
    };
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let a = Gate::new(false);
    a.release.add_permits(8);
    let (first, second) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![second.clone(), first.clone()]));
    let (small, gate_a) = (fence.deployment_id.clone(), a.clone());
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations.clone(),
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        scripted.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |work| {
            if work.fence().deployment_id == small {
                return Ok(test_driver(gate_a.clone()));
            }
            match launches.lock().unwrap().pop() {
                Some(gate) => Ok(test_driver(gate)),
                None => Err(CoordinatorError::Service("no scripted engine left".into())),
            }
        }),
    )
    .unwrap();
    let id = big.deployment_id.clone();
    let start_big = |key: &str| w.commands().start("owner", &id, big.revision, key, 60_000);
    let status = |owner: &SharedCoordinatorState| {
        let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
        snapshot
            .deployments
            .into_iter()
            .find(|d| d.id == id)
            .unwrap()
    };

    // Another engine holds a charge: refused, typed, nothing reserved.
    let other = w.start(&fence, 60_000).unwrap();
    assert_eq!(
        other.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    assert!(matches!(
        start_big("start-beside"),
        Err(CoordinatorCommandError::Lifecycle(
            LifecycleError::StartupRequiresEmptyHost
        ))
    ));
    assert!(footprint(&owner, &id).is_none());
    // Status shows what a start would reserve: the whole managed limit, not
    // the 80 GiB placeholder above it.
    let before = serde_json::to_value(status(&owner).startup.unwrap()).unwrap();
    assert_eq!(before["provenance"], "whole_host");
    assert_eq!(before["bytes"], 36 * GIB);

    // Alone on the host it starts and holds the whole managed limit.
    let stop = w.stop("owner", &fence, "stop-small", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    start_big("start-alone").unwrap();
    first.entered().await;
    let held = footprint(&owner, &id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(held.allocations[0].bytes, 36 * GIB);
    let reserved =
        serde_json::to_value(status(&owner).instances[0].startup.clone().unwrap()).unwrap();
    assert_eq!(reserved["provenance"], "whole_host");
    assert_eq!(reserved["bytes"], 36 * GIB);
    // Its load drops availability by 34 GiB, then it settles at Ready.
    available.store(baseline - 34 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    available.store(baseline - 32 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    first.release.add_permits(1);
    until("the solo start to reach Ready", || {
        footprint(&owner, &id).is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    assert_eq!(
        footprint(&owner, &id).unwrap().allocations[0].bytes,
        32 * GIB + OVERHEAD
    );
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let peak = |sql: &rusqlite::Connection| -> Option<i64> {
        sql.query_row(
            "SELECT peak_bytes FROM startup_measurements WHERE deployment_id=?1",
            [&id],
            |r| r.get(0),
        )
        .ok()
    };
    until("the measured peak", || peak(&sql).is_some()).await;
    assert_eq!(peak(&sql), Some(34 * GIB));

    // The next start reserves the measured peak, not the whole host.
    available.store(baseline, Ordering::SeqCst);
    w.commands()
        .stop("owner", &id, big.revision, "stop-big", 60_000)
        .unwrap();
    until("the solo run to stop", || footprint(&owner, &id).is_none()).await;
    start_big("start-measured").unwrap();
    second.entered().await;
    let held = footprint(&owner, &id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(held.allocations[0].bytes, 34 * GIB);
    let reserved =
        serde_json::to_value(status(&owner).instances[0].startup.clone().unwrap()).unwrap();
    assert_eq!(reserved["provenance"], "measured");
    second.release.add_permits(1);
    until("the measured start to reach Ready", || {
        footprint(&owner, &id).is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    assert_eq!(w.status(), WorkerStatus::Running);
    w.shutdown().await.unwrap();
}

/// Owner decision 2026-09-23 (solo first start), found live 2026-09-23: a
/// revision accepted while its checkpoint digest was pending was frozen with
/// the request as its startup placeholder, so the solo first start never
/// triggered. The host sizes the weights (a stat walk) right after deploy, the
/// estimate is recomputed from them, and a start beside another engine is then
/// refused `startup_requires_empty_host`, all while the digest stays pending.
// T26 T27 T29
#[tokio::test]
async fn weights_sized_while_the_digest_is_pending_trigger_the_solo_first_start() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    let (_dir, owner, fence, observations) = setup().await;
    managed_limit(&owner, &observations, 36 * GIB);
    let big = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        host["resource_policy"]["domains"]["unified"]["managed_limit"] = serde_json::json!("36GiB");
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("big");
        deployment["routes"] = serde_json::json!(["big"]);
        // A declared request: accepted and startable while the digest is
        // pending, its placeholder startup frozen at the request (30 GiB).
        deployment["engine_config"]["memory"] =
            serde_json::json!({"request": "30GiB", "kv_cache": "4GiB"});
        o.store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "big",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap()
    };
    let id = big.deployment_id.clone();
    let startup = |owner: &SharedCoordinatorState| {
        let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
        let d = snapshot
            .deployments
            .into_iter()
            .find(|d| d.id == id)
            .unwrap();
        serde_json::to_value(d.startup.unwrap()).unwrap()
    };
    assert_eq!(startup(&owner)["bytes"], 30 * GIB + GRAPHS + OVERHEAD);
    // The host sized 24 GiB of weights; the digest itself is still pending.
    {
        let o = owner.lock().unwrap();
        assert!(o
            .store()
            .record_checkpoint_weights(
                o.session(),
                &id,
                big.revision,
                "lab",
                24 * GIB,
                None,
                None,
                1700
            )
            .unwrap());
        let digest = o
            .store()
            .checkpoint_digest(&id, big.revision)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(digest.state).unwrap(),
            serde_json::json!("pending")
        );
    }
    // 24 × 2.25 = 54 GiB (plus the margin): above the 36 GiB limit, so a
    // start would reserve the whole managed limit, and status says so.
    let estimate = startup(&owner);
    assert_eq!(estimate["provenance"], "whole_host");
    assert_eq!(estimate["bytes"], 36 * GIB);

    let a = Gate::new(false);
    a.release.add_permits(8);
    let small = fence.deployment_id.clone();
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        Arc::new(ScriptedAvailability {
            domains: observations.clone(),
            available: Arc::new(AtomicI64::new(observations[0].available_bytes)),
            sampled: AtomicI64::new(1000),
        }),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions::default(),
        Arc::new(move |work| {
            assert_eq!(
                work.fence().deployment_id,
                small,
                "only the small engine launches"
            );
            Ok(test_driver(a.clone()))
        }),
    )
    .unwrap();
    let other = w.start(&fence, 60_000).unwrap();
    assert_eq!(
        other.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    assert!(matches!(
        w.commands()
            .start("owner", &id, big.revision, "start-beside", 60_000),
        Err(CoordinatorCommandError::Lifecycle(
            LifecycleError::StartupRequiresEmptyHost
        ))
    ));
    assert!(footprint(&owner, &id).is_none());
    w.shutdown().await.unwrap();
}

/// Owner decision 2026-09-23 (solo first start), found live 2026-10-16 on a
/// GB10 whose managed limit was raised to 108 GiB: a parking vLLM deployment
/// requesting 96 GiB, its checkpoint 76328140836 bytes, has the eager-loader
/// placeholder, since ADR 0014 amendment A22 `weights + min(weights × 2.6,
/// 32 GiB) + 8 GiB` plus the engine's CUDA context: 120619991076 bytes
/// (112.3 GiB; amendment A21's uncapped `weights × 3.6` gave 284713418881,
/// 265.2 GiB). Still above the limit, so a start reserves the whole managed
/// limit; status showed the placeholder as `default` instead. Status names
/// what a start reserves, and the start agrees.
// T14 T26 T29
#[tokio::test]
async fn status_shows_the_whole_host_a_start_above_the_managed_limit_reserves() {
    use keystone_config::effective::{
        default_startup_bytes, EagerStartup, VLLM_EAGER_STARTUP_EXTRA_CAP_BYTES,
        VLLM_OVERHEAD_MARGIN_BYTES,
    };
    const WEIGHTS: i64 = 76_328_140_836;
    const LIMIT: i64 = 108 * GIB;
    let placeholder = default_startup_bytes(
        96 * GIB,
        Some(WEIGHTS),
        VLLM_OVERHEAD_MARGIN_BYTES,
        Some(GRAPHS),
        Some(EagerStartup::Capped(VLLM_EAGER_STARTUP_EXTRA_CAP_BYTES)),
    )
    .unwrap()
        + OVERHEAD;
    assert_eq!(placeholder, 120_619_991_076);
    assert!(placeholder > LIMIT);

    let (_dir, owner, _fence, observations) = setup().await;
    managed_limit(&owner, &observations, LIMIT);
    let big = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        host["resource_policy"]["domains"]["unified"]["managed_limit"] =
            serde_json::json!("108GiB");
        // The fixture parks (`residency: deep`), so vLLM gets the eager loader.
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("big");
        deployment["routes"] = serde_json::json!(["big"]);
        deployment["engine_config"]["memory"] = serde_json::json!({"request": "96GiB"});
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "big",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap();
        o.store()
            .record_checkpoint_digest(
                o.session(),
                &receipt.deployment_id,
                receipt.revision,
                "lab",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                WEIGHTS,
                1700,
            )
            .unwrap();
        receipt
    };
    let id = big.deployment_id.clone();
    let status = |owner: &SharedCoordinatorState| {
        let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
        snapshot
            .deployments
            .into_iter()
            .find(|d| d.id == id)
            .unwrap()
    };
    let shown = serde_json::to_value(status(&owner).startup.unwrap()).unwrap();
    assert_eq!(shown["provenance"], "whole_host", "{shown}");
    assert_eq!(shown["bytes"], LIMIT, "{shown}");

    // Alone on the host, the start holds that same figure until Ready.
    let gate = Gate::new(false);
    let launch = gate.clone();
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        Arc::new(ScriptedAvailability {
            domains: observations.clone(),
            available: Arc::new(AtomicI64::new(observations[0].available_bytes)),
            sampled: AtomicI64::new(1000),
        }),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions::default(),
        Arc::new(move |_| Ok(test_driver(launch.clone()))),
    )
    .unwrap();
    w.commands()
        .start("owner", &id, big.revision, "start-alone", 60_000)
        .unwrap();
    gate.entered().await;
    let held = footprint(&owner, &id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(held.allocations[0].bytes, LIMIT);
    let reserved =
        serde_json::to_value(status(&owner).instances[0].startup.clone().unwrap()).unwrap();
    assert_eq!(reserved, shown);
    gate.release.add_permits(1);
    until("the solo start to reach Ready", || {
        footprint(&owner, &id).is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    w.shutdown().await.unwrap();
}

/// ADR 0019 §3: a host with one 16 GB card (`gpu0`, a device domain) beside
/// host RAM (`system`), as the engine bindings' discrete fixture states it.
fn discrete_host(host: &mut serde_json::Value) {
    host["resource_policy"]["domains"] = serde_json::json!({
        "system": {"memory": "distinct", "managed_limit": "30GiB", "free_reserve": "12GiB",
                   "parked_limit": "15GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                 "free_reserve": "1536MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] =
        serde_json::json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
}

/// A deployment that states only its card request: its startup peak on the
/// card is the request (ADR 0019 amendment A1). The loader-aware host
/// placeholder (T54) reduces to the overhead for these zero-weight fixtures.
fn discrete_deployment(deployment: &mut serde_json::Value) {
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["residency"] = serde_json::json!("restart_only");
    deployment["engine_config"]["memory"] =
        serde_json::json!({"request": "12GiB", "kv_cache": "4GiB"});
}

/// A coordinator store on the discrete host, with that deployment stopped.
fn discrete_setup() -> (
    tempfile::TempDir,
    SharedCoordinatorState,
    DeploymentFence,
    Vec<MemoryObservation>,
) {
    discrete_setup_with(|_, _| {}, Some(0))
}

fn discrete_setup_with(
    customize: impl Fn(&mut serde_json::Value, &mut serde_json::Value),
    weights: Option<i64>,
) -> (
    tempfile::TempDir,
    SharedCoordinatorState,
    DeploymentFence,
    Vec<MemoryObservation>,
) {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture::fixture_with(|deployment, host| {
        discrete_deployment(deployment);
        discrete_host(host);
        customize(deployment, host);
    });
    let fence = fixture::managed_edit(&f, "discrete", |deployment, host| {
        discrete_deployment(deployment);
        discrete_host(host);
        customize(deployment, host);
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
    if let Some(weights) = weights {
        record_startup_fixture_weights(&owner, &fence, weights);
    }
    (dir, owner, fence, f.observations.clone())
}

/// A discrete host whose processes the test scripts. Each observation is
/// sampled a millisecond after the last, never past the service clock.
struct ScriptedProcesses {
    domains: Vec<MemoryObservation>,
    residents: Mutex<Vec<ProcessResident>>,
    sampled: AtomicI64,
}
impl ScriptedProcesses {
    fn hold(&self, residents: Vec<ProcessResident>) {
        *self.residents.lock().unwrap() = residents;
    }
    async fn sampled(&self, samples: i64) {
        let from = self.sampled.load(Ordering::SeqCst);
        until("the startup sampler to read the scripted processes", || {
            self.sampled.load(Ordering::SeqCst) >= from + samples
        })
        .await;
    }
}
impl ServiceObservation for ScriptedProcesses {
    fn observe(&self, _: String) -> ObservationFuture {
        let at = self.sampled.fetch_add(1, Ordering::SeqCst).min(1899);
        let values = self
            .domains
            .iter()
            .map(|o| MemoryObservation {
                sampled_at_ms: at,
                ..o.clone()
            })
            .collect();
        Box::pin(async move { Ok(values) })
    }
    fn observe_with_residents(&self, host: String) -> ResidentObservationFuture {
        let observed = self.observe(host);
        let residents = self.residents.lock().unwrap().clone();
        Box::pin(async move { Ok((observed.await?, residents)) })
    }
}

/// One process as the host samples it: GPU bytes on the card and resident
/// pages in host RAM, apart. The Fake engine's processes are pids 71 and 72.
fn process(pid: u32, device: i64, host: i64) -> ProcessResident {
    ProcessResident {
        pid,
        boot_id: "fake-lifecycle-boot".into(),
        start_ticks: if pid == 72 { 101 } else { 100 },
        bytes: device + host,
        device_bytes: device,
        host_bytes: host,
        per_device: Vec::new(),
    }
}

fn on(footprint: &PhaseFootprint, domain: &str) -> i64 {
    footprint
        .allocations
        .iter()
        .find(|a| a.domain == domain)
        .unwrap()
        .bytes
}

fn deployment_startup(owner: &SharedCoordinatorState, id: &str) -> serde_json::Value {
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let status = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    serde_json::to_value(status.startup.as_ref().unwrap()).unwrap()
}

fn instance_startup(owner: &SharedCoordinatorState, id: &str) -> serde_json::Value {
    let snapshot = owner.lock().unwrap().store().snapshot().unwrap();
    let status = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    serde_json::to_value(status.instances[0].startup.as_ref().unwrap()).unwrap()
}

fn recorded_peaks(dir: &tempfile::TempDir, fence: &DeploymentFence) -> Vec<(String, i64)> {
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let rows = sql
        .prepare(
            "SELECT domain,peak_bytes FROM startup_measurements
              WHERE deployment_id=?1 AND revision=?2 ORDER BY domain",
        )
        .unwrap()
        .query_map(
            rusqlite::params![fence.deployment_id, fence.revision],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows
}

/// ADR 0019 §3, ADR 0014 amendment A2 (found live on a 16 GB laptop GPU: the
/// cold phase charged the card and host RAM, so no peak was ever measured):
/// on a discrete GPU a first start's peak is measured per memory domain from
/// the launch's own processes, the card from the GPU memory the driver
/// attributes to them and host RAM from their resident pages. Another
/// process's memory is not counted. Both are recorded, status says each was
/// measured, and the next start reserves each domain's measured peak (never
/// below its steady charge) until Ready, then the steady footprint.
// T14 T26
#[tokio::test]
async fn a_discrete_startup_peak_is_measured_per_memory_domain() {
    use keystone_config::effective::ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES as RAM;
    let (dir, owner, fence, observations) = discrete_setup();
    let (gate, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), gate.clone()]));
    let host = Arc::new(ScriptedProcesses {
        domains: observations.clone(),
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    // The placeholders: on the card the request and the CUDA context (ADR
    // 0019 amendment A1, #219: a declared request's startup peak is the
    // request, so the first start is charged its Ready figure), in host RAM
    // the engine host overhead.
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(cold.phase, ResourcePhase::Cold);
    let estimate = on(&cold, "gpu0");
    assert_eq!(
        estimate,
        12 * GIB + keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES
    );
    assert_eq!(on(&cold, "system"), RAM);
    let placeholder = instance_startup(&owner, &fence.deployment_id);
    assert_eq!(placeholder["device_provenance"], "default", "{placeholder}");
    assert_eq!(placeholder["host_provenance"], "default", "{placeholder}");
    // Loading: the engine's two processes hold 14 GiB of the card and 7 GiB
    // of host RAM at most; a foreign process holds more of both throughout.
    let foreign = process(99, GIB, 20 * GIB);
    host.hold(vec![
        process(71, 10 * GIB, 3 * GIB),
        process(72, 4 * GIB, 4 * GIB),
        foreign.clone(),
    ]);
    host.sampled(5).await;
    host.hold(vec![
        process(71, 9 * GIB, 2 * GIB),
        process(72, 4 * GIB, GIB),
        foreign,
    ]);
    host.sampled(5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    until("both measured peaks", || {
        recorded_peaks(&dir, &fence).len() == 2
    })
    .await;
    assert_eq!(
        recorded_peaks(&dir, &fence),
        vec![("gpu0".into(), 14 * GIB), ("system".into(), 7 * GIB)]
    );
    let ready = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(ready.phase, ResourcePhase::Ready);
    let steady = on(&ready, "gpu0");
    assert!(steady < 14 * GIB, "{steady}");
    let shown = deployment_startup(&owner, &fence.deployment_id);
    assert_eq!(shown["provenance"], "measured", "{shown}");
    assert_eq!(shown["device_provenance"], "measured", "{shown}");
    assert_eq!(shown["host_provenance"], "measured", "{shown}");
    assert_eq!(shown["device_bytes"], 14 * GIB, "{shown}");
    assert_eq!(shown["host_bytes"], 7 * GIB, "{shown}");
    assert_eq!(shown["bytes"], 21 * GIB, "{shown}");
    assert_eq!(shown["measured"][0]["domain"], "gpu0", "{shown}");
    assert_eq!(shown["measured"][1]["domain"], "system", "{shown}");

    // The next start reserves each measured peak until Ready.
    let stop = w.stop("owner", &fence, "stop-discrete", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "start-discrete-again",
            60_000,
        )
        .unwrap();
    again.entered().await;
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(cold.phase, ResourcePhase::Cold);
    assert_eq!(on(&cold, "gpu0"), 14 * GIB);
    assert_eq!(on(&cold, "system"), 7 * GIB);
    let reserved = instance_startup(&owner, &fence.deployment_id);
    assert_eq!(reserved, {
        let mut shown = shown.clone();
        shown.as_object_mut().unwrap().remove("measured");
        shown
    });
    again.release.add_permits(1);
    until("the second start to reach Ready", || {
        footprint(&owner, &fence.deployment_id)
            .is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    let ready = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(on(&ready, "gpu0"), steady);
    assert_eq!(on(&ready, "system"), RAM);
    w.shutdown().await.unwrap();
}

/// ADR 0019 §3: a domain is replaced only once it is measured. A host whose
/// reporter does not split a process's memory (no card figure) measures host
/// RAM only: the card keeps its placeholder and says so, and a host RAM peak
/// below the steady charge there is reserved at the steady charge.
// T14 T26
#[tokio::test]
async fn a_discrete_domain_keeps_its_estimate_until_it_is_measured() {
    use keystone_config::effective::ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES as RAM;
    let (dir, owner, fence, observations) = discrete_setup();
    let (gate, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), gate.clone()]));
    let host = Arc::new(ScriptedProcesses {
        domains: observations.clone(),
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    let estimate = on(&footprint(&owner, &fence.deployment_id).unwrap(), "gpu0");
    host.hold(vec![process(71, 0, 3 * GIB)]);
    host.sampled(5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    until("the host RAM peak", || {
        !recorded_peaks(&dir, &fence).is_empty()
    })
    .await;
    assert_eq!(
        recorded_peaks(&dir, &fence),
        vec![("system".into(), 3 * GIB)]
    );
    let shown = deployment_startup(&owner, &fence.deployment_id);
    assert_eq!(shown["device_provenance"], "default", "{shown}");
    assert_eq!(shown["host_provenance"], "measured", "{shown}");
    assert_eq!(
        shown["provenance"], "default",
        "the card's, shown first: {shown}"
    );
    assert_eq!(shown["device_bytes"], estimate, "{shown}");
    assert_eq!(
        shown["host_bytes"], RAM,
        "never below the steady charge: {shown}"
    );

    let stop = w.stop("owner", &fence, "stop-partial", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "start-partial-again",
            60_000,
        )
        .unwrap();
    again.entered().await;
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(on(&cold, "gpu0"), estimate);
    assert_eq!(on(&cold, "system"), RAM);
    let reserved = instance_startup(&owner, &fence.deployment_id);
    assert_eq!(reserved["device_provenance"], "default", "{reserved}");
    assert_eq!(reserved["host_provenance"], "measured", "{reserved}");
    again.release.add_permits(1);
    until("the second start to reach Ready", || {
        footprint(&owner, &fence.deployment_id)
            .is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    w.shutdown().await.unwrap();
}

// T46 (ADR 0035 §§3, 8): a startup sample's device figure is the most any one
// GPU held, each GPU's bytes summed over the launch's processes, never the sum
// over GPUs; a single-GPU launch keeps today's figure, a stray context on a
// second GPU no longer adds to it, and an older reading counts toward one GPU.
#[test]
fn the_startup_peak_is_the_largest_per_gpu_figure() {
    use keystone_domain::resources::DeviceBytes;
    let on = |pid: u32, readings: &[(&str, i64)]| {
        let mut p = process(pid, readings.iter().map(|(_, b)| b).sum(), GIB);
        p.per_device = readings
            .iter()
            .map(|(device, bytes)| DeviceBytes {
                device: (*device).into(),
                bytes: *bytes as u64,
            })
            .collect();
        p
    };
    let peak = |processes: &[ProcessResident]| {
        super::super::per_gpu_peak(&processes.iter().collect::<Vec<_>>())
    };
    // Two ranks, 20 GiB each on their own GPU plus 1 GiB contexts on the peer.
    let ranks = [
        on(71, &[("gpu0", 20 * GIB), ("gpu1", GIB)]),
        on(72, &[("gpu1", 20 * GIB), ("gpu0", GIB)]),
    ];
    assert_eq!(peak(&ranks), Some(21 * GIB));
    // One GPU: the processes' bytes there, summed, as before.
    assert_eq!(
        peak(&[on(71, &[("gpu0", 9 * GIB)]), on(72, &[("gpu0", GIB)])]),
        Some(10 * GIB)
    );
    assert_eq!(
        peak(&[on(71, &[("gpu0", 9 * GIB), ("gpu1", GIB / 2)])]),
        Some(9 * GIB)
    );
    assert_eq!(
        peak(&[process(71, 9 * GIB, GIB), process(72, GIB, 0)]),
        Some(10 * GIB)
    );
    assert_eq!(peak(&[]), Some(0));
}

/// SPEC §14 (#241, found on a discrete GPU: vLLM's loader held 26.3 GiB of
/// host RAM, recorded as the startup peak, against a 16 GiB system limit): a
/// measured peak above a domain's whole managed limit is reserved by every
/// later start, which no host can take even empty. The refusal is
/// `CapacityBeyondLimit` and names the limit and the setting to raise, and
/// nothing is reserved.
// T14 T26
#[tokio::test]
async fn a_discrete_host_ram_peak_above_the_system_limit_is_refused_naming_the_setting() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_config::effective::ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES as RAM;
    use keystone_store::lifecycle::LifecycleError;
    let (dir, owner, fence, observations) = discrete_setup();
    let gate = Gate::new(false);
    let launches = Arc::new(Mutex::new(vec![gate.clone()]));
    let host = Arc::new(ScriptedProcesses {
        domains: observations.clone(),
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    // The first start is charged the host overhead in host RAM, and its two
    // processes then hold 40 GiB there, above the 30 GiB system limit.
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    assert_eq!(
        on(&footprint(&owner, &fence.deployment_id).unwrap(), "system"),
        RAM
    );
    host.hold(vec![
        process(71, 10 * GIB, 20 * GIB),
        process(72, 4 * GIB, 20 * GIB),
    ]);
    host.sampled(5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    until("both measured peaks", || {
        recorded_peaks(&dir, &fence).len() == 2
    })
    .await;
    assert_eq!(recorded_peaks(&dir, &fence)[1], ("system".into(), 40 * GIB));
    let stop = w.stop("owner", &fence, "stop-discrete", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    match w.commands().start(
        "owner",
        &fence.deployment_id,
        fence.revision,
        "start-discrete-again",
        60_000,
    ) {
        Err(CoordinatorCommandError::Lifecycle(LifecycleError::CapacityBeyondLimit(detail))) => {
            assert_eq!(
                detail,
                "host lab needs 40.0 GiB of system memory, above its whole 30.0 GiB limit \
                 (raise host.resource_policy.memory.system.managed_limit)"
            )
        }
        other => panic!("{:?}", other.map(|_| "accepted")),
    }
    assert!(footprint(&owner, &fence.deployment_id).is_none());
    w.shutdown().await.unwrap();
}

// T54 T26: #244's first start reserves the whole system limit alone,
// retains the card's independent charge, measures #241's exact host peak,
// then refuses the next start with #242's actionable setting.
#[tokio::test]
async fn an_eager_discrete_first_start_runs_solo_then_keeps_the_measured_peak() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    let (dir, owner, fence, observations) = discrete_setup_with(
        |deployment, host| {
            deployment["engine_config"]["memory"] =
                serde_json::json!({"request": "26GiB", "kv_cache": "2GiB"});
            deployment["engine_config"]["vllm"] =
                serde_json::json!({"safetensors_load_strategy": "eager"});
            host["resource_policy"]["domains"]["system"]["managed_limit"] =
                serde_json::json!("16GiB");
            host["resource_policy"]["domains"]["system"]["free_reserve"] =
                serde_json::json!("6GiB");
            host["resource_policy"]["domains"]["system"]["parked_limit"] =
                serde_json::json!("8GiB");
            host["resource_policy"]["domains"]["gpu0"]["managed_limit"] =
                serde_json::json!("30GiB");
        },
        Some(18_800_000_000),
    );
    let shown = deployment_startup(&owner, &fence.deployment_id);
    assert_eq!(shown["host_bytes"], 16 * GIB, "{shown}");
    assert_eq!(shown["host_provenance"], "whole_host", "{shown}");
    assert_eq!(shown["device_provenance"], "default", "{shown}");
    let gate = Gate::new(false);
    let launch = gate.clone();
    let host = Arc::new(ScriptedProcesses {
        domains: observations,
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| Ok(test_driver(launch.clone()))),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(on(&cold, "system"), 16 * GIB);
    assert_eq!(on(&cold, "gpu0"), 26 * GIB + OVERHEAD);
    assert_eq!(
        instance_startup(&owner, &fence.deployment_id)["host_provenance"],
        "whole_host"
    );
    host.hold(vec![process(71, 25 * GIB, 28_262_187_008)]);
    host.sampled(5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    until("both discrete peaks", || {
        recorded_peaks(&dir, &fence).len() == 2
    })
    .await;
    let measured = deployment_startup(&owner, &fence.deployment_id);
    assert_eq!(measured["host_bytes"], 28_262_187_008_i64, "{measured}");
    assert_eq!(measured["host_provenance"], "measured", "{measured}");
    assert_eq!(
        on(&footprint(&owner, &fence.deployment_id).unwrap(), "system"),
        4 * GIB
    );
    let stop = w.stop("owner", &fence, "stop-reported", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    match w.commands().start(
        "owner",
        &fence.deployment_id,
        fence.revision,
        "again-reported",
        60_000,
    ) {
        Err(CoordinatorCommandError::Lifecycle(LifecycleError::CapacityBeyondLimit(detail))) => {
            assert!(detail.contains("26.3 GiB of system memory"), "{detail}");
            assert!(detail.contains("16.0 GiB limit"), "{detail}");
            assert!(
                detail.contains("host.resource_policy.memory.system.managed_limit"),
                "{detail}"
            );
        }
        other => panic!("{:?}", other.map(|_| "accepted")),
    }
    assert!(footprint(&owner, &fence.deployment_id).is_none());
    w.shutdown().await.unwrap();
}

/// SPEC §14 (#241): on unified memory a solo first start reserves the whole
/// managed limit, but its measured drop in availability can still exceed it;
/// the next start reserves that peak and is refused the same way, naming the
/// setting to raise.
// T26 T29
#[tokio::test]
async fn a_unified_peak_above_the_managed_limit_is_refused_naming_the_setting() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    let (dir, owner, _, observations) = setup().await;
    managed_limit(&owner, &observations, 36 * GIB);
    let big = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        host["resource_policy"]["domains"]["unified"]["managed_limit"] = serde_json::json!("36GiB");
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("big");
        deployment["routes"] = serde_json::json!(["big"]);
        deployment["engine_config"]["memory"] = serde_json::json!({"kv_cache": "4GiB"});
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "big",
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
                1700,
            )
            .unwrap();
        o.store()
            .record_checkpoint_digest(
                o.session(),
                &receipt.deployment_id,
                receipt.revision,
                "lab",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                20 * GIB,
                1700,
            )
            .unwrap();
        receipt
    };
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let first = Gate::new(false);
    let launches = Arc::new(Mutex::new(vec![first.clone()]));
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations.clone(),
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        scripted.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    let id = big.deployment_id.clone();
    let start_big = |key: &str| w.commands().start("owner", &id, big.revision, key, 60_000);
    // Alone on the host it holds the whole 36 GiB limit; its load drops
    // availability by 40 GiB, then it settles at Ready.
    start_big("start-alone").unwrap();
    first.entered().await;
    available.store(baseline - 40 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    available.store(baseline - 32 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    first.release.add_permits(1);
    until("the solo start to reach Ready", || {
        footprint(&owner, &id).is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let peak = || -> Option<i64> {
        sql.query_row(
            "SELECT peak_bytes FROM startup_measurements WHERE deployment_id=?1",
            [&id],
            |r| r.get(0),
        )
        .ok()
    };
    until("the measured peak", || peak().is_some()).await;
    assert_eq!(peak(), Some(40 * GIB));
    available.store(baseline, Ordering::SeqCst);
    w.commands()
        .stop("owner", &id, big.revision, "stop-big", 60_000)
        .unwrap();
    until("the solo run to stop", || footprint(&owner, &id).is_none()).await;
    match start_big("start-measured") {
        Err(CoordinatorCommandError::Lifecycle(LifecycleError::CapacityBeyondLimit(detail))) => {
            assert_eq!(
                detail,
                "host lab needs 40.0 GiB of unified memory, above its whole 36.0 GiB limit \
                 (raise host.resource_policy.memory.system.managed_limit)"
            )
        }
        other => panic!("{:?}", other.map(|_| "accepted")),
    }
    assert!(footprint(&owner, &id).is_none());
    w.shutdown().await.unwrap();
}

// T52: an over-ceiling fixed-share peak is never promoted to Ready or saved as
// a larger grant. The real failed-launch path stops the Fake and proves it gone.
#[tokio::test]
async fn fixed_memory_share_peak_overrun_stops_owned_engine_before_ready() {
    for declared_startup in [None, Some("16GiB")] {
        let (dir, owner, _, mut observations) = setup().await;
        for observation in &mut observations {
            observation.capacity_bytes = 64 * GIB;
            observation.available_bytes = 64 * GIB;
        }
        let fence = {
            let o = owner.lock().unwrap();
            let source: serde_json::Value = serde_json::from_str(include_str!(
                "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
            ))
            .unwrap();
            let mut host = source["input"]["host"].clone();
            host["runtime_profiles"]["local"]["build_fingerprint"] =
                serde_json::json!("qualification-fake-v1");
            host["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
            let mut deployment = source["input"]["deployment"].clone();
            deployment.as_object_mut().unwrap().remove("resources");
            deployment["name"] = serde_json::json!("fixed-share");
            deployment["routes"] = serde_json::json!(["fixed-share"]);
            deployment["engine_config"] = serde_json::json!({
                "context_length": 4096, "memory": {"share": 0.2}
            });
            if let Some(startup) = declared_startup {
                deployment["engine_config"]["memory"]["startup"] = serde_json::json!(startup);
            }
            let receipt = o
                .store()
                .create_managed_configuration_on_hosts(
                    o.session(),
                    "owner",
                    "fixed-share",
                    &serde_json::json!({"config": deployment}).to_string(),
                    &[keystone_store::managed_configuration::HostTarget {
                        host_id: "lab".into(),
                        host_name: "lab".into(),
                        trusted_host: host,
                        scoped: false,
                        observations: observations.clone(),
                    }],
                    &[],
                    1700,
                )
                .unwrap();
            DeploymentFence {
                deployment_id: receipt.deployment_id,
                revision: receipt.revision,
                generation: receipt.generation,
            }
        };
        let baseline = observations[0].available_bytes;
        let available = Arc::new(AtomicI64::new(baseline));
        let scripted = Arc::new(ScriptedAvailability {
            domains: observations,
            available: available.clone(),
            sampled: AtomicI64::new(1000),
        });
        let gate = Gate::new(false);
        let launch = gate.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let saw_stop = stopped.clone();
        let w = OwnedCoordinator::spawn(
            owner.clone(),
            scripted.clone(),
            Arc::new(|| Ok(1900)),
            CoordinatorOptions {
                startup_sample_interval: Some(Duration::from_millis(10)),
                ..Default::default()
            },
            Arc::new(move |_| {
                let base = test_driver(launch.clone());
                let engine = launch.clone();
                let stopped = saw_stop.clone();
                Ok(Arc::new(Driver {
                    engine: base.engine.clone(),
                    cleanup: base.cleanup.clone(),
                    tools: None,
                    settle: Some(Arc::new(move |context| {
                        let engine = engine.clone();
                        let stopped = stopped.clone();
                        Box::pin(async move {
                            let evidence = engine
                                .engine
                                .lifecycle_cleanup(
                                    &context.binding_id,
                                    &context.incarnation,
                                    &context.identities,
                                    true,
                                    1900,
                                )
                                .map_err(|error| CoordinatorError::Service(error.to_string()))?;
                            stopped.store(true, Ordering::SeqCst);
                            Ok(evidence)
                        })
                    })),
                    lmcache: None,
                    engine_tracing: None,
                }))
            }),
        )
        .unwrap();
        let start = w.start(&fence, 60_000).unwrap();
        gate.entered().await;
        if declared_startup.is_some() {
            assert_eq!(
                footprint(&owner, &fence.deployment_id).unwrap().allocations[0].bytes,
                16 * GIB + OVERHEAD,
            );
        }
        available.store(baseline - 30 * GIB, Ordering::SeqCst);
        until_sampled(&scripted, 3).await;
        gate.release.add_permits(1);
        assert_eq!(
            start.wait(Duration::from_secs(10)).await.unwrap(),
            InitializeStatus::Closed
        );
        assert!(stopped.load(Ordering::SeqCst));
        assert!(footprint(&owner, &fence.deployment_id).is_none());
        let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
        let count: i64 = sql
            .query_row(
                "SELECT COUNT(*) FROM startup_measurements WHERE deployment_id=?1",
                [&fence.deployment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let events = owner.lock().unwrap().store().snapshot().unwrap();
        let status = events
            .deployments
            .iter()
            .find(|d| d.id == fence.deployment_id)
            .unwrap();
        assert!(serde_json::to_string(status)
            .unwrap()
            .contains("fixed_share_peak_exceeds_charge"));
        w.shutdown().await.unwrap();
    }
}

// T52 / ADR 0014 A25: successful sampled evidence is retained, but a declared
// fixed-share charge remains identical in Ready and on the next cold start.
#[tokio::test]
async fn declared_fixed_share_charge_survives_measured_peak_and_restart() {
    let (dir, owner, _, mut observations) = setup().await;
    for observation in &mut observations {
        observation.capacity_bytes = 64 * GIB;
        observation.available_bytes = 64 * GIB;
    }
    let fence = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = source["input"]["host"].clone();
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
        let mut deployment = source["input"]["deployment"].clone();
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["name"] = serde_json::json!("declared-peak");
        deployment["routes"] = serde_json::json!(["declared-peak"]);
        deployment["engine_config"] = serde_json::json!({
            "context_length": 4096, "memory": {"share": 0.2, "startup": "16GiB"}
        });
        let receipt = o
            .store()
            .create_managed_configuration_on_hosts(
                o.session(),
                "owner",
                "declared-peak",
                &serde_json::json!({"config": deployment}).to_string(),
                &[keystone_store::managed_configuration::HostTarget {
                    host_id: "lab".into(),
                    host_name: "lab".into(),
                    trusted_host: host,
                    scoped: false,
                    observations: observations.clone(),
                }],
                &[],
                1700,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    record_startup_fixture_content(&owner, &fence);
    let baseline = observations[0].available_bytes;
    let available = Arc::new(AtomicI64::new(baseline));
    let (gate, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), gate.clone()]));
    let scripted = Arc::new(ScriptedAvailability {
        domains: observations,
        available: available.clone(),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        scripted.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| match launches.lock().unwrap().pop() {
            Some(gate) => Ok(test_driver(gate)),
            None => Err(CoordinatorError::Service("no scripted engine left".into())),
        }),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    let charge = 16 * GIB + OVERHEAD;
    assert_eq!(
        footprint(&owner, &fence.deployment_id).unwrap().allocations[0].bytes,
        charge
    );
    available.store(baseline - 12 * GIB, Ordering::SeqCst);
    until_sampled(&scripted, 5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed,
    );
    let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
    let measured = || -> Option<i64> {
        sql.query_row(
            "SELECT peak_bytes FROM startup_measurements WHERE deployment_id=?1 AND revision=?2",
            rusqlite::params![fence.deployment_id, fence.revision],
            |row| row.get(0),
        )
        .ok()
    };
    until("the declared startup evidence", || measured().is_some()).await;
    assert_eq!(measured(), Some(12 * GIB));
    let held = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Ready);
    assert_eq!(held.allocations[0].bytes, charge);
    available.store(baseline, Ordering::SeqCst);
    let stop = w
        .stop("owner", &fence, "stop-declared-peak", 60_000)
        .unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed,
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "restart-declared-peak",
            60_000,
        )
        .unwrap();
    again.entered().await;
    let held = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(held.allocations[0].bytes, charge);
    again.release.add_permits(1);
    w.shutdown().await.unwrap();
}

// T52: a changed observed capacity is not evidence of a tighter cgroup;
// either direction refuses the immutable deployment with redeploy guidance.
#[test]
fn fixed_share_unified_prelaunch_requires_fresh_capacity_and_refuses_changed_total() {
    for engine in ["vllm", "sglang"] {
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/f2-deployment.json"
        ))
        .unwrap();
        let (mut deployment, mut host) = (source["deployment"].clone(), source["host"].clone());
        deployment.as_object_mut().unwrap().remove("resources");
        deployment["engine_config"] = serde_json::json!({
            "context_length": 4096, "memory": {"share": 0.1}
        });
        host["runtime_profiles"]["local"]["engine"] = engine.into();
        host["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            "secret://admin".into();
        let effective = keystone_config::effective::resolve_effective_with_checkpoint(
            &deployment,
            &host,
            keystone_config::effective::CheckpointFacts {
                unified_total_bytes: Some(121 * GIB),
                ..Default::default()
            },
        )
        .unwrap();
        let observation = MemoryObservation {
            domain: "unified".into(),
            capacity_bytes: 121 * GIB,
            available_bytes: 121 * GIB,
            sampled_at_ms: 100,
            outside_processes: None,
        };
        assert!(check_fixed_share_observation(
            &effective,
            std::slice::from_ref(&observation),
            100,
            2000
        )
        .is_ok());
        for total in [121 * GIB - 233_472, 121 * GIB + 233_472] {
            let mut changed = observation.clone();
            changed.capacity_bytes = total;
            changed.available_bytes = total;
            let error =
                check_fixed_share_observation(&effective, &[changed], 100, 2000).unwrap_err();
            assert_eq!(step_code(&error), "fixed_share_memory_total_changed");
            assert!(error.to_string().contains("deploy it again"));
        }
        let mut invalid = observation.clone();
        invalid.capacity_bytes = 0;
        for (evidence, now) in [
            (Vec::new(), 100),
            (vec![observation.clone()], 2101),
            (vec![observation.clone()], 99),
            (vec![invalid], 100),
            (vec![observation.clone(), observation.clone()], 100),
        ] {
            let error =
                check_fixed_share_observation(&effective, &evidence, now, 2000).unwrap_err();
            assert_eq!(step_code(&error), "fixed_share_capacity_unobserved");
        }
        assert_eq!(
            effective.engine_config.memory().share.unwrap().total_bytes,
            121 * GIB
        );
    }
}

// T54 T52: A25 declares the card peak, not the independent host peak.
// A first host estimate can run solo; after measurement only host RAM changes.
#[tokio::test]
async fn a_declared_card_peak_keeps_its_independent_host_measurement() {
    let (dir, owner, fence, observations) = discrete_setup_with(
        |deployment, host| {
            deployment["engine_config"] = serde_json::json!({
                "context_length": 4096,
                "memory": {"share": 0.8, "startup": "26GiB"},
                "vllm": {"safetensors_load_strategy": "eager"}
            });
            host["runtime_profiles"]["local"]["args"] = serde_json::json!([]);
            host["resource_policy"]["domains"]["system"]["managed_limit"] =
                serde_json::json!("16GiB");
            host["resource_policy"]["domains"]["system"]["free_reserve"] =
                serde_json::json!("6GiB");
            host["resource_policy"]["domains"]["system"]["parked_limit"] =
                serde_json::json!("8GiB");
            host["resource_policy"]["domains"]["gpu0"]["managed_limit"] =
                serde_json::json!("30GiB");
        },
        Some(18_800_000_000),
    );
    let (gate, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), gate.clone()]));
    let host = Arc::new(ScriptedProcesses {
        domains: observations,
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |_| Ok(test_driver(launches.lock().unwrap().pop().unwrap()))),
    )
    .unwrap();
    let first = w.start(&fence, 60_000).unwrap();
    gate.entered().await;
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(on(&cold, "gpu0"), 26 * GIB + OVERHEAD);
    assert_eq!(on(&cold, "system"), 16 * GIB);
    host.hold(vec![process(71, 25 * GIB, 7 * GIB)]);
    host.sampled(5).await;
    gate.release.add_permits(1);
    assert_eq!(
        first.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    until("the fixed-share host peak", || {
        recorded_peaks(&dir, &fence).len() == 2
    })
    .await;
    let measured = deployment_startup(&owner, &fence.deployment_id);
    assert_eq!(measured["device_bytes"], 26 * GIB + OVERHEAD, "{measured}");
    assert_eq!(measured["device_provenance"], "declared", "{measured}");
    assert_eq!(measured["host_bytes"], 7 * GIB, "{measured}");
    assert_eq!(measured["host_provenance"], "measured", "{measured}");
    let stop = w.stop("owner", &fence, "stop-share", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "again-share",
            60_000,
        )
        .unwrap();
    again.entered().await;
    let cold = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(on(&cold, "gpu0"), 26 * GIB + OVERHEAD);
    assert_eq!(on(&cold, "system"), 7 * GIB);
    again.release.add_permits(1);
    until("the fixed-share restart to reach Ready", || {
        footprint(&owner, &fence.deployment_id).is_some_and(|f| f.phase == ResourcePhase::Ready)
    })
    .await;
    w.shutdown().await.unwrap();
}

// T54 T27: a resident on another card is not stopped or queued by a plain
// first-start command. Once one solo run measures host RAM, normal co-residence
// resumes: the measured start can fit beside that same resident.
#[tokio::test]
async fn an_unmeasured_discrete_first_start_refuses_a_resident_until_measured() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    fn two_card_host(host: &mut serde_json::Value) {
        discrete_host(host);
        host["resource_policy"]["domains"]["system"]["managed_limit"] = serde_json::json!("16GiB");
        host["resource_policy"]["domains"]["system"]["free_reserve"] = serde_json::json!("6GiB");
        host["resource_policy"]["domains"]["system"]["parked_limit"] = serde_json::json!("8GiB");
        host["resource_policy"]["domains"]["gpu1"] =
            host["resource_policy"]["domains"]["gpu0"].clone();
        host["resource_policy"]["domains"]["gpu1"]["device"] = serde_json::json!("gpu1");
        host["resource_policy"]["devices"]["gpu1"] =
            serde_json::json!({"domain": "gpu1", "sharing": "shared"});
    }
    let (dir, owner, fence, observations) =
        discrete_setup_with(|_, host| two_card_host(host), Some(8 * GIB));
    let resident = {
        let o = owner.lock().unwrap();
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let (mut deployment, mut host) = (
            source["input"]["deployment"].clone(),
            source["input"]["host"].clone(),
        );
        discrete_deployment(&mut deployment);
        two_card_host(&mut host);
        host["runtime_profiles"]["local"]["build_fingerprint"] =
            serde_json::json!("qualification-fake-v1");
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            serde_json::json!("secret://another-admin");
        deployment["name"] = serde_json::json!("resident");
        deployment["routes"] = serde_json::json!(["resident"]);
        deployment["devices"] = serde_json::json!([{"id": "gpu1", "sharing": "shared"}]);
        let receipt = o
            .store()
            .create_stopped_managed_configuration(
                o.session(),
                "owner",
                "resident",
                &serde_json::json!({"config": deployment}).to_string(),
                &host,
                1700,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    };
    record_startup_fixture_content(&owner, &resident);
    let resident_gate = Gate::new(false);
    resident_gate.release.add_permits(1);
    // The Fake fences itself to one incarnation, just like one engine process.
    let resident_again = Gate::new(false);
    resident_again.release.add_permits(1);
    let (first, again) = (Gate::new(false), Gate::new(false));
    let launches = Arc::new(Mutex::new(vec![again.clone(), first.clone()]));
    let resident_id = resident.deployment_id.clone();
    let resident_launch = Arc::new(Mutex::new(vec![resident_again, resident_gate]));
    let host = Arc::new(ScriptedProcesses {
        domains: observations,
        residents: Mutex::new(Vec::new()),
        sampled: AtomicI64::new(1000),
    });
    let w = OwnedCoordinator::spawn(
        owner.clone(),
        host.clone(),
        Arc::new(|| Ok(1900)),
        CoordinatorOptions {
            startup_sample_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        Arc::new(move |work| {
            if work.fence().deployment_id == resident_id {
                Ok(test_driver(resident_launch.lock().unwrap().pop().unwrap()))
            } else {
                Ok(test_driver(launches.lock().unwrap().pop().unwrap()))
            }
        }),
    )
    .unwrap();
    let other = w.start(&resident, 60_000).unwrap();
    assert_eq!(
        other.wait(Duration::from_secs(10)).await.unwrap(),
        InitializeStatus::Completed
    );
    assert!(matches!(
        w.commands().start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "first-beside",
            60_000
        ),
        Err(CoordinatorCommandError::Lifecycle(
            LifecycleError::StartupRequiresEmptyHost
        ))
    ));
    assert!(first.calls.lock().unwrap().is_empty());
    assert!(footprint(&owner, &fence.deployment_id).is_none());
    assert_eq!(
        footprint(&owner, &resident.deployment_id).unwrap().phase,
        ResourcePhase::Ready
    );
    let stop = w.stop("owner", &resident, "stop-resident", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "first-alone",
            60_000,
        )
        .unwrap();
    first.entered().await;
    assert_eq!(
        on(&footprint(&owner, &fence.deployment_id).unwrap(), "system"),
        16 * GIB
    );
    host.hold(vec![process(71, 12 * GIB, 7 * GIB)]);
    host.sampled(5).await;
    first.release.add_permits(1);
    until("the solo first start to be measured", || {
        recorded_peaks(&dir, &fence).len() == 2
    })
    .await;
    let stop = w.stop("owner", &fence, "stop-measured", 60_000).unwrap();
    assert_eq!(
        stop.wait(Duration::from_secs(10)).await.unwrap(),
        OrdinaryCleanupStatus::Completed
    );
    host.hold(Vec::new());
    w.commands()
        .start(
            "owner",
            &resident.deployment_id,
            resident.revision,
            "resident-again",
            60_000,
        )
        .unwrap();
    until("the resident to be Ready again", || {
        footprint(&owner, &resident.deployment_id).is_some_and(|f| f.phase == ResourcePhase::Ready)
    })
    .await;
    w.commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "measured-beside",
            60_000,
        )
        .unwrap();
    again.entered().await;
    assert_eq!(
        on(&footprint(&owner, &fence.deployment_id).unwrap(), "system"),
        7 * GIB
    );
    assert_eq!(
        footprint(&owner, &resident.deployment_id).unwrap().phase,
        ResourcePhase::Ready
    );
    again.release.add_permits(1);
    until(
        "the measured start beside the resident to reach Ready",
        || footprint(&owner, &fence.deployment_id).is_some_and(|f| f.phase == ResourcePhase::Ready),
    )
    .await;
    w.shutdown().await.unwrap();
}

// T54: a declared card request permits pending digests, but an unknown
// host-loading peak must first get the stat walk's weight bytes, not a hash.
#[tokio::test]
async fn an_unsized_discrete_loader_waits_only_for_the_stat_walk() {
    use crate::coordinator::CoordinatorCommandError;
    use keystone_store::lifecycle::LifecycleError;
    let (dir, owner, fence, observations) = discrete_setup_with(
        |_, host| {
            host["resource_policy"]["domains"]["system"]["managed_limit"] =
                serde_json::json!("16GiB");
            host["resource_policy"]["domains"]["system"]["free_reserve"] =
                serde_json::json!("6GiB");
            host["resource_policy"]["domains"]["system"]["parked_limit"] =
                serde_json::json!("8GiB");
        },
        None,
    );
    let gate = Gate::new(false);
    let worker = startup_worker(
        owner.clone(),
        Arc::new(ScriptedProcesses {
            domains: observations,
            residents: Mutex::new(Vec::new()),
            sampled: AtomicI64::new(1000),
        }),
        BTreeMap::from([(fence.deployment_id.clone(), gate.clone())]),
        CoordinatorOptions::default(),
    );
    let result = worker.commands().start(
        "owner",
        &fence.deployment_id,
        fence.revision,
        "unsized",
        60_000,
    );
    assert!(matches!(
        result,
        Err(CoordinatorCommandError::Lifecycle(
            LifecycleError::CheckpointDigestPending
        ))
    ));
    assert!(footprint(&owner, &fence.deployment_id).is_none());
    {
        let o = owner.lock().unwrap();
        let host = o
            .store()
            .checkpoint_digest(&fence.deployment_id, fence.revision)
            .unwrap()
            .unwrap()
            .host_id;
        assert!(o
            .store()
            .record_checkpoint_weights(
                o.session(),
                &fence.deployment_id,
                fence.revision,
                &host,
                8 * GIB,
                None,
                None,
                1700,
            )
            .unwrap());
        assert!(o
            .store()
            .checkpoint_digest(&fence.deployment_id, fence.revision)
            .unwrap()
            .unwrap()
            .digest
            .is_none());
    }
    worker
        .commands()
        .start(
            "owner",
            &fence.deployment_id,
            fence.revision,
            "sized",
            60_000,
        )
        .unwrap();
    gate.entered().await;
    let held = footprint(&owner, &fence.deployment_id).unwrap();
    assert_eq!(held.phase, ResourcePhase::Cold);
    assert_eq!(
        held.allocations
            .iter()
            .find(|a| a.domain == "system")
            .unwrap()
            .bytes,
        16 * GIB
    );
    gate.release.add_permits(1);
    until("the sized start to reach Ready", || {
        footprint(&owner, &fence.deployment_id)
            .is_some_and(|held| held.phase == ResourcePhase::Ready)
    })
    .await;
    worker.shutdown().await.unwrap();
    drop(owner);
    drop(dir);
}
