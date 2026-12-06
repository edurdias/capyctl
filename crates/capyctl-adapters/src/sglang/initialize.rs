//! The SGLang Initialize step (Spec §4). The builder does the whole step:
//! render the protected command, spawn through the director's tool with the
//! three protected descriptors, wait for readiness while watching the process,
//! probe once, enumerate the group, and report identities and facts.
//!
//! The builder never learns where identities are recorded: the tool the
//! director hands it makes the spawn durable, so a step that dies mid-launch
//! still leaves an owner behind an identity somebody else wrote down.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use capyctl_domain::completion::{
    EffectObservation, ExecutionIdentities, Milestone, Presence, ProcessIdentity,
    StepExecutionContext,
};
use capyctl_domain::launch::LaunchSettings;

use crate::protected::ProtectedLaunchDescriptors;
use crate::traits::{EngineAdapter, MemberRef, Readiness, RuntimeCommand, RuntimeError};
use crate::vllm::args::redact_text;

use super::adapter::{LaunchCredentials, SglangAdapter};
use super::args::ProtectedDescriptorFds;

/// How often the builder asks the engine whether it is serving the model.
/// SGLang's startup is minutes of weight staging on this hardware, so a
/// tighter poll only buys load on the engine's own event loop.
const READINESS_POLL: Duration = Duration::from_millis(500);

/// How far ahead of the coordinator's bound the builder gives up. The builder's
/// reason — deadline, dead process, unanswered probe — is worth more than a bare
/// timeout, so it must be the one that arrives first (Spec §4).
const BUILDER_MARGIN_MS: i64 = 2_000;

/// Lines of engine log quoted when a launch fails.
const LOG_TAIL_LINES: usize = 20;

/// The most log bytes read for a tail. An engine that logged a gigabyte before
/// dying must not be read into memory to explain itself.
const LOG_TAIL_BYTES: usize = 64 * 1024;

/// The private descriptor the launcher reads on fd 3.
///
/// Wire contract with `runtime/sglang_entry.py`: exactly the schema version 2
/// shape the entry validates, whose `launch_scope` carries the same fields as
/// the controller's shared builder (`native_launch.rs::private_descriptor`),
/// cross-checked by the entry's `_validate_launch_scope` against the public
/// settings' binding id and incarnation. The session ULID is the coordinator
/// session the spawn factory threaded onto this adapter; the rest comes from
/// the step execution context the coordinator armed. Never log the output: it
/// carries the checkpoint root.
fn private_descriptor(
    session_id: &str,
    context: &StepExecutionContext,
    checkpoint_root: &str,
    public_settings: &serde_json::Value,
    placement_digest: Option<&str>,
) -> Result<Vec<u8>, RuntimeError> {
    let mut descriptor = json!({
        "schema_version": 2,
        "kind": "sglang_private_launch",
        "checkpoint_root": checkpoint_root,
        "public_settings": public_settings,
        "launch_scope": {
            "session_id": session_id,
            "deployment_id": context.token.deployment_id,
            "operation_id": context.token.operation_id,
            "step_id": context.token.step_id,
            "revision": context.token.revision,
            "generation": context.token.generation,
            "binding_id": context.binding_id,
            "incarnation": context.incarnation,
            "issued_at_ms": context.issued_at_ms,
            "deadline_ms": context.deadline_ms,
        },
    });
    if let Some(digest) = placement_digest {
        descriptor
            .as_object_mut()
            .ok_or_else(|| RuntimeError::Uncertain("descriptor encoding failed".into()))?
            .insert("placement_digest".into(), json!(digest));
    }
    serde_json::to_vec(&descriptor)
        .map_err(|_| RuntimeError::Uncertain("descriptor encoding failed".into()))
}

