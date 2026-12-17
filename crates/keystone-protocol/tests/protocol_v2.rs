//! Session protocol version 2 additions (plan W3): Park and Restore member
//! actions, load reports and member exit reports. Shape and binding only; no
//! host or controller behavior is exercised here.
use keystone_protocol::execution::{validate_result, MemberAction, MemberCommand};
use keystone_protocol::reports::{
    ExitStatus, LoadReport, MemberExit, MAX_LOAD_REPORT_BYTES, MAX_LOAD_SAMPLES,
};
use keystone_protocol::{pb, COMMAND_ENCODING_VERSION, PROTOCOL_VERSION};
use prost::Message;

fn base() -> MemberCommand {
    MemberCommand::try_from(pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(pb::ExecuteMember {
            identity: Some(pb::CommandIdentity {
                controller_id: "controller".into(),
                host_id: "host".into(),
                member_id: "rank-0".into(),
                deployment_id: "model".into(),
                operation_id: "op".into(),
                command_id: "command".into(),
                step_id: "park".into(),
                generation: 3,
                revision: 1,
                deadline_unix_ms: 100,
                payload_digest: vec![1; 32],
                expected_state: "ready".into(),
                profile_fingerprint: "pinned".into(),
                protocol_version: COMMAND_ENCODING_VERSION.into(),
                instance_index: 0,
            }),
            action: Some(pb::execute_member::Action::Inspect(true)),
            restore_checkpoint_digest: String::new(),
            terminate_recorded_processes: Vec::new(),
            group_member_launch: None,
            probe_max_tokens: 0,
            probe_decision: false,
            probe_embedding: false,
            probe_extraction: false,
            trace_parent: String::new(),
        })),
    })
    .unwrap()
}

fn with_action(action: MemberAction) -> MemberCommand {
    let mut command = base();
    command.action = action;
    command.identity.payload_digest = command.canonical_digest();
    command
}
fn park(handle: &str) -> MemberCommand {
    with_action(MemberAction::Park {
        owned_handle: handle.into(),
    })
}
fn restore(handle: &str) -> MemberCommand {
    with_action(MemberAction::Restore {
        owned_handle: handle.into(),
        checkpoint_digest: String::new(),
    })
}
fn wire(command: &MemberCommand) -> pb::ServerToAgent {
    pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(command.to_wire())),
    }
}

// T34 T37: Park and Restore survive the wire unchanged, are digest-bound to
// the launch they name, and are distinct actions from each other and Probe.
#[test]
fn park_and_restore_roundtrip_and_are_digest_bound() {
    for command in [park("launch"), restore("launch")] {
        command.verify_digest().unwrap();
        let bytes = wire(&command).encode_to_vec();
        let decoded =
            MemberCommand::try_from(pb::ServerToAgent::decode(bytes.as_slice()).unwrap()).unwrap();
        assert_eq!(decoded, command);
        decoded.verify_digest().unwrap();
        // Moving the command to another launch invalidates its digest.
        let mut moved = command.clone();
        moved.action = match &command.action {
            MemberAction::Park { .. } => MemberAction::Park {
                owned_handle: "other".into(),
            },
            _ => MemberAction::Restore {
                owned_handle: "other".into(),
                checkpoint_digest: String::new(),
            },
        };
        assert!(moved.verify_digest().is_err());
        for handle in ["", " ", &"x".repeat(4097)] {
            let mut bad = command.clone();
            bad.action = match &command.action {
                MemberAction::Park { .. } => MemberAction::Park {
                    owned_handle: handle.into(),
                },
                _ => MemberAction::Restore {
                    owned_handle: handle.into(),
                    checkpoint_digest: String::new(),
                },
            };
            bad.identity.payload_digest = bad.canonical_digest();
            assert!(bad.verify_digest().is_err(), "{handle:?}");
        }
    }
    let digests = [
        park("launch").canonical_digest(),
        restore("launch").canonical_digest(),
        with_action(MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: None,
            decision: false,
            embedding: false,
            extraction: false,
        })
        .canonical_digest(),
        with_action(MemberAction::Terminate {
            owned_handle: "launch".into(),
            recorded: Vec::new(),
        })
        .canonical_digest(),
    ];
    for (i, a) in digests.iter().enumerate() {
        for b in &digests[i + 1..] {
            assert_ne!(a, b);
        }
    }
    // The new actions use the next free ExecuteMember oneof fields.
    let Some(pb::server_to_agent::Msg::ExecuteMember(parked)) = wire(&park("h")).msg else {
        panic!()
    };
    assert!(matches!(
        parked.action,
        Some(pb::execute_member::Action::ParkOwnedHandle(_))
    ));
    let encoded = parked.encode_to_vec();
    assert!(encoded.ends_with(&[(9 << 3) | 2, 1, b'h']), "field 9");
    let Some(pb::server_to_agent::Msg::ExecuteMember(restored)) = wire(&restore("h")).msg else {
        panic!()
    };
    assert!(
        restored
            .encode_to_vec()
            .ends_with(&[(10 << 3) | 2, 1, b'h']),
        "field 10"
    );
}

// T34: an action this build does not know is refused, never guessed. A newer
// peer's action on an unknown field decodes as no action at all.
#[test]
fn unknown_or_missing_action_is_rejected() {
    let mut message = park("launch").to_wire();
    message.action = None;
    let mut bytes = message.encode_to_vec();
    // Field 12, length-delimited: a future action this build cannot interpret
    // (field 11 is WE3's DigestCheckpoint).
    bytes.extend_from_slice(&[(12 << 3) | 2, 6]);
    bytes.extend_from_slice(b"launch");
    let decoded = pb::ExecuteMember::decode(bytes.as_slice()).unwrap();
    assert!(decoded.action.is_none());
    assert!(MemberCommand::try_from(pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(decoded)),
    })
    .is_err());
}

// T34: a stale or zero generation and a mismatched encoding version never
// become a Park command, and a result for another generation never settles it.
#[test]
fn stale_generation_and_version_are_rejected() {
    let command = park("launch");
    let mut zero = command.clone();
    zero.identity.generation = 0;
    zero.identity.payload_digest = zero.canonical_digest();
    assert!(zero.verify_digest().is_err());
    // A command identity carries the command encoding version, not the session
    // protocol version.
    let mut message = command.to_wire();
    message.identity.as_mut().unwrap().protocol_version = PROTOCOL_VERSION.into();
    assert!(MemberCommand::try_from(pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(message)),
    })
    .is_err());
    let mut stale = parked_result(&command);
    stale.identity.as_mut().unwrap().generation -= 1;
    assert!(validate_result(&command, &stale).is_err());
}

// SPEC §13.1 T34: only a peer on this session protocol version is compatible.
#[test]
fn incompatible_peer_versions_are_refused() {
    assert!(keystone_protocol::compatible_peer(PROTOCOL_VERSION));
    for version in ["1", "", "3", "2 ", "v2"] {
        assert!(!keystone_protocol::compatible_peer(version), "{version:?}");
    }
}

