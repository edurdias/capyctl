//! ADR 0017: protocol features added after the protocol version 2 baseline,
//! by name, and which of them a server-to-host command needs.
//!
//! The baseline is protocol version 2 as introduced: the typed member actions
//! (Prepare, Launch, LaunchSingle with its original plan fields, Inspect,
//! Terminate, CloseIngress, Probe, Park, Restore), member results with
//! residency evidence, load reports and member exit reports. Everything added
//! since is additive on new field numbers, and an absent field encodes exactly
//! as before, so journaled command digests stay verifiable.
//!
//! What an additive field cannot do is reach an older host safely: the host
//! decodes the command, drops the field it does not know, recomputes the
//! payload digest over what it kept, and refuses the command as a digest
//! mismatch. So a host declares every post-baseline feature it implements in
//! `Connect.capabilities`, and the server never sends a command needing one the
//! host did not declare. It refuses that operation for that host instead, with
//! `host_capability_missing:<name>`, before anything is sent.
//!
//! Host-to-server features are listed too. The server needs no gate for them
//! (an older host simply never sends them, and absence already means "not
//! reported"), but declaring them makes a host's feature set visible in status.
use crate::pb;
use std::collections::BTreeSet;

/// Owner decision 2026-09-23: application heartbeats, both directions, and the
/// SessionReady heartbeat bounds (`Connect.heartbeats`).
pub const HEARTBEATS: &str = "heartbeats";
/// ADR 0008: the MaterializeSource action (`Connect.model_sources`).
pub const MODEL_SOURCES: &str = "model_sources";
/// ADR 0014 §7 (WE3): the DigestCheckpoint action and a LaunchSingle plan's
/// `checkpoint_digest` / `checkpoint_weights_bytes`.
pub const CHECKPOINT_DIGEST: &str = "checkpoint_digest";
/// Owner decision 2026-09-23 (solo first start): `DigestCheckpointRequest.size_only`.
pub const CHECKPOINT_SIZE_ONLY: &str = "checkpoint_size_only";
/// Owner decision 2026-09-23: a LaunchSingle plan's `startup_bytes`.
pub const STARTUP_BYTES: &str = "startup_bytes";
/// ADR 0014 amendment A16: a LaunchSingle plan's
/// `checkpoint_state_slot_bytes` (and `CheckpointDigestEvidence.state_slot_bytes`
/// from the host).
pub const CHECKPOINT_STATE_SLOT: &str = "checkpoint_state_slot";
/// ADR 0013 §5: a nonzero `CommandIdentity.instance_index`.
pub const INSTANCE_INDEX: &str = "instance_index";
/// ADR 0014 §7, owner decision 5 (2026-09-22): `ExecuteMember.restore_checkpoint_digest`.
pub const RESTORE_CHECKPOINT_DIGEST: &str = "restore_checkpoint_digest";
/// ADR 0016: `ExecuteMember.terminate_recorded_processes`.
pub const TERMINATE_RECORDED_PROCESSES: &str = "terminate_recorded_processes";
/// SPEC §§6.3–6.4 / T10: authenticated ownership while Initialize is
/// unsettled, and Terminate with expected_state `initializing`. Older hosts
/// keep deferring an administrative stop until Initialize settles.
pub const STOP_DURING_INITIALIZE: &str = "stop_during_initialize";
/// SPEC §§6.4, 13.2: `MemberExecutionResult.launch_failure`.
pub const LAUNCH_FAILURE: &str = "launch_failure";
/// SPEC §13: `MemberExecutionResult.refused` and `IngressProvisioned.refused`.
pub const POLICY_REFUSAL: &str = "policy_refusal";
/// SPEC §17 (M80): `LoadSample.latency`.
pub const LOAD_LATENCY: &str = "load_latency";
/// SPEC §4.3: the HostDraining notice and its acknowledgement.
pub const HOST_DRAINING: &str = "host_draining";
/// ADR 0007: `DomainObservation.residents`.
pub const PROCESS_RESIDENCY: &str = "process_residency";
/// ADR 0008 (owner decision 2026-09-23): the installation fields of
/// `RuntimeProfileStatus`.
pub const INSTALLATION_FINGERPRINT: &str = "installation_fingerprint";
/// ADR 0018: PublishProfiles / RetireProfile from the host and
/// ProfilesPublished / ProfileRetirement from the server. Server-to-host: the
/// server sends its two messages only to a host that declared it, and a host
/// sends its two only to a server whose SessionReady lists it.
pub const LIVE_PROFILE_UPDATE: &str = "live_profile_update";
/// ADR 0019 (discrete GPU design §8): the host observes a discrete GPU's
/// memory as its own `device` domain. One capability covers the three
/// additions a discrete host needs: `DomainObservation.kind = "device"` with
/// its `device_id`, the split `ProcessResidency.device_bytes` / `host_bytes`,
/// and launches whose footprint and chosen GPU name a device domain. The
/// server places such a launch only on a host that declared it; any other
/// host is refused `host_capability_missing:device_memory_domains` before
/// anything is sent. A unified host needs it for nothing.
pub const DEVICE_MEMORY_DOMAINS: &str = "device_memory_domains";
/// ADR 0028 §14: multi-node engine groups. Covers the Prepare and Launch group
/// plans' engine, topology, generation, role, model path and worker port, the
/// member launch plan's `checkpoint_layout` (ADR 0028 §5, amendment of
/// 2026-10-07), and `ReportInventory.group`. The server places a group member
/// only on a host that declared it; any other host is refused
/// `host_capability_missing:engine_groups` before anything is sent.
pub const ENGINE_GROUPS: &str = "engine_groups";
/// SPEC §13.3 / T21: the EngineLogTail action and its result's
/// `engine_log` evidence. A host that did not declare it is refused
/// `host_capability_missing:engine_log_tail` and sent nothing.
pub const ENGINE_LOG_TAIL: &str = "engine_log_tail";
/// ADR 0014 amendment A20 (owner decision 2026-10-09): a LaunchSingle plan's
/// `checkpoint_tables` (and `CheckpointDigestEvidence.tables` from the host),
/// sent only when the engine keeps the checkpoint's tables on disk. A host
/// without it is refused `host_capability_missing:checkpoint_tables` for such
/// a launch before anything is sent; every other launch needs nothing.
pub const CHECKPOINT_TABLES: &str = "checkpoint_tables";
/// ADR 0029 §9: a LaunchSingle plan's `checkpoint_gguf` (and
/// `CheckpointDigestEvidence.gguf` from the host), sent only for a llama.cpp
/// revision. A host without it is refused
/// `host_capability_missing:checkpoint_gguf` for such a launch before
/// anything is sent; every other launch needs nothing.
pub const CHECKPOINT_GGUF: &str = "checkpoint_gguf";
/// ADR 0030 §1: the host serves decision models (`api: decisions`): it
/// resolves the field, proves such a deployment ready with a decision rather
/// than generated text, and forwards `/v1/systemone`. The server places a
/// decisions deployment only on a host that declared it; any other host is
/// refused `host_capability_missing:decisions` before anything is sent, so an
/// older host never receives a deployment whose checks it would run as chat.
pub const DECISIONS: &str = keystone_config::decisions::HOST_CAPABILITY;
/// ADR 0036 §1: the host serves embedding models (`api: embeddings`): it
/// resolves the field, proves such a deployment ready with a fixed embedding
/// rather than generated text, and forwards `/v1/embeddings`. The server
/// places an embeddings deployment only on a host that declared it; any
/// other host is refused `host_capability_missing:embeddings` before
/// anything is sent, so an older host never runs a chat probe against an
/// embedding server.
pub const EMBEDDINGS: &str = keystone_config::embeddings::HOST_CAPABILITY;
/// ADR 0041 §1: extraction launches need a host that serves the fields contract
/// and proves readiness with its declared extraction types.
pub const EXTRACTIONS: &str = keystone_config::extractions::HOST_CAPABILITY;
/// ADR 0053 §1: video launches need a host that serves `/v1/videos` custom
/// engines and proves readiness via the manifest health path and loopback check.
pub const VIDEOS: &str = keystone_config::videos::HOST_CAPABILITY;
/// ADR 0031 §9: the host runs custom engines (a profile of kind `custom`:
/// the manifest's command, its placeholders, the loopback check). The server
/// places a deployment whose selected profile is a custom engine only on a
/// host that declared it; any other is refused
/// `host_capability_missing:custom_engines` before anything is sent.
pub const CUSTOM_ENGINES: &str = keystone_config::custom::CAPABILITY;
/// ADR 0019 §3: a LaunchSingle plan's `startup_host_bytes`, sent for a launch
/// on a discrete GPU whose startup peak the server measured per memory
/// domain, and (#219) for an unmeasured one on a host that declared it, so
/// the host charges the server's figure. A host without it is refused
/// `host_capability_missing:startup_host_bytes` for a measured launch before
/// anything is sent and gets an unmeasured one without the field; every other
/// launch needs nothing.
pub const STARTUP_HOST_BYTES: &str = "startup_host_bytes";
/// ADR 0033 §13: the host runs LMCache (ADR 0033): it renders the connector,
/// owns the private server per instance and reads the `lmcache` setting of
/// its own document and of a deployment's. The server places a deployment
/// with `lmcache: required` only on a host that declared it; any other host
/// is refused `host_capability_missing:lmcache` before anything is sent. An
/// `auto` deployment on such a host runs without LMCache, as before. It also
/// covers a LaunchSingle plan's `lmcache` grant (sent only to such a host),
/// and from the host `MemberExecutionResult.lmcache`,
/// `ResidencyEvidence.engine_stopped` and `ReportLoad.lmcache`. The last is
/// sent only to a server whose SessionReady lists it ([`server_capabilities`]),
/// since an older server would refuse a report left with no load sample.
pub const LMCACHE: &str = keystone_config::lmcache::CAPABILITY;
/// ADR 0033 §§10, 13: the host honours zero data retention (memory engine
/// logs, no core dumps, no LMCache), its own `retention` setting and a
/// deployment's. The server places a deployment with `retention: zero` only
/// on a host that declared it; any other host is refused
/// `host_capability_missing:retention` before anything is sent, since it
/// would not honour it.
pub const RETENTION: &str = keystone_config::lmcache::RETENTION_CAPABILITY;
/// ADR 0034 §1: the host renders engine-driven LMCache transfer for a
/// parking residency (`--supported-transfer-mode engine_driven` on the
/// server, `lmcache.mp.mp_transfer_mode` on the connector) and its
/// launch-time check verifies the installation offers it. The server plans
/// LMCache for a parking residency only on a host that declared it; on any
/// other the launch runs with LMCache off (`host_capability_missing`), since
/// an older host would render lmcache-driven transfer for it, which deep
/// parking breaks. Nothing new travels on the wire for it.
pub const LMCACHE_ENGINE_DRIVEN: &str = keystone_config::lmcache::ENGINE_DRIVEN_CAPABILITY;
/// ADR 0032 §2, §3: the host's ingress sets Keystone's request ID as SGLang's
/// `rid` on a capable launch, and the host runs the AbortRequest action (an
/// abort posted to a retained launch's engine on loopback). The server sends
/// an AbortRequest only to a host that declared it, and counts a remote lane
/// as capable only on such a host; any other is refused
/// `host_capability_missing:request_abort` before anything is sent and keeps
/// today's settlement rule.
pub const REQUEST_ABORT: &str = "request_abort";
/// ADR 0035 §11: one model on several GPUs of one host. Covers a LaunchSingle
/// plan's rank-ordered `devices` (sent only for a launch on two or more GPUs),
/// the per-GPU process readings (`ProcessResidency.per_device`, ADR 0035 §8),
/// the `rank-N` process role and a result's per-process `rank` (§6), and the
/// listener check on built-in engines (§5). The server sends a launch on
/// several GPUs only to a host that declared it; any other host is refused
/// `host_capability_missing:local_tensor_parallel` before anything is sent.
/// Any other launch needs nothing new.
pub const LOCAL_TENSOR_PARALLEL: &str = "local_tensor_parallel";
/// ADR 0037 §6: the host reads W3C trace context: `traceparent` and
/// `tracestate` on the router's forward to its ingress, and
/// `ExecuteMember.trace_parent` on a lifecycle command. Neither is part of a
/// command's digest, so a host without it is never refused anything: the
/// server simply sends it neither (ADR 0017), and the trace ends at the
/// server's span.
pub const TRACE_CONTEXT: &str = "trace_context";
/// ADR 0039 §15: the host runs TensorFold's native line (a release root's
/// `tensorfold-native`: its render and environment, its readiness and idle
/// reads, the loopback check). The server places a revision whose effective
/// profile is `line: native` only on a host that declared it; any other is
/// refused `host_capability_missing:tensorfold_native` before anything is
/// sent, so an older host never renders a native installation with the 0.6
/// command.
pub const TENSORFOLD_NATIVE: &str = keystone_config::tensorfold_native::HOST_CAPABILITY;
/// ADR 0019 §§3–4, #225; ADR 0017 §3: a launch plan's true
/// `vllm_device_request_no_floor` selects weights-plus-KV discrete request
/// derivation. An older host would ignore it and rederive the historical
/// 75% floor. False/absent needs no capability and keeps that old derivation.
pub const VLLM_DEVICE_REQUEST_NO_FLOOR: &str = "vllm_device_request_no_floor";
/// SPEC §15.3, #236; ADR 0017 §3: a launch deployment's SGLang-only
/// `engine_config.cuda_graphs` phase object. Older hosts accept only scalar
/// booleans, which continue to need no new capability.
pub const CUDA_GRAPH_PHASES: &str = "cuda_graph_phases";
/// ADR 0017 / #235: the server accepts the editable-SGLang policy refusal.
/// A host sends it only after SessionReady advertises this capability.
pub const INSTALLATION_UNSUPPORTED: &str = "installation_unsupported";
/// SPEC §8.2 / ADR 0014 A25: the server accepts the changed-total refusal.
/// Older servers must receive a baseline refusal, never an unknown wire code.
pub const FIXED_SHARE_MEMORY_TOTAL_CHANGED: &str = "fixed_share_memory_total_changed";
/// SPEC §13.3 / T67, ADR 0017: the server accepts the `source_incomplete:*`
/// policy refusals (a local vLLM or SGLang source without a config or
/// tokenizer file). An older server ends the session on an unknown refusal
/// code, so a host sends them only after SessionReady advertises this.
pub const SOURCE_INCOMPLETE: &str = "source_incomplete";
/// ADR 0040 §10 (amending this table): the host runs host administration
/// operations: the server's HostAdminRequest and the host's HostAdminReply.
/// The server sends a HostAdminRequest only to a host that declared it; any
/// other host is refused `host_capability_missing:host_admin` and sent
/// nothing (an older host would end its session on the unknown message).
pub const HOST_ADMIN: &str = "host_admin";
/// ADR 0044 §4: durable user-local engine install operations and receipts.
pub const ENGINE_INSTALL_V1: &str = "engine_install_v1";
/// ADR 0035 §8 / SPEC §7.2 (owner decision 2026-11-13): bounded GPU
/// holders outside this Keystone in `DomainObservation`. Status only; never
/// required for placement or a server-to-host command.
pub const OUTSIDE_GPU_PROCESSES: &str = "outside_gpu_processes";
/// ADR 0036 §10 / ADR 0041 §3: the authenticated control session carries
/// live body-byte limits and their application acknowledgements. Without
/// this capability either peer keeps the legacy 8 MiB host body limit.
pub const INFERENCE_BODY_LIMITS: &str = "inference_body_limits";

