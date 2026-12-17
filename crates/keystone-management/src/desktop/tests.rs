use super::*;
use keystone_store::desktop_grants::DesktopScope;
use keystone_store::snapshot::{deployment_actions, instance_actions};
use serde_json::{json, Value};

const NOW: i64 = 1_800_000_000_000;
const ID: &str = "01M5E0MPXN61STKHGZ6BTEFVM3";
const CURSOR: &str = "01M5E0M1C4VQT1DXDZNMJ75NRN";
fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/design/fixtures/desktop-status")
}
// The fixtures describe the wire shape, not the release running this test.
fn expected_status(name: &str) -> Status {
    let mut expected: Status =
        serde_json::from_slice(&std::fs::read(fixtures().join(format!("{name}.json"))).unwrap())
            .unwrap();
    expected.controller.version = env!("CARGO_PKG_VERSION").into();
    expected
}
fn sample() -> MemoryObservation {
    MemoryObservation {
        domain: "system".into(),
        capacity_bytes: 32 << 30,
        available_bytes: 24 << 30,
        sampled_at_ms: NOW - 1000,
        outside_processes: None,
    }
}
fn host(id: &str, online: bool, source: &'static str, reserved: u64) -> HostInput {
    HostInput {
        id: id.into(),
        name: id.into(),
        connectivity: if online { "online" } else { "offline" }.into(),
        start_refusal_code: (!online).then_some("observation_stale"),
        domains: vec![DomainInput {
            id: "system".into(),
            kind: "unified".into(),
            sample: Some(sample()),
            source,
            reserved: Some(reserved),
            outside_use: None,
        }],
    }
}
fn source(state: &str) -> Snapshot {
    let f = keystone_testkit::fixture::fixture();
    keystone_testkit::fixture::managed(&f, "local-model");
    shaped(&f, state)
}
// The real snapshot of the fixture's one deployment, in the state under test.
fn shaped(f: &keystone_testkit::fixture::Fixture, state: &str) -> Snapshot {
    let mut snapshot = f.store.snapshot().unwrap();
    snapshot.cursor = keystone_store::events::EventCursor {
        incarnation: CURSOR.into(),
        sequence: 12,
    };
    let d = &mut snapshot.deployments[0];
    d.id = ID.into();
    d.name = "local-model".into();
    d.revision = "1".into();
    d.observed_state = state.into();
    d.latest_operation = None;
    d.instances.truncate(1);
    let i = &mut d.instances[0];
    i.index = 0;
    i.host_id = Some("desktop".into());
    i.observed_state = state.into();
    i.lifecycle = "active".into();
    i.latest_operation = None;
    i.last_error = None;
    i.actions = instance_actions(i);
    d.actions = deployment_actions(d);
    snapshot
}

// T59: fixed equivalent states, not fixture-supplied responses. This compares
// every field against the published examples, including action hints and nulls.
#[test]
fn projections_match_all_contract_fixtures() {
    for (name, state) in [
        ("nothing-deployed", "ready"),
        ("serving", "ready"),
        ("loading", "starting"),
        ("parked", "parked"),
        ("refused-start", "stopped"),
        ("failed-start", "failed"),
        ("host-offline", "ready"),
        ("unknown-state", "future_state"),
        ("observations-missing", "ready"),
    ] {
        let mut snapshot = source(state);
        let refusals = Refusals::default();
        let mut hosts = vec![host("desktop", true, "controller_observation", 6 << 30)];
        let role = if name == "host-offline" {
            "server"
        } else {
            "standalone"
        };
        match name {
            "nothing-deployed" => {
                snapshot.deployments.clear();
                hosts[0].domains[0].reserved = Some(0);
            }
            "loading" => {
                let op = LatestOperation {
                    id: "01M5E0PW0GTNAZM76H039K3YFY".into(),
                    kind: "initialize".into(),
                    state: "running".into(),
                    accepted_at_ms: Some(NOW - 2000),
                    error_code: None,
                    reason: None,
                    hint: None,
                    given_up: false,
                };
                snapshot.deployments[0].latest_operation = Some(op.clone());
                snapshot.deployments[0].instances[0].latest_operation = Some(op);
            }
            "refused-start" => {
                hosts[0].domains[0].reserved = Some(0);
                refusals.update(ID.into(), None, Some("capacity_blocked"));
            }
            "failed-start" => {
                hosts[0].domains[0].reserved = Some(0);
                let op = LatestOperation {
                    id: "01M5E0PW0GTNAZM76H039K3YFY".into(),
                    kind: "initialize".into(),
                    state: "failed".into(),
                    accepted_at_ms: Some(NOW - 2000),
                    error_code: Some("internal".into()),
                    reason: Some("/private/model: Bearer private-key must never escape".into()),
                    hint: None,
                    given_up: true,
                };
                snapshot.deployments[0].latest_operation = Some(op.clone());
                snapshot.deployments[0].instances[0].latest_operation = Some(op);
            }
            "host-offline" => {
                hosts[0].domains[0].source = "host_report";
                let mut offline = host("remote-host", false, "host_report", 6 << 30);
                offline.domains[0].sample.as_mut().unwrap().sampled_at_ms = NOW - 61000;
                hosts.push(offline);
            }
            "observations-missing" => hosts[0].domains[0].sample = None,
            _ => {}
        }
        let actual = project(&snapshot, role, hosts, &refusals, NOW, Credential::Admin);
        assert_eq!(actual, expected_status(name), "{name}");
        assert_safe(&serde_json::to_value(actual).unwrap());
    }
}

fn assert_safe(value: &Value) {
    const FORBIDDEN: &[&str] = &[
        "config",
        "configuration",
        "effective",
        "path",
        "model_store",
        "env",
        "environment",
        "engine_key",
        "api_key",
        "token",
        "credentials",
        "log",
        "logs",
        "engine_log",
        "log_tail",
        "outside_processes",
        "processes",
        "pid",
        "pids",
        "prompt",
        "messages",
        "request",
        "response",
        "content",
        "recorded_identities",
        "rendezvous",
    ];
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                assert!(!FORBIDDEN.contains(&key.as_str()), "forbidden key: {key}");
                assert_safe(value);
            }
        }
        Value::Array(array) => array.iter().for_each(assert_safe),
        Value::String(text) => {
            assert!(!text.contains(['/', '\\']), "path: {text}");
            assert!(
                !["Bearer ", "sk-", "hf_", "secret://", "BEGIN PRIVATE"]
                    .iter()
                    .any(|s| text.contains(s)),
                "key: {text}"
            );
            assert!(
                !text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|s| s.len() >= 32),
                "key-like value: {text}"
            );
        }
        _ => {}
    }
}