fn process(role: &str, pid: u32) -> pb::OwnedProcessObservation {
    pb::OwnedProcessObservation {
        role: role.into(),
        pid,
        boot_id: "boot".into(),
        start_ticks: 7,
        presence: "alive".into(),
        rank: None,
    }
}
fn residency(state: &str) -> pb::ResidencyEvidence {
    pb::ResidencyEvidence {
        state: state.into(),
        mem_available_before_bytes: 10,
        mem_available_after_bytes: 90,
        milestones: vec!["sleep_level_2".into(), "released".into()],
        engine_stopped: false,
    }
}
fn parked_result(command: &MemberCommand) -> pb::MemberExecutionResult {
    pb::MemberExecutionResult {
        identity: command.to_wire().identity,
        state: "completed".into(),
        owned_handle: "launch".into(),
        processes: vec![process("api", 10), process("worker-0", 11)],
        observed_at_unix_ms: 50,
        claim_retained: true,
        model_usable: false,
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        residency: Some(residency("parked")),
        checkpoint: None,
        refused: String::new(),
        launch_failure: String::new(),
        source: None,
        kernel_builds: Vec::new(),
        escalated: false,
        probe_tokens: Vec::new(),
        engine_log: None,
        probe_text: String::new(),
        probe_decision: None,
        probe_embedding: None,
        probe_extraction: None,
        cache_salt_supported: false,
        lmcache: None,
        engine_tracing: String::new(),
    }
}

// T16 T20 T34: parked is claimed only by a completed Park of the named launch,
// still owned, with its api and worker alive (process identity unchanged) and
// a named binding. A park never claims a usable model.
#[test]
fn park_result_claims_parked_only_with_owned_live_group() {
    let command = park("launch");
    let good = parked_result(&command);
    validate_result(&command, &good).unwrap();
    let edits: &[fn(&mut pb::MemberExecutionResult)] = &[
        |r| r.model_usable = true,
        |r| r.owned_handle = "other".into(),
        |r| r.state = "accepted".into(),
        |r| r.state = "attempted".into(),
        |r| r.state = "launched".into(),
        |r| r.claim_retained = false,
        |r| r.binding_id.clear(),
        |r| r.incarnation.clear(),
        |r| r.processes.retain(|p| p.role != "api"),
        |r| r.processes.retain(|p| p.role == "api"),
        |r| r.processes[1].presence = "gone".into(),
        |r| r.processes[1].boot_id = "other-boot".into(),
        |r| r.residency.as_mut().unwrap().state = "restored".into(),
        |r| r.residency.as_mut().unwrap().state = "evicted".into(),
        |r| r.residency.as_mut().unwrap().mem_available_after_bytes = -2,
        |r| r.residency.as_mut().unwrap().milestones.push(String::new()),
        |r| {
            r.residency
                .as_mut()
                .unwrap()
                .milestones
                .push("Has Spaces".into())
        },
        |r| {
            r.residency
                .as_mut()
                .unwrap()
                .milestones
                .push("x".repeat(65))
        },
        |r| {
            r.residency.as_mut().unwrap().milestones = vec!["step".into(); 33];
        },
    ];
    for edit in edits {
        let mut result = good.clone();
        edit(&mut result);
        assert!(validate_result(&command, &result).is_err(), "{result:?}");
    }
    // A failed or ambiguous park is ordinary evidence: no claim, no readiness.
    let mut failed = good.clone();
    failed.residency = Some(residency("unchanged"));
    failed.processes[1].presence = "gone".into();
    validate_result(&command, &failed).unwrap();
    let mut pending = good.clone();
    pending.state = "attempted".into();
    pending.residency = None;
    validate_result(&command, &pending).unwrap();
    let mut unobserved = good.clone();
    unobserved
        .residency
        .as_mut()
        .unwrap()
        .mem_available_before_bytes = -1;
    unobserved
        .residency
        .as_mut()
        .unwrap()
        .mem_available_after_bytes = -1;
    validate_result(&command, &unobserved).unwrap();
}

// T15 T16 T34: restored is claimed only by a completed Restore of the named
// launch; a usable model only with restored evidence and a live owned group
// (the fresh native probe that closes a restore, SPEC §6.1).
#[test]
fn restore_result_claims_usable_only_after_restored() {
    let command = restore("launch");
    let mut good = parked_result(&command);
    good.residency = Some(residency("restored"));
    good.model_usable = true;
    validate_result(&command, &good).unwrap();
    // Restored without a successful probe is valid evidence, not readiness.
    let mut unprobed = good.clone();
    unprobed.model_usable = false;
    validate_result(&command, &unprobed).unwrap();
    let edits: &[fn(&mut pb::MemberExecutionResult)] = &[
        |r| r.residency = None,
        |r| r.residency.as_mut().unwrap().state = "unchanged".into(),
        |r| r.residency.as_mut().unwrap().state = "parked".into(),
        |r| r.owned_handle = "other".into(),
        |r| r.state = "attempted".into(),
        |r| r.claim_retained = false,
        |r| r.processes[0].presence = "unknown".into(),
        |r| r.binding_id.clear(),
    ];
    for edit in edits {
        let mut result = good.clone();
        edit(&mut result);
        assert!(validate_result(&command, &result).is_err(), "{result:?}");
    }
}

// T34 T37: residency evidence belongs to Park and Restore results only.
#[test]
fn residency_evidence_is_refused_on_other_actions() {
    for action in [
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: None,
            decision: false,
            embedding: false,
            extraction: false,
        },
        MemberAction::Terminate {
            owned_handle: "launch".into(),
            recorded: Vec::new(),
        },
        MemberAction::Inspect,
    ] {
        let command = with_action(action);
        let mut result = parked_result(&command);
        result.model_usable = false;
        for state in ["parked", "restored", "unchanged", "unknown"] {
            result.residency = Some(residency(state));
            assert!(validate_result(&command, &result).is_err(), "{state}");
        }
        result.residency = None;
        validate_result(&command, &result).unwrap();
    }
}

fn sample(deployment: &str, generation: i64) -> pb::LoadSample {
    pb::LoadSample {
        deployment_id: deployment.into(),
        generation,
        owned_handle: "01K00000000000000000000001".into(),
        sampled_at_unix_ms: 1_000,
        ingress_in_flight: 2,
        running: 3,
        waiting: 4,
        kv_usage_ppm: 250_000,
        scrape_ok: true,
        latency: None,
        max_running: None,
    }
}
fn load(samples: Vec<pb::LoadSample>) -> pb::ReportLoad {
    pb::ReportLoad {
        host_id: "host".into(),
        samples,
        lmcache: Vec::new(),
    }
}