/// ADR 0018: bounds on the new messages' strings and lists.
pub const MAX_REQUEST_ID: usize = 64;
pub const MAX_RETIREMENT_DEPLOYMENTS: usize = 256;
pub const MAX_REASON: usize = 512;

/// ADR 0018: what this server advertises in `SessionReady.capabilities`.
/// ADR 0033 §12: `lmcache`, so a host sends its LMCache samples; #235:
/// `installation_unsupported`, so an upgraded host may report that refusal.
pub fn server_capabilities() -> Vec<String> {
    vec![
        LIVE_PROFILE_UPDATE.to_owned(),
        LMCACHE.to_owned(),
        INSTALLATION_UNSUPPORTED.to_owned(),
        FIXED_SHARE_MEMORY_TOTAL_CHANGED.to_owned(),
        SOURCE_INCOMPLETE.to_owned(),
        STOP_DURING_INITIALIZE.to_owned(),
        INFERENCE_BODY_LIMITS.to_owned(),
    ]
}

/// ADR 0017 / #235: unknown refusal codes must not end an older server's
/// control session. Every pre-existing refusal still passes unchanged.
pub fn server_takes_refusal(server: &[String], reason: &str) -> bool {
    if reason == FIXED_SHARE_MEMORY_TOTAL_CHANGED {
        return server
            .iter()
            .any(|name| name == FIXED_SHARE_MEMORY_TOTAL_CHANGED);
    }
    if reason.starts_with("source_incomplete:") {
        return server.iter().any(|name| name == SOURCE_INCOMPLETE);
    }
    !reason.starts_with("installation_unsupported:")
        || server.iter().any(|name| name == INSTALLATION_UNSUPPORTED)
}