pub(super) async fn initialize(
    adapter: &SglangAdapter,
    command: &RuntimeCommand,
) -> Result<EffectObservation, RuntimeError> {
    // ADR 0041 §1: no native engine is qualified for extractions.
    if adapter.extractions() {
        return Err(RuntimeError::Unsupported);
    }
    let context = &command.context;
    // Unsupported when any part is missing: a builder without its launch, its
    // tools or its credentials cannot launch anything, and must not half-run
    // the step. A group worker has no credentials to miss (ADR 0012).
    let parts = adapter.launch_parts()?;
    if !matches!(context.launch_settings, Some(LaunchSettings::Sglang(_)))
        || !matches!(context.identities, ExecutionIdentities::OwnedLaunch)
    {
        return Err(RuntimeError::Unsupported);
    }
    // One launch per incarnation: a repeat would start a second engine holding
    // the same device memory while the first is still recorded as owned.
    adapter.claim_incarnation(&context.binding_id, &context.incarnation)?;
    launch(adapter, command, parts, Spawn::Launch).await
}

/// ADR 0033 §7: the Restore of a restart-parked launch: the Initialize body
/// again, on the launch's running server (`LmcacheLaunch::Attached`), its
/// engine spawned once for this wake step. The adapter's one-launch claim is
/// not taken again: the wake key (`"{incarnation}#wake-{step}"`) is the
/// once-only guard, one per step.
pub(super) async fn restore_engine(
    adapter: &SglangAdapter,
    command: &RuntimeCommand,
) -> Result<EffectObservation, RuntimeError> {
    // ADR 0041 §1: an extraction launch cannot restart as a chat engine.
    if adapter.extractions() {
        return Err(RuntimeError::Unsupported);
    }
    let parts = adapter.launch_parts()?;
    crate::lmcache::restore_server(command)?;
    if !matches!(
        adapter.lmcache().and_then(|state| state.launch()),
        Some(crate::lmcache::LmcacheLaunch::Attached { .. })
    ) {
        return Err(RuntimeError::Unsupported);
    }
    launch(adapter, command, parts, Spawn::Wake).await
}

/// How the engine of this step is spawned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spawn {
    /// The launch's engine (`spawn_durable_protected`).
    Launch,
    /// ADR 0033 §7: a restart-parked launch's engine again, for this wake step.
    Wake,
}

