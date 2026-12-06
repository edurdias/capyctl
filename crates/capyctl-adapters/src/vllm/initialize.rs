//! The vLLM Initialize step (Spec §4). The builder does the whole step: render,
//! spawn through the director's tool, wait for readiness while watching the
//! process, probe once, enumerate the group, and report identities and facts.
//!
//! The builder never learns where identities are recorded: the tool the director
//! hands it makes the spawn durable, so a step that dies mid-launch still leaves
//! an owner behind an identity somebody else wrote down.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use capyctl_domain::completion::{
    EffectObservation, ExecutionIdentities, Milestone, Presence, ProcessIdentity,
};

use crate::engine_env::SYSTEM_PATH;
use crate::traits::{EngineAdapter, MemberRef, Readiness, RuntimeCommand, RuntimeError};
use crate::vllm::adapter::VllmAdapter;
use crate::vllm::args::{redact_text, render_command};

/// How often the builder asks the engine whether it is serving the model. vLLM's
/// startup is minutes of weight staging on this hardware, so a tighter poll only
/// buys load on the engine's own event loop.
const READINESS_POLL: Duration = Duration::from_millis(500);

/// How far ahead of the coordinator's bound the builder gives up. The builder's
/// reason — deadline, dead process, unanswered probe — is worth more than a bare
/// timeout, so it must be the one that arrives first (Spec §4).
const BUILDER_MARGIN_MS: i64 = 2_000;

/// SPEC §13.3 / T21: variables an engine may take from the agent's own
/// environment. Everything else it sees is named here by capyctl.
const PASS_THROUGH: &[&str] = &["HOME", "CUDA_VISIBLE_DEVICES"];

/// Every variable a vLLM engine may be started with (SPEC §13.3 / T21). The
/// launcher clears the agent's environment, so this is all the engine sees.
pub const ENGINE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "CUDA_VISIBLE_DEVICES",
    // Discrete GPU design §7: set with an index-pinned GPU, never inherited.
    "CUDA_DEVICE_ORDER",
    "HF_HUB_OFFLINE",
    "TRANSFORMERS_OFFLINE",
    "VLLM_API_KEY",
    "CAPYCTL_VLLM_ADMIN_KEY",
    "VLLM_SERVER_DEV_MODE",
    "PYTHONPATH",
    "VLLM_PLUGINS",
    "PYTHONDONTWRITEBYTECODE",
    "CAPYCTL_ENGINE_LOG",
    "CAPYCTL_EXTRA_APPROVALS",
    // SPEC §13.3 amendment (owner decisions 2026-09-25): the toolchain and
    // the JIT build limits (engine_env.rs).
    "CUDA_HOME",
    "MAX_JOBS",
    "FLASHINFER_NVCC_THREADS",
    // Owner decision 2026-10-22: the usage-reporting opt-outs, under the
    // host's `engine_telemetry: off` (engine_telemetry.rs).
    "DO_NOT_TRACK",
    "VLLM_DO_NOT_TRACK",
    "VLLM_NO_USAGE_STATS",
];

/// ADR 0028 §10 (R11): the variables a group member's launch renders beyond
/// the single-rank allowlist. Admitted only for a group plan and only as
/// rendered: never inherited, never from the resolved engine env.
const GROUP_ENV: &[&str] = &[
    "VLLM_HOST_IP",
    crate::group::GLOO_SOCKET_IFNAME,
    crate::group::GROUP_MODE_ENV,
    crate::group::GROUP_EXPECTED_ENV,
];