/// Which way a feature's messages flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The server sends it; the host must declare it before it is sent.
    ServerToHost,
    /// The host sends it; absence already means "not reported".
    HostToServer,
}

/// Every post-baseline feature this build knows.
pub const CATALOGUE: &[(&str, Direction)] = &[
    (HEARTBEATS, Direction::ServerToHost),
    (MODEL_SOURCES, Direction::ServerToHost),
    (CHECKPOINT_DIGEST, Direction::ServerToHost),
    (CHECKPOINT_SIZE_ONLY, Direction::ServerToHost),
    (STARTUP_BYTES, Direction::ServerToHost),
    (INSTANCE_INDEX, Direction::ServerToHost),
    (RESTORE_CHECKPOINT_DIGEST, Direction::ServerToHost),
    (TERMINATE_RECORDED_PROCESSES, Direction::ServerToHost),
    (STOP_DURING_INITIALIZE, Direction::ServerToHost),
    (LAUNCH_FAILURE, Direction::HostToServer),
    (POLICY_REFUSAL, Direction::HostToServer),
    (LOAD_LATENCY, Direction::HostToServer),
    (HOST_DRAINING, Direction::HostToServer),
    (PROCESS_RESIDENCY, Direction::HostToServer),
    (INSTALLATION_FINGERPRINT, Direction::HostToServer),
    (LIVE_PROFILE_UPDATE, Direction::ServerToHost),
    (DEVICE_MEMORY_DOMAINS, Direction::ServerToHost),
    (CHECKPOINT_STATE_SLOT, Direction::ServerToHost),
    (ENGINE_GROUPS, Direction::ServerToHost),
    (ENGINE_LOG_TAIL, Direction::ServerToHost),
    (CHECKPOINT_TABLES, Direction::ServerToHost),
    (CHECKPOINT_GGUF, Direction::ServerToHost),
    (DECISIONS, Direction::ServerToHost),
    (EMBEDDINGS, Direction::ServerToHost),
    (EXTRACTIONS, Direction::ServerToHost),
    (VIDEOS, Direction::ServerToHost),
    (CUSTOM_ENGINES, Direction::ServerToHost),
    (STARTUP_HOST_BYTES, Direction::ServerToHost),
    (LMCACHE, Direction::ServerToHost),
    (RETENTION, Direction::ServerToHost),
    (LMCACHE_ENGINE_DRIVEN, Direction::ServerToHost),
    (REQUEST_ABORT, Direction::ServerToHost),
    (LOCAL_TENSOR_PARALLEL, Direction::ServerToHost),
    (TRACE_CONTEXT, Direction::ServerToHost),
    (TENSORFOLD_NATIVE, Direction::ServerToHost),
    (VLLM_DEVICE_REQUEST_NO_FLOOR, Direction::ServerToHost),
    (CUDA_GRAPH_PHASES, Direction::ServerToHost),
    (INSTALLATION_UNSUPPORTED, Direction::HostToServer),
    (FIXED_SHARE_MEMORY_TOTAL_CHANGED, Direction::HostToServer),
    (SOURCE_INCOMPLETE, Direction::HostToServer),
    (HOST_ADMIN, Direction::ServerToHost),
    (ENGINE_INSTALL_V1, Direction::ServerToHost),
    (OUTSIDE_GPU_PROCESSES, Direction::HostToServer),
    (INFERENCE_BODY_LIMITS, Direction::ServerToHost),
];