// SPEC §17 T34: a load report round-trips on AgentToServer field 7 and keeps a
// failed scrape distinct from an idle engine.
#[test]
fn load_report_roundtrips_on_the_session_stream() {
    let mut failed = sample("other", 1);
    failed.scrape_ok = false;
    failed.running = 0;
    failed.waiting = 0;
    failed.kv_usage_ppm = 0;
    let report = LoadReport::try_from(load(vec![sample("model", 3), failed])).unwrap();
    assert!(report.samples[0].engine.is_some());
    assert!(report.samples[1].engine.is_none());
    assert_eq!(report.samples[1].ingress_in_flight, 2);
    let message = pb::AgentToServer {
        msg: Some(pb::agent_to_server::Msg::ReportLoad(report.to_wire())),
    };
    let bytes = message.encode_to_vec();
    assert_eq!(bytes[0], (7 << 3) | 2, "AgentToServer field 7");
    let Some(pb::agent_to_server::Msg::ReportLoad(decoded)) =
        pb::AgentToServer::decode(bytes.as_slice()).unwrap().msg
    else {
        panic!()
    };
    assert_eq!(LoadReport::try_from(decoded).unwrap(), report);
}

// SPEC §17 cardinality: batches are bounded in count and bytes, gauges are
// bounded, and one scope appears once per report.
#[test]
fn load_report_is_bounded() {
    let full: Vec<_> = (0..MAX_LOAD_SAMPLES)
        .map(|i| sample(&format!("d{i}"), 1))
        .collect();
    LoadReport::try_from(load(full.clone())).unwrap();
    let mut over = full.clone();
    over.push(sample("extra", 1));
    assert!(LoadReport::try_from(load(over)).is_err());
    assert!(LoadReport::try_from(load(Vec::new())).is_err());
    let mut heavy = full;
    for s in &mut heavy {
        s.owned_handle = "h".repeat(4096);
    }
    assert!(load(heavy.clone()).encoded_len() > MAX_LOAD_REPORT_BYTES);
    assert!(LoadReport::try_from(load(heavy)).is_err());
    let edits: &[fn(&mut pb::LoadSample)] = &[
        |s| s.generation = 0,
        |s| s.generation = -1,
        |s| s.deployment_id.clear(),
        |s| s.deployment_id = "d".repeat(129),
        |s| s.owned_handle = " ".into(),
        |s| s.sampled_at_unix_ms = -1,
        |s| s.kv_usage_ppm = 1_000_001,
        |s| s.running = u32::MAX,
        |s| s.waiting = (1 << 20) + 1,
        |s| s.ingress_in_flight = u32::MAX,
        |s| s.scrape_ok = false,
        |s| s.max_running = Some(0),
        |s| s.max_running = Some((1 << 20) + 1),
    ];
    for edit in edits {
        let mut s = sample("model", 1);
        edit(&mut s);
        assert!(
            LoadReport::try_from(load(vec![s.clone()])).is_err(),
            "{s:?}"
        );
    }
    assert!(LoadReport::try_from(load(vec![sample("model", 1), sample("model", 1)])).is_err());
    let mut anonymous = load(vec![sample("model", 1)]);
    anonymous.host_id.clear();
    assert!(LoadReport::try_from(anonymous).is_err());
}

// SPEC §§10, 17 (owner decision 2026-10-08): the running limit an engine
// reports travels with the sample, also beside a failed scrape (it is read
// once per launch), and a sender that predates it sends none.
#[test]
fn the_engines_running_limit_travels_with_the_sample() {
    let mut reported = sample("model", 3);
    reported.max_running = Some(48);
    let mut failed = sample("other", 1);
    (
        failed.scrape_ok,
        failed.running,
        failed.waiting,
        failed.kv_usage_ppm,
    ) = (false, 0, 0, 0);
    failed.max_running = Some(8);
    let report = LoadReport::try_from(load(vec![reported, failed, sample("older", 2)])).unwrap();
    let limits: Vec<_> = report.samples.iter().map(|s| s.max_running).collect();
    assert_eq!(limits, [Some(48), Some(8), None]);
    let decoded = pb::ReportLoad::decode(report.to_wire().encode_to_vec().as_slice()).unwrap();
    assert_eq!(LoadReport::try_from(decoded).unwrap(), report);
}

// T18 T34: a sample for another generation is stale and dropped by the receiver.
#[test]
fn load_sample_is_fenced_by_generation() {
    let report = LoadReport::try_from(load(vec![sample("model", 3)])).unwrap();
    assert!(report.samples[0].is_for_generation(3));
    assert!(!report.samples[0].is_for_generation(4));
    assert!(!report.samples[0].is_for_generation(2));
}

fn exit() -> pb::MemberExit {
    pb::MemberExit {
        host_id: "host".into(),
        deployment_id: "model".into(),
        generation: 3,
        owned_handle: "01K00000000000000000000001".into(),
        process: Some(pb::OwnedProcessObservation {
            presence: "gone".into(),
            ..process("worker-0", 11)
        }),
        also_exited: Vec::new(),
        exit_code: None,
        exit_signal: Some(9),
        observed_at_unix_ms: 1_000,
    }
}

// SPEC §13.2 T20 T33: an exit report names one owned process by PID plus start
// identity, round-trips on AgentToServer field 8, and keeps its status exact.
#[test]
fn member_exit_roundtrips_with_exact_status() {
    for (code, signal, status) in [
        (None, Some(9), ExitStatus::Signal(9)),
        (Some(0), None, ExitStatus::Code(0)),
        (Some(137), None, ExitStatus::Code(137)),
        (None, None, ExitStatus::Unobserved),
    ] {
        let mut wire = exit();
        wire.exit_code = code;
        wire.exit_signal = signal;
        let typed = MemberExit::try_from(wire).unwrap();
        assert_eq!(typed.status, status);
        let message = pb::AgentToServer {
            msg: Some(pb::agent_to_server::Msg::MemberExit(typed.to_wire())),
        };
        let bytes = message.encode_to_vec();
        assert_eq!(bytes[0], (8 << 3) | 2, "AgentToServer field 8");
        let Some(pb::agent_to_server::Msg::MemberExit(decoded)) =
            pb::AgentToServer::decode(bytes.as_slice()).unwrap().msg
        else {
            panic!()
        };
        assert_eq!(MemberExit::try_from(decoded).unwrap(), typed);
    }
}