/// The closed environment one vLLM launch starts with: the rendered variables,
/// the keys, the engine's tool path, a few named pass-throughs, the pins
/// (no plugins, no bytecode) and, unless the host allows the engine's own
/// usage reporting, its opt-outs. Anything outside the allowlist is dropped.
fn engine_environment(
    rendered: &std::collections::BTreeMap<String, String>,
    plan: &crate::vllm::args::PlanInputVllm,
    key: &str,
    admin: Option<&str>,
    inherited: &dyn Fn(&str) -> Option<String>,
    toolchain: &std::collections::BTreeMap<String, String>,
    telemetry: crate::engine_telemetry::EngineTelemetry,
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for name in PASS_THROUGH {
        if let Some(value) = inherited(name) {
            env.insert((*name).to_string(), value);
        }
    }
    // ADR 0028 §2.1: the resolved engine env and the toolchain come before
    // everything CapyCTL renders, so a rendered or fixed value is never replaced.
    env.extend(toolchain.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.extend(rendered.iter().map(|(k, v)| (k.clone(), v.clone())));
    // Spec §3: the keys ride the environment, never argv. ADR 0028 §10 /
    // ADR 0012: the key-guarded surfaces are the head's alone; a headless
    // worker has no listener and gets no credential.
    if plan.group.as_ref().is_none_or(|group| group.is_head()) {
        env.insert("VLLM_API_KEY".into(), key.to_string());
        if let Some(admin) = admin {
            env.insert("CAPYCTL_VLLM_ADMIN_KEY".into(), admin.to_string());
        }
    }
    // The engine's runtime PATH carries its own venv bin (the JIT compile step
    // needs the venv's tools), the profile's CUDA bin when it names one, then
    // fixed system directories only (SPEC §13.3 as amended 2026-09-25).
    let path = crate::engine_env::tool_path(
        plan.engine_path_extra.as_deref(),
        plan.cuda_home.as_deref(),
        SYSTEM_PATH,
    );
    env.insert("PATH".into(), path);
    // ADR 0012 / T21: no vLLM plugin loads; SPEC §9.1: no bytecode is
    // written beside capyctl's checked runtime source; SPEC §13.3 / T67:
    // vLLM launches with Hub offline switches pinned.
    env.insert("VLLM_PLUGINS".into(), String::new());
    env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    crate::engine_env::pin_offline_switches(&mut env);
    if let Some(log) = &plan.engine_log {
        env.insert("CAPYCTL_ENGINE_LOG".into(), log.clone());
    }
    // Owner decision 2026-10-22: vLLM reports no usage off the host unless
    // the host allows it.
    crate::engine_telemetry::apply(&mut env, crate::engine_telemetry::VLLM, telemetry);
    // ADR 0028 §2.1: the resolved engine env's names join the fixed list.
    // ADR 0028 §10: a group member also keeps exactly the group names
    // `render_command` rendered (none exist for a single rank, T39).
    // ADR 0033 §3 (A7): a launch with the LMCache connector keeps the
    // telemetry switches `render_command` rendered for it.
    // ADR 0035 §4: a launch on several GPUs keeps the expected shape
    // `render_command` rendered for the entry's `tp_drift` check.
    // ADR 0037 §7: a traced launch keeps the tracing variables
    // `render_command` rendered; they are reserved names a profile or a
    // deployment cannot set, so only the rendered values ever get here.
    env.retain(|name, _| {
        ENGINE_ENV_ALLOWLIST.contains(&name.as_str())
            || plan.build_env.contains_key(name)
            || (plan.group.is_some()
                && GROUP_ENV.contains(&name.as_str())
                && rendered.contains_key(name))
            || (plan.group.is_none()
                && plan.tensor_parallel_size > 1
                && name == crate::vllm::args::TP_EXPECTED_ENV
                && rendered.contains_key(name))
            || (plan.kv_transfer_config.is_some()
                && crate::lmcache::NO_USAGE_TRACKING
                    .iter()
                    .any(|(tracking, _)| tracking == name)
                && rendered.contains_key(name))
            || (plan.engine_tracing.is_some()
                && crate::engine_tracing::VLLM_ENV.contains(&name.as_str())
                && rendered.contains_key(name))
    });
    env
}

pub(super) async fn initialize(
    adapter: &VllmAdapter,
    command: &RuntimeCommand,
) -> Result<EffectObservation, RuntimeError> {
    // ADR 0041 §1: no native engine is qualified for extractions.
    if adapter.extractions() {
        return Err(RuntimeError::Unsupported);
    }
    let context = &command.context;
    // Unsupported when any part is missing: a builder without its plan, its tools
    // or its key cannot launch anything, and must not half-run the step.
    let (plan, tools, key) = adapter.launch_parts()?;
    if !matches!(
        context.launch_settings,
        Some(capyctl_domain::launch::LaunchSettings::Vllm(_))
    ) || !matches!(context.identities, ExecutionIdentities::OwnedLaunch)
    {
        return Err(RuntimeError::Unsupported);
    }
    // One launch per incarnation: a repeat would start a second engine holding the
    // same device memory while the first is still recorded as owned.
    adapter.claim_incarnation(&context.binding_id, &context.incarnation)?;
    launch(adapter, command, plan, tools, key, Spawn::Launch).await
}

/// ADR 0033 §7: the Restore of a restart-parked launch: the Initialize body
/// again, on the launch's running server (`LmcacheLaunch::Attached`), its
/// engine spawned once for this wake step. The adapter's one-launch claim is
/// not taken again: the wake key (`"{incarnation}#wake-{step}"`) is the
/// once-only guard, one per step.
pub(super) async fn restore_engine(
    adapter: &VllmAdapter,
    command: &RuntimeCommand,
) -> Result<EffectObservation, RuntimeError> {
    // ADR 0041 §1: an extraction launch cannot restart as a chat engine.
    if adapter.extractions() {
        return Err(RuntimeError::Unsupported);
    }
    let (plan, tools, key) = adapter.launch_parts()?;
    crate::lmcache::restore_server(command)?;
    if !matches!(
        plan.lmcache.as_ref().and_then(|state| state.launch()),
        Some(crate::lmcache::LmcacheLaunch::Attached { .. })
    ) {
        return Err(RuntimeError::Unsupported);
    }
    launch(adapter, command, plan, tools, key, Spawn::Wake).await
}

/// How the engine of this step is spawned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spawn {
    /// The launch's engine (`spawn_durable`).
    Launch,
    /// ADR 0033 §7: a restart-parked launch's engine again, for this wake step.
    Wake,
}

