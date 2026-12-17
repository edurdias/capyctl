//! ADR 0040 §8: the snapshot's supported-action hints. Each deployment and
//! instance lists the actions the management API takes, whether each is
//! available in the current state and, when not, the code the action's
//! handler refuses it with. Only refusals that depend on state alone are
//! hinted; the handlers stay authoritative.
//!
//! Fake-engine tests through the real handlers in-process. They are not
//! qualification of any native engine recipe.
mod support;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use keystone_controller::{
    coordinator::{
        CoordinatorError, CoordinatorOptions, ObservationFuture, OwnedCoordinator,
        ServiceObservation,
    },
    OwnedCoordinatorState,
};
use keystone_domain::resources::MemoryObservation;
use keystone_management::{
    actions::OwnedActionSource, configuration::SharedConfigurationSource, lifecycle_router,
    ManagementCredentials,
};
use keystone_testkit::fixture;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

const MANAGEMENT: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";
const DEPLOYMENT_ACTIONS: [&str; 5] = ["start", "stop", "park", "preinitialize", "delete"];
const INSTANCE_ACTIONS: [&str; 2] = ["start", "stop"];

/// Host observations that wait while the gate is closed, so a start can be
/// held before it arms (`queued`).
struct Gate {
    values: Vec<MemoryObservation>,
    open: tokio::sync::watch::Sender<bool>,
}
impl ServiceObservation for Gate {
    fn observe(&self, _: String) -> ObservationFuture {
        let values = self.values.clone();
        let mut open = self.open.subscribe();
        Box::pin(async move {
            let _ = open.wait_for(|open| *open).await;
            Ok(values)
        })
    }
}

struct LiveMembers(Vec<std::process::Child>);

impl Drop for LiveMembers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    _members: LiveMembers,
    owner: Arc<Mutex<OwnedCoordinatorState>>,
    worker: OwnedCoordinator,
    gate: tokio::sync::watch::Sender<bool>,
    /// The stopped managed deployment `ordinary`, one instance.
    id: String,
    app: axum::Router,
}

impl Setup {
    async fn shutdown(self) {
        self.gate.send_replace(true);
        self.worker.shutdown().await.unwrap();
    }
}

async fn setup(live_members: bool) -> Setup {
    let source = fixture::owned_source().await;
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("srv.sqlite3");
    std::fs::copy(source.dir.path().join("srv.sqlite3"), &path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = Arc::new(Mutex::new(OwnedCoordinatorState::open(dir.path()).unwrap()));
    let (gate, _) = tokio::sync::watch::channel(true);
    // T16: the Fake and coordinator verify both recorded members after a
    // park/restore. These stand-in engine processes belong to this fixture.
    let members = LiveMembers(if live_members {
        (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("600")
                    .spawn()
                    .unwrap()
            })
            .collect()
    } else {
        Vec::new()
    });
    let clock: keystone_controller::coordinator::ServiceClock =
        Arc::new(|| Ok::<_, CoordinatorError>(1900));
    let runtime = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
    let bindings = if live_members {
        keystone_testkit::fake_bindings_with_members(
            clock.clone(),
            dir.path().join("logs"),
            runtime,
            vec![
                keystone_testkit::live_identity("api", members.0[0].id()),
                keystone_testkit::live_identity("worker-0", members.0[1].id()),
            ],
        )
    } else {
        keystone_testkit::fake_bindings(clock.clone(), dir.path().join("logs"), runtime)
    };
    let worker = OwnedCoordinator::spawn_resolved(
        owner.clone(),
        Arc::new(Gate {
            values: source.observations.clone(),
            open: gate.clone(),
        }),
        clock,
        // A protocol bound short enough that a stop with a long deadline
        // drains for the whole `stop_drain_timeout` (see `stopping`).
        CoordinatorOptions {
            protocol_timeout: Duration::from_secs(7),
            terminate_grace: Duration::from_secs(1),
            ..Default::default()
        },
        bindings,
        keystone_testkit::fake_tools_factory(),
    )
    .unwrap();
    let host: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let configuration = Arc::new(
        SharedConfigurationSource::new(owner.clone(), host["input"]["host"].clone(), "owner")
            .unwrap(),
    );
    let app = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        lifecycle_router(Arc::new(
            OwnedActionSource::new(configuration, worker.commands()).unwrap(),
        )),
    );
    Setup {
        _dir: dir,
        _members: members,
        owner,
        worker,
        gate,
        id: source.fence.deployment_id.clone(),
        app,
    }
}

async fn body(response: axum::response::Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 8 << 20).await.unwrap()).unwrap()
}