// T46: a same-scan collapse preserves every absent identity, without giving
// the additional processes the primary process's exit status. Older senders
// omit the additive field and retain the single-process interpretation.
#[test]
fn member_exit_preserves_same_scan_absences() {
    let mut wire = exit();
    assert!(MemberExit::try_from(wire.clone())
        .unwrap()
        .also_exited
        .is_empty());
    wire.also_exited = vec![
        pb::OwnedProcessObservation {
            presence: "gone".into(),
            ..process("rank-0", 12)
        },
        pb::OwnedProcessObservation {
            presence: "gone".into(),
            ..process("rank-1", 13)
        },
    ];
    let typed = MemberExit::try_from(wire.clone()).unwrap();
    assert_eq!(typed.also_exited.len(), 2);
    assert_eq!(typed.also_exited[1].role, "rank-1");
    assert_eq!(typed.to_wire(), wire);
    let edits: &[fn(&mut pb::OwnedProcessObservation)] = &[
        |p| p.presence = "alive".into(),
        |p| p.pid = 0,
        |p| p.start_ticks = 0,
        |p| p.boot_id.clear(),
        |p| p.role.clear(),
    ];
    for edit in edits {
        let mut invalid = wire.clone();
        edit(&mut invalid.also_exited[1]);
        assert!(MemberExit::try_from(invalid).is_err());
    }
}

// SPEC §13.2 T34: a PID alone, a live process, an ambiguous status or a stale
// generation never becomes an exit report.
#[test]
fn member_exit_is_rejected_when_malformed_or_stale() {
    let edits: &[fn(&mut pb::MemberExit)] = &[
        |e| e.generation = 0,
        |e| e.host_id.clear(),
        |e| e.deployment_id.clear(),
        |e| e.owned_handle.clear(),
        |e| e.observed_at_unix_ms = -1,
        |e| e.process = None,
        |e| e.process.as_mut().unwrap().pid = 0,
        |e| e.process.as_mut().unwrap().start_ticks = 0,
        |e| e.process.as_mut().unwrap().boot_id.clear(),
        |e| e.process.as_mut().unwrap().role.clear(),
        |e| e.process.as_mut().unwrap().presence = "alive".into(),
        |e| e.process.as_mut().unwrap().presence = "unknown".into(),
        |e| e.exit_code = Some(0),
        |e| e.exit_signal = Some(0),
        |e| e.exit_signal = Some(65),
    ];
    for edit in edits {
        let mut wire = exit();
        edit(&mut wire);
        assert!(MemberExit::try_from(wire.clone()).is_err(), "{wire:?}");
    }
    let typed = MemberExit::try_from(exit()).unwrap();
    assert!(typed.is_for_generation(3));
    assert!(!typed.is_for_generation(4));
}

/// SPEC §§9.1, 10, 13 (W4): a Park or Restore the host's policy refused before
/// anything was journaled (for example a `restart_only` launch, ADR 0012) is
/// terminal evidence that the launch is `unchanged`, with a closed reason.
// T21 T34
#[test]
fn a_policy_refused_park_is_unchanged_with_a_closed_reason() {
    for command in [park("launch"), restore("launch")] {
        let mut result = parked_result(&command);
        result.residency = Some(pb::ResidencyEvidence {
            state: "unchanged".into(),
            mem_available_before_bytes: -1,
            mem_available_after_bytes: -1,
            milestones: vec![],
            engine_stopped: false,
        });
        result.refused = "residency_tier".into();
        validate_result(&command, &result).unwrap();
        result.refused = "not_a_reason".into();
        assert!(validate_result(&command, &result).is_err());
        result.refused = "residency_tier".into();
        result.residency = Some(residency("unknown"));
        assert!(validate_result(&command, &result).is_err());
    }
    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    let mut result = parked_result(&probe);
    result.residency = None;
    result.refused = "unauthorized".into();
    assert!(validate_result(&probe, &result).is_err());
}

/// Owner decision 5 (2026-09-22): a Restore may carry the checkpoint digest the
/// server recorded, so a launch journaled before WE3 (whose plan has none) can
/// be woken against it. The digest is bound into the command; an empty one
/// encodes exactly as before; it belongs to Restore alone and must be a
/// checkpoint digest.
// T14 T15 T34
#[test]
fn restore_carries_a_recorded_checkpoint_digest() {
    let digest = format!("sha256:{}", "ab".repeat(32));
    let command = with_action(MemberAction::Restore {
        owned_handle: "launch".into(),
        checkpoint_digest: digest.clone(),
    });
    command.verify_digest().unwrap();
    assert_eq!(command.to_wire().restore_checkpoint_digest, digest);
    let bytes = wire(&command).encode_to_vec();
    let decoded =
        MemberCommand::try_from(pb::ServerToAgent::decode(bytes.as_slice()).unwrap()).unwrap();
    assert_eq!(decoded, command);
    // The digest is bound: another digest invalidates the command.
    let mut swapped = command.clone();
    swapped.action = MemberAction::Restore {
        owned_handle: "launch".into(),
        checkpoint_digest: format!("sha256:{}", "cd".repeat(32)),
    };
    assert!(swapped.verify_digest().is_err());
    assert_ne!(
        command.canonical_digest(),
        restore("launch").canonical_digest()
    );
    // Without a digest the wire is the pre-decision encoding.
    assert!(restore("launch")
        .to_wire()
        .restore_checkpoint_digest
        .is_empty());
    // Malformed digests are refused.
    for bad in ["sha256:short", "md5:abc", " "] {
        let mut wire = command.to_wire();
        wire.restore_checkpoint_digest = bad.into();
        let decoded = MemberCommand::try_from(pb::ServerToAgent {
            msg: Some(pb::server_to_agent::Msg::ExecuteMember(wire)),
        });
        assert!(decoded.is_err(), "{bad:?}");
    }
    // Only a Restore may carry one.
    let mut parked = park("launch").to_wire();
    parked.restore_checkpoint_digest = digest;
    assert!(MemberCommand::try_from(pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(parked)),
    })
    .is_err());
}

fn recorded(pid: u32) -> keystone_domain::completion::ProcessIdentity {
    keystone_domain::completion::ProcessIdentity {
        role: "api".into(),
        pid,
        boot_id: "boot".into(),
        start_ticks: 7,
    }
}