async fn launch(
    adapter: &SglangAdapter,
    command: &RuntimeCommand,
    (mut launch, tools, credentials): super::adapter::LaunchParts,
    spawn: Spawn,
) -> Result<EffectObservation, RuntimeError> {
    let context = &command.context;
    let wrapper = adapter.wrapper_path()?.to_path_buf();
    let session = adapter.session()?;
    // Issue #371: refuse an incomplete local checkpoint before spawning SGLang.
    // Draft models (EAGLE/MTP heads) consume target token IDs and do not need a
    // separate tokenizer.
    crate::engine_env::check_local_hf_source(
        launch.frozen.checkpoint_root(),
        crate::engine_env::LocalHfSourceCheck::TARGET,
    )?;
    if let Some(draft) = launch.frozen.draft_model_path() {
        crate::engine_env::check_local_hf_source(
            draft,
            crate::engine_env::LocalHfSourceCheck::DRAFT,
        )?;
    }

    // ADR 0033 §3 "Order": the server first, proven up and on loopback, then
    // the engine with the connector. Under `required` a server that did not
    // start ends the step here, before any engine exists.
    let connector = crate::lmcache::connect(
        adapter.lmcache(),
        &tools,
        &context.incarnation,
        &context.binding_id,
    )
    .await?;
    if let Some(connector) = &connector {
        // ADR 0033 §4: the owner-only connector file, named by the public
        // settings; the entry renders `enable_lmcache` and the file and pins
        // both after SGLang resolved its arguments. ADR 0034 §1: the file
        // names the transfer mode the server serves.
        let dir = connector.plan().config_dir.clone();
        let port = connector.rpc_port();
        let transfer = connector.plan().transfer;
        let file = tokio::task::spawn_blocking(move || {
            crate::lmcache::write_sglang_config(&dir, port, transfer)
        })
        .await
        .map_err(|_| RuntimeError::Uncertain("LMCache configuration task failed".into()))?
        .map_err(|e| RuntimeError::Uncertain(format!("LMCache configuration: {e}")))?;
        launch.rendered = launch.rendered.with_lmcache_config_file(&file)?;
    }
    // ADR 0037 §7: a launch decided traced names its collector in the
    // public descriptor; the entry renders and pins the owned options.
    if let Some(endpoint) = adapter.trace_endpoint() {
        launch.rendered = launch.rendered.with_trace_endpoint(endpoint)?;
    }

    // SPEC §13.3: the private descriptor and the two credentials ride protected
    // descriptors the launcher hands the child; nothing enters argv or env.
    // ADR 0028 §10, ADR 0012: a group worker is handed the private descriptor
    // and, when deep, its observation credential (ADR 0028 §12) instead.
    let private = private_descriptor(
        session,
        context,
        launch.frozen.checkpoint_root(),
        launch.rendered.public_metadata(),
        launch.frozen.metadata().placement_digest.as_deref(),
    )?;
    let descriptors = match &credentials {
        LaunchCredentials::Api { inference, admin } => {
            ProtectedLaunchDescriptors::new(&private, inference.as_bytes(), admin.as_bytes())
        }
        LaunchCredentials::Worker { observation } => ProtectedLaunchDescriptors::for_worker(
            &private,
            observation.as_deref().map(str::as_bytes),
        ),
    }
    .map_err(|e| RuntimeError::Uncertain(redact_text(&format!("protected descriptors: {e}"))))?;
    let numbers = descriptors.numbers();
    let fds = match (&credentials, numbers.as_slice()) {
        (LaunchCredentials::Api { .. }, &[launch_fd, inference_fd, admin_fd]) => {
            ProtectedDescriptorFds::for_launcher(
                i64::from(launch_fd),
                i64::from(inference_fd),
                i64::from(admin_fd),
            )?
        }
        (LaunchCredentials::Worker { .. }, &[launch_fd]) => {
            ProtectedDescriptorFds::for_worker(i64::from(launch_fd), None)?
        }
        (LaunchCredentials::Worker { .. }, &[launch_fd, observation_fd]) => {
            ProtectedDescriptorFds::for_worker(
                i64::from(launch_fd),
                Some(i64::from(observation_fd)),
            )?
        }
        _ => return Err(RuntimeError::Unsupported),
    };
    let mut cmd = launch.rendered.render_for_launcher(fds, &wrapper)?;
    // SPEC §13.3: tools come from the selected installation and fixed system
    // directories, never the caller's shell PATH. FlashInfer needs venv ninja.
    let engine_bin = std::path::Path::new(launch.frozen.executable())
        .parent()
        .ok_or(RuntimeError::Unsupported)?;
    // SPEC §13.3 as amended 2026-09-25: the profile's CUDA bin, when it names
    // one, follows the engine's own bin (engine_env.rs).
    let engine_bin = engine_bin.to_str().ok_or(RuntimeError::Unsupported)?;
    let tool_path = crate::engine_env::tool_path(
        (!engine_bin.is_empty()).then_some(engine_bin),
        launch.frozen.cuda_home(),
        "/usr/bin:/bin",
    );
    // ADR 0028 §2.1: the resolved engine env; what CapyCTL rendered or sets
    // below is never replaced by it.
    for (name, value) in launch.frozen.build_env() {
        cmd.env.entry(name.clone()).or_insert_with(|| value.clone());
    }
    cmd.env.insert("PATH".into(), tool_path);
    // JIT build jobs use host availability less this engine's Ready charge
    // on the compiler pool and that pool's free reserve (issue #330).
    // FlashInfer builds after the weights load (found live 2026-10-09).
    let (toolchain, limits) = crate::engine_env::toolchain_environment(
        launch.frozen.cuda_home(),
        launch.frozen.build_env(),
        crate::engine_env::mem_available_bytes(),
        launch.frozen.build_ready_bytes(),
        launch.frozen.build_reserve_bytes(),
        crate::engine_env::cpu_count(),
    );
    capyctl_domain::role_log::notice(
        capyctl_domain::role_log::Level::Notice,
        &format!("{limits} (binding {})", context.binding_id),
    );
    cmd.env.extend(toolchain);
    // SPEC §9.1 / T21: neither the entry nor any engine child writes bytecode
    // beside capyctl's checked runtime source.
    cmd.env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    // Owner decision 2026-10-22: SGLang and what it imports report no usage
    // off the host unless the host allows it (engine_telemetry.rs).
    crate::engine_telemetry::apply(
        &mut cmd.env,
        crate::engine_telemetry::DO_NOT_TRACK,
        crate::engine_telemetry::host_setting(),
    );
    // ADR 0014 §8, SPEC §8.2: the host's approvals for sensitive extras.
    if let Some(approvals) = adapter.extra_approvals() {
        cmd.env.insert(
            capyctl_config::engine_policy::EXTRA_APPROVALS_ENV.into(),
            approvals.into(),
        );
    }
    let debug_logs = std::env::var("CAPYCTL_DEBUG_ENGINE_LOGS").as_deref() == Ok("1");
    if debug_logs {
        cmd.env
            .insert("CAPYCTL_DEBUG_ENGINE_LOGS".into(), "1".into());
    }
    if let Some(log) = adapter.engine_log() {
        cmd.env.insert("CAPYCTL_ENGINE_LOG".into(), log.to_string());
    }
    // SPEC §9.2: a memory-saver launch enrolls its saver observation in the
    // host's private directory (the entry revalidates it and scopes it to this
    // binding); without one the launch serves and Park is refused unchanged.
    if let (true, Some(dir)) = (
        launch.frozen.settings().memory_saver,
        adapter.observation_dir(),
    ) {
        let dir = dir.to_str().ok_or(RuntimeError::Unsupported)?;
        cmd.env.insert("CAPYCTL_OBSERVATION_DIR".into(), dir.into());
    }
    // SPEC §8.2 / T21: a host-named rendezvous directory, removed by the host
    // on gone evidence; without one the entry makes its own temporary one.
    // ADR 0028 §10: a group member has no file rendezvous.
    if let (None, Some(dir)) = (launch.frozen.group(), adapter.rendezvous_dir()) {
        let dir = dir.to_str().ok_or(RuntimeError::Unsupported)?;
        cmd.env.insert("CAPYCTL_RENDEZVOUS_DIR".into(), dir.into());
    }
    // SPEC §3: the profile env allowlist rejects `CUDA_VISIBLE_DEVICES` by name
    // (`engine_policy.rs::SAFE_ENV`), so the guarded launcher sets it here as a
    // launch parameter, from the host policy's service-frozen device mapping —
    // the same physical UUID the native placement gate corroborates against the
    // published inventory digest. Setting this environment before any CUDA
    // import is the guarded-service obligation `runtime/sglang_device.py`
    // names; the entry observes the namespace, it never invents it. Absent
    // when the host published no inventory UUID, which leaves the namespace
    // unset and placement fail-closed.
    // ADR 0035 §4: on several GPUs, every one in rank order (rank r is
    // `cuda:r`): every UUID, or every index in PCI bus order.
    let metadata = launch.frozen.metadata();
    let selections = if metadata.devices.is_empty() {
        std::slice::from_ref(&metadata.device)
    } else {
        metadata.devices.as_slice()
    };
    let namespaces: Option<Vec<capyctl_config::effective::CudaNamespace>> = selections
        .iter()
        .map(
            |device| match (&device.physical_gpu_uuid, device.cuda_pci_index) {
                (Some(uuid), _) => {
                    Some(capyctl_config::effective::CudaNamespace::Uuid(uuid.clone()))
                }
                // Discrete GPU design §7 (review decision): a host with a choice of
                // GPU that published no UUID pins the selected one by its index, in
                // the PCI bus order `nvidia-smi` published it under.
                (None, Some(index)) => {
                    Some(capyctl_config::effective::CudaNamespace::PciIndex(index))
                }
                (None, None) => None,
            },
        )
        .collect();
    if let Some(namespaces) = namespaces {
        for (name, value) in capyctl_config::effective::CudaNamespace::environment_of(&namespaces) {
            cmd.env.insert(name.into(), value);
        }
    }
    // ADR 0028 §10 (R11): a group member renders its own peer address, the
    // interface holding it when the host resolved one, and the entry's group
    // switch, last so they win; no other NCCL_*, GLOO_* or MASTER_* name
    // reaches the engine.
    if let Some(group) = launch.frozen.group() {
        cmd.env.retain(|name, _| {
            !["NCCL_", "GLOO_", "MASTER_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        });
        cmd.env.insert(
            crate::group::SGLANG_HOST_IP.into(),
            group.own_address.to_string(),
        );
        if let Some(interface) = &group.own_interface {
            cmd.env
                .insert(crate::group::GLOO_SOCKET_IFNAME.into(), interface.clone());
        }
        cmd.env
            .insert(crate::group::GROUP_MODE_ENV.into(), "1".into());
    }

    // The tool is synchronous on purpose (capyctl-launchers has no runtime), so every
    // call into it leaves the async threads free.
    let incarnation = context.incarnation.clone();
    let wake = context.token.step_id.clone();
    let spawn_tools = tools.clone();
    let api = tokio::task::spawn_blocking(move || match spawn {
        Spawn::Launch => spawn_tools.spawn_durable_protected(&incarnation, &cmd, &descriptors),
        Spawn::Wake => {
            spawn_tools.spawn_durable_wake(&incarnation, &wake, &cmd, Some(&descriptors))
        }
    })
    .await
    .map_err(|_| RuntimeError::Uncertain("spawn task failed".into()))??;
    // ADR 0033 §8: from here a failure before Ready is the engine's start
    // with the connector failing; ownership errors are not.
    let failed = |error: RuntimeError| {
        crate::lmcache::engine_failed(connector.as_ref(), adapter.engine_log(), error)
    };
    // ADR 0014 amendment A12: note any kernel build until the step ends.
    let builds = crate::kernel_builds::BuildWatch::start(tools.clone(), api.clone());

    // ADR 0028 §9: readiness is the head's. A worker's health server always
    // passes and is never probed; its step ends once its tree, its ranks'
    // schedulers included (each enrolls its saver observation), is recorded
    // and present.
    if launch.rendered.is_group_worker() {
        let receipt = format!(
            "sglang {} group worker spawned; readiness is the head's",
            adapter.fingerprint()?
        );
        let ranks = launch.frozen.group().map_or(1, |group| group.local_ranks());
        return crate::group::worker_spawned(
            context,
            tools,
            api,
            ranks as usize,
            builds,
            || launch_failed(adapter, debug_logs),
            receipt,
        )
        .await;
    }

    // Spec §4: the builder ends before the coordinator's bound so its own error wins.
    let stop_at = context.deadline_ms.saturating_sub(BUILDER_MARGIN_MS);
    let member = MemberRef {
        deployment_id: context.token.deployment_id.clone(),
        member_id: context.binding_id.clone(),
    };
    loop {
        // Each poll is bounded by the smaller of the model list's own timeout
        // and the builder's remaining budget: one stalled answer must become a
        // reported poll failure, never a hang past the coordinator's bound.
        let remaining_ms = (stop_at - now_ms()?).max(0) as u64;
        let poll_budget = Duration::from_millis(remaining_ms).min(super::http::MODELS_TIMEOUT);
        match tokio::time::timeout(poll_budget, adapter.check_readiness(&member)).await {
            // Spec §4: the builder's own bound ends first, so its reason, not a
            // bare coordinator timeout, is what gets recorded.
            Err(_elapsed) => {
                return Err(failed(if now_ms()? >= stop_at {
                    builds.deadline_error("readiness poll deadline reached with the engine alive")
                } else {
                    RuntimeError::Uncertain(
                        "readiness poll deadline reached with the engine alive".into(),
                    )
                }))
            }
            Ok(Ok(Readiness::Ready)) => break,
            Ok(Ok(Readiness::Initializing)) => {}
            // Spec §3: both exits from this step are journaled, so both pass
            // redaction. Display, not Debug, so the reason carries one prefix
            // rather than nesting this one inside the error's own.
            Ok(Err(e)) => {
                return Err(RuntimeError::Uncertain(redact_text(&format!(
                    "readiness: {e}"
                ))))
            }
        }
        // Spec §4 step 4: a process that left is the answer, and waiting out the
        // deadline would only delay it.
        let presence_tools = tools.clone();
        let watched = api.clone();
        match tokio::task::spawn_blocking(move || presence_tools.present(&watched))
            .await
            .map_err(|_| RuntimeError::Uncertain("presence task failed".into()))?
        {
            Presence::Alive => {}
            // SPEC §§6.4, 13.2: an engine that left before readiness is a
            // launch failure with its own reason, not ownership uncertainty.
            Presence::Gone => return Err(failed(launch_failed(adapter, debug_logs))),
            // Unknown is retained, never absent: the step fails but says why.
            Presence::Unknown => {
                return Err(RuntimeError::Uncertain(
                    "engine presence could not be established during readiness".into(),
                ))
            }
        }
        // ADR 0033 §3: a server that exits while its engine is still starting
        // is an engine start failure with the connector.
        if let Some(connector) = &connector {
            if connector.server_gone(&tools).await {
                return Err(failed(connector.server_exited(adapter.engine_log())));
            }
        }
        if now_ms()? >= stop_at {
            return Err(failed(builds.deadline_error(
                "readiness deadline reached with the engine alive",
            )));
        }
        tokio::time::sleep(READINESS_POLL).await;
    }

    // SPEC §6.1: the served model in the list is not a model that answers. One
    // probe, through the same authenticated path inference will use.
    // Spec §4: every wait is bounded by the context deadline, and the builder's own
    // waits end first so its reason, not a bare coordinator timeout, is what gets
    // recorded. The probe is bounded by the remaining budget alone, never by the
    // transport's shorter read bound (a slow first completion is still startup).
    let probe_budget = Duration::from_millis(u64::try_from(stop_at - now_ms()?).unwrap_or(0));
    if adapter.decisions() {
        // ADR 0030 §3, SPEC §6.1: a decision model generates nothing; it is
        // ready when it answers the fixed decision completely and
        // well-formed. Never a chat probe in its place.
        tokio::time::timeout(
            probe_budget,
            crate::traits::ChatForward::decision_probe(
                adapter,
                adapter.served_name(),
                probe_budget,
            ),
        )
        .await
        .map_err(|_| failed(builds.deadline_error("probe deadline reached with the engine alive")))?
        .map_err(|e| {
            RuntimeError::Uncertain(redact_text(&format!(
                "engine listed the model but did not answer the decision probe: {e}"
            )))
        })?;
    } else if adapter.embeddings() {
        // ADR 0036 §5, SPEC §6.1: an embedding server is ready when it
        // answers the fixed embedding with one finite vector whose norm is
        // above 1e-6. Never a chat probe in its place.
        tokio::time::timeout(
            probe_budget,
            crate::traits::ChatForward::embedding_probe(
                adapter,
                adapter.served_name(),
                probe_budget,
            ),
        )
        .await
        .map_err(|_| failed(builds.deadline_error("probe deadline reached with the engine alive")))?
        .map_err(|e| {
            RuntimeError::Uncertain(redact_text(&format!(
                "engine listed the model but did not answer the embedding probe: {e}"
            )))
        })?;
    } else {
        let mut body = json!({
            "model": adapter.served_name(),
            "messages": [{"role": "user", "content": "Say ready."}],
            "max_tokens": 8,
            "temperature": 0,
        });
        // SPEC §6.1: Inkling's template defaults to effort 0.9 and ignores
        // enable_thinking. Disable it for the bounded readiness probe too.
        if adapter.http.as_ref().is_some_and(|http| http.is_inkling()) {
            body["chat_template_kwargs"] = json!({"reasoning_effort": "none"});
        }
        let answer = crate::forward::startup_probe(adapter, &body.into(), probe_budget)
            .await
            .ok_or_else(|| {
                failed(builds.deadline_error("probe deadline reached with the engine alive"))
            })?
            .map_err(|e| {
                RuntimeError::Uncertain(redact_text(&format!(
                    "engine listed the model but did not answer: {e:?}"
                )))
            })?;
        if !crate::forward::probe_answered(&answer) {
            return Err(RuntimeError::Uncertain(
                "engine answered with empty content".into(),
            ));
        }
    }

    let group_tools = tools.clone();
    let led_by = api.clone();
    let identities = tokio::task::spawn_blocking(move || group_tools.observe_group(&led_by))
        .await
        .map_err(|_| RuntimeError::Uncertain("group task failed".into()))??;
    // A group without its API process, or without a single worker, is not the
    // deployment this step was asked to build; reporting it would record an
    // ownership set that does not cover the processes holding the device.
    // ADR 0033 §3: the engine's own group alone is counted here.
    if identities.first().map(|i| i.role.as_str()) != Some("api") || identities.len() < 2 {
        return Err(RuntimeError::Uncertain(format!(
            "engine group incomplete: {}",
            roles(&identities)
        )));
    }
    // ADR 0033 §3: the launch owns both groups; LMCache is on.
    let identities = match &connector {
        Some(connector) => connector.ready(identities),
        None => identities,
    };

    Ok(EffectObservation {
        token: context.token.clone(),
        binding_id: context.binding_id.clone(),
        incarnation: context.incarnation.clone(),
        identities,
        observed_at_ms: now_ms()?,
        // The receipt carries provenance, never a credential.
        receipt: format!(
            "sglang {} ready on {}; probe answered{}",
            adapter.fingerprint()?,
            adapter.endpoint()?,
            if connector.is_some() {
                "; LMCache on"
            } else {
                ""
            }
        ),
        facts: vec![
            Milestone::AllocationsRestored,
            Milestone::WeightsUsable,
            Milestone::CacheValid,
            Milestone::ModelUsable,
        ],
        kernel_builds: builds.finish(),
        extraction_probe: None,
    })
}

/// SPEC §§6.4, 13.2: an engine that left before readiness is a launch failure
/// with its own reason, not ownership uncertainty. The summary names refused
/// options only, never values, so it is read from the tail even when the full
/// log is retained privately.
fn launch_failed(adapter: &SglangAdapter, debug_logs: bool) -> RuntimeError {
    let tail = log_tail(adapter.engine_log(), LOG_TAIL_LINES);
    let summary = crate::launch_failure::summary(&tail, None);
    RuntimeError::LaunchFailed(format!(
        "{summary}; log tail:\n{}",
        if debug_logs {
            "full native log retained privately; omitted from public diagnostics".into()
        } else {
            tail
        }
    ))
}

fn roles(identities: &[ProcessIdentity]) -> String {
    identities
        .iter()
        .map(|i| format!("{}:{}", i.role, i.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The last `lines` lines of the engine's log, bounded and redacted. The tail is
/// the engine's own account of why it left, and it is quoted into an error that
/// reaches a journal, so it is passed through redaction first (Spec §3).
fn log_tail(path: Option<&str>, lines: usize) -> String {
    let Some(path) = path else {
        return "(no engine log was configured for this launch)".into();
    };
    // Owner decision 2026-10-20: the shared reader, so a launch whose output
    // is kept in memory (`engine_logs: memory`) is explained as one with a file.
    let text = match crate::engine_log::tail_bytes(std::path::Path::new(path), LOG_TAIL_BYTES) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return format!("(engine log {path} could not be read: {e})"),
    };
    let tail: Vec<&str> = text
        .lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.is_empty() {
        return format!("(engine log {path} is empty)");
    }
    redact_text(&tail.join("\n"))
}

/// Wall-clock milliseconds. A clock that cannot answer leaves the step uncertain
/// rather than stamping evidence with a time nobody read.
fn now_ms() -> Result<i64, RuntimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RuntimeError::Uncertain("system clock is before the epoch".into()))
        .map(|d| d.as_millis() as i64)
}