/// What this build's agent declares: it implements every feature it knows.
pub fn agent_capabilities() -> Vec<String> {
    CATALOGUE
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect()
}

/// The server-to-host features a host must have for this server to place new
/// work on it: every launch carries the recorded checkpoint digest (WE3) and
/// its startup reservation, and every wake carries the recorded digest. A
/// host without them could only have its existing work stopped. A Terminate's
/// recorded identities are not among them: the server leaves them out for a
/// host without the feature, which then acts on its own journal as before.
pub const PLACEMENT_REQUIRED: &[&str] =
    &[CHECKPOINT_DIGEST, STARTUP_BYTES, RESTORE_CHECKPOINT_DIGEST];

/// The most capability names one Connect may declare.
pub const MAX_DECLARED: usize = 64;

/// The capability set a Connect declares: its list plus the two earlier
/// boolean flags. `None` when the list is malformed (too long, or a name that
/// is not a short lowercase identifier); the session is refused then. A name
/// this build does not know is kept: it grants nothing here.
pub fn declared(connect: &pb::Connect) -> Option<BTreeSet<String>> {
    if connect.capabilities.len() > MAX_DECLARED
        || !connect.capabilities.iter().all(|name| {
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
    {
        return None;
    }
    let mut set: BTreeSet<String> = connect.capabilities.iter().cloned().collect();
    if connect.heartbeats {
        set.insert(HEARTBEATS.into());
    }
    if connect.model_sources {
        set.insert(MODEL_SOURCES.into());
    }
    Some(set)
}

/// The server-to-host features `command` carries, in catalogue order. An
/// absent (default) field needs nothing: it encodes exactly as the baseline.
/// The exception is a group action: every Prepare and Launch always needs
/// `engine_groups` (ADR 0028 §14), whatever its plan holds.
pub fn required(command: &pb::ExecuteMember) -> Vec<&'static str> {
    use pb::execute_member::Action;
    let mut needs = Vec::new();
    if matches!(command.action, Some(Action::TerminateOwnedHandle(_)))
        && command
            .identity
            .as_ref()
            .is_some_and(|identity| identity.expected_state == "initializing")
    {
        needs.push(STOP_DURING_INITIALIZE);
    }
    match &command.action {
        Some(Action::LaunchSingle(plan)) => {
            if !plan.checkpoint_digest.is_empty() || plan.checkpoint_weights_bytes.is_some() {
                needs.push(CHECKPOINT_DIGEST);
            }
            if plan.startup_bytes.is_some() {
                needs.push(STARTUP_BYTES);
            }
            if plan.startup_host_bytes.is_some() {
                needs.push(STARTUP_HOST_BYTES);
            }
            if plan.checkpoint_state_slot_bytes.is_some() {
                needs.push(CHECKPOINT_STATE_SLOT);
            }
            // ADR 0035 §§11, 12: a launch on several GPUs of one host is a
            // single-host launch, never a group: its device list (and the
            // layout its rank share is sized with) needs
            // `local_tensor_parallel`, never `engine_groups`.
            if !plan.devices.is_empty() {
                needs.push(LOCAL_TENSOR_PARALLEL);
            } else if plan.checkpoint_layout.is_some() {
                needs.push(ENGINE_GROUPS);
            }
            if plan.checkpoint_tables.is_some() {
                needs.push(CHECKPOINT_TABLES);
            }
            if plan.checkpoint_gguf.is_some() {
                needs.push(CHECKPOINT_GGUF);
            }
            // ADR 0033 §§3, 6: an older host would drop the grant.
            if plan.lmcache.is_some() {
                needs.push(LMCACHE);
            }
            lmcache_needs(&plan.deployment_config, &mut needs);
            api_needs(&plan.deployment_config, &mut needs);
            launch_feature_needs(plan, &mut needs);
        }
        // ADR 0028 §14: a group plan carries fields an older host would drop.
        Some(Action::Prepare(_) | Action::Launch(_)) => needs.push(ENGINE_GROUPS),
        Some(Action::DigestCheckpoint(request)) => {
            needs.push(CHECKPOINT_DIGEST);
            if request.size_only {
                needs.push(CHECKPOINT_SIZE_ONLY);
            }
        }
        Some(Action::MaterializeSource(_)) => needs.push(MODEL_SOURCES),
        Some(Action::EngineLogTail(_)) => needs.push(ENGINE_LOG_TAIL),
        Some(Action::AbortRequest(_)) => needs.push(REQUEST_ABORT),
        _ => {}
    }
    if command
        .identity
        .as_ref()
        .is_some_and(|id| id.instance_index != 0)
    {
        needs.push(INSTANCE_INDEX);
    }
    if !command.restore_checkpoint_digest.is_empty() {
        needs.push(RESTORE_CHECKPOINT_DIGEST);
    }
    if !command.terminate_recorded_processes.is_empty() {
        needs.push(TERMINATE_RECORDED_PROCESSES);
    }
    // ADR 0028 §9, §14 (decided 2026-10-06): an older host would drop the
    // completion probe's token bound and answer a readiness probe instead.
    if command.probe_max_tokens != 0 {
        needs.push(ENGINE_GROUPS);
    }
    // ADR 0030 §1, ADR 0017: an older host would drop the decision flag and
    // answer a readiness probe instead.
    if command.probe_decision {
        needs.push(DECISIONS);
    }
    // ADR 0041 §1: older agents must never drop the extraction flag.
    if command.probe_extraction {
        needs.push(EXTRACTIONS);
    }
    // ADR 0036 §§5, 6, ADR 0017: likewise for the embedding flag.
    if command.probe_embedding {
        needs.push(EMBEDDINGS);
    }
    // ADR 0014 amendment A20: a group member's own launch carries the tables
    // as a single launch does.
    if let Some(plan) = command.group_member_launch.as_ref() {
        if plan.checkpoint_tables.is_some() {
            needs.push(CHECKPOINT_TABLES);
        }
        if plan.lmcache.is_some() {
            needs.push(LMCACHE);
        }
        lmcache_needs(&plan.deployment_config, &mut needs);
        api_needs(&plan.deployment_config, &mut needs);
        launch_feature_needs(plan, &mut needs);
    }
    needs.sort_by_key(|need| CATALOGUE.iter().position(|(name, _)| name == need));
    // ADR 0033: a grant and `lmcache: required` both name `lmcache`.
    needs.dedup();
    needs
}

/// ADR 0017 §3: the 0.2.0 launch features apply equally to single launches
/// and a group member's own launch.
fn launch_feature_needs(plan: &pb::SingleLaunchPlan, needs: &mut Vec<&'static str>) {
    if plan.vllm_device_request_no_floor {
        needs.push(VLLM_DEVICE_REQUEST_NO_FLOOR);
    }
    if cuda_graph_phases_required(&plan.deployment_config) {
        needs.push(CUDA_GRAPH_PHASES);
    }
}

/// SPEC §15.3, #236; ADR 0017 §3: whether a deployment carries the
/// SGLang-only graph phase object. Resolution validates the engine, which
/// may be selected through a host profile rather than the deployment's type.
/// Scalar booleans need no capability. Used by preflight and the send fence
/// so an older host is refused before any preliminary request is sent.
pub fn cuda_graph_phases_required(deployment_config: &str) -> bool {
    if !deployment_config.contains("cuda_graphs") {
        return false;
    }
    let Ok(document) = serde_json::from_str::<serde_json::Value>(deployment_config) else {
        return false;
    };
    document
        .get("engine_config")
        .and_then(|settings| settings.get("cuda_graphs"))
        .is_some_and(serde_json::Value::is_object)
}

/// ADR 0033 §13: what a launch's deployment document needs of the host: a
/// deployment with `lmcache: required` needs `lmcache`, one with
/// `retention: zero` needs `retention`. An older host would not honour
/// either. A document that does not parse needs nothing here; the host
/// refuses it on its own.
fn lmcache_needs(deployment_config: &str, needs: &mut Vec<&'static str>) {
    use keystone_config::lmcache::{deployment_settings, LmcacheMode, Retention};
    // Only a document that names either setting is parsed.
    if !deployment_config.contains("lmcache") && !deployment_config.contains("retention") {
        return;
    }
    let Ok(document) = serde_json::from_str::<serde_json::Value>(deployment_config) else {
        return;
    };
    let (mode, retention) = deployment_settings(&document);
    if mode == LmcacheMode::Required {
        needs.push(LMCACHE);
    }
    if retention == Retention::Zero {
        needs.push(RETENTION);
    }
}

/// ADR 0036 §1, ADR 0041 §1: non-chat launch documents need their API's
/// capability; an older host would otherwise prove them with a chat probe.
/// A document that does not parse needs nothing here; the host refuses it.
fn api_needs(deployment_config: &str, needs: &mut Vec<&'static str>) {
    // Only a document that names a gated API value is parsed.
    if !deployment_config.contains("embeddings")
        && !deployment_config.contains("extractions")
        && !deployment_config.contains("videos")
    {
        return;
    }
    let Ok(document) = serde_json::from_str::<serde_json::Value>(deployment_config) else {
        return;
    };
    match document.get("api").and_then(serde_json::Value::as_str) {
        Some("embeddings") => needs.push(EMBEDDINGS),
        Some("extractions") => {
            // ADR 0041 §1: extraction engines are custom and require both.
            needs.push(EXTRACTIONS);
            needs.push(CUSTOM_ENGINES);
        }
        Some("videos") => {
            // ADR 0053 §1: video engines are custom and require both.
            needs.push(VIDEOS);
            needs.push(CUSTOM_ENGINES);
        }
        _ => {}
    }
}

/// ADR 0017: the actions a drain-only host may still be sent. They stop,
/// close, re-prove or observe what the server already owns there; none of
/// them places, starts, wakes, parks, measures or downloads anything. An
/// engine log tail (SPEC §13.3) only reads what a retained launch wrote; a
/// request abort (ADR 0032 §3) only stops work a retained launch is running.
pub fn drain_only_permits(command: &pb::ExecuteMember) -> bool {
    use pb::execute_member::Action;
    matches!(
        command.action,
        Some(
            Action::Inspect(_)
                | Action::TerminateOwnedHandle(_)
                | Action::CloseIngress(_)
                | Action::ProbeOwnedHandle(_)
                | Action::EngineLogTail(_)
                | Action::AbortRequest(_)
        )
    )
}

/// The typed refusal for a host that is drain-only under the version policy.
pub const HOST_UPGRADE_REQUIRED: &str = "host_upgrade_required";
/// The prefix of the typed refusal for a missing capability.
pub const HOST_CAPABILITY_MISSING: &str = "host_capability_missing";

/// `host_capability_missing:<name>`.
pub fn missing(name: &str) -> String {
    format!("{HOST_CAPABILITY_MISSING}:{name}")
}

/// Whether `reason` is one of this module's typed refusals.
pub fn is_gate_refusal(reason: &str) -> bool {
    reason == HOST_UPGRADE_REQUIRED
        || reason
            .strip_prefix(HOST_CAPABILITY_MISSING)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|name| CATALOGUE.iter().any(|(known, _)| *known == name))
}