// T34 (ADR 0016, additive): a Terminate carries the identities the server
// recorded. Empty, it encodes and digests exactly as before; carried, they
// round-trip and are bound by the digest; they are bounded, well formed and
// distinct, and belong to a Terminate only.
#[test]
fn terminate_recorded_identities_are_additive_and_bound() {
    let plain = with_action(MemberAction::Terminate {
        owned_handle: "launch".into(),
        recorded: Vec::new(),
    });
    let Some(pb::server_to_agent::Msg::ExecuteMember(encoded)) = wire(&plain).msg else {
        panic!()
    };
    assert!(encoded.terminate_recorded_processes.is_empty());
    let mut legacy = encoded.clone();
    legacy.terminate_recorded_processes.clear();
    assert_eq!(encoded.encode_to_vec(), legacy.encode_to_vec());

    let carried = with_action(MemberAction::Terminate {
        owned_handle: "launch".into(),
        recorded: vec![recorded(10), recorded(11)],
    });
    assert_ne!(carried.canonical_digest(), plain.canonical_digest());
    carried.verify_digest().unwrap();
    let decoded = MemberCommand::try_from(wire(&carried)).unwrap();
    assert_eq!(decoded, carried);
    // Changing a recorded identity breaks the bound digest.
    let mut forged = carried.clone();
    if let MemberAction::Terminate { recorded, .. } = &mut forged.action {
        recorded[0].pid = 12;
    }
    assert!(forged.verify_digest().is_err());

    let decode = |processes: Vec<pb::RecordedProcess>, action: pb::execute_member::Action| {
        let Some(pb::server_to_agent::Msg::ExecuteMember(mut message)) = wire(&plain).msg else {
            panic!()
        };
        message.terminate_recorded_processes = processes;
        message.action = Some(action);
        MemberCommand::try_from(pb::ServerToAgent {
            msg: Some(pb::server_to_agent::Msg::ExecuteMember(message)),
        })
    };
    let one = |pid: u32, ticks: u64, role: &str, boot: &str| pb::RecordedProcess {
        role: role.into(),
        pid,
        boot_id: boot.into(),
        start_ticks: ticks,
    };
    let terminate = || pb::execute_member::Action::TerminateOwnedHandle("launch".into());
    assert!(decode(vec![one(1, 7, "api", "boot")], terminate()).is_ok());
    for bad in [
        vec![one(0, 7, "api", "boot")],
        vec![one(1, 0, "api", "boot")],
        vec![one(1, 7, "", "boot")],
        vec![one(1, 7, "api", "")],
        vec![one(1, 7, &"r".repeat(65), "boot")],
        vec![one(1, 7, "api", "boot"), one(1, 7, "worker-0", "boot")],
        (1..=65).map(|pid| one(pid, 7, "api", "boot")).collect(),
    ] {
        assert!(decode(bad, terminate()).is_err());
    }
    // Only a Terminate carries recorded identities.
    assert!(decode(
        vec![one(1, 7, "api", "boot")],
        pb::execute_member::Action::ProbeOwnedHandle("launch".into())
    )
    .is_err());
}

/// Today's encoding of `Probe { owned_handle: "launch" }` on [`base`], captured
/// before the completion probe was added (T39).
const PLAIN_PROBE_BYTES: &[u8] = &[
    10, 110, 10, 10, 99, 111, 110, 116, 114, 111, 108, 108, 101, 114, 18, 4, 104, 111, 115, 116,
    26, 6, 114, 97, 110, 107, 45, 48, 34, 5, 109, 111, 100, 101, 108, 42, 2, 111, 112, 50, 7, 99,
    111, 109, 109, 97, 110, 100, 58, 4, 112, 97, 114, 107, 64, 3, 72, 1, 80, 100, 90, 32, 156, 132,
    70, 204, 102, 97, 150, 212, 159, 125, 183, 30, 69, 30, 82, 136, 50, 80, 160, 209, 32, 230, 131,
    25, 149, 164, 44, 121, 231, 5, 107, 77, 98, 5, 114, 101, 97, 100, 121, 106, 6, 112, 105, 110,
    110, 101, 100, 114, 1, 49, 66, 6, 108, 97, 117, 110, 99, 104,
];

fn decode(bytes: &[u8]) -> Result<MemberCommand, keystone_domain::group::GroupIdentityError> {
    MemberCommand::try_from(pb::ServerToAgent {
        msg: Some(pb::server_to_agent::Msg::ExecuteMember(
            pb::ExecuteMember::decode(bytes).unwrap(),
        )),
    })
}

// T39 (decided 2026-10-06): the completion probe is additive; a plain probe encodes and digests as before.
#[test]
fn completion_probe_is_additive() {
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert_eq!(plain.to_wire().encode_to_vec(), PLAIN_PROBE_BYTES);
    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: Some(8),
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert_ne!(probe.canonical_digest(), plain.canonical_digest());
    assert_eq!(
        decode(&probe.to_wire().encode_to_vec()).unwrap().action,
        probe.action
    );
    probe.verify_digest().unwrap();
    // ADR 0028 §9: the token bound is the next free ExecuteMember field (16),
    // set only with a probe; zero is today's readiness probe.
    let mut wire = probe.to_wire();
    assert_eq!(wire.probe_max_tokens, 8);
    wire.probe_max_tokens = 0;
    assert_eq!(decode(&wire.encode_to_vec()).unwrap().action, plain.action);
    let mut inspect = with_action(MemberAction::Inspect).to_wire();
    inspect.probe_max_tokens = 1;
    assert!(decode(&inspect.encode_to_vec()).is_err());
    let mut greedy = probe.to_wire();
    greedy.probe_max_tokens = keystone_protocol::execution::MAX_PROBE_TOKENS + 1;
    assert!(decode(&greedy.encode_to_vec()).is_err());
    // T34: an older host would answer a readiness probe instead; only a host
    // with `engine_groups` is sent a completion probe.
    use keystone_protocol::capabilities::{required, ENGINE_GROUPS};
    assert_eq!(required(&probe.to_wire()), vec![ENGINE_GROUPS]);
    assert!(required(&plain.to_wire()).is_empty());
}

// T30, T34 (decided 2026-10-06): generated token ids answer a completion probe
// only, never more than it asked for.
#[test]
fn probe_tokens_answer_a_completion_probe_only() {
    let answer = |command: &MemberCommand, tokens: Vec<u32>| pb::MemberExecutionResult {
        identity: command.to_wire().identity,
        state: "completed".into(),
        owned_handle: "launch".into(),
        observed_at_unix_ms: 1,
        claim_retained: true,
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        probe_tokens: tokens,
        ..Default::default()
    };
    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: Some(2),
        decision: false,
        embedding: false,
        extraction: false,
    });
    validate_result(&probe, &answer(&probe, vec![7, 8])).unwrap();
    validate_result(&probe, &answer(&probe, Vec::new())).unwrap();
    assert!(validate_result(&probe, &answer(&probe, vec![7, 8, 9])).is_err());
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    validate_result(&plain, &answer(&plain, Vec::new())).unwrap();
    assert!(validate_result(&plain, &answer(&plain, vec![7])).is_err());
    let parked = park("launch");
    assert!(validate_result(&parked, &answer(&parked, vec![7])).is_err());
}

// T20 (owner decision 2026-10-09): generated text answers a completed
// completion probe only, bounded.
#[test]
fn probe_text_answers_a_completion_probe_only() {
    let answer = |command: &MemberCommand, text: String| pb::MemberExecutionResult {
        identity: command.to_wire().identity,
        state: "completed".into(),
        owned_handle: "launch".into(),
        observed_at_unix_ms: 1,
        claim_retained: true,
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        probe_text: text,
        ..Default::default()
    };
    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: Some(8),
        decision: false,
        embedding: false,
        extraction: false,
    });
    validate_result(&probe, &answer(&probe, "Ready.".into())).unwrap();
    let max = keystone_protocol::execution::PROBE_TEXT_MAX_BYTES;
    validate_result(&probe, &answer(&probe, "x".repeat(max))).unwrap();
    assert!(validate_result(&probe, &answer(&probe, "x".repeat(max + 1))).is_err());
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert!(validate_result(&plain, &answer(&plain, "Ready.".into())).is_err());
}