/// `path` is `<id>` or `<id>/instances/<n>`.
async fn send(s: &Setup, path: &str, key: &str, action: &str, deadline_ms: i64) -> (u16, Value) {
    let response = s
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/management/v1/deployments/{path}/actions"))
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .header("content-type", "application/json")
                .header("idempotency-key", key)
                .body(Body::from(
                    json!({"expected_revision":1,"action":action,"deadline_ms":deadline_ms})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status().as_u16(), body(response).await)
}

/// The deployment as `GET /management/v1/snapshot` answers it.
async fn deployment(s: &Setup) -> Value {
    let response = s
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/management/v1/snapshot")
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let snapshot = body(response).await;
    snapshot["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == s.id.as_str())
        .unwrap()
        .clone()
}

/// `(action, reason)` in the order listed; `None` is available. Every entry
/// has a reason exactly when it is unavailable.
fn hints(actions: &Value) -> Vec<(String, Option<String>)> {
    actions
        .as_array()
        .unwrap()
        .iter()
        .map(|hint| {
            let reason = hint.get("reason").map(|r| r.as_str().unwrap().to_owned());
            assert_eq!(hint["available"], reason.is_none(), "{hint}");
            (hint["action"].as_str().unwrap().to_owned(), reason)
        })
        .collect()
}

fn expect(table: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
    table
        .iter()
        .map(|(action, reason)| ((*action).to_owned(), reason.map(str::to_owned)))
        .collect()
}

async fn wait_for(s: &Setup, state: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let observed = {
                let owner = s.owner.lock().unwrap();
                let snapshot = owner.store().snapshot().unwrap();
                let d = snapshot.deployments.iter().find(|d| d.id == s.id).unwrap();
                d.observed_state.clone()
            };
            if observed == state {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let owner = s.owner.lock().unwrap();
        let snapshot = owner.store().snapshot().unwrap();
        let d = snapshot.deployments.iter().find(|d| d.id == s.id).unwrap();
        panic!(
            "expected {state}, observed {}: {:?}",
            d.observed_state, d.latest_operation
        );
    });
}

/// A fresh setup with the deployment held in `state`.
async fn in_state(state: &str) -> Setup {
    let s = setup(matches!(state, "parked" | "parking" | "waking")).await;
    match state {
        "stopped" => {}
        "suspended" => {
            s.owner
                .lock()
                .unwrap()
                .store()
                .set_suspended(&s.id, true)
                .unwrap();
        }
        "parked" | "waking" => {
            let (status, answer) = send(&s, &s.id, "to-ready", "start", 10000).await;
            assert_eq!(status, 202, "{answer}");
            wait_for(&s, "ready").await;
            let (status, answer) = send(&s, &s.id, "to-parked", "park", 10000).await;
            assert_eq!(status, 202, "{answer}");
            wait_for(&s, "parked").await;
            if state == "waking" {
                s.gate.send_replace(false);
                let (status, answer) = send(&s, &s.id, "to-waking", "start", 10000).await;
                assert_eq!(status, 202, "{answer}");
                wait_for(&s, "waking").await;
            }
        }
        // T16 / U6: seed durable failure/reconciliation evidence after the
        // real launch completes; the handlers still execute against that ledger.
        "failed" | "reconciling" | "uncertain" => {
            let (status, answer) = send(&s, &s.id, "to-ready", "start", 10000).await;
            assert_eq!(status, 202, "{answer}");
            wait_for(&s, "ready").await;
            if state == "failed" {
                let (status, answer) = send(&s, &s.id, "to-stopped", "stop", 10000).await;
                assert_eq!(status, 202, "{answer}");
                wait_for(&s, "stopped").await;
            }
            let _owner = s.owner.lock().unwrap();
            let sql = rusqlite::Connection::open(s._dir.path().join("srv.sqlite3")).unwrap();
            match state {
                "failed" => {
                    sql.execute(
                        "UPDATE deployments SET admin_stopped=0 WHERE id=?1",
                        [&s.id],
                    )
                    .unwrap();
                    sql.execute("UPDATE deployment_instances SET desired_state='ready',admission_enabled=0 WHERE deployment_id=?1", [&s.id]).unwrap();
                    sql.execute(
                        "UPDATE lifecycle_runs SET action='activate' WHERE deployment_id=?1",
                        [&s.id],
                    )
                    .unwrap();
                    // SPEC §6 / T30: retry requires a verified failed
                    // initialize, not merely a failed display-state derivation.
                    sql.execute(
                        "UPDATE operations SET kind='initialize',state='failed',error_code='launch_failed'
                         WHERE id IN (SELECT operation_id FROM lifecycle_runs WHERE deployment_id=?1 AND generation=(SELECT generation FROM deployment_instances WHERE deployment_id=?1 AND instance_index=0))",
                        [&s.id],
                    ).unwrap();
                    sql.execute(
                        "UPDATE lifecycle_runs SET state='failed' WHERE deployment_id=?1 AND generation=(SELECT generation FROM deployment_instances WHERE deployment_id=?1 AND instance_index=0)",
                        [&s.id],
                    ).unwrap();
                }
                "reconciling" => {
                    sql.execute(
                        "UPDATE deployment_instances SET dispatch_enabled=0 WHERE deployment_id=?1",
                        [&s.id],
                    )
                    .unwrap();
                }
                "uncertain" => {
                    sql.execute("UPDATE deployment_instances SET observed_state='stopped',dispatch_enabled=0 WHERE deployment_id=?1", [&s.id]).unwrap();
                }
                _ => unreachable!(),
            }
        }
        "ready" => {
            let (status, start) = send(&s, &s.id, "to-ready", "start", 10000).await;
            assert_eq!(status, 202, "{start}");
            wait_for(&s, "ready").await;
        }
        // A start accepted and held before it arms.
        "queued" => {
            s.gate.send_replace(false);
            let (status, start) = send(&s, &s.id, "to-queued", "start", 10000).await;
            assert_eq!(status, 202, "{start}");
            wait_for(&s, "queued").await;
        }
        // SPEC §6.3: a stop drains the requests already accepted before it
        // terminates. One request in flight holds the stop in its drain.
        "stopping" | "parking" => {
            let (status, start) = send(&s, &s.id, "to-ready", "start", 10000).await;
            assert_eq!(status, 202, "{start}");
            wait_for(&s, "ready").await;
            {
                let owner = s.owner.lock().unwrap();
                let granted = owner
                    .store()
                    .apply_request_lease_batch(
                        owner.session(),
                        &[keystone_store::dispatch::LeaseWrite::Grant {
                            deployment_id: s.id.clone(),
                            max_per_deployment: 8,
                            max_total: 8,
                        }],
                    )
                    .unwrap();
                assert!(granted[0].is_ok(), "{granted:?}");
            }
            let action = if state == "parking" { "park" } else { "stop" };
            let (status, stop) = send(&s, &s.id, "to-draining", action, 60000).await;
            assert_eq!(status, 202, "{stop}");
            wait_for(&s, state).await;
        }
        other => unreachable!("{other}"),
    }
    s
}

// ADR 0040 §8. SPEC §6.3: an operator's Stop of a deployment that holds
// nothing is recorded (it suspends automatic activation), so a stopped
// deployment offers it; it has nothing Ready to park.
#[tokio::test]
async fn a_stopped_deployment_offers_start_stop_preinitialize_and_delete_but_not_park() {
    let s = in_state("stopped").await;
    let d = deployment(&s).await;
    assert_eq!(d["observed_state"], "stopped");
    assert_eq!(
        hints(&d["actions"]),
        expect(&[
            ("start", None),
            ("stop", None),
            ("park", Some("lifecycle_conflict")),
            ("preinitialize", None),
            ("delete", None),
        ])
    );
    assert_eq!(
        hints(&d["instances"][0]["actions"]),
        expect(&[("start", None), ("stop", None)])
    );
    s.shutdown().await;
}

// ADR 0040 §8: a Ready deployment holds a runtime, so a start has nothing to
// start and a delete waits for verified cleanup; both carry the code their
// handler answers.
#[tokio::test]
async fn a_ready_deployment_offers_stop_and_park_and_refuses_delete_until_cleanup() {
    let s = in_state("ready").await;
    let d = deployment(&s).await;
    assert_eq!(d["observed_state"], "ready");
    assert_eq!(
        hints(&d["actions"]),
        expect(&[
            ("start", Some("deployment_already_running")),
            ("stop", None),
            ("park", None),
            ("preinitialize", None),
            ("delete", Some("delete_requires_cleanup")),
        ])
    );
    assert_eq!(
        hints(&d["instances"][0]["actions"]),
        expect(&[
            ("start", Some("deployment_already_running")),
            ("stop", None)
        ])
    );
    s.shutdown().await;
}

// T10 / ADR 0040 §8: a repeated Stop joins cleanup already in flight.
// Preinitialize is accepted too (SPEC §6.5: it waits for the current work).
#[tokio::test]
async fn a_stopping_deployment_offers_stop_and_preinitialize() {
    let s = in_state("stopping").await;
    let d = deployment(&s).await;
    assert_eq!(d["observed_state"], "stopping");
    assert_eq!(
        hints(&d["actions"]),
        expect(&[
            ("start", Some("runtime_retained")),
            ("stop", None),
            ("park", Some("lifecycle_conflict")),
            ("preinitialize", None),
            ("delete", Some("delete_requires_cleanup")),
        ])
    );
    assert_eq!(
        hints(&d["instances"][0]["actions"]),
        expect(&[
            ("start", Some("runtime_retained")),
            ("stop", Some("reconciliation_required")),
        ])
    );
    s.shutdown().await;
}

// T16 / ADR 0040 §8: suspension closes activation even while observed stopped.
#[tokio::test]
async fn a_suspended_deployment_refuses_start_until_resumed() {
    let s = in_state("stopped").await;
    let stopped = deployment(&s).await;
    s.owner
        .lock()
        .unwrap()
        .store()
        .set_suspended(&s.id, true)
        .unwrap();
    let suspended = deployment(&s).await;
    assert_eq!(suspended["suspended"], true);
    assert_eq!(suspended["observed_state"], "stopped");
    assert_ne!(suspended["actions"], stopped["actions"]);
    assert_eq!(
        hints(&suspended["actions"])[0],
        ("start".into(), Some("lifecycle_conflict".into()))
    );
    assert_eq!(
        hints(&suspended["instances"][0]["actions"])[0],
        ("start".into(), Some("lifecycle_conflict".into()))
    );
    let listed: Vec<String> = hints(&suspended["actions"])
        .into_iter()
        .map(|(action, _)| action)
        .collect();
    assert_eq!(listed, DEPLOYMENT_ACTIONS);
    s.shutdown().await;
}
// T55: the web action bar consumes these server hints, not a hard-coded
// failure-code list. A build timeout offers the same direct Start retry.
#[tokio::test]
async fn a_cleaned_up_kernel_build_timeout_offers_and_accepts_start() {
    for instance in [false, true] {
        let s = in_state("failed").await;
        {
            let _owner = s.owner.lock().unwrap();
            let sql = rusqlite::Connection::open(s._dir.path().join("srv.sqlite3")).unwrap();
            sql.execute(
                "UPDATE operations SET error_code='kernel_build_timeout'
                 WHERE deployment_id=?1 AND kind='initialize' AND state='failed'",
                [&s.id],
            )
            .unwrap();
        }
        let view = deployment(&s).await;
        let (actions, path) = if instance {
            (
                &view["instances"][0]["actions"],
                format!("{}/instances/0", s.id),
            )
        } else {
            (&view["actions"], s.id.clone())
        };
        let start = hints(actions)
            .into_iter()
            .find(|(action, _)| action == "start")
            .unwrap();
        assert!(start.1.is_none(), "{start:?}");
        let (status, answer) = send(&s, &path, "retry-build", "start", 10000).await;
        assert_eq!(status, 202, "{answer}");
        wait_for(&s, "ready").await;
        s.shutdown().await;
    }
}

// T16 / U6 / ADR 0040 §8: parity with the handlers, in both directions, for every state
// the Fake reaches in-process. An action hinted available is accepted; an
// action hinted unavailable is refused with the hinted code. Each action runs
// against its own fresh copy of the state, since an accepted one changes it.
#[tokio::test]
async fn hints_agree_with_the_handlers_in_both_directions() {
    for state in [
        "stopped",
        "suspended",
        "failed",
        "ready",
        "queued",
        "stopping",
        "parked",
        "parking",
        "waking",
        "reconciling",
        "uncertain",
    ] {
        let targets = DEPLOYMENT_ACTIONS
            .iter()
            .map(|action| (false, *action))
            .chain(INSTANCE_ACTIONS.iter().map(|action| (true, *action)));
        for (instance, action) in targets {
            let s = in_state(state).await;
            let d = deployment(&s).await;
            assert_eq!(
                d["observed_state"],
                if state == "suspended" {
                    "stopped"
                } else {
                    state
                }
            );
            let (actions, path) = if instance {
                (
                    &d["instances"][0]["actions"],
                    format!("{}/instances/0", s.id),
                )
            } else {
                (&d["actions"], s.id.clone())
            };
            let hinted = hints(actions)
                .into_iter()
                .find(|(name, _)| name == action)
                .unwrap_or_else(|| panic!("{state}: {action} is hinted"))
                .1;
            let (status, answer) = send(&s, &path, "parity", action, 10000).await;
            let target = if instance { "instance" } else { "deployment" };
            match hinted {
                None => assert!(
                    (200..300).contains(&status),
                    "{state} {target} {action}: hinted available, answered {status} {answer}"
                ),
                Some(reason) => assert_eq!(
                    answer["error"]["code"],
                    reason.as_str(),
                    "{state} {target} {action}: hinted {reason}, answered {status} {answer}"
                ),
            }
            s.shutdown().await;
        }
    }
}