/// ADR 0028 §14: the typed refusal for placing a group member on a host that
/// did not declare `engine_groups`, or `None` when it may be placed. The server
/// calls this before it sends anything for the group.
pub fn group_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(ENGINE_GROUPS)).then(|| missing(ENGINE_GROUPS))
}

/// ADR 0030 §1: the typed refusal for placing a decisions deployment on a
/// host that did not declare `decisions`, or `None` when it may be placed.
pub fn decisions_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(DECISIONS)).then(|| missing(DECISIONS))
}

/// ADR 0036 §1: the typed refusal for placing an embeddings deployment on a
/// host that did not declare `embeddings`, or `None` when it may be placed.
pub fn embeddings_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(EMBEDDINGS)).then(|| missing(EMBEDDINGS))
}

/// ADR 0041 §1: an old host must never receive an extraction deployment.
pub fn extractions_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(EXTRACTIONS)).then(|| missing(EXTRACTIONS))
}

/// ADR 0053 §1: an old host must never receive a video deployment.
pub fn videos_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(VIDEOS)).then(|| missing(VIDEOS))
}

/// ADR 0031 §9: the typed refusal for placing a deployment on a custom
/// engine on a host that did not declare `custom_engines`, or `None` when it
/// may be placed. A decisions custom engine needs [`decisions_refusal`] too.
pub fn custom_engines_refusal(host_capabilities: &BTreeSet<String>) -> Option<String> {
    (!host_capabilities.contains(CUSTOM_ENGINES)).then(|| missing(CUSTOM_ENGINES))
}