fn decision_probe() -> MemberCommand {
    with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: true,
        embedding: false,
        extraction: false,
    })
}

// T43, T34 (ADR 0030 §4): the decision probe is additive; a plain probe
// encodes and digests as before, and only a host with `decisions` is sent one.
#[test]
fn decision_probe_is_additive() {
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert_eq!(plain.to_wire().encode_to_vec(), PLAIN_PROBE_BYTES);
    let probe = decision_probe();
    assert_ne!(probe.canonical_digest(), plain.canonical_digest());
    assert_eq!(
        decode(&probe.to_wire().encode_to_vec()).unwrap().action,
        probe.action
    );
    probe.verify_digest().unwrap();
    let mut wire = probe.to_wire();
    assert!(wire.probe_decision);
    wire.probe_decision = false;
    assert_eq!(decode(&wire.encode_to_vec()).unwrap().action, plain.action);
    // The flag rides a probe only, and never a completion probe.
    let mut inspect = with_action(MemberAction::Inspect).to_wire();
    inspect.probe_decision = true;
    assert!(decode(&inspect.encode_to_vec()).is_err());
    let mut both = probe.to_wire();
    both.probe_max_tokens = 8;
    assert!(decode(&both.encode_to_vec()).is_err());
    use keystone_protocol::capabilities::{required, DECISIONS};
    assert_eq!(required(&probe.to_wire()), vec![DECISIONS]);
    assert!(required(&plain.to_wire()).is_empty());
}

// T43 (ADR 0030 §4): a decision answer belongs to a completed decision probe
// only, and must be well-formed.
#[test]
fn decision_answer_belongs_to_a_completed_decision_probe_only() {
    use keystone_protocol::execution::{
        DECISION_PROBE_MAX_OPTIONS, DECISION_PROBE_OPTION_MAX_BYTES, DECISION_PROBE_VERSION,
    };
    let evidence = |choice: &str, options: &[(&str, f64)]| pb::DecisionProbeEvidence {
        probe_version: DECISION_PROBE_VERSION,
        choice: choice.into(),
        probabilities: options
            .iter()
            .map(|(option, probability)| pb::DecisionProbability {
                option: (*option).into(),
                probability: *probability,
            })
            .collect(),
    };
    let answer =
        |command: &MemberCommand, decision: pb::DecisionProbeEvidence| pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            owned_handle: "launch".into(),
            observed_at_unix_ms: 1,
            claim_retained: true,
            binding_id: "binding".into(),
            incarnation: "incarnation".into(),
            probe_decision: Some(decision),
            ..Default::default()
        };
    let good = evidence("yes", &[("yes", 0.75), ("no", 0.25)]);
    let probe = decision_probe();
    validate_result(&probe, &answer(&probe, good.clone())).unwrap();
    let mut bare = answer(&probe, good.clone());
    bare.probe_decision = None;
    validate_result(&probe, &bare).unwrap();
    let mut failed = answer(&probe, good.clone());
    failed.state = "attempted".into();
    assert!(validate_result(&probe, &failed).is_err());
    for other in [
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: None,
            decision: false,
            embedding: false,
            extraction: false,
        },
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: Some(8),
            decision: false,
            embedding: false,
            extraction: false,
        },
    ] {
        let other = with_action(other);
        assert!(validate_result(&other, &answer(&other, good.clone())).is_err());
    }
    let parked = park("launch");
    assert!(validate_result(&parked, &answer(&parked, good.clone())).is_err());
    // A decision probe never carries a completion probe's answer.
    let mut tokens = answer(&probe, good.clone());
    tokens.probe_tokens = vec![7];
    assert!(validate_result(&probe, &tokens).is_err());
    let mut text = answer(&probe, good.clone());
    text.probe_text = "Ready.".into();
    assert!(validate_result(&probe, &text).is_err());
    // Bounds: the most options and the longest name pass; one more fails.
    let long = "x".repeat(DECISION_PROBE_OPTION_MAX_BYTES);
    validate_result(&probe, &answer(&probe, evidence(&long, &[(&long, 1.0)]))).unwrap();
    let names: Vec<String> = (0..=DECISION_PROBE_MAX_OPTIONS)
        .map(|i| format!("o{i}"))
        .collect();
    let many: Vec<(&str, f64)> = names.iter().map(|n| (n.as_str(), 0.0)).collect();
    validate_result(
        &probe,
        &answer(&probe, evidence("o0", &many[..DECISION_PROBE_MAX_OPTIONS])),
    )
    .unwrap();
    let longer = "x".repeat(DECISION_PROBE_OPTION_MAX_BYTES + 1);
    let mut wrong_version = good.clone();
    wrong_version.probe_version = DECISION_PROBE_VERSION + 1;
    for malformed in [
        evidence("yes", &[("yes", f64::NAN), ("no", 0.25)]),
        evidence("yes", &[("yes", f64::INFINITY)]),
        evidence("yes", &[("yes", 1.5), ("no", 0.25)]),
        evidence("yes", &[("yes", -0.1)]),
        evidence("yes", &[("yes", 0.5), ("yes", 0.5)]),
        evidence("maybe", &[("yes", 0.75), ("no", 0.25)]),
        evidence("", &[("", 1.0)]),
        evidence(&longer, &[(&longer, 1.0)]),
        evidence("yes", &[]),
        evidence("o0", &many),
        wrong_version,
    ] {
        assert!(validate_result(&probe, &answer(&probe, malformed)).is_err());
    }
}

fn embedding_probe() -> MemberCommand {
    with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: true,
        extraction: false,
    })
}

// T47 (ADR 0036 §§5, 6, ADR 0017): the embedding probe is additive; a plain
// probe encodes and digests as before, an older host's decoder (one that
// does not know the flag) reads it as the plain probe, and only a host with
// `embeddings` is sent one. The flag rides a probe only, never a completion
// or decision probe.
#[test]
fn embedding_probe_is_additive() {
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert_eq!(plain.to_wire().encode_to_vec(), PLAIN_PROBE_BYTES);
    let probe = embedding_probe();
    assert_ne!(probe.canonical_digest(), plain.canonical_digest());
    assert_eq!(
        decode(&probe.to_wire().encode_to_vec()).unwrap().action,
        probe.action
    );
    probe.verify_digest().unwrap();
    let mut wire = probe.to_wire();
    assert!(wire.probe_embedding);
    wire.probe_embedding = false;
    assert_eq!(decode(&wire.encode_to_vec()).unwrap().action, plain.action);
    let mut inspect = with_action(MemberAction::Inspect).to_wire();
    inspect.probe_embedding = true;
    assert!(decode(&inspect.encode_to_vec()).is_err());
    let mut completion = probe.to_wire();
    completion.probe_max_tokens = 8;
    assert!(decode(&completion.encode_to_vec()).is_err());
    let mut decision = probe.to_wire();
    decision.probe_decision = true;
    assert!(decode(&decision.encode_to_vec()).is_err());
    use keystone_protocol::capabilities::{required, EMBEDDINGS};
    assert_eq!(required(&probe.to_wire()), vec![EMBEDDINGS]);
    assert!(required(&plain.to_wire()).is_empty());
}