// T59: traverse the JSON, including hostile labels and diagnostics, not just
// a top-level denylist. The allowlist never serializes source configuration.
#[test]
fn excluded_data_cannot_escape_even_through_labels_or_reasons() {
    for unsafe_name in [
        "/private/model",
        "C:\\models\\private",
        "sk-abcdefghijklmnopqrstuvwxyz0123456789",
        "Bearer private-token",
    ] {
        let mut snapshot = source("failed");
        snapshot.deployments[0].name = unsafe_name.into();
        snapshot.deployments[0].operator_action = Some(unsafe_name.into());
        snapshot.deployments[0].instances[0].last_error = Some(unsafe_name.into());
        let mut h = host(unsafe_name, true, "controller_observation", 0);
        h.domains[0].sample.as_mut().unwrap().outside_processes =
            Some(keystone_domain::resources::OutsideProcesses {
                processes: vec![keystone_domain::resources::OutsideProcess {
                    pid: 4_294_967_291,
                    name: Some(unsafe_name.into()),
                    bytes: 1,
                    keystone_state_dir: Some(unsafe_name.into()),
                    other_keystone: true,
                }],
                remainder: None,
                complete: true,
            });
        let value = serde_json::to_value(project(
            &snapshot,
            "standalone",
            vec![h],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        ))
        .unwrap();
        assert_safe(&value);
        assert!(!value.to_string().contains("4294967291"));
        assert!(!value.to_string().contains(unsafe_name));
    }
}

