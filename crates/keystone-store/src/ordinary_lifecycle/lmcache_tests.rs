//! ADR 0033 store tests: the per-launch LMCache plan, its ports and charge,
//! the host's report, the engine-start fallback, restart-only parking, the
//! server's exit and a role start's retirement. CPU only; nothing here
//! qualifies an engine or LMCache.
use super::*;
use crate::ordinary_lifecycle::engine_exit::{EngineExit, ExitSource};
use crate::ordinary_lifecycle::park::{ResidencyArm, ResidencyKind, WakeScope};
use crate::Store;
use keystone_config::effective::{resolve_effective, Residency};
use keystone_domain::completion::{CleanupEvidence, EffectObservation, Milestone};
use keystone_domain::resources::{MemoryLimit, MemoryObservation};
use serde_json::{json, Value};

const GIB: i64 = 1 << 30;
const MIB: i64 = 1 << 20;
const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn fixture() -> (Value, Value) {
    let value: Value = serde_json::from_str(include_str!(
        "../../../keystone-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    (value["deployment"].clone(), value["host"].clone())
}

fn identity(role: &str, pid: u32) -> ProcessIdentity {
    ProcessIdentity {
        role: role.into(),
        pid,
        boot_id: "boot-1".into(),
        start_ticks: 1,
    }
}

fn engine(base: u32) -> Vec<ProcessIdentity> {
    vec![identity("api", base), identity("worker-0", base + 1)]
}

fn server(base: u32) -> Vec<ProcessIdentity> {
    vec![identity("lmcache", base + 50)]
}

fn observed(now: i64) -> Vec<MemoryObservation> {
    vec![MemoryObservation {
        outside_processes: None,
        domain: "unified".into(),
        capacity_bytes: 64 << 30,
        available_bytes: 60 << 30,
        sampled_at_ms: now,
    }]
}

/// A host whose vLLM profile is 0.32.0 with LMCache 0.5.6 registered, so a
/// `restart_only` deployment plans LMCache on.
struct Lab {
    store: Store,
    session: CoordinatorSession,
    host: Value,
}

impl Lab {
    fn new(edit_host: impl FnOnce(&mut Value)) -> Self {
        let (config, mut host) = fixture();
        let profile = &mut host["runtime_profiles"]["local"];
        profile["build_fingerprint"] = json!("0.32.0");
        profile["lmcache"] = json!({"version": "0.5.6", "digest": DIGEST});
        host["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!("8GiB");
        edit_host(&mut host);
        let effective = resolve_effective(&on(config), &host).unwrap();
        let store = Store::open_in_memory().unwrap();
        let session = store.begin_coordinator_session().unwrap();
        store
            .import_resource_policy(&session, &effective.host, &observed(1), 1)
            .unwrap();
        Self {
            store,
            session,
            host,
        }
    }

    fn deploy(&self, name: &str, edit: impl FnOnce(&mut Value)) -> DeploymentFence {
        let (config, _) = fixture();
        let mut config = on(config);
        config["name"] = json!(name);
        config["routes"] = json!([name]);
        edit(&mut config);
        let body = json!({ "config": config }).to_string();
        let receipt = self
            .store
            .create_stopped_managed_configuration(
                &self.session,
                "principal",
                name,
                &body,
                &self.host,
                10,
            )
            .unwrap();
        DeploymentFence {
            deployment_id: receipt.deployment_id,
            revision: receipt.revision,
            generation: receipt.generation,
        }
    }

    fn limits(&self) -> Vec<MemoryLimit> {
        let policy = self.store.resource_policy("lab").unwrap().unwrap();
        policy
            .controls
            .domains
            .iter()
            .map(|(domain, d)| MemoryLimit {
                domain: domain.clone(),
                managed_bytes: d.managed_limit,
                free_reserve_bytes: d.free_reserve,
                reserve_absorbs_unmanaged: false,
                host_kv_bytes: d.host_kv_limit,
                parked_bytes: d.parked_limit,
            })
            .collect()
    }

    fn arm_start(&self, step: &str, now: i64) -> Result<StepExecutionContext, LifecycleError> {
        let observations = observed(now);
        let limits = self.limits();
        let policy = self.store.resource_policy("lab").unwrap().unwrap();
        self.store.arm_step(
            &self.session,
            step,
            AdmissionContext::new(
                &observations,
                &limits,
                now,
                policy.controls.observation_ttl_ms,
                policy.controls.max_parked as usize,
            ),
        )?;
        self.store.initialize_execution(&self.session, step)
    }

    fn start(&self, fence: &DeploymentFence, now: i64) -> (Start, StepExecutionContext) {
        let accepted = self
            .store
            .accept_start(&self.session, fence, now, now + 100_000)
            .unwrap();
        let context = self.arm_start(&accepted.step_id, now).unwrap();
        (accepted, context)
    }

    /// Bring a started launch Ready with the engine from `base` and, when
    /// LMCache ran, its server, after its host reported `outcome`.
    fn ready(
        &self,
        context: &StepExecutionContext,
        base: u32,
        outcome: Option<LmcacheOutcome>,
        now: i64,
    ) -> Vec<ProcessIdentity> {
        let mut identities = engine(base);
        if outcome == Some(LmcacheOutcome::On) {
            self.store
                .record_launch_identity(
                    &self.session,
                    &fence_of(context),
                    &context.binding_id,
                    &server(base)[0],
                )
                .unwrap();
            identities.extend(server(base));
        }
        if let Some(outcome) = &outcome {
            self.store
                .record_launch_lmcache(&self.session, &context.binding_id, outcome, now)
                .unwrap();
        }
        self.store
            .record_owned_launch(
                &self.session,
                &context.token.step_id,
                &OwnedLaunchReceipt {
                    binding_id: context.binding_id.clone(),
                    incarnation: context.incarnation.clone(),
                    identities: identities.clone(),
                    observed_at_ms: now,
                    receipt: "fake ready".into(),
                },
                now,
            )
            .unwrap();
        self.store
            .complete_step(
                &self.session,
                &context.token.step_id,
                &CompletionEvidence {
                    token: context.token.clone(),
                    identities: identities.clone(),
                    observed_at_ms: now,
                    control_receipt: Some("fake ready".into()),
                    milestones: ResidencyKind::Restore.facts().to_vec(),
                },
                now,
                2_000,
            )
            .unwrap();
        identities
    }

    fn arm_residency(&self, step: &str, now: i64) -> StepExecutionContext {
        let observations = observed(now);
        let limits = self.limits();
        let policy = self.store.resource_policy("lab").unwrap().unwrap();
        match self
            .store
            .arm_residency(
                &self.session,
                step,
                AdmissionContext::new(
                    &observations,
                    &limits,
                    now,
                    policy.controls.observation_ttl_ms,
                    policy.controls.max_parked as usize,
                ),
            )
            .unwrap()
        {
            ResidencyArm::New(context) => *context,
            other => panic!("expected a fresh arm, got {other:?}"),
        }
    }

    fn complete_residency(
        &self,
        context: &StepExecutionContext,
        identities: Vec<ProcessIdentity>,
        facts: Vec<Milestone>,
        now: i64,
    ) -> Result<(), LifecycleError> {
        self.store.complete_residency(
            &self.session,
            &context.token.step_id,
            &EffectObservation {
                token: context.token.clone(),
                binding_id: context.binding_id.clone(),
                incarnation: context.incarnation.clone(),
                identities,
                observed_at_ms: now,
                receipt: "fake host".into(),
                facts,
                kernel_builds: Vec::new(),
                extraction_probe: None,
                cache_salt_supported: false,
            },
            now,
        )
    }

    fn footprint(&self, fence: &DeploymentFence) -> PhaseFootprint {
        let owner = crate::instances::instance_owner_id(&fence.deployment_id, 0);
        self.store.resource_snapshot().unwrap().owners[&owner].clone()
    }

    fn row<T: rusqlite::types::FromSql>(&self, sql: &str, id: &str) -> T {
        self.store.conn.query_row(sql, [id], |r| r.get(0)).unwrap()
    }

    fn events(&self, kind: &str, deployment: &str) -> Vec<Value> {
        self.store
            .conn
            .prepare("SELECT payload_json FROM management_events WHERE kind=?1 AND deployment_id=?2 ORDER BY sequence")
            .unwrap()
            .query_map([kind, deployment], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
            .collect()
    }

    fn release(&self, context: &StepExecutionContext, identities: Vec<ProcessIdentity>, now: i64) {
        let ttl = self
            .store
            .observation_ttl_for_step(&context.token.step_id)
            .unwrap();
        self.store
            .release_failed_launch(
                &self.session,
                &context.token.step_id,
                &gone(context, identities, now),
                now,
                ttl,
            )
            .unwrap();
    }
}

/// The fixture deployment as a `restart_only` one with a 1 GiB pool.
fn on(mut config: Value) -> Value {
    config["residency"] = json!("restart_only");
    config["lmcache_pool"] = json!("1GiB");
    config
}

fn fence_of(context: &StepExecutionContext) -> DeploymentFence {
    DeploymentFence {
        deployment_id: context.token.deployment_id.clone(),
        revision: context.token.revision,
        generation: context.token.generation,
    }
}

fn gone(
    context: &StepExecutionContext,
    identities: Vec<ProcessIdentity>,
    now: i64,
) -> CleanupEvidence {
    CleanupEvidence {
        binding_id: context.binding_id.clone(),
        incarnation: context.incarnation.clone(),
        identities,
        observed_at_ms: now,
        receipt: "every recorded process observed gone".into(),
    }
}

fn unified(footprint: &PhaseFootprint) -> (i64, i64) {
    let a = footprint
        .allocations
        .iter()
        .find(|a| a.domain == "unified")
        .unwrap();
    (a.bytes, a.host_kv_bytes)
}

/// The LMCache charge on unified memory (ADR 0033 §6, LC1): the pool, the
/// overhead allowance and the device allowance, all in the one pool.
const CHARGE: i64 = GIB + 1280 * MIB + 512 * MIB;

// T45: the server's two ports come from the host's endpoint range, apart from
// every engine port and every other server's, and stay held until the launch
// is released; a new revision's launch (a new binding) gets its own server.
#[test]
fn ports_are_leased_disjoint_and_held_until_release() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let b = lab.deploy("b", |_| {});
    let (_, ca) = lab.start(&a, 100);
    let (_, cb) = lab.start(&b, 100);
    let grant_a = lab
        .store
        .launch_lmcache_grant(&ca.binding_id)
        .unwrap()
        .unwrap();
    let grant_b = lab
        .store
        .launch_lmcache_grant(&cb.binding_id)
        .unwrap()
        .unwrap();
    let engine_ports: Vec<u16> = lab
        .store
        .conn
        .prepare("SELECT port FROM endpoint_leases")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut every = engine_ports.clone();
    every.extend([
        grant_a.rpc_port,
        grant_a.http_port,
        grant_b.rpc_port,
        grant_b.http_port,
    ]);
    let distinct: std::collections::BTreeSet<_> = every.iter().collect();
    assert_eq!(distinct.len(), every.len(), "{every:?}");
    assert!(every.iter().all(|p| (8100..=8199).contains(p)));
    assert_eq!(grant_a.pool_bytes, GIB);
    // Held while the binding is retained.
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    assert!(port_held(&tx, "lab", grant_a.rpc_port).unwrap());
    drop(tx);
    // Released with the launch, so a later start may lease them again.
    lab.release(&ca, Vec::new(), 200);
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    assert!(!port_held(&tx, "lab", grant_a.rpc_port).unwrap());
    assert!(!port_held(&tx, "lab", grant_a.http_port).unwrap());
    assert!(port_held(&tx, "lab", grant_b.http_port).unwrap());
}

// T45 T43: a reason the store knows journals `lmcache_off` once per launch;
// the deployment's own `lmcache: off` journals nothing.
#[test]
fn store_known_off_reasons_are_recorded_once_and_disabled_is_not() {
    let lab = Lab::new(|_| {});
    let disabled = lab.deploy("off", |c| {
        c["lmcache"] = json!("off");
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    let parked = lab.deploy("deep", |c| c["residency"] = json!("deep"));
    let (_, cd) = lab.start(&disabled, 100);
    let (_, cp) = lab.start(&parked, 100);
    let plan = lab.store.launch_lmcache(&cd.binding_id).unwrap().unwrap();
    assert_eq!(
        plan.planned,
        PlannedLmcache::Off(LmcacheOff::new(LmcacheOffReason::Disabled))
    );
    assert!(lab
        .events("lmcache_off", &disabled.deployment_id)
        .is_empty());
    let plan = lab.store.launch_lmcache(&cp.binding_id).unwrap().unwrap();
    assert!(
        matches!(&plan.planned, PlannedLmcache::Off(off) if off.reason == LmcacheOffReason::ParkUnqualified)
    );
    let events = lab.events("lmcache_off", &parked.deployment_id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reason"], "park_unqualified");
    assert_eq!(events[0]["binding_id"], json!(cp.binding_id));
    // The host reporting the same reason again records nothing more.
    lab.store
        .record_launch_lmcache(
            &lab.session,
            &cp.binding_id,
            &LmcacheOutcome::Off {
                reason: LmcacheOffReason::ParkUnqualified,
                detail: String::new(),
            },
            150,
        )
        .unwrap();
    assert_eq!(lab.events("lmcache_off", &parked.deployment_id).len(), 1);
    // No ports were leased for either.
    assert!(lab
        .store
        .launch_lmcache_grant(&cd.binding_id)
        .unwrap()
        .is_none());
}

// T45 T14: the cold and Ready charges are the engine's plus the pool and the
// allowances (unified: all in the one pool, the pool against host_kv_limit);
// a host's Off report drops the charge at Ready; a measured overhead replaces
// the allowances for the revision's next launch.
#[test]
fn the_charge_is_pool_plus_allowance_then_measured() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    assert_eq!(unified(&lab.footprint(&a)), (10 * GIB + CHARGE, 2 * GIB));
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    assert_eq!(unified(&lab.footprint(&a)), (8 * GIB + CHARGE, 2 * GIB));
    assert!(
        lab.store
            .record_lmcache_overhead(&lab.session, &context.binding_id, 600 * MIB, 300 * MIB, 300)
            .unwrap()
            .grew
    );
    // Max-merged: a smaller figure does not lower it.
    assert!(
        !lab.store
            .record_lmcache_overhead(&lab.session, &context.binding_id, 500 * MIB, 200 * MIB, 301)
            .unwrap()
            .grew
    );
    // A second instance of the same revision charges the measured figures.
    let b = lab.deploy("b", |_| {});
    let (_, cb) = lab.start(&b, 400);
    let grant = lab
        .store
        .launch_lmcache_grant(&cb.binding_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (grant.overhead_bytes, grant.device_bytes),
        (1280 * MIB, 512 * MIB)
    );
    // The revision's next launch on the host charges the measured figures
    // in place of the allowances.
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    let (_, e) = effective(&tx, &a).unwrap();
    let plan = sized_plan(&tx, &a.deployment_id, a.revision, 0, "lab", &e)
        .unwrap()
        .plan;
    let (charge, measured) = plan_charge(&tx, &plan, &a.deployment_id, a.revision, "lab", &e)
        .unwrap()
        .unwrap();
    assert!(measured);
    assert_eq!(
        (
            charge.pool_bytes,
            charge.overhead_bytes,
            charge.device_bytes
        ),
        (GIB, 600 * MIB, 300 * MIB)
    );
    assert_eq!(charge.held_kv_bytes, 4 * GIB);
    drop(tx);

    lab.release(&cb, Vec::new(), 500);
    // Reported off at Ready: the steady charge is the engine's alone.
    let c = lab.deploy("c", |_| {});
    let (_, cc) = lab.start(&c, 600);
    lab.ready(
        &cc,
        30,
        Some(LmcacheOutcome::Off {
            reason: LmcacheOffReason::ServerStartFailed,
            detail: "no /status within 30 s".into(),
        }),
        700,
    );
    assert_eq!(unified(&lab.footprint(&c)), (8 * GIB, GIB));
    assert_eq!(lab.events("lmcache_off", &c.deployment_id).len(), 1);
}

// T45 (ADR 0034 §1, LC15): engine-driven transfer never maps engine KV,
// whether the host is embedded or enrolled. LMCache-driven restart parking
// still reserves the old engine's KV until a measurement proves it released.
#[test]
fn engine_driven_lmcache_never_reserves_held_engine_kv() {
    for enrolled in [false, true] {
        let lab = Lab::new(|_| {});
        let fence = lab.deploy("charge", |_| {});
        if enrolled {
            enroll(&lab, &[lc::CAPABILITY, lc::ENGINE_DRIVEN_CAPABILITY]);
        }
        let tx = lab.store.conn.unchecked_transaction().unwrap();
        let (_, e) = effective(&tx, &fence).unwrap();
        let mut plan = sized_plan(&tx, &fence.deployment_id, fence.revision, 0, "lab", &e)
            .unwrap()
            .plan;
        for residency in [
            Residency::Deep,
            Residency::HostBacked,
            Residency::RestartOnly,
        ] {
            plan.transfer = lc::transfer_mode(residency);
            let (charge, _) =
                plan_charge(&tx, &plan, &fence.deployment_id, fence.revision, "lab", &e)
                    .unwrap()
                    .unwrap();
            assert_eq!(
                charge.held_kv_bytes,
                if plan.transfer == lc::TransferMode::EngineDriven {
                    0
                } else {
                    4 * GIB
                },
                "{residency:?}, enrolled={enrolled}"
            );
        }
    }
}

// T45 T14 (ADR 0034 §4, owner decision 3): the pool counts against
// host_kv_limit, and an automatic one never makes the start fail for it. On a
// host whose limit (3 GiB) is below the 4 GiB default, the automatic pool is
// capped at the limit less the engine's own 1 GiB of host KV, and the start
// runs; with no room left beside the engine's host KV, it runs without
// LMCache (`host_kv_room`, journaled once). A stated pool that does not fit
// is still refused at arm.
#[test]
fn the_pool_counts_against_host_kv_limit() {
    let lab = Lab::new(|h| {
        h["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!("3GiB");
    });
    let auto = lab.deploy("auto", |c| {
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    let (_, context) = lab.start(&auto, 100);
    let grant = lab
        .store
        .launch_lmcache_grant(&context.binding_id)
        .unwrap()
        .unwrap();
    assert_eq!(grant.pool_bytes, 2 * GIB);
    assert_eq!(unified(&lab.footprint(&auto)).1, 3 * GIB);
    lab.release(&context, Vec::new(), 200);

    let stated = lab.deploy("stated", |c| c["lmcache_pool"] = json!("4GiB"));
    let accepted = lab
        .store
        .accept_start(&lab.session, &stated, 300, 300_100)
        .unwrap();
    assert!(lab.arm_start(&accepted.step_id, 300).is_err());

    let lab = Lab::new(|h| {
        h["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!("1GiB");
    });
    let auto = lab.deploy("auto", |c| {
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    let (_, context) = lab.start(&auto, 100);
    assert_eq!(
        planned(&lab, &context),
        PlannedLmcache::Off(LmcacheOff::new(LmcacheOffReason::HostKvRoom))
    );
    assert_eq!(unified(&lab.footprint(&auto)), (10 * GIB, GIB));
    let off = lab.events("lmcache_off", &auto.deployment_id);
    assert_eq!(off.len(), 1);
    assert_eq!(off[0]["reason"], "host_kv_room");
}

// T45 T23 (ADR 0033 §6, ADR 0025 amendment of 2026-10-23): a start the
// host-KV limit refuses on standalone's embedded host is still
// `CapacityBlocked`, and its detail names host_kv, what the instance needs,
// what is already held, the limit, and standalone's setting to raise. An
// instance deferred for it records the same words in `last_error`.
#[test]
fn a_host_kv_refusal_names_the_limit_and_standalones_setting() {
    use crate::ordinary_lifecycle::placement::StartScope;
    let lab = Lab::new(|_| {});
    let start = |id: &str, key: &str| {
        lab.store.accept_scoped_start_command(
            &lab.session,
            "principal",
            id,
            StartScope::All,
            1,
            key,
            100,
            100_100,
            None,
        )
    };
    let advice = "raise host.resource_policy.memory.system.host_kv_limit \
                  or lower lmcache_pool or the deployment's host_kv_bytes";
    // A 12 GiB pool beside the engine's 1 GiB of host KV against 8 GiB.
    let big = lab.deploy("big", |c| c["lmcache_pool"] = json!("12GiB"));
    match start(&big.deployment_id, "start-big") {
        Err(LifecycleError::CapacityBlocked(Some(detail))) => assert_eq!(
            detail,
            format!(
                "host lab: insufficient_capacity: host_kv (needs 13.0 GiB, limit 8.0 GiB; {advice})"
            )
        ),
        other => panic!("{other:?}"),
    }
    // Two instances with 4 GiB pools: the first is placed, the second waits
    // with the limit, its need and what the first already holds.
    let pair = lab.deploy("pair", |c| {
        c["lmcache_pool"] = json!("4GiB");
        c["instances"] = json!(2);
    });
    start(&pair.deployment_id, "start-pair").unwrap();
    let status = lab.store.snapshot().unwrap();
    let instances = &status
        .deployments
        .iter()
        .find(|d| d.id == pair.deployment_id)
        .unwrap()
        .instances;
    assert_eq!(instances[0].last_error, None);
    assert_eq!(
        instances[1].last_error.as_deref(),
        Some(
            format!(
                "placement: insufficient_capacity: host_kv (needs 5.0 GiB, 5.0 GiB already held, \
                 limit 8.0 GiB; {advice})"
            )
            .as_str()
        )
    );
}

// T45 T10 T16: a restart_only launch with LMCache on parks by stopping its
// engine (explicit park and idle park), parked charge = server charge + the
// engine KV it keeps mapped; an on-demand wake starts a new engine on the same
// server, whose identities the binding then records.
#[test]
fn restart_park_parks_on_the_server_and_wakes_a_new_engine() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let recorded = lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    assert_eq!(
        lab.store.park_mode(&a.deployment_id, 0).unwrap(),
        ParkMode::EngineStop
    );
    let park = lab
        .store
        .accept_park_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "park-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    assert!(
        matches!(&parking.identities, ExecutionIdentities::Retained(ids) if *ids == canonical_members(&recorded).unwrap())
    );
    // The engine still named: refused.
    assert!(lab
        .complete_residency(
            &parking,
            recorded.clone(),
            vec![Milestone::Quiesced, Milestone::MemoryReleased],
            1_200
        )
        .is_err());
    lab.complete_residency(
        &parking,
        server(10),
        vec![Milestone::Quiesced, Milestone::MemoryReleased],
        1_200,
    )
    .unwrap();
    // LC1: the server keeps the stopped engine's 4 GiB KV mapped.
    assert_eq!(unified(&lab.footprint(&a)), (CHARGE + 4 * GIB, GIB));
    assert_eq!(
        lab.store
            .runtime_binding_identities(&context.binding_id)
            .unwrap(),
        server(10)
    );
    // T10: an on-demand wake restores it.
    let wake = lab
        .store
        .accept_restore_command(
            &lab.session,
            "router",
            &a.deployment_id,
            WakeScope::OnDemand,
            a.revision,
            "wake-1",
            2_000,
            62_000,
        )
        .unwrap()
        .unwrap();
    let waking = lab.arm_residency(&wake.step_id, 2_100);
    assert!(matches!(&waking.identities, ExecutionIdentities::Retained(ids) if *ids == server(10)));
    // The wake's engine is recorded before it runs.
    lab.store
        .record_wake_identity(
            &lab.session,
            &a,
            &context.binding_id,
            &wake.step_id,
            &identity("api", 70),
        )
        .unwrap();
    let mut woken = vec![identity("api", 70), identity("worker-0", 71)];
    woken.extend(server(10));
    lab.complete_residency(
        &waking,
        woken.clone(),
        ResidencyKind::Restore.facts().to_vec(),
        2_200,
    )
    .unwrap();
    assert_eq!(
        lab.store
            .runtime_binding_identities(&context.binding_id)
            .unwrap(),
        canonical_members(&woken).unwrap()
    );
    // A13: the server still holds the stopped engine's KV beside the new
    // engine until a reading shows it released.
    assert_eq!(
        unified(&lab.footprint(&a)),
        (8 * GIB + CHARGE + 4 * GIB, 2 * GIB)
    );
    // A reading of the server's own memory alone releases it.
    lab.store
        .record_lmcache_overhead(&lab.session, &context.binding_id, 0, 406 * MIB, 2_300)
        .unwrap();
    assert_eq!(unified(&lab.footprint(&a)), (8 * GIB + CHARGE, 2 * GIB));

    // T10: the idle policy parks it the same way and keeps it eligible.
    let actions = lab
        .store
        .apply_idle_policy(
            &lab.session,
            1_000_000,
            crate::ordinary_lifecycle::park::IdlePolicy {
                ready_idle_ms: Some(1_000),
                ..Default::default()
            },
            &|_, _| None,
            0,
        )
        .unwrap();
    assert!(
        matches!(
            actions.as_slice(),
            [crate::ordinary_lifecycle::park::IdleAction::Parked { .. }]
        ),
        "{actions:?}"
    );
}

/// Park `a`'s Ready launch (engine from 10, server beside it) by stopping
/// its engine, then wake a new engine (from 70) on the same server; `sample`
/// runs while the park is armed, and again while parked.
fn restart_park_round_trip(
    lab: &Lab,
    a: &DeploymentFence,
    context: &StepExecutionContext,
    sample: impl Fn(),
) {
    let park = lab
        .store
        .accept_park_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "park-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    sample();
    lab.complete_residency(
        &parking,
        server(10),
        vec![Milestone::Quiesced, Milestone::MemoryReleased],
        1_200,
    )
    .unwrap();
    sample();
    let wake = lab
        .store
        .accept_restore_command(
            &lab.session,
            "router",
            &a.deployment_id,
            WakeScope::OnDemand,
            a.revision,
            "wake-1",
            2_000,
            62_000,
        )
        .unwrap()
        .unwrap();
    let waking = lab.arm_residency(&wake.step_id, 2_100);
    lab.store
        .record_wake_identity(
            &lab.session,
            a,
            &context.binding_id,
            &wake.step_id,
            &identity("api", 70),
        )
        .unwrap();
    let mut woken = vec![identity("api", 70), identity("worker-0", 71)];
    woken.extend(server(10));
    lab.complete_residency(
        &waking,
        woken,
        ResidencyKind::Restore.facts().to_vec(),
        2_200,
    )
    .unwrap();
}

// T45 T14 T10 (ADR 0033 §§6, 7, amendment A13; found live on vLLM 2026-10-23:
// after a restart-park's wake the server kept the old engine's KV mapped,
// 1574 MiB of GPU memory where it holds 406 MiB, until the new engine first
// stored KV). The wake and the Ready launch after it keep the held KV charged
// until a GPU reading of the server below that KV, taken while Ready, shows
// it released: an inflated reading or no reading changes nothing, a low
// reading while still parked releases nothing. No server GPU reading from the
// park's arm until that release is recorded as the revision's measurement, so
// the next launch charges the normal figure.
#[test]
fn a_wake_keeps_the_held_kv_charged_until_a_reading_shows_it_released() {
    held_kv_until_released(|_| {});
}

// T45 T14 T10 (ADR 0033 amendment A13): SGLang's restart-park goes through
// the same park and wake, and its server also kept a stopped engine's KV
// (1608-1656 MiB of GPU memory live): the same charge and measurement rules.
#[test]
fn an_sglang_wake_keeps_the_held_kv_charged_until_a_reading_shows_it_released() {
    held_kv_until_released(sglang_host);
}

fn held_kv_until_released(edit_host: impl FnOnce(&mut Value)) {
    let lab = Lab::new(edit_host);
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    let measure = |device: i64| {
        lab.store
            .record_lmcache_overhead(&lab.session, &context.binding_id, 600 * MIB, device, 300)
            .unwrap()
    };
    let recorded = || -> (i64, i64) {
        lab.store
            .conn
            .query_row(
                "SELECT overhead_bytes,device_bytes FROM lmcache_measurements WHERE deployment_id=?1",
                [&a.deployment_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    // What the store says of a sample: whether the server may hold the
    // stopped engine's KV, and the GPU memory the launch's charge holds.
    let held = |held: bool, charged: i64| LmcacheMeasured {
        grew: false,
        held_kv_bytes: held.then_some(4 * GIB),
        charged_device_bytes: Some(charged),
    };
    let ready = (8 * GIB + CHARGE, 2 * GIB);
    let ready_holding = (8 * GIB + CHARGE + 4 * GIB, 2 * GIB);
    // The steady server: 406 MiB of GPU memory, recorded.
    assert!(measure(406 * MIB).grew);
    assert_eq!(recorded(), (600 * MIB, 406 * MIB));
    assert_eq!(unified(&lab.footprint(&a)), ready);

    // Armed and parked, the server's reading counts the engine's KV (LC4:
    // 406 -> 1430 MiB): never the measurement; while parked, even a reading
    // below the KV releases nothing. While the park is armed no reading
    // raises the charge (A15: a lifecycle run is open); once parked the
    // charge holds the KV.
    restart_park_round_trip(&lab, &a, &context, || {
        let sample = measure(406 * MIB + 4 * GIB);
        assert!(
            sample == held(true, 512 * MIB) || sample == held(true, 512 * MIB + 4 * GIB),
            "{sample:?}"
        );
        assert_eq!(measure(200 * MIB).held_kv_bytes, Some(4 * GIB));
    });
    assert_eq!(recorded(), (600 * MIB, 406 * MIB));

    // Woken: the Ready launch keeps the held KV charged, and status says so.
    assert_eq!(unified(&lab.footprint(&a)), ready_holding);
    let status = instance_status(&lab, &a)["lmcache"].clone();
    assert_eq!(status["charge_bytes"], json!(CHARGE + 4 * GIB));
    assert_eq!(status["held_kv_bytes"], json!(4 * GIB));
    // The reading after the wake still counts the old KV (1574 MiB live),
    // within the charge, and no reading at all proves nothing: both change
    // nothing.
    assert_eq!(
        measure(500 * MIB + 4 * GIB),
        held(true, 512 * MIB + 4 * GIB)
    );
    assert_eq!(measure(0), held(true, 512 * MIB + 4 * GIB));
    assert_eq!(unified(&lab.footprint(&a)), ready_holding);
    assert_eq!(recorded(), (600 * MIB, 406 * MIB));
    let released = || -> i64 {
        lab.store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM journal_entries WHERE state='lmcache_kv_released'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(released(), 0);

    // The new engine stored KV: the server is back to its own memory. That
    // reading releases the held KV, journaled once, and is a measurement
    // again (no larger than the one recorded).
    assert_eq!(measure(406 * MIB), held(false, 512 * MIB));
    assert_eq!(unified(&lab.footprint(&a)), ready);
    assert_eq!(
        instance_status(&lab, &a)["lmcache"]["charge_bytes"],
        json!(CHARGE)
    );
    assert_eq!(released(), 1);
    assert_eq!(measure(300 * MIB), held(false, 512 * MIB));
    assert_eq!(released(), 1);
    assert_eq!(recorded(), (600 * MIB, 406 * MIB));

    // The revision's next launch charges the steady figure, not the reading
    // that counted the held KV.
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    let (_, e) = effective(&tx, &a).unwrap();
    let plan = sized_plan(&tx, &a.deployment_id, a.revision, 0, "lab", &e)
        .unwrap()
        .plan;
    let (charge, measured) = plan_charge(&tx, &plan, &a.deployment_id, a.revision, "lab", &e)
        .unwrap()
        .unwrap();
    assert!(measured);
    assert_eq!(
        (charge.overhead_bytes, charge.device_bytes),
        (600 * MIB, 406 * MIB)
    );
}

/// The lab's host profile as SGLang 0.5.22 with LMCache 0.5.6.
fn sglang_host(host: &mut Value) {
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("sglang");
    profile["build_fingerprint"] = json!("0.5.22");
    profile["args"] = json!([]);
    profile["security"]["admin_credential_ref"] = json!("secret://engine-admin-key");
}

/// The journal entries of `state`, as (operation, evidence).
fn journaled(lab: &Lab, state: &str) -> Vec<(String, String)> {
    lab.store
        .conn
        .prepare("SELECT operation_id,evidence FROM journal_entries WHERE state=?1 ORDER BY rowid")
        .unwrap()
        .query_map([state], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

// T45 T14 (ADR 0033 §6, amendment A15; found live on SGLang 0.5.22 with
// LMCache 0.5.6, 2026-10-23: the server held 53,624 MiB of GPU memory where
// the launch was charged 18.8 GiB). A GPU reading of the server above what
// the charge holds raises every phase's charge to it, from the embedded
// watch and from a host's report alike: Ready, parked with the stopped
// engine's KV, and Ready after the wake. A smaller reading never lowers it,
// nor does a reading while a lifecycle run is open raise it; only the
// reading that releases the held KV lowers it.
#[test]
fn a_reading_above_the_charge_raises_it_until_the_release() {
    reading_above_the_charge(|_| {});
}

// T45 T14 (ADR 0033 amendment A15): the same on SGLang, where it was found.
#[test]
fn an_sglang_reading_above_the_charge_raises_it_until_the_release() {
    reading_above_the_charge(sglang_host);
}

fn reading_above_the_charge(edit_host: impl FnOnce(&mut Value)) {
    let lab = Lab::new(edit_host);
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    let step = context.token.step_id.clone();
    let measure = |device: i64| {
        lab.store
            .record_lmcache_overhead(&lab.session, &context.binding_id, 0, device, 300)
            .unwrap()
            .charged_device_bytes
    };
    let reported = |device: i64| {
        lab.store
            .record_host_lmcache_measurement(
                &lab.session,
                "lab",
                &a.deployment_id,
                a.generation,
                &step,
                GIB,
                device,
                300,
            )
            .unwrap()
            .charged_device_bytes
    };
    let charge = || instance_status(&lab, &a)["lmcache"]["charge_bytes"].clone();
    let raised = || journaled(&lab, "lmcache_charge_raised").len();
    let ready = 8 * GIB + CHARGE;

    // Ready with no KV held: the server's 700 MiB is above its 512 MiB.
    assert_eq!(measure(400 * MIB), Some(512 * MIB));
    assert_eq!(measure(700 * MIB), Some(700 * MIB));
    assert_eq!(unified(&lab.footprint(&a)).0, ready + 188 * MIB);
    assert_eq!(charge(), json!(CHARGE + 188 * MIB));
    assert_eq!(raised(), 1);
    assert_eq!(measure(600 * MIB), Some(700 * MIB));
    assert_eq!(unified(&lab.footprint(&a)).0, ready + 188 * MIB);

    // Armed, no reading raises it; parked, a server holding 1 GiB more than
    // the stopped engine's KV it is charged for raises the parked charge.
    let samples = std::cell::Cell::new(0);
    restart_park_round_trip(&lab, &a, &context, || {
        samples.set(samples.get() + 1);
        if samples.get() == 1 {
            assert_eq!(reported(512 * MIB + 5 * GIB), Some(700 * MIB));
            assert_eq!(raised(), 1);
        } else {
            assert_eq!(reported(512 * MIB + 5 * GIB), Some(512 * MIB + 5 * GIB));
            assert_eq!(unified(&lab.footprint(&a)).0, CHARGE + 5 * GIB);
            assert_eq!(charge(), json!(CHARGE + 5 * GIB));
            assert_eq!(raised(), 2);
            assert_eq!(reported(512 * MIB + 4 * GIB), Some(512 * MIB + 5 * GIB));
        }
    });
    // Woken, the Ready charge keeps the raised figure beside the new engine.
    assert_eq!(unified(&lab.footprint(&a)).0, ready + 5 * GIB);
    assert_eq!(charge(), json!(CHARGE + 5 * GIB));
    assert_eq!(measure(512 * MIB + 4 * GIB), Some(512 * MIB + 5 * GIB));
    assert_eq!(raised(), 2);

    // The release reading lowers it, with the held KV, journaled once.
    assert_eq!(measure(406 * MIB), Some(512 * MIB));
    assert_eq!(unified(&lab.footprint(&a)).0, ready);
    assert_eq!(charge(), json!(CHARGE));
    let released = journaled(&lab, "lmcache_kv_released");
    assert_eq!(released.len(), 1);
    assert!(released[0].1.contains("(5632 MiB)"), "{released:?}");
    // Raised again from a new reading above it.
    assert_eq!(measure(700 * MIB), Some(700 * MIB));
    assert_eq!(unified(&lab.footprint(&a)).0, ready + 188 * MIB);
    assert_eq!(raised(), 3);
}

// T45 T10 T16 (ADR 0033 amendment A15; found live on SGLang 0.5.22 with
// LMCache 0.5.6: with the same prompt every cycle no new KV was stored, the
// server kept the KV of every stopped engine, and the tenth wake was refused
// for memory). A park of an instance whose server still holds the KV of the
// engine an earlier restart-park stopped (no release reading since the wake)
// is a stop of the instance with its server, journaled
// `lmcache_server_stopped` (`held_kv_unreleased`), answered under the park
// command and replayed by it; the stop releases nothing until the evidence
// names the engine's and the server's exits. The next start is a new launch
// with a new server, which restart-parks again.
#[test]
fn a_second_park_while_the_kv_is_held_stops_the_instance_and_its_server() {
    second_park_while_held(|_| {});
}

// T45 T10 T16 (ADR 0033 amendment A15): the same on SGLang.
#[test]
fn an_sglang_second_park_while_the_kv_is_held_stops_the_instance_and_its_server() {
    second_park_while_held(sglang_host);
}

fn second_park_while_held(edit_host: impl FnOnce(&mut Value)) {
    let lab = Lab::new(edit_host);
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    restart_park_round_trip(&lab, &a, &context, || {});
    let mut woken = engine(70);
    woken.extend(server(10));
    // No path parks on the server again while it holds the old KV.
    assert!(matches!(
        lab.store.accept_instance_park(
            &lab.session,
            "idle",
            &a.deployment_id,
            0,
            "instance-park",
            3_000,
            63_000
        ),
        Err(LifecycleError::Conflict)
    ));
    let park = || {
        lab.store
            .accept_park_command(
                &lab.session,
                "operator",
                &a.deployment_id,
                a.revision,
                "park-2",
                3_000,
                63_000,
            )
            .unwrap()
    };
    let stop = park();
    assert_eq!(park(), stop, "a retry replays the stop");
    let kind: String = lab.row(
        "SELECT kind FROM operations WHERE id=?1",
        &stop.operation_id,
    );
    assert_eq!(kind, "ordinary_cleanup");
    let stopped = journaled(&lab, "lmcache_server_stopped");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].0, stop.operation_id);
    assert!(
        stopped[0].1.starts_with("held_kv_unreleased: "),
        "{stopped:?}"
    );

    // The engine's exit alone releases nothing: the server is recorded too.
    let (_, cleanup) = lab
        .store
        .arm_ordinary_cleanup_with_context(&lab.session, &stop.step_id, 3_100)
        .unwrap();
    let cleanup = cleanup.unwrap();
    let ttl = lab
        .store
        .resource_policy("lab")
        .unwrap()
        .unwrap()
        .controls
        .observation_ttl_ms;
    let evidence = |identities: Vec<ProcessIdentity>| CleanupEvidence {
        binding_id: cleanup.binding_id.clone(),
        incarnation: cleanup.incarnation.clone(),
        identities,
        observed_at_ms: 3_200,
        receipt: "every recorded process observed gone".into(),
    };
    assert!(lab
        .store
        .complete_cleanup(
            &lab.session,
            &stop.step_id,
            &evidence(engine(70)),
            3_200,
            ttl
        )
        .is_err());
    let owner = crate::instances::instance_owner_id(&a.deployment_id, 0);
    assert!(lab
        .store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key(&owner));
    lab.store
        .complete_cleanup(&lab.session, &stop.step_id, &evidence(woken), 3_200, ttl)
        .unwrap();
    assert!(!lab
        .store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key(&owner));
    assert_eq!(instance_status(&lab, &a)["observed_state"], "stopped");

    // The next start is a new launch with a new server, holding no KV, and
    // it restart-parks.
    let restarted = DeploymentFence {
        generation: lab.row(
            "SELECT current_generation FROM deployments WHERE id=?1",
            &a.deployment_id,
        ),
        ..a.clone()
    };
    let (_, next) = lab.start(&restarted, 4_000);
    assert_ne!(next.binding_id, context.binding_id);
    lab.ready(&next, 80, Some(LmcacheOutcome::On), 4_100);
    assert_eq!(unified(&lab.footprint(&a)), (8 * GIB + CHARGE, 2 * GIB));
    let park = lab
        .store
        .accept_park_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "park-3",
            5_000,
            65_000,
        )
        .unwrap();
    let kind: String = lab.row(
        "SELECT kind FROM operations WHERE id=?1",
        &park.operation_id,
    );
    assert_eq!(kind, "park");
}

// T45 T10 (ADR 0033 amendment A15): the idle policy stops an instance whose
// server still holds an earlier stopped engine's KV, with its server,
// journaled, instead of parking it again (released, it parks:
// `restart_park_parks_on_the_server_and_wakes_a_new_engine`). vLLM and SGLang.
#[test]
fn an_idle_park_while_the_kv_is_held_stops_instead() {
    let edits: [fn(&mut Value); 2] = [|_| {}, sglang_host];
    for edit in edits {
        let lab = Lab::new(edit);
        let a = lab.deploy("a", |_| {});
        let (_, context) = lab.start(&a, 100);
        lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
        restart_park_round_trip(&lab, &a, &context, || {});
        let actions = lab
            .store
            .apply_idle_policy(
                &lab.session,
                1_000_000,
                crate::ordinary_lifecycle::park::IdlePolicy {
                    ready_idle_ms: Some(1_000),
                    ..Default::default()
                },
                &|_, _| None,
                0,
            )
            .unwrap();
        let [crate::ordinary_lifecycle::park::IdleAction::Stopped {
            operation_id,
            reason,
            ..
        }] = actions.as_slice()
        else {
            panic!("{actions:?}");
        };
        assert_eq!(*reason, "ready_idle_held_kv_unreleased");
        let kind: String = lab.row("SELECT kind FROM operations WHERE id=?1", operation_id);
        assert_eq!(kind, "ordinary_cleanup");
        let stopped = journaled(&lab, "lmcache_server_stopped");
        assert_eq!(stopped.len(), 1);
        assert_eq!(&stopped[0].0, operation_id);
        assert!(
            stopped[0].1.starts_with("held_kv_unreleased: "),
            "{stopped:?}"
        );
    }
}

// T45 (ADR 0033 §6, amendment A13): a caller of the measurement writes the
// store only for a sample that may change something: a larger figure, or,
// while the server may hold a stopped engine's KV, a GPU reading below it.
#[test]
fn a_measurement_caller_sends_the_release_reading_while_kv_is_held() {
    let mut seen = MeasurementSeen::default();
    assert!(!seen.wants(0, 0));
    assert!(seen.wants(800 * MIB, 406 * MIB));
    seen.sent(800 * MIB, 406 * MIB, LmcacheMeasured::default());
    assert!(!seen.wants(800 * MIB, 406 * MIB));
    assert!(seen.wants(800 * MIB, 1430 * MIB));
    seen.sent(
        800 * MIB,
        1430 * MIB,
        LmcacheMeasured {
            grew: false,
            held_kv_bytes: Some(GIB),
            charged_device_bytes: None,
        },
    );
    // Held: a larger reading counts the KV; only one below it is sent, and
    // the store keeps the held state until it is Ready.
    assert!(!seen.wants(800 * MIB, 1574 * MIB));
    assert!(!seen.wants(800 * MIB, 0));
    assert!(seen.wants(800 * MIB, 406 * MIB));
    assert!(seen.wants(900 * MIB, 1574 * MIB));
    seen.sent(800 * MIB, 406 * MIB, LmcacheMeasured::default());
    assert!(!seen.wants(800 * MIB, 406 * MIB));
    assert!(seen.wants(800 * MIB, 410 * MIB));
}

// T45 (ADR 0033 §6, amendment A15): a caller also sends a GPU reading above
// the server's GPU memory the launch's charge holds, as the store last said,
// held KV or not, and again after a sample the store could not raise the
// charge on (it answers the charge it still holds).
#[test]
fn a_measurement_caller_sends_a_reading_above_the_charge() {
    let mut seen = MeasurementSeen::default();
    let said = |held: Option<i64>, charged: i64| LmcacheMeasured {
        grew: false,
        held_kv_bytes: held,
        charged_device_bytes: Some(charged),
    };
    seen.sent(800 * MIB, 1430 * MIB, said(Some(GIB), 512 * MIB + GIB));
    // Within the charge: nothing to raise or release.
    assert!(!seen.wants(800 * MIB, 1500 * MIB));
    // Above it: sent, the store raised the charge to it.
    assert!(seen.wants(800 * MIB, 2 * GIB));
    seen.sent(800 * MIB, 2 * GIB, said(Some(GIB), 2 * GIB));
    assert!(!seen.wants(800 * MIB, 2 * GIB));
    // A run was open: the store kept the charge, so the reading goes again.
    assert!(seen.wants(800 * MIB, 3 * GIB));
    seen.sent(800 * MIB, 3 * GIB, said(Some(GIB), 2 * GIB));
    assert!(seen.wants(800 * MIB, 3 * GIB));
    // Released: the charge is the server's own figure again.
    seen.sent(800 * MIB, 406 * MIB, said(None, 512 * MIB));
    assert!(!seen.wants(800 * MIB, 400 * MIB));
    assert!(seen.wants(800 * MIB, 600 * MIB));
}

// T45: a restart_only launch whose host reported LMCache off does not park.
#[test]
fn restart_only_without_a_server_refuses_the_park() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(
        &context,
        10,
        Some(LmcacheOutcome::Off {
            reason: LmcacheOffReason::CheckFailed,
            detail: "the package digest differs".into(),
        }),
        200,
    );
    assert_eq!(
        lab.store.park_mode(&a.deployment_id, 0).unwrap(),
        ParkMode::None
    );
    assert!(matches!(
        lab.store.accept_park_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "park-1",
            1_000,
            61_000
        ),
        Err(LifecycleError::Unsupported)
    ));
}

// T45 T30: the engine failing with the connector is released and started
// again once without LMCache, the fallback sticks for the revision on the
// profile; under `required` it fails `lmcache_unavailable:engine_start_failed`
// and nothing starts again.
#[test]
fn the_engine_start_fallback_relaunches_once_and_sticks() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.store
        .record_launch_identity(&lab.session, &a, &context.binding_id, &server(10)[0])
        .unwrap();
    let ttl = lab
        .store
        .observation_ttl_for_step(&context.token.step_id)
        .unwrap();
    let outcome = lab
        .store
        .release_failed_launch_lmcache(
            &lab.session,
            &context.token.step_id,
            &gone(&context, server(10), 200),
            200,
            ttl,
            "RuntimeError: connector handshake failed",
        )
        .unwrap();
    let LmcacheFallback::Relaunched(start) = outcome else {
        panic!("expected a relaunch, got {outcome:?}");
    };
    let plan = lab
        .store
        .launch_lmcache(&start.binding_id)
        .unwrap()
        .unwrap();
    assert!(
        matches!(&plan.planned, PlannedLmcache::Off(off) if off.reason == LmcacheOffReason::EngineStartFailed)
    );
    let events = lab.events("lmcache_off", &a.deployment_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["reason"], "engine_start_failed");
    assert!(events[0]["detail"]
        .as_str()
        .unwrap()
        .contains("connector handshake failed"));
    let code: String = lab.row(
        "SELECT error_code FROM operations WHERE id=?1",
        &context.token.operation_id,
    );
    assert_eq!(code, "launch_failed");
    // Sticky: the relaunch fails too, and the next start of the revision
    // still runs without LMCache.
    let relaunched = lab.arm_start(&start.step_id, 300).unwrap();
    lab.release(&relaunched, Vec::new(), 400);
    // ADR 0011 decision 4: the failed instance closes its admission, as the
    // coordinator's conclusion does.
    lab.store
        .close_instance_admission_at(&a.deployment_id, 0, a.generation)
        .unwrap();
    let again = lab
        .store
        .accept_start(&lab.session, &a, 500, 100_500)
        .unwrap();
    let plan = lab
        .store
        .launch_lmcache(&again.binding_id)
        .unwrap()
        .unwrap();
    assert!(
        matches!(&plan.planned, PlannedLmcache::Off(off) if off.reason == LmcacheOffReason::EngineStartFailed)
    );

    // Under `required`: no relaunch, the closed code, nothing running.
    let r = lab.deploy("r", |c| c["lmcache"] = json!("required"));
    let (_, cr) = lab.start(&r, 100);
    let ttl = lab
        .store
        .observation_ttl_for_step(&cr.token.step_id)
        .unwrap();
    let outcome = lab
        .store
        .release_failed_launch_lmcache(
            &lab.session,
            &cr.token.step_id,
            &gone(&cr, Vec::new(), 200),
            200,
            ttl,
            "engine log tail",
        )
        .unwrap();
    assert_eq!(
        outcome,
        LmcacheFallback::Failed("lmcache_unavailable:engine_start_failed".into())
    );
    let code: String = lab.row(
        "SELECT error_code FROM operations WHERE id=?1",
        &cr.token.operation_id,
    );
    assert_eq!(code, "lmcache_unavailable:engine_start_failed");
    let open: i64 = lab.row(
        "SELECT COUNT(*) FROM runtime_bindings WHERE deployment_id=?1 AND state!='released'",
        &r.deployment_id,
    );
    assert_eq!(open, 0);
}

// T45 T24: the server exiting while Ready closes the instance's dispatch and
// journals `lmcache_server_exited` once; while parked too.
#[test]
fn a_server_exit_fails_the_instance_once_ready_or_parked() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    let exit = EngineExit {
        deployment_id: a.deployment_id.clone(),
        generation: a.generation,
        step_id: context.token.step_id.clone(),
        process: server(10)[0].clone(),
        also_exited: Vec::new(),
        status: "signal 9".into(),
        observed_at_ms: 300,
    };
    let exited = lab
        .store
        .record_engine_exit(&lab.session, ExitSource::Embedded, &exit)
        .unwrap()
        .unwrap();
    assert!(exited.lmcache_server && !exited.parked && exited.first);
    let dispatch: bool = lab.row(
        "SELECT dispatch_enabled=1 FROM deployment_instances WHERE deployment_id=?1",
        &a.deployment_id,
    );
    assert!(!dispatch);
    lab.store
        .record_engine_exit(&lab.session, ExitSource::Embedded, &exit)
        .unwrap();
    assert_eq!(
        lab.events("lmcache_server_exited", &a.deployment_id).len(),
        1
    );

    // Parked: the server is all the launch holds.
    let b = lab.deploy("b", |_| {});
    let (_, cb) = lab.start(&b, 100);
    lab.ready(&cb, 20, Some(LmcacheOutcome::On), 200);
    let park = lab
        .store
        .accept_instance_park(
            &lab.session,
            "idle",
            &b.deployment_id,
            0,
            "idle-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    lab.complete_residency(&parking, server(20), vec![Milestone::MemoryReleased], 1_200)
        .unwrap();
    let exited = lab
        .store
        .record_engine_exit(
            &lab.session,
            ExitSource::Embedded,
            &EngineExit {
                deployment_id: b.deployment_id.clone(),
                generation: b.generation,
                step_id: cb.token.step_id.clone(),
                process: server(20)[0].clone(),
                also_exited: Vec::new(),
                status: "exit code 1".into(),
                observed_at_ms: 1_300,
            },
        )
        .unwrap()
        .unwrap();
    assert!(exited.lmcache_server && exited.parked);
    assert_eq!(
        lab.events("lmcache_server_exited", &b.deployment_id).len(),
        1
    );
    let local = lab.store.local_lmcache_launches(&lab.session).unwrap();
    assert!(local
        .iter()
        .all(|l| l.binding_id != cb.binding_id || l.parked));
}

// T45 T10: a role starting with `lmcache: off` (or `retention: zero`) stops
// each instance running a server: a Ready one owes a start without LMCache,
// a parked one is released like an idle stop; `lmcache_off` once each.
#[test]
fn role_start_retirement_stops_servers_and_owes_ready_ones_a_relaunch() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, ca) = lab.start(&a, 100);
    lab.ready(&ca, 10, Some(LmcacheOutcome::On), 200);
    let b = lab.deploy("b", |_| {});
    let (_, cb) = lab.start(&b, 100);
    lab.ready(&cb, 20, Some(LmcacheOutcome::On), 200);
    let park = lab
        .store
        .accept_instance_park(
            &lab.session,
            "idle",
            &b.deployment_id,
            0,
            "idle-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    lab.complete_residency(&parking, server(20), vec![Milestone::MemoryReleased], 1_200)
        .unwrap();
    let stops = lab
        .store
        .retire_lmcache_on_host(&lab.session, "lab", LmcacheOffReason::HostOff, 2_000)
        .unwrap();
    assert_eq!(stops.len(), 2);
    // Idempotent: instances already stopping are not stopped again.
    assert!(lab
        .store
        .retire_lmcache_on_host(&lab.session, "lab", LmcacheOffReason::HostOff, 2_001)
        .unwrap()
        .is_empty());
    let owed: i64 = lab.row(
        "SELECT COUNT(*) FROM lmcache_relaunches WHERE deployment_id=?1",
        &a.deployment_id,
    );
    assert_eq!(owed, 1);
    let owed: i64 = lab.row(
        "SELECT COUNT(*) FROM lmcache_relaunches WHERE deployment_id=?1",
        &b.deployment_id,
    );
    assert_eq!(owed, 0);
    for d in [&a, &b] {
        let events = lab.events("lmcache_off", &d.deployment_id);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["reason"], "host_off");
    }
    // Nothing is relaunched before the stop completed.
    assert!(lab
        .store
        .relaunch_retired_lmcache(&lab.session, 2_100, None)
        .unwrap()
        .is_empty());
}

// T45 T10 (ADR 0033 §§9, 10; finding 9, live 2026-10-22): standalone's
// embedded host restarted into `lmcache: off` or `retention: zero` has no
// approved publication, and its revisions were resolved with LMCache
// allowed. Planned from the settings the role records at its start, the
// relaunch owed after the retirement starts without LMCache, and so does a
// later start of the same revision.
#[test]
fn a_role_restarted_into_lmcache_off_or_zero_retention_starts_without_lmcache() {
    use keystone_config::lmcache::{HostLmcache, Retention};
    for (lmcache, retention, reason) in [
        (
            HostLmcache::Off,
            Retention::Standard,
            LmcacheOffReason::HostOff,
        ),
        (
            HostLmcache::Auto,
            Retention::Zero,
            LmcacheOffReason::RetentionZero,
        ),
    ] {
        let lab = Lab::new(|_| {});
        let a = lab.deploy("a", |_| {});
        let (_, context) = lab.start(&a, 100);
        let running = lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
        // The role starts again under the new settings.
        lab.store
            .record_embedded_host_settings("lab", lmcache, retention, 1_000)
            .unwrap();
        let stops = lab
            .store
            .retire_lmcache_on_host(&lab.session, "lab", reason, 2_000)
            .unwrap();
        assert_eq!(stops.len(), 1, "{reason:?}");
        let step: String = lab.row(
            "SELECT id FROM lifecycle_steps WHERE operation_id=?1",
            &stops[0],
        );
        finish_stop(&lab, &step, running, 2_100);
        let relaunched = lab
            .store
            .relaunch_retired_lmcache(&lab.session, 2_300, None)
            .unwrap();
        assert_eq!(relaunched.len(), 1, "{reason:?}");
        let planned = |binding: &str| lab.store.launch_lmcache(binding).unwrap().unwrap().planned;
        assert!(
            matches!(&planned(&relaunched[0].binding_id), PlannedLmcache::Off(off) if off.reason == reason),
            "{reason:?}: the relaunch starts no server"
        );
        // Ready without a server, stopped, then started again: still off.
        let context = lab.arm_start(&relaunched[0].step_id, 2_400).unwrap();
        let running = lab.ready(&context, 30, None, 2_500);
        let stop = lab
            .store
            .accept_ordinary_stop_command(
                &lab.session,
                "operator",
                &a.deployment_id,
                a.revision,
                "stop-later",
                3_000,
                63_000,
            )
            .unwrap();
        finish_stop(&lab, &stop.step_id, running, 3_100);
        let fence = DeploymentFence {
            generation: lab.row(
                "SELECT current_generation FROM deployments WHERE id=?1",
                &a.deployment_id,
            ),
            ..a.clone()
        };
        let (later, _) = lab.start(&fence, 4_000);
        assert!(
            matches!(&planned(&later.binding_id), PlannedLmcache::Off(off) if off.reason == reason),
            "{reason:?}: a later start starts no server"
        );
    }
}

// T45: the server's group stands beside the engine's in a canonical set, and
// alone for a restart-parked launch; members need their leader.
#[test]
fn canonical_members_set_the_server_group_aside() {
    let mut both = engine(10);
    both.extend([identity("lmcache", 60), identity("lmcache-1", 61)]);
    assert!(canonical_members(&both).is_ok());
    assert!(canonical_members(&server(10)).is_ok());
    assert!(canonical_members(&[identity("api", 10), identity("lmcache-1", 61)]).is_err());
    assert!(canonical_members(&[identity("lmcache-1", 61)]).is_err());
}

// T45: the server's leader is recorded before it runs, then the engine's;
// a different server identity for the launch is a conflict.
#[test]
fn launch_identities_record_both_leaders_once() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let lmcache = server(10)[0].clone();
    lab.store
        .record_launch_identity(&lab.session, &a, &context.binding_id, &lmcache)
        .unwrap();
    lab.store
        .record_launch_identity(&lab.session, &a, &context.binding_id, &identity("api", 10))
        .unwrap();
    lab.store
        .record_launch_identity(&lab.session, &a, &context.binding_id, &lmcache)
        .unwrap();
    assert!(matches!(
        lab.store.record_launch_identity(
            &lab.session,
            &a,
            &context.binding_id,
            &identity("lmcache", 99)
        ),
        Err(LifecycleError::Conflict)
    ));
    assert_eq!(
        lab.store
            .runtime_binding_identities(&context.binding_id)
            .unwrap()
            .len(),
        2
    );
}

// T45 T14: ADR 0033 §§6, 12 (lifecycle design §7). What a host measured of
// its launch's server (resident memory beyond the pool is the overhead, and
// its GPU memory) is recorded for the revision on that host, max-merged per
// figure. The revision's next launch there charges it in place of the
// allowances; the same revision on another host still charges the
// allowances. A sample from another host, of another generation or naming
// no launch, changes nothing.
#[test]
fn a_host_measurement_replaces_the_allowances_of_the_next_launch_there() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let recorded = lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    let step = context.token.step_id.clone();
    // The server group's resident memory is the 1 GiB pool plus `beyond`
    // MiB; its GPU memory is `device` MiB.
    let measure = |host: &str, step: &str, generation: i64, beyond: i64, device: i64| {
        lab.store
            .record_host_lmcache_measurement(
                &lab.session,
                host,
                &a.deployment_id,
                generation,
                step,
                GIB + beyond * MIB,
                device * MIB,
                300,
            )
            .unwrap()
            .grew
    };
    let rows = || -> Vec<(String, i64, i64)> {
        lab.store
            .conn
            .prepare(
                "SELECT host_id,overhead_bytes,device_bytes FROM lmcache_measurements
                  WHERE deployment_id=?1 ORDER BY host_id",
            )
            .unwrap()
            .query_map([&a.deployment_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let generation = a.generation;
    assert!(!measure("other", &step, generation, 600, 300));
    assert!(!measure("lab", &step, generation + 1, 600, 300));
    assert!(!measure("lab", "no-such-launch", generation, 600, 300));
    // A server within its pool using no GPU memory measured no overhead.
    assert!(!measure("lab", &step, generation, 0, 0));
    assert!(rows().is_empty());

    assert!(measure("lab", &step, generation, 600, 300));
    // A smaller sample does not lower it; a larger figure grows on its own.
    assert!(!measure("lab", &step, generation, 500, 200));
    assert!(measure("lab", &step, generation, 700, 100));
    assert_eq!(rows(), [("lab".to_owned(), 700 * MIB, 300 * MIB)]);
    // The running launch keeps the charge it was granted.
    assert_eq!(unified(&lab.footprint(&a)), (8 * GIB + CHARGE, 2 * GIB));

    // Stopped, then started again: the next launch of the revision on this
    // host is granted the measured figures.
    let stop = lab
        .store
        .accept_ordinary_stop_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "stop-1",
            1_000,
            61_000,
        )
        .unwrap();
    let (_, cleanup) = lab
        .store
        .arm_ordinary_cleanup_with_context(&lab.session, &stop.step_id, 1_100)
        .unwrap();
    let cleanup = cleanup.unwrap();
    let ttl = lab
        .store
        .resource_policy("lab")
        .unwrap()
        .unwrap()
        .controls
        .observation_ttl_ms;
    lab.store
        .complete_cleanup(
            &lab.session,
            &stop.step_id,
            &CleanupEvidence {
                binding_id: cleanup.binding_id,
                incarnation: cleanup.incarnation,
                identities: recorded,
                observed_at_ms: 1_200,
                receipt: "every recorded process observed gone".into(),
            },
            1_200,
            ttl,
        )
        .unwrap();
    let restarted = DeploymentFence {
        generation: lab.row(
            "SELECT current_generation FROM deployments WHERE id=?1",
            &a.deployment_id,
        ),
        ..a.clone()
    };
    let (_, next) = lab.start(&restarted, 2_000);
    let grant = lab
        .store
        .launch_lmcache_grant(&next.binding_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (grant.pool_bytes, grant.overhead_bytes, grant.device_bytes),
        (GIB, 700 * MIB, 300 * MIB)
    );
    assert_eq!(
        unified(&lab.footprint(&a)),
        (10 * GIB + GIB + 700 * MIB + 300 * MIB, 2 * GIB)
    );
    // The same revision on another host is charged the allowances.
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    let (_, e) = effective(&tx, &a).unwrap();
    let plan = sized_plan(&tx, &a.deployment_id, a.revision, 0, "other", &e)
        .unwrap()
        .plan;
    let (charge, measured) = plan_charge(&tx, &plan, &a.deployment_id, a.revision, "other", &e)
        .unwrap()
        .unwrap();
    assert!(!measured);
    assert_eq!(
        (charge.overhead_bytes, charge.device_bytes),
        (1280 * MIB, 512 * MIB)
    );
}

// T45 T14 (ADR 0033 §§6, 12, A1; found live 2026-10-22, GB10): a host's
// report whose server GPU memory nothing read (device zero) records the
// overhead alone, and the revision's next launch there keeps the device
// allowance; once a report reads the GPU memory, that figure replaces it.
#[test]
fn a_host_measurement_without_a_gpu_reading_keeps_the_device_allowance() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    let step = context.token.step_id.clone();
    let measure = |resident: i64, device: i64| {
        lab.store
            .record_host_lmcache_measurement(
                &lab.session,
                "lab",
                &a.deployment_id,
                a.generation,
                &step,
                resident,
                device,
                300,
            )
            .unwrap()
            .grew
    };
    let next = || {
        let tx = lab.store.conn.unchecked_transaction().unwrap();
        let (_, e) = effective(&tx, &a).unwrap();
        let plan = sized_plan(&tx, &a.deployment_id, a.revision, 0, "lab", &e)
            .unwrap()
            .plan;
        let (charge, measured) = plan_charge(&tx, &plan, &a.deployment_id, a.revision, "lab", &e)
            .unwrap()
            .unwrap();
        (measured, charge.overhead_bytes, charge.device_bytes)
    };
    // The server's `VmRSS` is the 1 GiB pool plus 807 MiB.
    assert!(measure(GIB + 807 * MIB, 0));
    assert_eq!(next(), (true, 807 * MIB, 512 * MIB));
    assert!(measure(GIB + 807 * MIB, 406 * MIB));
    assert_eq!(next(), (true, 807 * MIB, 406 * MIB));
    // A later report without a GPU reading lowers nothing.
    assert!(!measure(GIB + 700 * MIB, 0));
    assert_eq!(next(), (true, 807 * MIB, 406 * MIB));
}

/// Instance 0 of `fence` in the status snapshot, as the management API
/// serializes it.
fn instance_status(lab: &Lab, fence: &DeploymentFence) -> Value {
    let snapshot = serde_json::to_value(lab.store.snapshot().unwrap()).unwrap();
    let deployment = snapshot["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == json!(fence.deployment_id))
        .unwrap()
        .clone();
    deployment["instances"][0].clone()
}

/// The `lmcache` object status shows for a launch with LMCache on that was
/// charged the allowances: the Lab's stated 1 GiB pool, certified (ADR 0034
/// §§3a, 4).
fn on_with_allowances(server: &str, charge: i64) -> Value {
    json!({
        "state": "on",
        "server": server,
        "pool_bytes": GIB,
        "overhead_bytes": 1280 * MIB,
        "device_bytes": 512 * MIB,
        "held_kv_bytes": 4 * GIB,
        "charge_bytes": charge,
        "measured": false,
        "certified": true,
        "pool_source": "stated",
        "pool_basis": "stated",
    })
}

// T45 T10 T14: ADR 0033 §§6, 7, 9. Status shows the charge the launch holds
// for its server, and it is the charge the store reserves: the pool and the
// allowances while starting and Ready; while restart-parked, the engine KV
// cache the server keeps mapped as well. A stop of the parked instance
// releases all of it, held KV included, and the stopped instance shows no
// LMCache.
#[test]
fn status_shows_the_server_charge_the_store_holds_through_park_and_stop() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    assert_eq!(
        instance_status(&lab, &a)["lmcache"],
        on_with_allowances("starting", CHARGE)
    );
    lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    assert_eq!(
        instance_status(&lab, &a)["lmcache"],
        on_with_allowances("running", CHARGE)
    );
    // The Ready footprint is the engine's 8 GiB plus exactly that charge.
    assert_eq!(unified(&lab.footprint(&a)).0, 8 * GIB + CHARGE);

    let park = lab
        .store
        .accept_park_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "park-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    lab.complete_residency(
        &parking,
        server(10),
        vec![Milestone::Quiesced, Milestone::MemoryReleased],
        1_200,
    )
    .unwrap();
    let parked = instance_status(&lab, &a);
    assert_eq!(parked["observed_state"], "parked");
    assert_eq!(
        parked["lmcache"],
        on_with_allowances("running", CHARGE + 4 * GIB)
    );
    // LC1: the parked footprint is the server's charge and the held KV.
    assert_eq!(unified(&lab.footprint(&a)).0, CHARGE + 4 * GIB);

    let stop = lab
        .store
        .accept_instance_stop_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            0,
            a.revision,
            "stop-1",
            2_000,
            62_000,
        )
        .unwrap()
        .unwrap();
    finish_stop(&lab, &stop.step_id, server(10), 2_100);
    let owner = crate::instances::instance_owner_id(&a.deployment_id, 0);
    assert!(!lab
        .store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key(&owner));
    // The stop retired the incarnation: the instance shows no LMCache until
    // its next start plans one.
    let stopped = instance_status(&lab, &a);
    assert_eq!(stopped["observed_state"], "stopped", "{stopped}");
    assert!(stopped.get("lmcache").is_none(), "{stopped}");
}

// T45 T14: ADR 0033 §§6, 9. A running launch keeps the allowances it was
// granted after its server is measured; the revision's next launch on the
// host shows the measured overhead and GPU memory, marked `measured`, and
// that is what the store charges for it.
#[test]
fn status_marks_the_measured_overhead_of_the_next_launch() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let recorded = lab.ready(&context, 10, Some(LmcacheOutcome::On), 200);
    assert!(
        lab.store
            .record_lmcache_overhead(&lab.session, &context.binding_id, 600 * MIB, 300 * MIB, 300)
            .unwrap()
            .grew
    );
    assert_eq!(
        instance_status(&lab, &a)["lmcache"],
        on_with_allowances("running", CHARGE)
    );

    let stop = lab
        .store
        .accept_ordinary_stop_command(
            &lab.session,
            "operator",
            &a.deployment_id,
            a.revision,
            "stop-1",
            1_000,
            61_000,
        )
        .unwrap();
    finish_stop(&lab, &stop.step_id, recorded, 1_100);
    let restarted = DeploymentFence {
        generation: lab.row(
            "SELECT current_generation FROM deployments WHERE id=?1",
            &a.deployment_id,
        ),
        ..a.clone()
    };
    lab.start(&restarted, 2_000);
    let measured = GIB + 600 * MIB + 300 * MIB;
    assert_eq!(
        instance_status(&lab, &a)["lmcache"],
        json!({
            "state": "on",
            "server": "starting",
            "pool_bytes": GIB,
            "overhead_bytes": 600 * MIB,
            "device_bytes": 300 * MIB,
            "held_kv_bytes": 4 * GIB,
            "charge_bytes": measured,
            "measured": true,
            "certified": true,
            "pool_source": "stated",
            "pool_basis": "stated",
        })
    );
    assert_eq!(unified(&lab.footprint(&a)).0, 10 * GIB + measured);
}

/// Arm the stop `step` and complete it on the host's evidence that
/// `identities` are gone.
fn finish_stop(lab: &Lab, step: &str, identities: Vec<ProcessIdentity>, now: i64) {
    let (_, cleanup) = lab
        .store
        .arm_ordinary_cleanup_with_context(&lab.session, step, now)
        .unwrap();
    let cleanup = cleanup.unwrap();
    let ttl = lab
        .store
        .resource_policy("lab")
        .unwrap()
        .unwrap()
        .controls
        .observation_ttl_ms;
    lab.store
        .complete_cleanup(
            &lab.session,
            step,
            &CleanupEvidence {
                binding_id: cleanup.binding_id,
                incarnation: cleanup.incarnation,
                identities,
                observed_at_ms: now + 100,
                receipt: "every recorded process observed gone".into(),
            },
            now + 100,
            ttl,
        )
        .unwrap();
}

// T45 T24 T30: ADR 0033 §§8, 9, 14. Status says why LMCache is off: the
// closed reason with the host's one-line detail, or the reason's sentence
// for a multi-line diagnostic, for the engine's log tail and for the
// deployment's own `off`; an off instance shows no figures. A server that
// exited shows `exited` while its launch is still held; a launch released
// before Ready shows it `stopped` with no charge. An instance never started
// shows no LMCache at all. One host per case: each start holds its charge.
#[test]
fn status_says_why_lmcache_is_off_and_when_its_server_exited() {
    let lmcache =
        |lab: &Lab, fence: &DeploymentFence| instance_status(lab, fence)["lmcache"].clone();
    let reported_off = |reason: LmcacheOffReason, detail: &str| {
        let lab = Lab::new(|_| {});
        let a = lab.deploy("a", |_| {});
        let (_, context) = lab.start(&a, 100);
        lab.ready(
            &context,
            10,
            Some(LmcacheOutcome::Off {
                reason,
                detail: detail.into(),
            }),
            200,
        );
        lmcache(&lab, &a)
    };
    assert_eq!(
        reported_off(
            LmcacheOffReason::ServerStartFailed,
            "no /status within 30 s"
        ),
        json!({"state": "off", "reason": "server_start_failed", "message": "no /status within 30 s"})
    );
    assert_eq!(
        reported_off(
            LmcacheOffReason::CheckFailed,
            "missing: lmcache/v1/multiprocess\nmissing: salt threading"
        ),
        json!({
            "state": "off",
            "reason": "check_failed",
            "message": "the launch-time check of the LMCache installation failed",
        })
    );

    let lab = Lab::new(|_| {});
    let disabled = lab.deploy("disabled", |c| {
        c["lmcache"] = json!("off");
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    lab.start(&disabled, 100);
    assert_eq!(
        lmcache(&lab, &disabled),
        json!({"state": "off", "reason": "disabled", "message": "turned off by the deployment"})
    );

    // ADR 0033 §8: the relaunch without LMCache shows the reason's sentence,
    // never the engine's log tail.
    let lab = Lab::new(|_| {});
    let fallback = lab.deploy("fallback", |_| {});
    let (_, context) = lab.start(&fallback, 100);
    lab.store
        .record_launch_identity(&lab.session, &fallback, &context.binding_id, &server(30)[0])
        .unwrap();
    let ttl = lab
        .store
        .observation_ttl_for_step(&context.token.step_id)
        .unwrap();
    let outcome = lab
        .store
        .release_failed_launch_lmcache(
            &lab.session,
            &context.token.step_id,
            &gone(&context, server(30), 200),
            200,
            ttl,
            "RuntimeError: connector handshake failed",
        )
        .unwrap();
    assert!(
        matches!(outcome, LmcacheFallback::Relaunched(_)),
        "{outcome:?}"
    );
    assert_eq!(
        lmcache(&lab, &fallback),
        json!({
            "state": "off",
            "reason": "engine_start_failed",
            "message": "the engine did not start with LMCache",
        })
    );

    let lab = Lab::new(|_| {});
    let exited = lab.deploy("exited", |_| {});
    let (_, context) = lab.start(&exited, 100);
    lab.ready(&context, 40, Some(LmcacheOutcome::On), 200);
    lab.store
        .record_engine_exit(
            &lab.session,
            ExitSource::Embedded,
            &EngineExit {
                deployment_id: exited.deployment_id.clone(),
                generation: exited.generation,
                step_id: context.token.step_id.clone(),
                process: server(40)[0].clone(),
                also_exited: Vec::new(),
                status: "signal 9".into(),
                observed_at_ms: 300,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        lmcache(&lab, &exited),
        on_with_allowances("exited", CHARGE),
        "the launch is still held until its stop proves it gone"
    );

    // A launch released before Ready keeps its incarnation: its server is
    // stopped and the launch holds no charge.
    let lab = Lab::new(|_| {});
    let released = lab.deploy("released", |_| {});
    let (_, context) = lab.start(&released, 100);
    lab.release(&context, Vec::new(), 200);
    let shown = lmcache(&lab, &released);
    assert_eq!(
        shown,
        json!({
            "state": "on",
            "server": "stopped",
            "pool_bytes": GIB,
            "overhead_bytes": 1280 * MIB,
            "device_bytes": 512 * MIB,
            "held_kv_bytes": 4 * GIB,
            "measured": false,
            "certified": true,
            "pool_source": "stated",
            "pool_basis": "stated",
        })
    );
    let owner = crate::instances::instance_owner_id(&released.deployment_id, 0);
    assert!(!lab
        .store
        .resource_snapshot()
        .unwrap()
        .owners
        .contains_key(&owner));

    let never = lab.deploy("never", |_| {});
    let snapshot = serde_json::to_value(lab.store.snapshot().unwrap()).unwrap();
    let never = snapshot["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == json!(never.deployment_id))
        .unwrap()
        .clone();
    assert!(
        never["instances"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i.get("lmcache").is_none()),
        "{never}"
    );
}

/// The binding's recorded identities, sorted.
fn recorded(lab: &Lab, binding: &str) -> Vec<ProcessIdentity> {
    let mut held = identities(
        &decode::<Vec<IdentityDto>>(&lab.row::<String>(
            "SELECT identities_json FROM runtime_bindings WHERE id=?1",
            binding,
        ))
        .unwrap(),
    );
    held.sort_by_key(|identity| identity.pid);
    held
}

// T45 T37 T14 T24 (ADR 0033 §§3, 9; found live on SGLang): a server that
// failed its listener check under `auto` was stopped (verified gone by the
// host) before the engine was spawned. Still recorded, it makes the engine's
// Ready a `lifecycle conflict`; once it left the binding's record (journaled
// `lmcache_server_departed`), the engine alone reaches Ready and status
// shows LMCache off with the reason. A departure is refused for a set that
// is not the server's, for a server the binding does not record, under a
// stale fence and once the launch is no longer armed; a repeat is a replay.
#[test]
fn a_server_stopped_before_its_engine_leaves_the_record_and_the_engine_reaches_ready() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let fence = fence_of(&context);
    let binding = context.binding_id.clone();
    let group = vec![identity("lmcache", 60), identity("lmcache-0", 61)];
    lab.store
        .record_launch_identity(&lab.session, &fence, &binding, &group[0])
        .unwrap();
    // The bug: the engine alone against a record that names the server.
    let receipt = OwnedLaunchReceipt {
        binding_id: binding.clone(),
        incarnation: context.incarnation.clone(),
        identities: engine(10),
        observed_at_ms: 150,
        receipt: "fake ready".into(),
    };
    assert!(matches!(
        lab.store
            .record_owned_launch(&lab.session, &context.token.step_id, &receipt, 150),
        Err(LifecycleError::Conflict)
    ));
    let depart = |fence: &DeploymentFence, server: &[ProcessIdentity]| {
        lab.store
            .depart_lmcache_server(&lab.session, fence, &binding, server)
    };
    assert!(matches!(
        depart(&fence, &engine(10)),
        Err(LifecycleError::Invalid)
    ));
    assert!(matches!(
        depart(&fence, &[identity("lmcache", 99)]),
        Err(LifecycleError::Conflict)
    ));
    let stale = DeploymentFence {
        generation: fence.generation + 1,
        ..fence.clone()
    };
    assert!(depart(&stale, &group).is_err());
    assert_eq!(recorded(&lab, &binding), group[..1]);

    depart(&fence, &group).unwrap();
    depart(&fence, &group).unwrap();
    assert!(recorded(&lab, &binding).is_empty());
    let departed: i64 = lab.row(
        "SELECT COUNT(*) FROM journal_entries WHERE operation_id=?1 AND state='lmcache_server_departed'",
        &context.token.operation_id,
    );
    assert_eq!(departed, 1);

    lab.store
        .record_launch_identity(&lab.session, &fence, &binding, &engine(10)[0])
        .unwrap();
    lab.ready(
        &context,
        10,
        Some(LmcacheOutcome::Off {
            reason: LmcacheOffReason::ListenerExposed,
            detail: "the LMCache server listens on 0.0.0.0:25002; the server was stopped".into(),
        }),
        200,
    );
    assert_eq!(recorded(&lab, &binding), engine(10));
    let status = instance_status(&lab, &a);
    assert_eq!(status["observed_state"], "ready", "{status}");
    assert_eq!(status["lmcache"]["state"], "off", "{status}");
    assert_eq!(status["lmcache"]["reason"], "listener_exposed", "{status}");
    assert_eq!(lab.events("lmcache_off", &a.deployment_id).len(), 1);
    assert!(matches!(
        depart(&fence, &group),
        Err(LifecycleError::Conflict)
    ));
}

// T45 T24 T10 (ADR 0033 §3; found live on SGLang): the server is its group's
// leader. A short-lived child recorded at Ready (`lmcache-0`) that exits is
// not the server's exit: the instance keeps serving, and a restart-park
// whose evidence no longer names the child parks with the child still
// recorded (only the launch's verified stop proves it gone). The leader's
// exit still fails the instance.
#[test]
fn a_server_member_exit_is_not_the_servers() {
    let lab = Lab::new(|_| {});
    let a = lab.deploy("a", |_| {});
    let (_, context) = lab.start(&a, 100);
    let fence = fence_of(&context);
    let group = vec![identity("lmcache", 60), identity("lmcache-0", 61)];
    lab.store
        .record_launch_identity(&lab.session, &fence, &context.binding_id, &group[0])
        .unwrap();
    lab.store
        .record_launch_lmcache(&lab.session, &context.binding_id, &LmcacheOutcome::On, 150)
        .unwrap();
    let mut launched = engine(10);
    launched.extend(group.clone());
    lab.store
        .record_owned_launch(
            &lab.session,
            &context.token.step_id,
            &OwnedLaunchReceipt {
                binding_id: context.binding_id.clone(),
                incarnation: context.incarnation.clone(),
                identities: launched.clone(),
                observed_at_ms: 150,
                receipt: "fake ready".into(),
            },
            150,
        )
        .unwrap();
    lab.store
        .complete_step(
            &lab.session,
            &context.token.step_id,
            &CompletionEvidence {
                token: context.token.clone(),
                identities: launched.clone(),
                observed_at_ms: 150,
                control_receipt: Some("fake ready".into()),
                milestones: ResidencyKind::Restore.facts().to_vec(),
            },
            150,
            2_000,
        )
        .unwrap();
    let exit = |process: &ProcessIdentity, at: i64| EngineExit {
        deployment_id: a.deployment_id.clone(),
        generation: a.generation,
        step_id: context.token.step_id.clone(),
        process: process.clone(),
        also_exited: Vec::new(),
        status: "exit code 0".into(),
        observed_at_ms: at,
    };
    assert_eq!(
        lab.store
            .record_engine_exit(&lab.session, ExitSource::Embedded, &exit(&group[1], 300))
            .unwrap(),
        None
    );
    let dispatch = |lab: &Lab| -> bool {
        lab.row(
            "SELECT dispatch_enabled=1 FROM deployment_instances WHERE deployment_id=?1",
            &a.deployment_id,
        )
    };
    assert!(dispatch(&lab), "the instance still serves");
    assert!(lab
        .events("lmcache_server_exited", &a.deployment_id)
        .is_empty());

    let park = lab
        .store
        .accept_instance_park(
            &lab.session,
            "idle",
            &a.deployment_id,
            0,
            "idle-1",
            1_000,
            61_000,
        )
        .unwrap();
    let parking = lab.arm_residency(&park.step_id, 1_100);
    lab.complete_residency(
        &parking,
        group[..1].to_vec(),
        vec![Milestone::MemoryReleased],
        1_200,
    )
    .unwrap();
    assert_eq!(recorded(&lab, &context.binding_id), group);

    let exited = lab
        .store
        .record_engine_exit(&lab.session, ExitSource::Embedded, &exit(&group[0], 1_300))
        .unwrap()
        .unwrap();
    assert!(exited.lmcache_server && exited.parked);
    assert_eq!(
        lab.events("lmcache_server_exited", &a.deployment_id).len(),
        1
    );
}

/// ADR 0033 §7 (amendment A12): a test's qualified row, the Lab's vLLM
/// 0.32.0 deep-parking a `qwen3` checkpoint on a GB10. The released table is
/// empty until LC4 passes.
const QWEN3_ON_GB10: &[lc::QualifiedParking] = &[lc::QualifiedParking {
    engine: "vllm",
    engine_version: "0.32.0",
    model_type: "qwen3",
    gpu: "NVIDIA GB10",
    residency: "deep",
}];

/// A Lab whose GPU publishes the product name `NVIDIA GB10`, and a deep
/// parking deployment on a checkpoint whose `config.json` names `model_type`.
fn deep_on_gb10(model_type: &str) -> (Lab, DeploymentFence, tempfile::TempDir) {
    let lab = Lab::new(|host| {
        host["resource_policy"]["devices"]["gpu0"]["product_name"] = json!("NVIDIA GB10");
    });
    let checkpoint = tempfile::tempdir().unwrap();
    std::fs::write(
        checkpoint.path().join("config.json"),
        json!({ "model_type": model_type }).to_string(),
    )
    .unwrap();
    let fence = lab.deploy("deep", |c| {
        c["residency"] = json!("deep");
        c["model"]["path"] = json!(checkpoint.path().to_str().unwrap());
    });
    (lab, fence, checkpoint)
}

fn planned(lab: &Lab, context: &StepExecutionContext) -> PlannedLmcache {
    lab.store
        .launch_lmcache(&context.binding_id)
        .unwrap()
        .unwrap()
        .planned
}

fn unqualified(model_type: &str) -> PlannedLmcache {
    PlannedLmcache::Off(LmcacheOff::with_detail(
        LmcacheOffReason::ParkUnqualified,
        format!("not qualified with deep park on vLLM 0.32.0 / {model_type} / NVIDIA GB10"),
    ))
}

// T45 (ADR 0033 §7, amendment A12): on the embedded host, a deep start's plan
// compares the checkpoint's own `config.json` model type and the GPU's
// published product name with the qualified table. A matching row runs
// LMCache with leased ports; any other combination stays off and names the
// real model type and GPU, never "unknown".
#[test]
fn an_embedded_deep_start_plans_lmcache_on_a_qualified_row_and_names_any_other() {
    let (lab, fence, _checkpoint) = deep_on_gb10("qwen3");
    let (_, context) = lab.start(&fence, 100);
    assert_eq!(planned(&lab, &context), unqualified("qwen3"));

    let (lab, fence, _checkpoint) = deep_on_gb10("qwen3");
    QUALIFIED_PARKING.set(QWEN3_ON_GB10);
    let (_, context) = lab.start(&fence, 100);
    assert!(
        matches!(planned(&lab, &context), PlannedLmcache::On(_)),
        "{:?}",
        planned(&lab, &context)
    );
    assert!(lab
        .store
        .launch_lmcache_grant(&context.binding_id)
        .unwrap()
        .is_some());

    let (lab, fence, _checkpoint) = deep_on_gb10("llama");
    let (_, context) = lab.start(&fence, 100);
    assert_eq!(planned(&lab, &context), unqualified("llama"));
    QUALIFIED_PARKING.set(lc::QUALIFIED_PARKING);
}

// T45 (ADR 0033 §7, amendment A12): an enrolled host's checkpoint is not on
// the server's machine, so its plan compares the model type that host
// reported with its sizing, then with its recorded digest; never what the
// server's own disk holds. Before any report it is unknown.
#[test]
fn a_remote_plan_compares_the_model_type_its_host_reported() {
    let (lab, fence, _checkpoint) = deep_on_gb10("llama");
    lab.store
        .conn
        .execute_batch(
            "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('lab','lab','key',0);
             INSERT INTO host_versions VALUES('lab','0.1.6','supported','','[\"lmcache\",\"lmcache_engine_driven\"]',1);",
        )
        .unwrap();
    QUALIFIED_PARKING.set(QWEN3_ON_GB10);
    let plan = || {
        let tx = lab.store.conn.unchecked_transaction().unwrap();
        let (_, e) =
            crate::checkpoint_digests::frozen_revision(&tx, &fence.deployment_id, fence.revision)
                .unwrap();
        sized_plan(&tx, &fence.deployment_id, fence.revision, 0, "lab", &e)
            .unwrap()
            .plan
            .state
    };
    assert_eq!(
        plan(),
        lc::LmcacheState::Off(LmcacheOff::with_detail(
            LmcacheOffReason::ParkUnqualified,
            "not qualified with deep park on vLLM 0.32.0 / an unknown model type / NVIDIA GB10",
        ))
    );
    // The host sized the checkpoint and read its model type.
    assert!(lab
        .store
        .record_checkpoint_weights(
            &lab.session,
            &fence.deployment_id,
            fence.revision,
            "lab",
            7,
            Some("qwen3"),
            None,
            200,
        )
        .unwrap());
    assert_eq!(plan(), lc::LmcacheState::On);
    // Its recorded digest names the model type from then on.
    assert!(matches!(
        lab.store
            .record_checkpoint_measurement(
                &lab.session,
                &fence.deployment_id,
                fence.revision,
                "lab",
                DIGEST,
                7,
                None,
                None,
                keystone_config::effective::DigestProvenance::Measured,
                None,
                None,
                Some("qwen3"),
                None,
                300,
            )
            .unwrap(),
        crate::checkpoint_digests::RecordOutcome::Recorded { .. }
    ));
    lab.store
        .conn
        .execute("DELETE FROM checkpoint_sizes", [])
        .unwrap();
    assert_eq!(plan(), lc::LmcacheState::On);
    // A model type outside the table stays off and is named.
    lab.store
        .conn
        .execute("UPDATE checkpoint_digests SET model_type='mistral'", [])
        .unwrap();
    assert_eq!(
        plan(),
        lc::LmcacheState::Off(LmcacheOff::with_detail(
            LmcacheOffReason::ParkUnqualified,
            "not qualified with deep park on vLLM 0.32.0 / mistral / NVIDIA GB10",
        ))
    );
    // A model type that is not a table key is refused, and records nothing.
    assert!(lab
        .store
        .record_checkpoint_weights(
            &lab.session,
            &fence.deployment_id,
            fence.revision,
            "lab",
            7,
            Some(" qwen3"),
            None,
            400,
        )
        .is_err());
    QUALIFIED_PARKING.set(lc::QUALIFIED_PARKING);
}

/// A Qwen3-4B checkpoint's `config.json`: 36 layers, 8 KV heads of
/// dimension 128 in BF16, so 144 KiB of KV per token.
fn qwen3_checkpoint() -> tempfile::TempDir {
    let checkpoint = tempfile::tempdir().unwrap();
    std::fs::write(
        checkpoint.path().join("config.json"),
        json!({"model_type": "qwen3", "num_hidden_layers": 36, "num_attention_heads": 32,
            "num_key_value_heads": 8, "head_dim": 128, "hidden_size": 2560,
            "max_position_embeddings": 131072, "torch_dtype": "bfloat16"})
        .to_string(),
    )
    .unwrap();
    checkpoint
}

/// Standalone's derived host-KV limit on a 128 GB GB10, 12.17 GiB.
const GB10_HOST_KV_LIMIT: &str = "12462MiB";

/// A Lab under the GB10's derived host-KV limit whose installation leaves
/// the context free (the fixture's fixes `--max-model-len`).
fn gb10_lab() -> Lab {
    Lab::new(|h| {
        h["runtime_profiles"]["local"]["args"] = json!([]);
        h["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!(GB10_HOST_KV_LIMIT);
    })
}

/// Every phase of `config` holding `bytes` (the parked phase 1 GiB) and
/// `host_kv` of host KV (none parked).
fn resources(config: &mut Value, bytes: &str, host_kv: &str) {
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["allocations"][0]["bytes"] = json!(bytes);
        config["resources"][phase]["allocations"][0]["host_kv_bytes"] = json!(host_kv);
    }
    config["resources"]["parked"]["allocations"][0]["bytes"] = json!("1GiB");
}

// T45 (ADR 0034 §4, the table of examples, GB10 standalone): an automatic
// pool holds one full context of the model after LMCache's eviction, at
// least 4 GiB and at most the 12.17 GiB limit in whole GiB: Qwen3-4B at
// 8,192 tokens gets the 4 GiB floor, at 32,768 tokens 8 GiB, and at 65,536
// tokens the 12 GiB cap with the warning, journaled once as
// `lmcache_pool_short`. The grant the host is sent is that pool; status
// shows its source, basis and the tokens it keeps. CPU only: not
// qualification.
#[test]
fn an_automatic_pool_holds_one_full_context_of_the_model() {
    let checkpoint = qwen3_checkpoint();
    for (context, written, pool, tokens) in [
        (8_192, "8,192", 4, 18_641),
        (32_768, "32,768", 8, 37_282),
        (65_536, "65,536", 12, 55_924),
    ] {
        let lab = gb10_lab();
        let fence = lab.deploy("qwen3", |c| {
            c.as_object_mut().unwrap().remove("lmcache_pool");
            c["model"]["path"] = json!(checkpoint.path().to_str().unwrap());
            c["engine_config"]["context_length"] = json!(context);
            resources(c, "10GiB", "0B");
        });
        let (_, started) = lab.start(&fence, 100);
        let grant = lab
            .store
            .launch_lmcache_grant(&started.binding_id)
            .unwrap()
            .unwrap();
        assert_eq!(grant.pool_bytes, pool * GIB, "{context}");
        assert_eq!(unified(&lab.footprint(&fence)).1, pool * GIB, "{context}");
        let shown = instance_status(&lab, &fence)["lmcache"].clone();
        assert_eq!(shown["pool_source"], "auto", "{context}");
        assert_eq!(shown["pool_tokens"], tokens, "{context}");
        assert_eq!(shown["certified"], true, "{context}");
        assert_eq!(
            shown["pool_basis"],
            format!("auto: one {written}-token context of qwen3 at 144 KiB per token")
        );
        let short = lab.events("lmcache_pool_short", &fence.deployment_id);
        if pool == 12 {
            let warning = "the LMCache pool (12 GiB) keeps about 55,900 tokens after eviction; \
                           one full context of 65,536 tokens needs 15 GiB: raise host_kv_limit \
                           or set lmcache_pool";
            assert_eq!(shown["warning"], warning);
            assert_eq!(short.len(), 1, "{short:?}");
            assert_eq!(short[0]["detail"], warning);
            assert_eq!(short[0]["binding_id"], json!(started.binding_id));
        } else {
            assert!(shown.get("warning").is_none(), "{shown}");
            assert!(short.is_empty(), "{short:?}");
        }
    }
}

// T45 T14 (ADR 0034 §4, owner decision 3; LC17's second deployment): with
// `lmcache: auto` and an automatic pool, admission shrinks the pool to the
// host-KV room left on the host, whole GiB, with the warning and one
// `lmcache_pool_short`; with less than 1 GiB left the launch runs without
// LMCache (`host_kv_room`, one `lmcache_off`). Placement never refuses
// either for its pool.
#[test]
fn admission_shrinks_an_automatic_pool_to_the_room_left_or_runs_without_lmcache() {
    let lab = Lab::new(|_| {});
    // 1 GiB of engine host KV and a stated 3 GiB pool: 4 of the 8 GiB held.
    let first = lab.deploy("first", |c| {
        resources(c, "5GiB", "1GiB");
        c["lmcache_pool"] = json!("3GiB");
    });
    lab.start(&first, 100);
    // 3 GiB of room beside its own 1 GiB: the 4 GiB default shrinks to 3.
    let second = lab.deploy("second", |c| {
        resources(c, "5GiB", "1GiB");
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    let (_, context) = lab.start(&second, 200);
    let grant = lab
        .store
        .launch_lmcache_grant(&context.binding_id)
        .unwrap()
        .unwrap();
    assert_eq!(grant.pool_bytes, 3 * GIB);
    assert_eq!(
        lab.row::<i64>(
            "SELECT pool_shrunk_from FROM launch_lmcache WHERE binding_id=?1",
            &context.binding_id
        ),
        4 * GIB
    );
    let warning = "the LMCache pool (3 GiB) was reduced from 4 GiB to the host-KV room left on \
                   the host: raise host_kv_limit or set lmcache_pool";
    assert_eq!(
        instance_status(&lab, &second)["lmcache"]["warning"],
        warning
    );
    let short = lab.events("lmcache_pool_short", &second.deployment_id);
    assert_eq!(short.len(), 1, "{short:?}");
    assert_eq!(short[0]["detail"], warning);
    // Nothing left: the third runs without LMCache.
    let third = lab.deploy("third", |c| {
        resources(c, "5GiB", "0B");
        c.as_object_mut().unwrap().remove("lmcache_pool");
    });
    let (_, context) = lab.start(&third, 300);
    assert_eq!(
        planned(&lab, &context),
        PlannedLmcache::Off(LmcacheOff::new(LmcacheOffReason::HostKvRoom))
    );
    let off = lab.events("lmcache_off", &third.deployment_id);
    assert_eq!(off.len(), 1, "{off:?}");
    assert_eq!(off[0]["reason"], "host_kv_room");
    assert!(lab
        .events("lmcache_pool_short", &third.deployment_id)
        .is_empty());
}

// T45 (ADR 0034 §3a, owner rule of 2026-10-27): `lmcache: required` on a deep
// combination outside the qualified table is not refused: it runs LMCache
// with its server's ports leased, recorded uncertified with the combination
// named, `lmcache_uncertified` journaled once, and status shows `certified:
// false`. Under `lmcache: auto` the same combination still parks with
// LMCache off (`park_unqualified`). CPU only: not qualification.
#[test]
fn lmcache_required_outside_the_table_runs_uncertified() {
    let lab = Lab::new(|host| {
        host["resource_policy"]["devices"]["gpu0"]["product_name"] = json!("NVIDIA GB10");
    });
    let checkpoint = tempfile::tempdir().unwrap();
    std::fs::write(
        checkpoint.path().join("config.json"),
        json!({ "model_type": "qwen3" }).to_string(),
    )
    .unwrap();
    let fence = lab.deploy("required", |c| {
        c["residency"] = json!("deep");
        c["lmcache"] = json!("required");
        c["model"]["path"] = json!(checkpoint.path().to_str().unwrap());
    });
    let (_, context) = lab.start(&fence, 100);
    assert!(
        matches!(planned(&lab, &context), PlannedLmcache::On(_)),
        "{:?}",
        planned(&lab, &context)
    );
    let detail = "vLLM 0.32.0 / qwen3 / NVIDIA GB10 / deep is not in the qualified table";
    assert_eq!(
        lab.row::<String>(
            "SELECT uncertified FROM launch_lmcache WHERE binding_id=?1",
            &context.binding_id
        ),
        detail
    );
    let events = lab.events("lmcache_uncertified", &fence.deployment_id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["detail"], detail);
    assert_eq!(events[0]["binding_id"], json!(context.binding_id));
    let shown = instance_status(&lab, &fence)["lmcache"].clone();
    assert_eq!(shown["certified"], false);
    assert_eq!(shown["uncertified"], detail);

    let (lab, fence, _checkpoint) = deep_on_gb10("qwen3");
    let (_, context) = lab.start(&fence, 100);
    assert_eq!(planned(&lab, &context), unqualified("qwen3"));
    assert!(lab
        .events("lmcache_uncertified", &fence.deployment_id)
        .is_empty());
}

/// The Lab's host enrolled, declaring `capabilities`.
fn enroll(lab: &Lab, capabilities: &[&str]) {
    lab.store
        .conn
        .execute(
            "INSERT INTO enrolled_hosts(host_id,host_name,key_digest,revoked) VALUES('lab','lab','key',0)",
            [],
        )
        .unwrap();
    lab.store
        .conn
        .execute(
            "INSERT INTO host_versions VALUES('lab','0.1.6','supported','',?1,1)",
            [json!(capabilities).to_string()],
        )
        .unwrap();
}

/// What a start of instance 0 of `fence` on the enrolled `lab` would plan.
fn remote_plan(lab: &Lab, fence: &DeploymentFence) -> SizedPlan {
    let tx = lab.store.conn.unchecked_transaction().unwrap();
    let (_, e) =
        crate::checkpoint_digests::frozen_revision(&tx, &fence.deployment_id, fence.revision)
            .unwrap();
    sized_plan(&tx, &fence.deployment_id, fence.revision, 0, "lab", &e).unwrap()
}

// T45 (ADR 0034 §4): an enrolled host's checkpoint is not on the server's
// machine, so its automatic pool is sized from the KV bytes per token and
// the context that host reported with its sizing: the 4 GiB default, saying
// why, until it has; then one full 32,768-token context of Qwen3-4B, 8 GiB.
#[test]
fn a_remote_pool_uses_the_basis_its_host_reported() {
    let lab = Lab::new(|h| {
        h["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!(GB10_HOST_KV_LIMIT);
    });
    let checkpoint = qwen3_checkpoint();
    let fence = lab.deploy("remote", |c| {
        c.as_object_mut().unwrap().remove("lmcache_pool");
        c["model"]["path"] = json!(checkpoint.path().to_str().unwrap());
    });
    enroll(&lab, &[lc::CAPABILITY, lc::ENGINE_DRIVEN_CAPABILITY]);
    let sizing = remote_plan(&lab, &fence).sizing.unwrap();
    assert_eq!(
        (sizing.pool_bytes, sizing.source, sizing.unknown.as_deref()),
        (
            4 << 30,
            lc::PoolSource::Default,
            Some("the host has not reported the checkpoint's KV size yet")
        )
    );
    assert!(lab
        .store
        .record_checkpoint_weights(
            &lab.session,
            &fence.deployment_id,
            fence.revision,
            "lab",
            7,
            Some("qwen3"),
            Some(lc::PoolBasis {
                bytes_per_token: 147_456,
                context_tokens: 32_768,
            }),
            200,
        )
        .unwrap());
    let sized = remote_plan(&lab, &fence);
    let sizing = sized.sizing.unwrap();
    assert_eq!(
        (sizing.pool_bytes, sizing.source),
        (8 << 30, lc::PoolSource::Auto)
    );
    assert_eq!(
        sizing.basis_text(sized.model_type.as_deref()),
        "auto: one 32,768-token context of qwen3 at 144 KiB per token"
    );
}

// T45 (ADR 0034 §1, ADR 0017): a parking residency's LMCache is
// engine-driven, which a host from before ADR 0034 does not render: on an
// enrolled host that does not declare `lmcache_engine_driven`, a deep launch
// on a qualified combination keeps LMCache off (`host_capability_missing`);
// once the host declares it, the same launch plans LMCache on.
#[test]
fn a_host_without_engine_driven_transfer_keeps_a_deep_launch_off() {
    let (lab, fence, _checkpoint) = deep_on_gb10("qwen3");
    enroll(&lab, &[lc::CAPABILITY]);
    assert!(lab
        .store
        .record_checkpoint_weights(
            &lab.session,
            &fence.deployment_id,
            fence.revision,
            "lab",
            7,
            Some("qwen3"),
            None,
            200,
        )
        .unwrap());
    QUALIFIED_PARKING.set(QWEN3_ON_GB10);
    assert_eq!(
        remote_plan(&lab, &fence).plan.state,
        lc::LmcacheState::Off(LmcacheOff::with_detail(
            LmcacheOffReason::HostCapabilityMissing,
            "the host predates engine-driven transfer, which a parking residency needs",
        ))
    );
    lab.store
        .conn
        .execute(
            "UPDATE host_versions SET capabilities_json=?1 WHERE host_id='lab'",
            [json!([lc::CAPABILITY, lc::ENGINE_DRIVEN_CAPABILITY]).to_string()],
        )
        .unwrap();
    assert_eq!(remote_plan(&lab, &fence).plan.state, lc::LmcacheState::On);
    QUALIFIED_PARKING.set(lc::QUALIFIED_PARKING);
}

// T45 T14 T23 (#456, ADR 0033 §6, owner decision 2026-09-23): an unmeasured
// first start whose placeholder (15.5 GiB) fits the managed limit alone but
// not beside its LMCache charge (2.75 GiB) runs solo, the engine reserving
// the limit less that charge, so the pair is the whole limit. When even the
// steady footprint cannot fit beside the charge, the refusal names the
// limit, its setting and how much of the need is LMCache's.
#[test]
fn a_solo_first_start_leaves_its_lmcache_charge_room_under_the_limit() {
    use crate::ordinary_lifecycle::placement::StartScope;
    let unmeasured = |c: &mut Value| {
        c.as_object_mut().unwrap().remove("resources");
    };
    let digested = |lab: &Lab, fence: &DeploymentFence| {
        lab.store
            .record_checkpoint_measurement(
                &lab.session,
                &fence.deployment_id,
                fence.revision,
                "lab",
                &format!("sha256:{}", "a".repeat(64)),
                GIB,
                None,
                None,
                keystone_config::effective::DigestProvenance::Measured,
                None,
                None,
                None,
                None,
                50,
            )
            .unwrap();
    };
    let lab = Lab::new(|h| {
        h["resource_policy"]["domains"]["unified"]["managed_limit"] = json!("17.5GiB");
    });
    let a = lab.deploy("a", unmeasured);
    digested(&lab, &a);
    let (_, context) = lab.start(&a, 100);
    let grant = lab
        .store
        .launch_lmcache_grant(&context.binding_id)
        .unwrap()
        .unwrap();
    assert_eq!(grant.pool_bytes, GIB);
    assert_eq!(unified(&lab.footprint(&a)).0, 35 * GIB / 2);

    let lab = Lab::new(|h| {
        h["resource_policy"]["domains"]["unified"]["managed_limit"] = json!("16GiB");
    });
    let a = lab.deploy("a", unmeasured);
    digested(&lab, &a);
    match lab.store.accept_scoped_start_command(
        &lab.session,
        "principal",
        &a.deployment_id,
        StartScope::All,
        1,
        "start-a",
        100,
        100_100,
        None,
    ) {
        Err(LifecycleError::CapacityBeyondLimit(detail)) => assert_eq!(
            detail,
            "host lab needs 18.2 GiB of unified memory (2.8 GiB of it for LMCache), above its \
             whole 16.0 GiB limit (raise host.resource_policy.memory.system.managed_limit)"
        ),
        other => panic!("{other:?}"),
    }
}