// T47 (ADR 0036 §§5, 6): an embedding answer belongs to a completed
// embedding probe only, and must be well-formed: this probe version, a
// bounded vector of finite values whose norm is above 1e-6. It round-trips
// exactly, and a result without it (an older host's) still validates.
#[test]
fn embedding_answer_belongs_to_a_completed_embedding_probe_only() {
    use keystone_protocol::execution::{EMBEDDING_PROBE_MAX_DIMENSION, EMBEDDING_PROBE_VERSION};
    let evidence = |vector: Vec<f32>| pb::EmbeddingProbeEvidence {
        probe_version: EMBEDDING_PROBE_VERSION,
        vector,
    };
    let answer =
        |command: &MemberCommand, embedded: pb::EmbeddingProbeEvidence| pb::MemberExecutionResult {
            identity: command.to_wire().identity,
            state: "completed".into(),
            owned_handle: "launch".into(),
            observed_at_unix_ms: 1,
            claim_retained: true,
            binding_id: "binding".into(),
            incarnation: "incarnation".into(),
            probe_embedding: Some(embedded),
            ..Default::default()
        };
    let good = evidence(vec![0.6, -0.8, 0.0]);
    let probe = embedding_probe();
    let result = answer(&probe, good.clone());
    validate_result(&probe, &result).unwrap();
    let decoded = pb::MemberExecutionResult::decode(result.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.probe_embedding, Some(good.clone()));
    let mut bare = answer(&probe, good.clone());
    bare.probe_embedding = None;
    validate_result(&probe, &bare).unwrap();
    let mut failed = answer(&probe, good.clone());
    failed.state = "attempted".into();
    assert!(validate_result(&probe, &failed).is_err());
    for other in [
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: None,
            decision: false,
            embedding: false,
            extraction: false,
        },
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: None,
            decision: true,
            embedding: false,
            extraction: false,
        },
        MemberAction::Probe {
            owned_handle: "launch".into(),
            max_tokens: Some(8),
            decision: false,
            embedding: false,
            extraction: false,
        },
    ] {
        let other = with_action(other);
        assert!(validate_result(&other, &answer(&other, good.clone())).is_err());
    }
    let parked = park("launch");
    assert!(validate_result(&parked, &answer(&parked, good.clone())).is_err());
    // An embedding probe never carries another probe's answer.
    let mut text = answer(&probe, good.clone());
    text.probe_text = "Ready.".into();
    assert!(validate_result(&probe, &text).is_err());
    // Bounds: the longest vector passes; one value more fails.
    validate_result(
        &probe,
        &answer(&probe, evidence(vec![0.5; EMBEDDING_PROBE_MAX_DIMENSION])),
    )
    .unwrap();
    let mut wrong_version = good.clone();
    wrong_version.probe_version = EMBEDDING_PROBE_VERSION + 1;
    for malformed in [
        evidence(vec![]),
        evidence(vec![0.5; EMBEDDING_PROBE_MAX_DIMENSION + 1]),
        evidence(vec![f32::NAN, 1.0]),
        evidence(vec![f32::INFINITY]),
        evidence(vec![0.0, 0.0]),
        evidence(vec![1e-7, 1e-7]),
        wrong_version,
    ] {
        assert!(validate_result(&probe, &answer(&probe, malformed)).is_err());
    }
}

// T50
#[test]
fn extraction_probe_roundtrip_and_closed_evidence() {
    // ADR 0041 §4: additive flags and evidence preserve every old encoding.
    let plain = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    assert_eq!(plain.to_wire().encode_to_vec(), PLAIN_PROBE_BYTES);
    // The pre-extraction result fields retain their original tags and bytes,
    // not merely a round trip through this version's encoder.
    let legacy_result = pb::MemberExecutionResult {
        state: "completed".into(),
        owned_handle: "launch".into(),
        observed_at_unix_ms: 1,
        ..Default::default()
    };
    assert_eq!(
        legacy_result.encode_to_vec(),
        b"\x12\x09completed\x1a\x06launch\x28\x01",
    );
    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: true,
    });
    assert_eq!(
        decode(&probe.to_wire().encode_to_vec()).unwrap().action,
        probe.action
    );
    assert_eq!(
        keystone_protocol::capabilities::required(&probe.to_wire()),
        vec![keystone_protocol::capabilities::EXTRACTIONS]
    );
    for flag in 0..4 {
        let mut wire = probe.to_wire();
        match flag {
            0 => wire.probe_max_tokens = 1,
            1 => wire.probe_decision = true,
            2 => wire.probe_embedding = true,
            _ => wire.action = Some(pb::execute_member::Action::Inspect(true)),
        }
        assert!(decode(&wire.encode_to_vec()).is_err());
    }
    let good = pb::ExtractionProbeEvidence {
        probe_version: 1,
        declared_field_types: vec!["text".into(), "number".into()],
        answers_json: b"{}".to_vec(),
    };
    let bare = pb::MemberExecutionResult {
        identity: probe.to_wire().identity,
        state: "completed".into(),
        owned_handle: "launch".into(),
        observed_at_unix_ms: 1,
        ..Default::default()
    };
    validate_result(&probe, &bare).unwrap();
    let bytes = bare.encode_to_vec();
    let mut result = bare.clone();
    result.probe_extraction = Some(good.clone());
    validate_result(&probe, &result).unwrap();
    assert_eq!(
        pb::MemberExecutionResult::decode(result.encode_to_vec().as_slice()).unwrap(),
        result
    );
    result.probe_extraction = None;
    assert_eq!(result.encode_to_vec(), bytes);
    for malformed in [
        pb::ExtractionProbeEvidence {
            probe_version: 2,
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec![],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec!["text".into(), "text".into()],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec!["number".into(), "text".into()],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec!["unknown".into()],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: b"[]".to_vec(),
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: b"{".to_vec(),
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: vec![b' '; 256 * 1024 + 1],
            ..good.clone()
        },
    ] {
        result.probe_extraction = Some(malformed);
        assert!(validate_result(&probe, &result).is_err());
    }
    result.probe_extraction = Some(good);
    result.state = "attempted".into();
    assert!(validate_result(&probe, &result).is_err());
    result.state = "completed".into();
    result.identity = plain.to_wire().identity;
    assert!(validate_result(&plain, &result).is_err());
}