async fn launch(
    adapter: &VllmAdapter,
    command: &RuntimeCommand,
    mut plan: crate::vllm::args::PlanInputVllm,
    tools: std::sync::Arc<dyn crate::traits::OwnedProcessLaunch>,
    key: String,
    spawn: Spawn,
) -> Result<EffectObservation, RuntimeError> {
    let context = &command.context;
    // Issue #371: refuse an incomplete local checkpoint before spawning vLLM.
    crate::engine_env::check_local_hf_source(
        &plan.model_path,
        crate::engine_env::LocalHfSourceCheck::from_vllm_args(
            plan.engine_args
                .iter()
                .chain(&plan.extra_args)
                .map(String::as_str),
        ),
    )?;
    // ADR 0033 §3 "Order": the server first, proven up and on loopback, then
    // the engine with the connector. Under `required` a server that did not
    // start ends the step here, before any engine exists.
    let connector = crate::lmcache::connect(
        plan.lmcache.as_ref(),
        &tools,
        &context.incarnation,
        &context.binding_id,
    )
    .await?;
    // ADR 0033 §4: the owned connector, rendered after the pass-through
    // validation (which refuses an LMCache connector there), in the transfer
    // mode its server serves (ADR 0034 §1).
    plan.kv_transfer_config = connector.as_ref().map(|connector| {
        crate::lmcache::vllm_kv_transfer_config(connector.rpc_port(), connector.plan().transfer)
    });

    // Spec §3: the key rides the environment, never argv.
    plan.api_key = None;
    let mut cmd =
        render_command(&plan).map_err(|e| RuntimeError::Uncertain(format!("render: {e}")))?;
    // JIT build jobs use host availability less this engine's Ready charge
    // on the compiler pool and that pool's free reserve (issue #330).
    let (toolchain, limits) = crate::engine_env::launch_environment_noted(
        &plan.build_env,
        Some(&plan.engine_bin),
        plan.cuda_home.as_deref(),
        crate::engine_env::mem_available_bytes(),
        plan.build_ready_bytes,
        plan.build_reserve_bytes,
        crate::engine_env::cpu_count(),
    );
    capyctl_domain::role_log::notice(
        capyctl_domain::role_log::Level::Notice,
        &format!("{limits} (binding {})", context.binding_id),
    );
    cmd.env = engine_environment(
        &cmd.env,
        &plan,
        &key,
        adapter.admin_key(),
        &|name| std::env::var(name).ok(),
        &toolchain,
        crate::engine_telemetry::host_setting(),
    );

    // The tool is synchronous on purpose (capyctl-launchers has no runtime), so every
    // call into it leaves the async threads free.
    let incarnation = context.incarnation.clone();
    let wake = context.token.step_id.clone();
    let spawn_tools = tools.clone();
    let api = tokio::task::spawn_blocking(move || match spawn {
        Spawn::Launch => spawn_tools.spawn_durable(&incarnation, &cmd),
        Spawn::Wake => spawn_tools.spawn_durable_wake(&incarnation, &wake, &cmd, None),
    })
    .await
    .map_err(|_| RuntimeError::Uncertain("spawn task failed".into()))??;
    // ADR 0033 §8: from here a failure before Ready is the engine's start
    // with the connector failing; ownership errors are not.
    let log = plan.engine_log.clone();
    let failed = |error: RuntimeError| {
        crate::lmcache::engine_failed(connector.as_ref(), log.as_deref(), error)
    };
    // ADR 0014 amendment A12: note any kernel build until the step ends.
    let builds = crate::kernel_builds::BuildWatch::start(tools.clone(), api.clone());

    // ADR 0028 §9, §10: a headless worker serves nothing; readiness is the
    // head's. Its step ends once its tree, its ranks' `VLLM::Worker_TP<n>`
    // processes included, is recorded and present.
    if let Some(group) = plan.group.as_ref().filter(|group| !group.is_head()) {
        let log = plan.engine_log.clone();
        return crate::group::worker_spawned(
            context,
            tools,
            api,
            group.local_ranks() as usize,
            builds,
            || {
                let tail = crate::launch_failure::log_tail(log.as_deref());
                RuntimeError::LaunchFailed(format!(
                    "{}; log tail:\n{tail}",
                    crate::launch_failure::summary(&tail, None)
                ))
            },
            format!(
                "vllm {} group worker spawned; readiness is the head's",
                adapter.fingerprint()
            ),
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
        let remaining = Duration::from_millis(u64::try_from(stop_at - now_ms()?).unwrap_or(0));
        match tokio::time::timeout(remaining, adapter.check_readiness(&member)).await {
            Err(_) => {
                return Err(failed(builds.deadline_error(
                    "readiness poll deadline reached with the engine alive",
                )));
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
            Presence::Gone => {
                let tail = crate::launch_failure::log_tail(plan.engine_log.as_deref());
                return Err(failed(RuntimeError::LaunchFailed(format!(
                    "{}; log tail:\n{tail}",
                    crate::launch_failure::summary(&tail, None)
                ))));
            }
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
                return Err(failed(connector.server_exited(plan.engine_log.as_deref())));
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
        // well-formed. Never a chat probe in its place: vLLM 0.32.0 serves a
        // decision model's checkpoint as a generating model too, so a chat
        // answer would prove nothing about `/v1/systemone`.
        tokio::time::timeout(
            probe_budget,
            crate::traits::ChatForward::decision_probe(
                adapter,
                &plan.served_model_name,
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
        // ADR 0036 §5, SPEC §6.1: an embedding model is ready when it answers
        // the fixed embedding with one finite vector whose norm is above
        // 1e-6. Never a chat probe in its place: a pooling server generates
        // nothing.
        tokio::time::timeout(
            probe_budget,
            crate::traits::ChatForward::embedding_probe(
                adapter,
                &plan.served_model_name,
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
        let body = json!({
            "model": plan.served_model_name,
            "messages": [{"role": "user", "content": "Say ready."}],
            "max_tokens": 8,
            "temperature": 0,
        });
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
            "vllm {} ready on {}; probe answered{}",
            adapter.fingerprint(),
            adapter.endpoint(),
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

fn roles(identities: &[ProcessIdentity]) -> String {
    identities
        .iter()
        .map(|i| format!("{}:{}", i.role, i.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Wall-clock milliseconds. A clock that cannot answer leaves the step uncertain
/// rather than stamping evidence with a time nobody read.
fn now_ms() -> Result<i64, RuntimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RuntimeError::Uncertain("system clock is before the epoch".into()))
        .map(|d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::engine_environment;
    use crate::vllm::args::{render_command, PlanInputVllm};
    use capyctl_domain::group::GroupMemberArgs;
    use std::collections::BTreeMap;

    fn input(group: Option<(u32, Option<&str>)>) -> PlanInputVllm {
        PlanInputVllm {
            engine_bin: "/opt/venv/bin/vllm".into(),
            model_path: "/models/m".into(),
            port: 8100,
            served_model_name: "m".into(),
            tensor_parallel_size: if group.is_some() { 2 } else { 1 },
            pipeline_parallel_size: 1,
            runtime_dir: Some("/opt/capyctl/runtime".into()),
            sleep_flags: vec!["--enable-sleep-mode".into()],
            group: group.map(|(rank, interface)| GroupMemberArgs {
                tensor_parallel: 2,
                pipeline_parallel: 1,
                nnodes: 2,
                node_rank: rank,
                head_address: "192.0.2.10".parse().unwrap(),
                rendezvous_port: 25000,
                own_address: format!("192.0.2.{}", 10 + rank).parse().unwrap(),
                worker_port: None,
                own_interface: interface.map(str::to_owned),
            }),
            ..PlanInputVllm::default()
        }
    }

    /// The final spawned environment, as `initialize` builds it, with an agent
    /// environment that tries to leak every transport family.
    fn spawned(plan: &PlanInputVllm) -> BTreeMap<String, String> {
        let rendered = render_command(plan).unwrap().env;
        let inherited = |name: &str| {
            (name.starts_with("NCCL_")
                || name.starts_with("GLOO_")
                || name.starts_with("MASTER_")
                || name == "VLLM_HOST_IP"
                || name == "HOME")
                .then(|| "inherited".to_string())
        };
        engine_environment(
            &rendered,
            plan,
            "engine-key",
            Some("admin-key"),
            &inherited,
            &BTreeMap::new(),
            crate::engine_telemetry::EngineTelemetry::Off,
        )
    }

    // T67 / issue #371: vLLM always pins both offline switches to 1,
    // regardless of the launching role's environment.
    #[test]
    fn t67_offline_switches_are_always_pinned() {
        let plan = input(None);
        for (hub, transformers) in [
            (None, None),
            (Some("1"), None),
            (None, Some("0")),
            (Some("0"), Some("0")),
        ] {
            let env = engine_environment(
                &render_command(&plan).unwrap().env,
                &plan,
                "engine-key",
                None,
                &|name| match name {
                    "HF_HUB_OFFLINE" => hub.map(str::to_owned),
                    "TRANSFORMERS_OFFLINE" => transformers.map(str::to_owned),
                    _ => None,
                },
                &BTreeMap::new(),
                crate::engine_telemetry::EngineTelemetry::Off,
            );
            assert_eq!(env.get("HF_HUB_OFFLINE").map(String::as_str), Some("1"));
            assert_eq!(
                env.get("TRANSFORMERS_OFFLINE").map(String::as_str),
                Some("1")
            );
        }
    }

    fn assert_no_transport(env: &BTreeMap<String, String>, ifname: Option<&str>) {
        assert!(!env
            .keys()
            .any(|k| k.starts_with("NCCL_") || k.starts_with("MASTER_")));
        let gloo: Vec<_> = env.keys().filter(|k| k.starts_with("GLOO_")).collect();
        match ifname {
            Some(i) => {
                assert_eq!(gloo, ["GLOO_SOCKET_IFNAME"]);
                assert_eq!(env["GLOO_SOCKET_IFNAME"], i);
            }
            None => assert!(gloo.is_empty()),
        }
    }

    // T14, T21, R11 (ADR 0028 §10): every member's spawned environment carries
    // the four rendered group names and no other transport variable.
    #[test]
    fn group_members_spawn_with_the_rendered_group_environment() {
        for rank in [0, 1] {
            for ifname in [Some("eth9"), None] {
                let plan = input(Some((rank, ifname)));
                let rendered = render_command(&plan).unwrap().env;
                let env = spawned(&plan);
                assert_eq!(env["VLLM_HOST_IP"], format!("192.0.2.{}", 10 + rank));
                assert_eq!(env["CAPYCTL_GROUP_MODE"], "1");
                assert_eq!(
                    env["CAPYCTL_GROUP_EXPECTED"],
                    rendered["CAPYCTL_GROUP_EXPECTED"]
                );
                assert_no_transport(&env, ifname);
                // Sleep-enabled workers keep the development switch.
                assert_eq!(env["VLLM_SERVER_DEV_MODE"], "1");
            }
        }
    }

    // T21, T37 (ADR 0012): the key-guarded surfaces are the head's; a headless
    // worker gets no credential.
    #[test]
    fn credentials_reach_the_head_and_single_rank_only() {
        for plan in [input(None), input(Some((0, Some("eth9"))))] {
            let env = spawned(&plan);
            assert_eq!(env["VLLM_API_KEY"], "engine-key");
            assert_eq!(env["CAPYCTL_VLLM_ADMIN_KEY"], "admin-key");
        }
        let env = spawned(&input(Some((1, Some("eth9")))));
        assert!(!env.contains_key("VLLM_API_KEY"));
        assert!(!env.contains_key("CAPYCTL_VLLM_ADMIN_KEY"));
    }

    // T39: a single-rank launch spawns with none of the group names.
    #[test]
    fn single_rank_spawn_has_no_group_names() {
        let env = spawned(&input(None));
        for name in super::GROUP_ENV {
            assert!(!env.contains_key(*name), "{name}");
        }
        assert!(!env
            .keys()
            .any(|k| k.starts_with("NCCL_") || k.starts_with("GLOO_") || k.starts_with("MASTER_")));
    }

    // T45 T21 (ADR 0033 §3, A7; found live; owner decision 2026-10-22): an
    // engine with the LMCache connector imports LMCache, so it spawns with
    // `LMCACHE_TRACK_USAGE=false` under either `engine_telemetry` setting;
    // `DO_NOT_TRACK` follows the setting alone, so under `allow` vLLM keeps
    // its own default. Without the connector CapyCTL renders no LMCache name.
    #[test]
    fn an_engine_with_the_connector_spawns_with_lmcache_telemetry_off() {
        use crate::engine_telemetry::EngineTelemetry;
        let mut plan = input(None);
        let spawn = |plan: &PlanInputVllm, telemetry: EngineTelemetry| {
            engine_environment(
                &render_command(plan).unwrap().env,
                plan,
                "engine-key",
                None,
                &|_| None,
                &BTreeMap::new(),
                telemetry,
            )
        };
        for telemetry in [EngineTelemetry::Off, EngineTelemetry::Allow] {
            assert!(!spawn(&plan, telemetry).contains_key("LMCACHE_TRACK_USAGE"));
        }
        plan.kv_transfer_config = Some(crate::lmcache::vllm_kv_transfer_config(
            25001,
            capyctl_config::lmcache::TransferMode::LmcacheDriven,
        ));
        let env = spawn(&plan, EngineTelemetry::Off);
        assert_eq!(
            (
                env["DO_NOT_TRACK"].as_str(),
                env["LMCACHE_TRACK_USAGE"].as_str()
            ),
            ("1", "false")
        );
        let env = spawn(&plan, EngineTelemetry::Allow);
        assert_eq!(env["LMCACHE_TRACK_USAGE"], "false");
        for (name, _) in crate::engine_telemetry::VLLM {
            assert!(!env.contains_key(*name), "{name}");
        }
    }

    // T48 T21 (ADR 0037 §7): a traced launch renders the endpoint in the
    // reserved block and spawns with exactly the three tracing variables; an
    // untraced one renders no tracing option and spawns with no `OTEL_*`
    // name, even when the agent's own environment has some.
    #[test]
    fn a_traced_launch_spawns_with_the_tracing_options_and_variables() {
        let mut plan = input(None);
        let spawn = |plan: &PlanInputVllm| {
            engine_environment(
                &render_command(plan).unwrap().env,
                plan,
                "engine-key",
                None,
                &|name: &str| name.starts_with("OTEL_").then(|| "inherited".to_owned()),
                &BTreeMap::new(),
                crate::engine_telemetry::EngineTelemetry::Off,
            )
        };
        let argv = render_command(&plan).unwrap().argv;
        assert!(!argv
            .iter()
            .any(|a| a.contains("otlp") || a.contains("detailed-traces")));
        assert!(!spawn(&plan).keys().any(|k| k.starts_with("OTEL_")));
        plan.engine_tracing = crate::engine_tracing::VllmTrace::for_launch(
            &crate::engine_tracing::EngineTracing::On {
                endpoint: "http://127.0.0.1:4318/v1/traces".into(),
            },
            "chat",
            0,
        );
        let argv = render_command(&plan).unwrap().argv;
        let marker = argv
            .iter()
            .position(|a| a == crate::vllm::args::USER_ARGS_MARKER)
            .unwrap();
        let flag = argv
            .iter()
            .position(|a| a == "--otlp-traces-endpoint")
            .unwrap();
        assert!(flag < marker, "rendered in the reserved block");
        assert_eq!(argv[flag + 1], "http://127.0.0.1:4318/v1/traces");
        assert!(!argv.iter().any(|a| a.contains("detailed-traces")));
        let env = spawn(&plan);
        let tracing: BTreeMap<_, _> = env
            .iter()
            .filter(|(k, _)| k.starts_with("OTEL_"))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            tracing,
            BTreeMap::from([
                ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf"),
                (
                    "OTEL_RESOURCE_ATTRIBUTES",
                    "capyctl.deployment=chat,capyctl.instance=0"
                ),
                ("OTEL_SERVICE_NAME", "vllm"),
            ])
        );
    }

    // T21 (owner decision 2026-10-22): under `engine_telemetry: off` every
    // vLLM launch, a group worker included, starts with vLLM's three
    // usage-reporting opt-outs; under `allow` none of them is set, so vLLM
    // keeps its own default.
    #[test]
    fn usage_reporting_is_off_unless_the_host_allows_it() {
        use crate::engine_telemetry::EngineTelemetry;
        for plan in [input(None), input(Some((1, Some("eth9"))))] {
            let env = spawned(&plan);
            for (name, value) in crate::engine_telemetry::VLLM {
                assert_eq!(env[*name], *value, "{name}");
            }
            let allowed = engine_environment(
                &render_command(&plan).unwrap().env,
                &plan,
                "engine-key",
                None,
                &|_| None,
                &BTreeMap::new(),
                EngineTelemetry::Allow,
            );
            for (name, _) in crate::engine_telemetry::VLLM {
                assert!(!allowed.contains_key(*name), "{name}");
            }
        }
    }

    // T46 T21 (ADR 0035 §4): a launch on two GPUs of this host spawns with
    // both GPUs in rank order (UUIDs, or indices in PCI bus order), the
    // expected shape its entry checks, the loopback pin left to the entry and
    // no group name or other transport variable; one GPU renders none of it.
    #[test]
    fn a_launch_on_two_gpus_spawns_with_its_device_list() {
        use capyctl_config::effective::CudaNamespace;
        let mut plan = input(None);
        plan.tensor_parallel_size = 2;
        for (namespaces, visible, order) in [
            (
                vec![
                    CudaNamespace::Uuid("GPU-a".into()),
                    CudaNamespace::Uuid("GPU-b".into()),
                ],
                "GPU-a,GPU-b",
                None,
            ),
            (
                vec![CudaNamespace::PciIndex(2), CudaNamespace::PciIndex(0)],
                "2,0",
                Some("PCI_BUS_ID"),
            ),
        ] {
            plan.cuda_namespaces = namespaces;
            let env = spawned(&plan);
            assert_eq!(env["CUDA_VISIBLE_DEVICES"], visible);
            assert_eq!(env.get("CUDA_DEVICE_ORDER").map(String::as_str), order);
            let expected: serde_json::Value =
                serde_json::from_str(&env[crate::vllm::args::TP_EXPECTED_ENV]).unwrap();
            assert_eq!(expected["tensor_parallel_size"], 2);
            assert_eq!(expected["distributed_executor_backend"], "mp");
            assert_eq!(
                expected["devices"],
                serde_json::json!(visible.split(',').collect::<Vec<_>>())
            );
            for name in super::GROUP_ENV {
                assert!(!env.contains_key(*name), "{name}");
            }
            assert_no_transport(&env, None);
        }
        let env = spawned(&input(None));
        assert!(!env.contains_key(crate::vllm::args::TP_EXPECTED_ENV));
    }
}