// T59: a unified physical pool is one row. Invalid/missing samples do not
// become zeros; known zero reservations remain separate from observation.
#[test]
fn memory_domains_are_separate_and_unknown_is_unavailable() {
    let s = source("ready");
    let value = project(
        &s,
        "standalone",
        vec![host("desktop", true, "controller_observation", 0)],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert_eq!(value.hosts[0].domains.len(), 1);
    assert_eq!(value.hosts[0].domains[0].kind, "unified");
    assert_eq!(value.hosts[0].domains[0].in_use_bytes, Some(8 << 30));
    for sample in [
        None,
        Some(MemoryObservation {
            capacity_bytes: 0,
            ..sample()
        }),
        Some(MemoryObservation {
            available_bytes: -1,
            ..sample()
        }),
        Some(MemoryObservation {
            available_bytes: 33 << 30,
            ..sample()
        }),
        Some(MemoryObservation {
            sampled_at_ms: 0,
            ..sample()
        }),
    ] {
        let d = domain(
            DomainInput {
                id: "system".into(),
                kind: "unified".into(),
                sample,
                source: "controller_observation",
                reserved: Some(0),
                outside_use: Some(123),
            },
            NOW,
        );
        assert_eq!(d.status, "unavailable");
        assert_eq!(d.free_bytes, None);
        assert_eq!(d.capacity_bytes, None);
        assert_eq!(d.in_use_bytes, None);
        assert_eq!(d.reserved_bytes, Some(0));
        assert_eq!(d.observation.age_ms, None);
        assert_eq!(d.outside_use.status, "unavailable");
        assert_eq!(d.outside_use.bytes, None);
    }
    // A clock adjustment can put a retained sample just ahead of collection.
    // It remains known evidence, with the ADR's nonnegative display age.
    let mut h = host("desktop", true, "controller_observation", 0);
    h.domains[0].sample.as_mut().unwrap().sampled_at_ms = NOW + 1;
    let value = project(
        &s,
        "standalone",
        vec![h],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert_eq!(value.hosts[0].domains[0].status, "available");
    assert_eq!(value.hosts[0].domains[0].observation.age_ms, Some(0));
}

// T59: unknown additive state strings deserialize; unknown states never
// inherit known-state action authority. P2 watch support is explicit.
#[test]
fn versions_unknown_states_and_watch_examples_are_explicit() {
    let value: Status =
        serde_json::from_slice(&std::fs::read(fixtures().join("unknown-state.json")).unwrap())
            .unwrap();
    assert_eq!(value.schema_version, 1);
    assert_eq!(value.api_version, "1");
    assert_eq!(value.capabilities.projection_version, 1);
    assert!(value.capabilities.cached_only);
    assert!(value.capabilities.watch);
    assert!(value.deployments[0].actions.iter().all(|a| !a.allowed));
    let known = ["snapshot", "status", "resync", "disconnected", "heartbeat"];
    for kind in known {
        let v: Value = serde_json::from_slice(
            &std::fs::read(fixtures().join(format!("watch-{kind}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["kind"], kind);
        assert!(v["cursor"].is_string());
        assert!(v["collected_at_ms"].is_i64());
        if let Some(status) = v.get("status") {
            let status: Status = serde_json::from_value(status.clone()).unwrap();
            assert!(status.capabilities.watch);
            assert_eq!(status.cursor, v["cursor"]);
        }
        assert_safe(&v);
    }
    let mut additive = serde_json::to_value(value).unwrap();
    additive["future_field"] = json!({"new":true});
    assert!(serde_json::from_value::<Status>(additive).is_ok());
}

// T59: refusing an action retains state; a later accepted intent clears the
// ephemeral refusal, including instance refusals on a deployment-wide action.
#[test]
fn refusal_lifetime_is_bounded_to_the_last_intent() {
    let r = Refusals::default();
    r.update(ID.into(), None, Some("capacity_blocked"));
    r.update(ID.into(), Some(0), Some("host_ineligible"));
    let first = project(
        &source("stopped"),
        "standalone",
        vec![],
        &r,
        NOW,
        Credential::Admin,
    );
    assert_eq!(first.deployments[0].state, "stopped");
    assert_eq!(
        first.deployments[0].last_problem.as_ref().unwrap().code,
        "capacity_blocked"
    );
    r.update(ID.into(), None, None);
    let next = project(
        &source("stopped"),
        "standalone",
        vec![],
        &r,
        NOW,
        Credential::Admin,
    );
    assert!(next.deployments[0].last_problem.is_none());
    assert!(next.deployments[0].instances[0].last_problem.is_none());
}

// T59/T60: the ADR's exact full JSON examples are the published fixtures, not
// drifting illustrative payloads.
#[test]
fn decision_record_examples_match_the_contract_files() {
    let adr = include_str!("../../../../docs/design/adr/0046-desktop-status.md");
    let blocks: Vec<_> = adr
        .split("```json\n")
        .skip(1)
        .map(|part| part.split("\n```").next().unwrap())
        .collect();
    let projection: Value = serde_json::from_str(blocks[0]).unwrap();
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(fixtures().join("serving.json")).unwrap()).unwrap();
    assert_eq!(projection, fixture);
    for record in blocks[1]
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
    {
        let name = format!("watch-{}.json", record["kind"].as_str().unwrap());
        let fixture: Value =
            serde_json::from_slice(&std::fs::read(fixtures().join(name)).unwrap()).unwrap();
        assert_eq!(record, fixture);
    }
}

// T59: the only engine/API labels come from typed decoded revision metadata.
#[test]
fn revision_summaries_cover_every_closed_label_without_guessing() {
    use keystone_config::effective::DeploymentApi;
    let mut snapshot = source("stopped");
    assert_eq!(
        snapshot.deployments[0].revision_summary,
        Some((Engine::Vllm, DeploymentApi::Chat))
    );
    for (engine, expected) in [
        (Engine::Vllm, "vllm"),
        (Engine::Sglang, "sglang"),
        (Engine::Tensorfold, "tensorfold"),
        (Engine::Llamacpp, "llamacpp"),
        (Engine::Custom, "custom"),
    ] {
        for (api, expected_api) in [
            (DeploymentApi::Chat, "chat"),
            (DeploymentApi::Embeddings, "embeddings"),
            (DeploymentApi::Decisions, "decisions"),
            (DeploymentApi::Extractions, "extractions"),
        ] {
            snapshot.deployments[0].revision_summary = Some((engine, api));
            let value = project(
                &snapshot,
                "standalone",
                vec![],
                &Refusals::default(),
                NOW,
                Credential::Admin,
            );
            assert_eq!(value.deployments[0].engine_kind, expected);
            assert_eq!(value.deployments[0].api, expected_api);
            assert_safe(&serde_json::to_value(value).unwrap());
        }
    }
    snapshot.deployments[0].revision_summary = None;
    // The old API field defaults to chat on bad data; it is not a fallback.
    snapshot.deployments[0].api = DeploymentApi::Chat;
    let value = project(
        &snapshot,
        "standalone",
        vec![],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert_eq!(value.deployments[0].engine_kind, "unavailable");
    assert_eq!(value.deployments[0].api, "unavailable");
    assert_safe(&serde_json::to_value(value).unwrap());
}

// T59: a partial/raw enum, a bad normalized revision, or no current revision
// must never masquerade as a known engine or as the historical chat default.
#[test]
fn invalid_or_missing_current_frozen_revision_is_unavailable() {
    let f = keystone_testkit::fixture::fixture();
    keystone_testkit::fixture::managed(&f, "local-model");
    for raw in [
        "not-json",
        r#"{"profile":{"engine":"vllm"},"api":"chat"}"#,
        r#"{"profile":{"engine":"/private/engine"},"api":"secret://api"}"#,
    ] {
        f.sql
            .execute("UPDATE effective_revisions SET effective_json=?1", [raw])
            .unwrap();
        let snapshot = f.store.snapshot().unwrap();
        let value = project(
            &snapshot,
            "standalone",
            vec![],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        assert_eq!(value.deployments[0].engine_kind, "unavailable");
        assert_eq!(value.deployments[0].api, "unavailable");
        assert_safe(&serde_json::to_value(value).unwrap());
    }
    // Simulate an absent historical revision without weakening production
    // referential integrity; the independent fixture writer creates corruption.
    f.sql
        .execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM effective_revisions;")
        .unwrap();
    let value = project(
        &f.store.snapshot().unwrap(),
        "standalone",
        vec![],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert_eq!(value.deployments[0].engine_kind, "unavailable");
    assert_eq!(value.deployments[0].api, "unavailable");
}

// T59: queued acceptance, not first dispatch or collection, starts elapsed time.
#[test]
fn operation_start_uses_only_durable_acceptance_even_while_queued() {
    let mut snapshot = source("queued");
    for time in [Some(NOW - 123_456), None, Some(0), Some(-1)] {
        for state in ["pending", "running"] {
            let op = LatestOperation {
                id: ID.into(),
                kind: "initialize".into(),
                state: state.into(),
                accepted_at_ms: time,
                error_code: None,
                reason: None,
                hint: None,
                given_up: false,
            };
            snapshot.deployments[0].latest_operation = Some(op.clone());
            snapshot.deployments[0].instances[0].latest_operation = Some(op);
            let value = project(
                &snapshot,
                "standalone",
                vec![],
                &Refusals::default(),
                NOW,
                Credential::Admin,
            );
            assert_eq!(
                value.deployments[0]
                    .operation
                    .as_ref()
                    .unwrap()
                    .started_at_ms,
                time
            );
            assert_eq!(
                value.deployments[0].instances[0]
                    .operation
                    .as_ref()
                    .unwrap()
                    .started_at_ms,
                time
            );
            assert_safe(&serde_json::to_value(value).unwrap());
        }
    }
    for state in ["succeeded", "failed", "cancelled", "future_operation"] {
        snapshot.deployments[0]
            .latest_operation
            .as_mut()
            .unwrap()
            .state = state.into();
        let value = project(
            &snapshot,
            "standalone",
            vec![],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        assert!(value.deployments[0].operation.is_none());
    }
    let op = snapshot.deployments[0].latest_operation.as_mut().unwrap();
    op.state = "pending".into();
    op.given_up = true;
    assert!(project(
        &snapshot,
        "standalone",
        vec![],
        &Refusals::default(),
        NOW,
        Credential::Admin
    )
    .deployments[0]
        .operation
        .is_none());
}

fn healthy_session() -> HostSessionView {
    HostSessionView {
        host_id: "desktop".into(),
        session_id: ID.into(),
        online: true,
        reconciled: true,
        eligible: true,
        drain_pending: false,
        unresponsive: false,
        binary_version: "0.2.0".into(),
        compatibility: "supported",
        compatibility_reason: "/private/host must not escape".into(),
        capabilities: vec![],
        capabilities_missing: vec![],
        domains: vec![],
        profiles: vec![],
        member_savers: vec![],
        group: None,
        memory_warnings: vec![],
        tracing: None,
    }
}

// T59: the closed code explains existing eligibility; it does not admit starts.
#[test]
fn host_eligibility_labels_obey_the_contract_precedence() {
    let mut session = healthy_session();
    assert_eq!(start_refusal(false, Some(&session), false), None);
    session.compatibility = "upgrade_recommended";
    assert_eq!(start_refusal(false, Some(&session), false), None);
    session.eligible = false;
    assert_eq!(
        start_refusal(false, Some(&session), false),
        Some("host_ineligible")
    );
    session.compatibility = "upgrade_required";
    assert_eq!(
        start_refusal(false, Some(&session), false),
        Some("host_upgrade_required")
    );
    session.drain_pending = true;
    assert_eq!(
        start_refusal(false, Some(&session), false),
        Some("host_policy_denied")
    );
    session.reconciled = false;
    assert_eq!(
        start_refusal(false, Some(&session), true),
        Some("reconciliation_required")
    );
    session.unresponsive = true;
    assert_eq!(
        start_refusal(false, Some(&session), true),
        Some("observation_stale")
    );
    session.online = false;
    assert_eq!(
        start_refusal(false, Some(&session), true),
        Some("observation_stale")
    );
    assert_eq!(
        start_refusal(true, Some(&session), true),
        Some("host_policy_denied")
    );
    assert_eq!(start_refusal(true, None, true), Some("host_policy_denied"));
    assert_eq!(start_refusal(false, None, true), Some("observation_stale"));
    assert_eq!(
        start_refusal(false, Some(&healthy_session()), true),
        Some("host_policy_denied")
    );
    for code in [
        None,
        Some("observation_stale"),
        Some("reconciliation_required"),
        Some("host_policy_denied"),
        Some("host_upgrade_required"),
        Some("host_ineligible"),
    ] {
        let mut h = host("desktop", true, "host_report", 0);
        h.start_refusal_code = code;
        let value = project(
            &source("stopped"),
            "server",
            vec![h],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        assert_eq!(value.hosts[0].eligible_for_start, code.is_none());
        assert_eq!(value.hosts[0].start_refusal_code.as_deref(), code);
        assert_safe(&serde_json::to_value(value).unwrap());
    }
}

// T59: consume only the cache's scalar, never the identity-bearing process list.
#[test]
fn outside_use_distinguishes_known_zero_missing_and_same_sample_unavailability() {
    for (bytes, expected) in [
        (None, "unavailable"),
        (Some(0), "available"),
        (Some(789), "available"),
    ] {
        let mut h = host("desktop", true, "controller_observation", 0);
        h.domains[0].outside_use = bytes;
        let value = project(
            &source("ready"),
            "standalone",
            vec![h],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        let domain = &value.hosts[0].domains[0];
        assert_eq!(domain.outside_use.status, expected);
        assert_eq!(domain.outside_use.bytes, bytes);
        assert_eq!(domain.observation.age_ms, Some(1000));
        assert_safe(&serde_json::to_value(value).unwrap());
    }
    let mut h = host("desktop", true, "controller_observation", 0);
    h.domains[0].sample = None;
    h.domains[0].outside_use = Some(789);
    let value = project(
        &source("ready"),
        "standalone",
        vec![h],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert_eq!(value.hosts[0].domains[0].outside_use.status, "unavailable");
    assert_eq!(value.hosts[0].domains[0].outside_use.bytes, None);
}

// T59: the identity is the persisted event incarnation, independent of names,
// credentials, event retention and the coordinator's process session.
#[test]
fn installation_identity_survives_restart_retention_and_admin_rotation() {
    use crate::{ui_sessions::SessionVerifier, ManagementCredentials};
    use keystone_store::Store;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite3");
    let identity = |store: &Store| {
        let snapshot = store.snapshot().unwrap();
        let value = project(
            &snapshot,
            "standalone",
            vec![],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        assert_eq!(
            value.controller.installation_id,
            snapshot.cursor.incarnation
        );
        assert_safe(&serde_json::to_value(&value).unwrap());
        value.controller.installation_id
    };
    let store = Store::open(&path).unwrap();
    let original = identity(&store);
    assert!(original.parse::<ulid::Ulid>().is_ok());
    drop(store);
    let store = Store::open(&path).unwrap();
    store.begin_coordinator_session().unwrap();
    assert_eq!(identity(&store), original);
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "INSERT INTO management_events(recorded_at_ms,kind,payload_json)
             VALUES(1,'fixture','{}');
             DELETE FROM management_events;
             UPDATE event_meta SET retained_after=1;",
        )
        .unwrap();
    assert_eq!(identity(&store), original);
    for admin in [
        "first-admin-credential-012345678901234567890",
        "rotated-admin-credential-012345678901234567890",
    ] {
        let verifier = SessionVerifier::open(
            ManagementCredentials::from_trusted_resolver(
                admin,
                "inference-credential-012345678901234567890",
            )
            .unwrap(),
            Store::open(&path).unwrap(),
        )
        .unwrap();
        assert_eq!(identity(&store), original);
        drop(verifier);
    }
    // Identical host/display names cannot couple independent installations.
    let independent = Store::open(&dir.path().join("independent.sqlite3")).unwrap();
    assert_ne!(identity(&independent), original);
    drop(writer);
    drop(store);
    std::fs::remove_file(&path).unwrap();
    let reinitialized = Store::open(&path).unwrap();
    assert_ne!(identity(&reinitialized), original);
}

// T59: harmless-looking process names are just as forbidden as paths, keys
// and PIDs. Even a hostile raw list cannot override the qualified cache scalar.
#[test]
fn outside_process_names_pids_and_counts_never_escape_the_projection() {
    let mut h = host("desktop", true, "controller_observation", 0);
    h.domains[0].outside_use = Some(30);
    h.domains[0].sample.as_mut().unwrap().outside_processes =
        Some(keystone_domain::resources::OutsideProcesses {
            complete: true,
            processes: vec![keystone_domain::resources::OutsideProcess {
                pid: 4_294_967_291,
                name: Some("outside-holder-canary".into()),
                bytes: 999,
                keystone_state_dir: Some("/private/outside-state".into()),
                other_keystone: true,
            }],
            remainder: Some(keystone_domain::resources::OutsideProcessRemainder {
                count: 31,
                bytes: 7,
            }),
        });
    let value = serde_json::to_value(project(
        &source("ready"),
        "standalone",
        vec![h],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    ))
    .unwrap();
    assert_eq!(value["hosts"][0]["domains"][0]["outside_use"]["bytes"], 30);
    assert_safe(&value);
    let text = value.to_string();
    for excluded in [
        "outside-holder-canary",
        "4294967291",
        "/private/outside-state",
        "\"count\"",
        "\"remainder\"",
    ] {
        assert!(!text.contains(excluded), "{excluded}");
    }
}

// ADR 0046 L2: a refusal is retained only for a deployment, and an instance,
// the projection lists; an invented identifier is never recorded.
#[test]
fn refusals_are_recorded_only_for_listed_deployments() {
    let f = keystone_testkit::fixture::fixture();
    let fence = keystone_testkit::fixture::managed(&f, "local-model");
    let id = fence.deployment_id.as_str();
    let listed = f.store.snapshot().unwrap();
    assert_eq!(listed.deployments.len(), 1);
    assert!(super::on_record(&f.store, id, None));
    for instance in &listed.deployments[0].instances {
        assert!(super::on_record(&f.store, id, Some(instance.index)));
    }
    assert!(!super::on_record(&f.store, id, Some(63)));
    let invented = ulid::Ulid::new().to_string();
    assert!(!super::on_record(&f.store, &invented, None));
    assert!(!super::on_record(&f.store, &invented, Some(0)));
    for code in [
        "desktop_scope_refused",
        "invalid_request",
        "unauthenticated",
        "queue_full",
        "not_found",
        "deployment_already_running",
        "unsupported_capability",
    ] {
        assert!(super::about_the_request(code), "{code}");
    }
    for code in ["revision_conflict", "capacity_blocked", "host_ineligible"] {
        assert!(!super::about_the_request(code), "{code}");
    }
}

// T61 / ADR 0046: state hints survive read scope; only deployments get Delete.
#[test]
fn t61_delete_hints_match_snapshot_for_every_state_and_credential() {
    for state in [
        "ready",
        "parked",
        "stopped",
        "failed",
        "starting",
        "waking",
        "queued",
        "parking",
        "stopping",
        "uncertain",
        "reconciling",
        "future_state",
    ] {
        let snapshot = source(state);
        let delete = snapshot.deployments[0]
            .actions
            .iter()
            .find(|hint| hint.action == HintedAction::Delete)
            .unwrap();
        let expected = if known(state) {
            delete
                .refusal
                .map(|refusal| crate::action_hints::code(HintedAction::Delete, refusal))
        } else {
            Some("reconciliation_required")
        };
        for credential in [Credential::Grant(DesktopScope::Read), Credential::Admin] {
            let status = project(
                &snapshot,
                "standalone",
                vec![host("desktop", true, "controller_observation", 0)],
                &Refusals::default(),
                NOW,
                credential,
            );
            let deployment = &status.deployments[0];
            let hint = deployment
                .actions
                .iter()
                .find(|hint| hint.action == "delete")
                .unwrap();
            assert_eq!(hint.allowed, expected.is_none(), "{state}");
            assert_eq!(
                hint.refusal.as_ref().map(|problem| problem.code.as_str()),
                expected
            );
            assert!(deployment
                .instances
                .iter()
                .all(|instance| instance.actions.iter().all(|hint| hint.action != "delete")));
        }
    }
}

// T61 / ADR 0046: old or missing memory blocks only Start/Wake, not controls
// that release memory. Capability authority remains independent of freshness.
#[test]
fn t61_stale_memory_only_blocks_start_or_wake_hints() {
    for state in ["ready", "parked", "stopped", "failed"] {
        let mut snapshot = source(state);
        snapshot.deployments[0].admission_enabled = false;
        snapshot.deployments[0].dispatch_enabled = false;
        snapshot.deployments[0].actions = deployment_actions(&snapshot.deployments[0]);
        let project_host = |h| {
            project(
                &snapshot,
                "server",
                vec![h],
                &Refusals::default(),
                NOW,
                Credential::Admin,
            )
        };
        let fresh = project_host(host("desktop", true, "controller_observation", 0));
        for missing in [false, true] {
            let mut h = host("desktop", true, "controller_observation", 0);
            if missing {
                h.domains[0].sample = None;
            } else {
                h.domains[0].sample.as_mut().unwrap().sampled_at_ms = NOW - 30_001;
            }
            let stale = project_host(h);
            assert_eq!(fresh.capabilities, stale.capabilities);
            for action in ["park", "stop", "delete"] {
                let find = |status: &Status| {
                    status.deployments[0]
                        .actions
                        .iter()
                        .find(|hint| hint.action == action)
                        .unwrap()
                        .clone()
                };
                assert_eq!(find(&fresh), find(&stale), "{state} {action}");
            }
            if fresh.deployments[0].actions[0].allowed {
                let start = &stale.deployments[0].actions[0];
                assert!(!start.allowed);
                assert_eq!(start.refusal.as_ref().unwrap().code, "observation_stale");
                let start = &stale.deployments[0].instances[0].actions[0];
                assert!(!start.allowed);
                assert_eq!(start.refusal.as_ref().unwrap().code, "observation_stale");
            }
        }
    }
}

// T61 / ADR 0046: manage retains the closed, payload-safe projection shape.
#[test]
fn t61_manage_projection_matches_contract_fixture() {
    let status = project(
        &source("ready"),
        "standalone",
        vec![host("desktop", true, "controller_observation", 6 << 30)],
        &Refusals::default(),
        NOW,
        Credential::Grant(DesktopScope::Manage),
    );
    assert_eq!(status, expected_status("manage"));
    assert_safe(&serde_json::to_value(status).unwrap());
}

// T61 / ADR 0046: a server's Start hint needs a report no older than 30
// seconds (the endpoint included). A standalone role's admission takes its own
// reading before memory admission, so a retained reading's age, however old,
// does not hold Start back there; a reading never obtained, an offline host,
// a missing placement and unknown domain kinds never enable Start.
#[test]
fn t61_start_hints_follow_each_roles_admission_evidence() {
    let snapshot = source("parked");
    for (age, online, kind, standalone, server) in [
        (30_000, true, "unified", true, true),
        (30_001, true, "unified", true, false),
        (3_600_000, true, "unified", true, false),
        (3_600_000, true, "host_ram", true, false),
        (3_600_000, true, "discrete_gpu", true, false),
        (1_000, false, "unified", false, false),
        (1_000, true, "future_domain", false, false),
    ] {
        for (role, allowed) in [("standalone", standalone), ("server", server)] {
            let mut h = host("desktop", online, "controller_observation", 0);
            h.domains[0].kind = kind.into();
            h.domains[0].sample.as_mut().unwrap().sampled_at_ms = NOW - age;
            let status = project(
                &snapshot,
                role,
                vec![h],
                &Refusals::default(),
                NOW,
                Credential::Admin,
            );
            assert_eq!(
                status.deployments[0].actions[0].allowed, allowed,
                "{role} {kind} {age} online={online}"
            );
            if !allowed {
                assert_eq!(
                    status.deployments[0].actions[0]
                        .refusal
                        .as_ref()
                        .unwrap()
                        .code,
                    "observation_stale"
                );
            }
        }
    }
    // A reading that was never obtained is unproven on either role.
    for role in ["standalone", "server"] {
        let mut h = host("desktop", true, "controller_observation", 0);
        h.domains[0].sample = None;
        let status = project(
            &snapshot,
            role,
            vec![h],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        assert!(!status.deployments[0].actions[0].allowed, "{role}");
    }
    let status = project(
        &snapshot,
        "standalone",
        vec![],
        &Refusals::default(),
        NOW,
        Credential::Admin,
    );
    assert!(!status.deployments[0].actions[0].allowed);
}

// T61 / ADR 0046: the lifecycle CLI and status share the same static vocabulary.
#[test]
fn t61_public_refusals_return_static_canonical_codes_and_fixed_words() {
    let dynamic = String::from("delete_requires_cleanup");
    assert_eq!(
        public_refusal(&dynamic),
        Some((
            "delete_requires_cleanup",
            "The model is still running or still being stopped.",
            "Stop the model, or use Stop and delete, and wait until it shows stopped.",
        ))
    );
    assert!(public_refusal("desktop_grant_limit").is_some());
    assert!(public_refusal("future_refusal").is_none());
}

// ADR 0046 P4 / T61: a read says which credential made it and, for a grant,
// its scope, rather than leaving a consumer to infer them from the verbs: a
// session and a manage grant may send the same four.
#[test]
fn t61_capabilities_name_the_credential_and_scope_they_were_read_with() {
    let verbs = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let all = ["start", "park", "stop", "delete"];
    for (credential, kind, scope, actions) in [
        (Credential::Admin, "admin", None, verbs(&all)),
        (Credential::Session, "session", None, verbs(&all)),
        (
            Credential::Grant(DesktopScope::Read),
            "desktop_grant",
            Some("read"),
            verbs(&[]),
        ),
        (
            Credential::Grant(DesktopScope::Operate),
            "desktop_grant",
            Some("operate"),
            verbs(&["start", "park", "stop"]),
        ),
        (
            Credential::Grant(DesktopScope::Manage),
            "desktop_grant",
            Some("manage"),
            verbs(&all),
        ),
    ] {
        let status = project(
            &source("ready"),
            "standalone",
            vec![host("desktop", true, "controller_observation", 0)],
            &Refusals::default(),
            NOW,
            credential,
        );
        let capabilities = &status.capabilities;
        assert!(capabilities.desktop_grants);
        assert_eq!(capabilities.credential_kind, kind);
        assert_eq!(capabilities.grant_scope.as_deref(), scope);
        assert_eq!(capabilities.actions, actions);
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["capabilities"]["desktop_grants"], true);
        assert_eq!(value["capabilities"]["credential_kind"], kind);
        assert_eq!(
            value["capabilities"]["grant_scope"],
            scope.map_or(Value::Null, Value::from)
        );
    }
}

// ADR 0046 P4: the additions are optional on the wire. Missing credential
// metadata cannot establish identity or grant support. A kind, scope, verb or
// field a future role adds is read as unknown, never as a failure.
#[test]
fn t61_capability_additions_default_when_missing_and_tolerate_future_values() {
    let mut legacy: Value =
        serde_json::from_slice(&std::fs::read(fixtures().join("serving.json")).unwrap()).unwrap();
    let capabilities = legacy["capabilities"].as_object_mut().unwrap();
    for key in ["desktop_grants", "credential_kind", "grant_scope"] {
        assert!(capabilities.remove(key).is_some(), "{key}");
    }
    let status: Status = serde_json::from_value(legacy.clone()).unwrap();
    assert!(!status.capabilities.desktop_grants);
    assert_eq!(status.capabilities.credential_kind, "unknown");
    assert_eq!(status.capabilities.grant_scope, None);
    for kind in ["watch-snapshot", "watch-status"] {
        let mut record: Value = serde_json::from_slice(
            &std::fs::read(fixtures().join(format!("{kind}.json"))).unwrap(),
        )
        .unwrap();
        let capabilities = record["status"]["capabilities"].as_object_mut().unwrap();
        for key in ["desktop_grants", "credential_kind", "grant_scope"] {
            assert!(capabilities.remove(key).is_some(), "{kind}: {key}");
        }
        let status: Status = serde_json::from_value(record["status"].take()).unwrap();
        assert!(!status.capabilities.desktop_grants, "{kind}");
        assert_eq!(status.capabilities.credential_kind, "unknown", "{kind}");
        assert!(status.capabilities.grant_scope.is_none(), "{kind}");
    }
    legacy["capabilities"]["desktop_grants"] = json!(true);
    legacy["capabilities"]["credential_kind"] = json!("future_kind");
    legacy["capabilities"]["grant_scope"] = json!("future_scope");
    legacy["capabilities"]["actions"] = json!(["start", "future_verb"]);
    legacy["capabilities"]["future_field"] = json!({"new": true});
    let status: Status = serde_json::from_value(legacy).unwrap();
    assert_eq!(status.capabilities.credential_kind, "future_kind");
    assert_eq!(
        status.capabilities.grant_scope.as_deref(),
        Some("future_scope")
    );
    assert_eq!(status.capabilities.actions, ["start", "future_verb"]);
}

// ADR 0046 / T61: Park is offered only where `park deployment` would accept
// it, from the current revision's resolved residency and the host's deep-park
// policy, and in the handler's own order: for a `restart_only` revision a state
// refusal comes first, then the engine's inability to park.
#[test]
fn t61_park_hint_follows_the_revisions_residency_in_the_handlers_order() {
    use keystone_store::snapshot::RevisionParks;
    let park = |snapshot: &Snapshot| {
        let status = project(
            snapshot,
            "standalone",
            vec![host("desktop", true, "controller_observation", 0)],
            &Refusals::default(),
            NOW,
            Credential::Admin,
        );
        let deployment = status.deployments.into_iter().next().unwrap();
        let stop = deployment
            .actions
            .iter()
            .find(|hint| hint.action == "stop")
            .unwrap()
            .allowed;
        let park = deployment
            .actions
            .into_iter()
            .find(|hint| hint.action == "park")
            .unwrap();
        (
            park.allowed,
            park.refusal.map(|problem| (problem.code, problem.reason)),
            stop,
        )
    };
    let unsupported = |refusal: Option<(String, String)>| {
        let (code, reason) = refusal.unwrap();
        assert_eq!(code, "unsupported_capability");
        assert_eq!(reason, "This Keystone role or host cannot do that.");
    };
    // A parking revision: the instance's state alone decides.
    let parking = source("ready");
    assert_eq!(
        parking.deployments[0].revision_parks,
        Some(RevisionParks::Engine)
    );
    assert_eq!(park(&parking), (true, None, true));
    let (allowed, refusal, _) = park(&source("stopped"));
    assert!(!allowed);
    assert_eq!(refusal.unwrap().0, "lifecycle_conflict");

    // `restart_only`, as the real store resolves a revision that says so.
    let f = keystone_testkit::fixture::fixture();
    keystone_testkit::fixture::managed_edit(&f, "local-model", |deployment, _| {
        deployment["residency"] = json!("restart_only");
    });
    let ready = shaped(&f, "ready");
    assert_eq!(
        ready.deployments[0].revision_parks,
        Some(RevisionParks::RestartOnly)
    );
    let (allowed, refusal, stop) = park(&ready);
    assert!(!allowed && stop, "an unsupported Park leaves Stop");
    unsupported(refusal);
    // Until an instance is ready the handler answers with the state, not the engine.
    for (state, code) in [
        ("stopped", "lifecycle_conflict"),
        ("future_state", "reconciliation_required"),
    ] {
        let (allowed, refusal, _) = park(&shaped(&f, state));
        assert!(!allowed, "{state}");
        assert_eq!(refusal.unwrap().0, code, "{state}");
    }

    // A revision that never parks, or does not decode, is refused first.
    for revision in [Some(RevisionParks::Never), None] {
        for state in ["ready", "stopped", "parked"] {
            let mut snapshot = source(state);
            snapshot.deployments[0].revision_parks = revision;
            let (allowed, refusal, _) = park(&snapshot);
            assert!(!allowed, "{revision:?} {state}");
            unsupported(refusal);
        }
    }
}

// ADR 0046 / T61: a grant hears the same closed code the administrator does for
// every lifecycle refusal the handlers can give, in the projection's fixed
// words. Nothing falls back to a generic text, or to `internal`.
#[tokio::test]
async fn t61_every_lifecycle_refusal_keeps_its_code_and_fixed_words_for_a_grant() {
    use crate::configuration::ConfigurationFailure as F;
    let refusals = [
        F::InvalidRequest,
        F::InvalidConfig,
        F::InvalidConfigReason {
            path: "p".into(),
            reason: "/private/path secret".into(),
        },
        F::BodyTooLarge,
        F::QueueFull,
        F::DeadlineExceeded,
        F::Unsupported,
        F::DesktopScopeRefused,
        F::NotFound,
        F::RevisionConflict,
        F::IdempotencyConflict,
        F::RouteConflict,
        F::AlreadyRunning,
        F::RuntimeRetained,
        F::DeleteRequiresCleanup,
        F::ReconciliationRequired,
        F::HostPolicyDenied,
        F::CapacityBlocked,
        F::CapacityBlockedBecause("/private/path secret".into()),
        F::HostIneligible("/private/path secret".into()),
        F::ProfileNotPublished {
            profile: "/private/path".into(),
            hosts: vec![],
        },
        F::StartupRequiresEmptyHost,
        F::SwitchFailed,
        F::StillStopping,
        F::LifecycleConflict,
        F::LifecycleStateChanged,
        F::CheckpointDigestPending,
        F::CheckpointMismatch,
        F::CheckpointUnusable("/private/path secret".into()),
        F::ModelSourcePending,
        F::ModelSourceFailed,
        F::Internal,
    ];
    for refusal in refusals {
        let admin = refusal.clone().response();
        let status = admin.status();
        let admin: Value =
            serde_json::from_slice(&to_bytes(admin.into_body(), 1 << 20).await.unwrap()).unwrap();
        let code = admin["error"]["code"].as_str().unwrap().to_owned();
        let (_, reason, _) = public_refusal(&code)
            .unwrap_or_else(|| panic!("{refusal:?}: {code} has no fixed words"));
        let grant = grant_action_response(refusal.clone().response()).await;
        assert_eq!(grant.status(), status, "{refusal:?}");
        let grant: Value =
            serde_json::from_slice(&to_bytes(grant.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(grant["error"]["code"], code, "{refusal:?}");
        assert_eq!(grant["error"]["message"], reason, "{refusal:?}");
        assert_eq!(grant["error"]["details"], json!({}), "{refusal:?}");
        assert_eq!(
            grant["error"]["retryable"], admin["error"]["retryable"],
            "{refusal:?}"
        );
        assert!(!grant.to_string().contains("/private"), "{refusal:?}");
    }
}

// ADR 0046 P4: a grant-specific refusal for the permission itself, beside the
// browser's, with the same words as the web vocabulary.
#[test]
fn t61_grant_refusals_use_grant_words_and_name_taken_is_closed() {
    assert_eq!(
        public_grant_refusal("unauthenticated").unwrap().1,
        "This desktop permission is missing, revoked or unreadable."
    );
    assert_eq!(
        public_refusal("unauthenticated").unwrap().1,
        "This browser is not signed in."
    );
    assert_eq!(
        public_grant_refusal("desktop_grant_name_taken"),
        Some((
            "desktop_grant_name_taken",
            "A desktop permission with this name already exists.",
            "Choose another name, or revoke the existing permission before creating it again.",
        ))
    );
    assert_eq!(
        public_grant_refusal("deployment_already_running").map(|(code, _, _)| code),
        Some("deployment_already_running")
    );
}

// ADR 0046 / T61: use a registered custom profile and the actual frozen
// revision, not a forged engine label or parking-support field.
#[test]
fn t61_custom_ready_projection_refuses_park_but_keeps_stop() {
    use keystone_config::custom::{CustomManifest, CustomProfile};
    use keystone_config::registration::{custom_profile_document, CustomProfileSpec};
    let f = keystone_testkit::fixture::fixture();
    keystone_testkit::fixture::managed_edit(&f, "local-model", |deployment, host| {
        let manifest = CustomManifest::from_value(json!({
            "kind":"custom_engine", "schema_version":1, "api":"chat",
            "args":["--host","{host}","--port","{port}","--model","{model_dir}"]
        }))
        .unwrap();
        let mut profile = custom_profile_document(&CustomProfileSpec {
            executable: "/opt/serve/bin/serve".into(),
            custom: CustomProfile::new(manifest),
            installation_drift: keystone_config::effective::InstallationDrift::Warn,
            env: Default::default(),
            approved_env: vec![],
        });
        profile["revision"] = deployment["runtime_profile_revision"].clone();
        host["runtime_profiles"]["local"] = profile;
        let deployment = deployment.as_object_mut().unwrap();
        deployment.remove("residency");
        deployment.remove("engine_config");
    });
    let snapshot = shaped(&f, "ready");
    assert_eq!(
        snapshot.deployments[0].revision_parks,
        Some(keystone_store::snapshot::RevisionParks::RestartOnly)
    );
    assert_eq!(
        snapshot.deployments[0].revision_summary,
        Some((
            Engine::Custom,
            keystone_config::effective::DeploymentApi::Chat
        ))
    );
    let status = project(
        &snapshot,
        "standalone",
        vec![host("desktop", true, "controller_observation", 0)],
        &Refusals::default(),
        NOW,
        Credential::Grant(DesktopScope::Operate),
    );
    let deployment = &status.deployments[0];
    assert_eq!(deployment.engine_kind, "custom");
    let park = deployment
        .actions
        .iter()
        .find(|a| a.action == "park")
        .unwrap();
    assert!(!park.allowed);
    assert_eq!(
        park.refusal.as_ref().unwrap().code,
        "unsupported_capability"
    );
    assert!(deployment
        .actions
        .iter()
        .any(|a| a.action == "stop" && a.allowed));
    assert!(deployment.last_problem.is_none());
}

// ADR 0046 / T61: restart-only still parks by a group stop or a retained
// LMCache server. Start with an actually resolved restart-only snapshot, then
// supply the launch DTOs as the snapshot exposes them. The ordinary engine
// case, each side of the LMCache conjunction, and inactive launch records must
// remain distinct, independent of the projected engine name.
#[test]
fn t61_restart_only_group_and_lmcache_launches_keep_their_park_hints() {
    use keystone_store::snapshot::{
        GroupMemberStatus, GroupStatus, GroupTopologyStatus, InstanceLmcache, RevisionParks,
    };
    let f = keystone_testkit::fixture::fixture();
    keystone_testkit::fixture::managed_edit(&f, "local-model", |deployment, _| {
        deployment["residency"] = json!("restart_only");
    });
    let snapshot = shaped(&f, "ready");
    assert_eq!(
        snapshot.deployments[0].revision_parks,
        Some(RevisionParks::RestartOnly)
    );
    let group = GroupStatus {
        engine: "vllm",
        topology: GroupTopologyStatus {
            tensor_parallel: 1,
            pipeline_parallel: 2,
        },
        rendezvous: "192.0.2.1:29000".into(),
        peer_transport: "unauthenticated",
        plan_generation: "1".into(),
        members: vec![GroupMemberStatus {
            host: "desktop".into(),
            node_rank: 0,
            role: "head",
            state: "launched",
            processes: 1,
            reservation: None,
            residency: Some("restart_only".into()),
            last_error: None,
        }],
    };
    let lmcache = InstanceLmcache {
        state: "on".into(),
        reason: None,
        message: None,
        server: Some("running".into()),
        pool_bytes: Some(4 << 30),
        overhead_bytes: Some(800 << 20),
        device_bytes: Some(0),
        held_kv_bytes: Some(0),
        charge_bytes: Some((4 << 30) + (800 << 20)),
        measured: Some(true),
        certified: Some(true),
        uncertified: None,
        pool_source: None,
        pool_tokens: None,
        pool_basis: None,
        warning: None,
    };
    for (grouped, cache_state, restart_park, lifecycle, expected) in [
        (false, None, false, "active", false),
        (true, None, false, "active", true),
        (true, None, false, "retiring", false),
        (false, Some("on"), true, "active", true),
        (false, Some("on"), false, "active", false),
        (false, Some("off"), true, "active", false),
        (false, Some("on"), true, "retiring", false),
    ] {
        let mut snapshot = snapshot.clone();
        let instance = &mut snapshot.deployments[0].instances[0];
        instance.lifecycle = lifecycle.into();
        instance.group = grouped.then(|| group.clone());
        instance.lmcache = cache_state.map(|state| InstanceLmcache {
            state: state.into(),
            held_kv_bytes: restart_park.then_some(0),
            ..lmcache.clone()
        });
        assert_eq!(
            parking(&snapshot.deployments[0]),
            if expected {
                Parking::Parks
            } else {
                Parking::OnceReady
            },
            "group={grouped} cache={cache_state:?} restart_park={restart_park} {lifecycle}"
        );
        let status = project(
            &snapshot,
            "standalone",
            vec![host("desktop", true, "controller_observation", 0)],
            &Refusals::default(),
            NOW,
            Credential::Grant(DesktopScope::Operate),
        );
        let deployment = &status.deployments[0];
        let park = deployment
            .actions
            .iter()
            .find(|a| a.action == "park")
            .unwrap();
        assert_eq!(park.allowed, expected);
        if !expected {
            assert_eq!(
                park.refusal.as_ref().unwrap().code,
                "unsupported_capability"
            );
        }
        assert!(deployment.last_problem.is_none());
        assert!(deployment
            .actions
            .iter()
            .any(|a| a.action == "stop" && a.allowed));
        assert_safe(&serde_json::to_value(status).unwrap());
    }
}