// T50
#[test]
fn extraction_startup_evidence_belongs_to_successful_extraction_launch_only() {
    // SPEC §6.1; ADR 0041 §§4–5: retain the first readiness answer, not a
    // second probe, as the launch's wake reference.
    let plan = keystone_protocol::execution::SingleLaunchPlan {
        deployment_config: r#"{"api":"extractions"}"#.into(),
        profile_name: "extractor".into(),
        checkpoint_fingerprint: "sha256:model".into(),
        host_policy_fingerprint: "a".repeat(64),
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        grant_id: "grant".into(),
        service_port: 30000,
        issued_at_ms: 1,
        coordinator_session_id: "session".into(),
        checkpoint_digest: String::new(),
        checkpoint_weights_bytes: None,
        startup_bytes: None,
        startup_host_bytes: None,
        checkpoint_state_slot_bytes: None,
        checkpoint_layout: None,
        checkpoint_tables: None,
        checkpoint_gguf: None,
        lmcache: None,
        devices: Vec::new(),
        unified_total_bytes: None,
        vllm_device_request_no_floor: false,
    };
    let command = with_action(MemberAction::LaunchSingle(plan.clone()));
    let mut result = parked_result(&command);
    result.state = "launched".into();
    result.owned_handle = command.identity.command_id.clone();
    result.model_usable = true;
    result.residency = None;
    // Old retained journals need not have recorded this additive field.
    validate_result(&command, &result).unwrap();
    let legacy_bytes = result.encode_to_vec();
    let good = pb::ExtractionProbeEvidence {
        probe_version: 1,
        declared_field_types: vec!["text".into(), "number".into()],
        answers_json: b"{}".to_vec(),
    };
    result.probe_extraction = Some(good.clone());
    validate_result(&command, &result).unwrap();
    assert_eq!(
        pb::MemberExecutionResult::decode(result.encode_to_vec().as_slice()).unwrap(),
        result,
    );
    let edits: &[fn(&mut pb::MemberExecutionResult)] = &[
        |r| r.state = "completed".into(),
        |r| r.state = "attempted".into(),
        |r| r.model_usable = false,
        |r| r.claim_retained = false,
        |r| r.launch_failure = "failed".into(),
        |r| r.refused = "failed".into(),
    ];
    for edit in edits {
        let mut invalid = result.clone();
        edit(&mut invalid);
        assert!(validate_result(&command, &invalid).is_err());
    }
    for api in ["chat", "decisions", "embeddings", ""] {
        let mut other_plan = plan.clone();
        other_plan.deployment_config = if api.is_empty() {
            "{}".into()
        } else {
            serde_json::json!({"api": api}).to_string()
        };
        let other = with_action(MemberAction::LaunchSingle(other_plan));
        let mut invalid = result.clone();
        invalid.identity = other.to_wire().identity;
        assert!(validate_result(&other, &invalid).is_err());
    }
    for action in [
        MemberAction::Inspect,
        park("launch").action,
        restore("launch").action,
    ] {
        let other = with_action(action);
        let mut invalid = result.clone();
        invalid.identity = other.to_wire().identity;
        invalid.model_usable = false;
        assert!(validate_result(&other, &invalid).is_err());
    }
    for malformed in [
        pb::ExtractionProbeEvidence {
            probe_version: 2,
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec![],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            declared_field_types: vec!["number".into(), "text".into()],
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: b"[]".to_vec(),
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: b"{".to_vec(),
            ..good.clone()
        },
        pb::ExtractionProbeEvidence {
            answers_json: vec![b' '; 256 * 1024 + 1],
            ..good.clone()
        },
    ] {
        let mut invalid = result.clone();
        invalid.probe_extraction = Some(malformed);
        assert!(validate_result(&command, &invalid).is_err());
    }
    result.probe_extraction = None;
    assert_eq!(result.encode_to_vec(), legacy_bytes);
}

#[test]
fn cache_salt_supported_roundtrips_and_requires_usable_launch() {
    let plan = keystone_protocol::execution::SingleLaunchPlan {
        deployment_config: r#"{"api":"chat","engine":"llamacpp"}"#.into(),
        profile_name: "llama".into(),
        checkpoint_fingerprint: "sha256:model".into(),
        host_policy_fingerprint: "a".repeat(64),
        binding_id: "binding".into(),
        incarnation: "incarnation".into(),
        grant_id: "grant".into(),
        service_port: 30000,
        issued_at_ms: 1,
        coordinator_session_id: "session".into(),
        checkpoint_digest: String::new(),
        checkpoint_weights_bytes: None,
        startup_bytes: None,
        startup_host_bytes: None,
        checkpoint_state_slot_bytes: None,
        checkpoint_layout: None,
        checkpoint_tables: None,
        checkpoint_gguf: None,
        lmcache: None,
        devices: Vec::new(),
        unified_total_bytes: None,
        vllm_device_request_no_floor: false,
    };
    let command = with_action(MemberAction::LaunchSingle(plan));
    let mut bare = parked_result(&command);
    bare.state = "launched".into();
    bare.owned_handle = command.identity.command_id.clone();
    bare.model_usable = true;
    bare.residency = None;
    let legacy_bytes = bare.encode_to_vec();
    validate_result(&command, &bare).unwrap();

    // Additive true round-trips on a usable LaunchSingle.
    let mut supported = bare.clone();
    supported.cache_salt_supported = true;
    validate_result(&command, &supported).unwrap();
    let decoded = pb::MemberExecutionResult::decode(supported.encode_to_vec().as_slice()).unwrap();
    assert!(decoded.cache_salt_supported);

    // Setting back to false yields byte-identical legacy encoding.
    supported.cache_salt_supported = false;
    assert_eq!(supported.encode_to_vec(), legacy_bytes);

    // Non-usable LaunchSingle or non-launch action claiming cache_salt_supported is refused.
    let mut unusable = bare.clone();
    unusable.model_usable = false;
    unusable.cache_salt_supported = true;
    assert!(validate_result(&command, &unusable).is_err());

    let probe = with_action(MemberAction::Probe {
        owned_handle: "launch".into(),
        max_tokens: None,
        decision: false,
        embedding: false,
        extraction: false,
    });
    let mut probe_result = pb::MemberExecutionResult {
        identity: probe.to_wire().identity,
        state: "completed".into(),
        owned_handle: "launch".into(),
        observed_at_unix_ms: 1,
        cache_salt_supported: true,
        ..Default::default()
    };
    assert!(validate_result(&probe, &probe_result).is_err());
    probe_result.cache_salt_supported = false;
    validate_result(&probe, &probe_result).unwrap();
}