/// ADR 0033 §§9, 10, 13: the typed refusal for placing a deployment with
/// these declared settings on a host with these settings and capabilities,
/// or `None` when it may be placed ([`keystone_config::lmcache::placement_refusal`]).
pub fn lmcache_refusal(
    host_capabilities: &BTreeSet<String>,
    mode: keystone_config::lmcache::LmcacheMode,
    retention: keystone_config::lmcache::Retention,
    host_lmcache: keystone_config::lmcache::HostLmcache,
    host_retention: keystone_config::lmcache::Retention,
) -> Option<&'static str> {
    keystone_config::lmcache::placement_refusal(
        mode,
        retention,
        host_lmcache,
        host_retention,
        |name| host_capabilities.contains(name),
    )
}

/// ADR 0035 §11: the typed refusal for placing a launch on `devices` GPUs of
/// one host on a host that did not declare `local_tensor_parallel`, or `None`
/// when it may be placed. A launch on one GPU needs nothing new.
pub fn local_tensor_parallel_refusal(
    host_capabilities: &BTreeSet<String>,
    devices: usize,
) -> Option<String> {
    (devices > 1 && !host_capabilities.contains(LOCAL_TENSOR_PARALLEL))
        .then(|| missing(LOCAL_TENSOR_PARALLEL))
}

/// ADR 0039 §15: the typed refusal for placing a revision of TensorFold's
/// native line on a host that did not declare `tensorfold_native`, or `None`
/// when it may be placed. Any other revision needs nothing new.
pub fn tensorfold_native_refusal(
    host_capabilities: &BTreeSet<String>,
    native: bool,
) -> Option<String> {
    (native && !host_capabilities.contains(TENSORFOLD_NATIVE)).then(|| missing(TENSORFOLD_NATIVE))
}

/// ADR 0017: why `command` may not be sent to a host with this policy state
/// and capability set, or `None` when it may.
pub fn refusal(
    drain_only: bool,
    capabilities: &BTreeSet<String>,
    command: &pb::ExecuteMember,
) -> Option<String> {
    if drain_only && !drain_only_permits(command) {
        return Some(HOST_UPGRADE_REQUIRED.into());
    }
    required(command)
        .into_iter()
        .find(|need| !capabilities.contains(*need))
        .map(missing)
}

#[cfg(test)]
mod extraction_tests {
    use super::*;

    // T50: the launch document gates extraction before anything reaches an old host.
    #[test]
    fn extraction_launch_requires_both_host_capabilities() {
        let command = pb::ExecuteMember {
            action: Some(pb::execute_member::Action::LaunchSingle(
                pb::SingleLaunchPlan {
                    deployment_config: r#"{"api":"extractions"}"#.into(),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let needs = required(&command);
        assert!(needs.contains(&EXTRACTIONS));
        assert!(needs.contains(&CUSTOM_ENGINES));
        for (declared, expected) in [
            (vec![CUSTOM_ENGINES], Some(missing(EXTRACTIONS))),
            (vec![EXTRACTIONS], Some(missing(CUSTOM_ENGINES))),
            (vec![EXTRACTIONS, CUSTOM_ENGINES], None),
        ] {
            let declared = declared.into_iter().map(String::from).collect();
            assert_eq!(refusal(false, &declared, &command), expected);
        }
        assert_eq!(
            extractions_refusal(&BTreeSet::new()),
            Some(missing(EXTRACTIONS))
        );
        assert!(is_gate_refusal(&missing(EXTRACTIONS)));
    }
}

#[cfg(test)]
mod initializing_stop_tests {
    use super::*;

    #[test]
    fn initializing_terminate_needs_negotiation_but_the_baseline_stop_does_not() {
        let mut command = pb::ExecuteMember {
            identity: Some(pb::CommandIdentity {
                expected_state: "initializing".into(),
                ..Default::default()
            }),
            action: Some(pb::execute_member::Action::TerminateOwnedHandle(
                "launch".into(),
            )),
            ..Default::default()
        };
        assert_eq!(required(&command), vec![STOP_DURING_INITIALIZE]);
        assert_eq!(
            refusal(false, &BTreeSet::new(), &command),
            Some(missing(STOP_DURING_INITIALIZE))
        );
        let current = agent_capabilities().into_iter().collect();
        assert_eq!(refusal(false, &current, &command), None);
        assert_eq!(refusal(true, &current, &command), None);
        assert!(server_capabilities()
            .iter()
            .any(|name| name == STOP_DURING_INITIALIZE));
        command.identity.as_mut().unwrap().expected_state = "retained".into();
        assert!(required(&command).is_empty());
        assert_eq!(refusal(false, &BTreeSet::new(), &command), None);
    }
}

#[cfg(test)]
mod engine_install_tests {
    use super::*;

    // T58 / ADR 0017: optional installation must not change old-host placement.
    #[test]
    fn engine_install_is_explicit_optional_and_advertised_by_the_host() {
        assert!(agent_capabilities().iter().any(|c| c == ENGINE_INSTALL_V1));
        assert!(!server_capabilities().iter().any(|c| c == ENGINE_INSTALL_V1));
        assert!(!PLACEMENT_REQUIRED.contains(&ENGINE_INSTALL_V1));
        assert!(!declared(&pb::Connect::default())
            .unwrap()
            .contains(ENGINE_INSTALL_V1));
    }
}
