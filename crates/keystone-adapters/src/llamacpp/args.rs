//! ADR 0029 §4–§6: one `llama-server` command from a resolved plan. No shell,
//! no key: the engine listens on loopback without one, Keystone's routed path
//! is the only way in, and every option Keystone owns is rendered here once.
use std::collections::BTreeMap;

use keystone_config::effective::DeploymentApi;
use keystone_config::engine_policy::{
    normalize_option_name, parse_options, validate_rendered_args, Engine, ProfileArgError,
};
use keystone_config::llamacpp::{
    is_pooling, is_reserved, refused_env_name, slot_pool_tokens, CACHE_TYPES, EMBEDDINGS_OPTION,
    RESERVED_NEVER_RENDERED, RESERVED_RENDERED,
};
use keystone_domain::launch::LlamacppGpuLayers;

use crate::traits::RenderedCommand;

/// Every variable a llama.cpp engine may start with (SPEC §13.3 / T21), besides
/// the resolved engine environment's own names.
pub const ENGINE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "CUDA_VISIBLE_DEVICES",
    "CUDA_DEVICE_ORDER",
    "XDG_CONFIG_HOME",
    "LLAMA_CACHE",
    "KEYSTONE_ENGINE_LOG",
    // Owner decision 2026-10-22: the usage-reporting convention, under the
    // host's `engine_telemetry: off` (engine_telemetry.rs).
    "DO_NOT_TRACK",
];
/// ADR 0035 §4: a launch on several GPUs keeps NCCL on loopback, so a build
/// that links NCCL stays there if a later version opens the `tensor` mode.
/// Rendered, and let through the closed environment, for such a launch only.
const NCCL_SOCKET_IFNAME: &str = "NCCL_SOCKET_IFNAME";
/// Variables taken from the agent's own environment. `HOME` is not one:
/// llama-server would find its user configuration and cache through it
/// (ADR 0029 §6), and both are pointed at Keystone's own directories.
const PASS_THROUGH: &[&str] = &["CUDA_VISIBLE_DEVICES"];

/// ADR 0029 §4: the listener is loopback only.
const LOOPBACK: &str = "127.0.0.1";
/// ADR 0029 §4: a web page from another origin cannot read the engine's answers.
const CORS_ORIGINS: &str = "localhost";

#[derive(Clone, PartialEq, Eq, Default)]
pub struct PlanInputLlamacpp {
    pub engine_bin: String,
    pub engine_path_extra: Option<String>,
    pub cuda_home: Option<String>,
    /// ADR 0028 §2.1: the resolved engine environment (profile and deployment).
    pub build_env: BTreeMap<String, String>,
    /// ADR 0029 §9: the GGUF rendered as `--model` (absolute; the first
    /// shard of a split model).
    pub model_file: String,
    /// ADR 0029 §9: the multimodal projector (`--mmproj`), absolute.
    pub mmproj_file: Option<String>,
    /// External per-layer embedding / Engram shard (`--ple`), absolute.
    pub ple_file: Option<String>,
    /// The declared draft model (`--model-draft`), absolute (the first shard
    /// of a split draft model).
    pub draft_model_file: Option<String>,
    pub served_model_name: String,
    pub port: u16,
    /// ADR 0029 §5: each request's window.
    pub context_length: u32,
    /// ADR 0029 §5: the slot count (`--parallel`).
    pub slots: u32,
    pub n_gpu_layers: LlamacppGpuLayers,
    /// ADR 0029 §5: one cache type for keys and values.
    pub cache_type: String,
    pub engine_args: Vec<String>,
    pub extra_args: Vec<String>,
    /// ADR 0029 §6: Keystone's private, empty `XDG_CONFIG_HOME`.
    pub config_dir: String,
    /// ADR 0029 §6: Keystone's private `LLAMA_CACHE`.
    pub cache_dir: String,
    pub engine_log: Option<String>,
    /// ADR 0019 §6, ADR 0035 §4: the GPUs the engine child's namespace is
    /// narrowed to, in rank order; empty keeps the agent's own.
    pub cuda_namespaces: Vec<keystone_config::effective::CudaNamespace>,
    /// ADR 0035 §4: on several GPUs, each GPU's share of the layers
    /// (`--tensor-split`), proportional to its grant, in rank order; empty on
    /// one GPU, which renders no split.
    pub tensor_split: Vec<u64>,
    /// ADR 0036 §2: the API the deployment serves. An embeddings deployment
    /// renders `--embeddings`, and `--ubatch-size` and `--batch-size` equal
    /// to the slot window unless its arguments state them; its own
    /// `--pooling` (never `none`) is ordinary.
    pub api: DeploymentApi,
}

/// ADR 0028 §2.1: `build_env` values may hold tokens, so Debug prints its names only.
impl std::fmt::Debug for PlanInputLlamacpp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanInputLlamacpp")
            .field("engine_bin", &self.engine_bin)
            .field("engine_path_extra", &self.engine_path_extra)
            .field("cuda_home", &self.cuda_home)
            .field("build_env", &self.build_env.keys().collect::<Vec<_>>())
            .field("model_file", &self.model_file)
            .field("mmproj_file", &self.mmproj_file)
            .field("ple_file", &self.ple_file)
            .field("draft_model_file", &self.draft_model_file)
            .field("served_model_name", &self.served_model_name)
            .field("port", &self.port)
            .field("context_length", &self.context_length)
            .field("slots", &self.slots)
            .field("n_gpu_layers", &self.n_gpu_layers)
            .field("cache_type", &self.cache_type)
            .field("engine_args", &self.engine_args)
            .field("extra_args", &self.extra_args)
            .field("config_dir", &self.config_dir)
            .field("cache_dir", &self.cache_dir)
            .field("engine_log", &self.engine_log)
            .field("cuda_namespaces", &self.cuda_namespaces)
            .field("tensor_split", &self.tensor_split)
            .field("api", &self.api)
            .finish()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LlamacppArgsError {
    #[error("reserved option {0} conflicts with a keystone-owned setting")]
    Reserved(String),
    #[error("duplicate option {0}")]
    Duplicate(String),
    #[error("malformed engine arguments: {0}")]
    Malformed(String),
    #[error("a llama.cpp launch needs a context length and at least one slot that fit llama.cpp's context")]
    NoContext,
    #[error("{0} is not one of llama.cpp's cache types")]
    CacheType(String),
    #[error(
        "the rendered command holds reserved option {0} other than once, where keystone renders it"
    )]
    RenderedReserved(String),
    #[error("llama-server splits --alias at commas and trims spaces, so it cannot serve the route {0:?}; name the route without them")]
    ServedName(String),
    /// ADR 0035 §4: a layer split names one positive share per GPU.
    #[error("a launch on several GPUs needs one positive layer share per GPU, in rank order")]
    TensorSplit,
}

/// ADR 0029 §4–§6: the options Keystone renders, in this order, before the
/// host-fixed and the deployment's arguments. `stated` names the options
/// those arguments set (normalized).
fn reserved_block(
    input: &PlanInputLlamacpp,
    ctx_size: u32,
    window: u32,
    stated: &[String],
) -> Vec<String> {
    let mut argv: Vec<String> = [
        "--host",
        LOOPBACK,
        "--port",
        &input.port.to_string(),
        "--model",
        &input.model_file,
        "--alias",
        &input.served_model_name,
        // ADR 0029 §5: every slot holds the declared window, allocated at start.
        "--ctx-size",
        &ctx_size.to_string(),
        "--parallel",
        &input.slots.to_string(),
        "--no-kv-unified",
        "--gpu-layers",
        &input.n_gpu_layers.argument(),
        "--cache-type-k",
        &input.cache_type,
        "--cache-type-v",
        &input.cache_type,
        // ADR 0029 §6: nothing adjusted to free memory after the grant.
        "--fit",
        "off",
        // SPEC §12: no engine-owned host cache until designed.
        "--cache-ram",
        "0",
        "--no-context-shift",
        // ADR 0029 §10, §11: the idle gate, load reports and readiness read these.
        "--metrics",
        "--slots",
        // ADR 0008: Keystone materializes checkpoints; the engine fetches nothing.
        "--offline",
        // ADR 0029 §4.
        "--no-webui",
        "--cors-origins",
        CORS_ORIGINS,
        "--no-cors-credentials",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if let Some(projector) = &input.mmproj_file {
        argv.extend(["--mmproj".to_owned(), projector.clone()]);
    }
    if let Some(ple) = &input.ple_file {
        argv.extend(["--ple".to_owned(), ple.clone()]);
    }
    if let Some(draft) = &input.draft_model_file {
        argv.extend(["--model-draft".to_owned(), draft.clone()]);
    }
    // ADR 0029 §6 as amended by ADR 0035 §4 (owner decision 5): on several
    // GPUs the layers split across them (`layer`; `row` and `tensor` are
    // never rendered), each GPU's share proportional to its grant, the
    // first GPU of the namespace the main one. One GPU renders none of it.
    if input.tensor_split.len() > 1 {
        argv.extend([
            "--split-mode".to_owned(),
            SPLIT_MODE_LAYER.to_owned(),
            "--tensor-split".to_owned(),
            input
                .tensor_split
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(","),
            "--main-gpu".to_owned(),
            "0".to_owned(),
        ]);
    }
    // ADR 0036 §2: an embedding server, its physical batch the slot window,
    // so any input that fits the context fits one batch (llama.cpp embeds
    // an input in one ubatch). A size the arguments state wins.
    if input.api == DeploymentApi::Embeddings {
        argv.push(EMBEDDINGS_OPTION.to_owned());
        for option in [UBATCH_SIZE, BATCH_SIZE] {
            if !stated.iter().any(|name| name == option) {
                argv.extend([option.to_owned(), window.to_string()]);
            }
        }
    }
    argv
}

/// ADR 0035 §4: the one `--split-mode` Keystone renders.
const SPLIT_MODE_LAYER: &str = "layer";

/// ADR 0036 §2: the batch sizes an embeddings deployment renders unless its
/// arguments state them.
const UBATCH_SIZE: &str = "--ubatch-size";
const BATCH_SIZE: &str = "--batch-size";

/// ADR 0036 §2: an embeddings deployment's `--pooling <type>` taken out of
/// its extra arguments, which are otherwise checked as host-fixed ones are
/// (where `--pooling` stays reserved). At most one, with a value, never
/// `none` (the OpenAI route refuses it). A `--pooling=<type>` spelling is
/// left in place for the shape check to refuse.
fn without_pooling(extra_args: &[String]) -> Result<Vec<String>, LlamacppArgsError> {
    let mut rest = Vec::with_capacity(extra_args.len());
    let mut tokens = extra_args.iter();
    let mut seen = false;
    while let Some(token) = tokens.next() {
        let name = normalize_option_name(token);
        if !token.starts_with("--") || token.contains('=') || !is_pooling(&name) {
            rest.push(token.clone());
            continue;
        }
        if std::mem::replace(&mut seen, true) {
            return Err(LlamacppArgsError::Duplicate(name));
        }
        match tokens.next() {
            Some(value) if value == "none" => return Err(LlamacppArgsError::Reserved(name)),
            Some(value) if !value.starts_with('-') => {}
            _ => {
                return Err(LlamacppArgsError::Malformed(format!(
                    "{name} needs a value"
                )))
            }
        }
    }
    Ok(rest)
}

fn pass_through_error(error: ProfileArgError) -> LlamacppArgsError {
    match error {
        ProfileArgError::Reserved(name) | ProfileArgError::ReservedField { option: name, .. } => {
            LlamacppArgsError::Reserved(name)
        }
        ProfileArgError::Duplicate(name) => LlamacppArgsError::Duplicate(name),
        other => LlamacppArgsError::Malformed(other.to_string()),
    }
}

pub fn render_command(input: &PlanInputLlamacpp) -> Result<RenderedCommand, LlamacppArgsError> {
    let ctx_size =
        slot_pool_tokens(input.context_length, input.slots).ok_or(LlamacppArgsError::NoContext)?;
    // ADR 0029 §5: each slot's window, `pad256(context_length)`.
    let window = slot_pool_tokens(input.context_length, 1).ok_or(LlamacppArgsError::NoContext)?;
    if !CACHE_TYPES.contains(&input.cache_type.as_str()) {
        return Err(LlamacppArgsError::CacheType(input.cache_type.clone()));
    }
    // ADR 0035 §4: a split names one positive share per GPU of the namespace.
    let several = input.tensor_split.len() > 1;
    if input.tensor_split.contains(&0)
        || input.tensor_split.len() == 1
        || (several && input.tensor_split.len() != input.cuda_namespaces.len())
    {
        return Err(LlamacppArgsError::TensorSplit);
    }
    // ADR 0029 §10: readiness waits for `/v1/models` to list the served name
    // as rendered; llama-server would split it at commas and trim it
    // (`common/arg.cpp`, `--alias`), so such a name could never be listed.
    let served = &input.served_model_name;
    if served.is_empty() || served.contains(',') || served.trim() != served {
        return Err(LlamacppArgsError::ServedName(served.clone()));
    }
    // ADR 0029 §6: no protected entry parses these, so the exact-name policy
    // is the check of the complete pass-through vector, again at render.
    // ADR 0036 §2: an embeddings deployment's own `--pooling` is ordinary.
    let extra_checked = if input.api == DeploymentApi::Embeddings {
        without_pooling(&input.extra_args)?
    } else {
        input.extra_args.clone()
    };
    let checked: Vec<String> = input
        .engine_args
        .iter()
        .chain(&extra_checked)
        .cloned()
        .collect();
    validate_rendered_args(Engine::Llamacpp, &checked, false).map_err(pass_through_error)?;
    let pass_through: Vec<String> = input
        .engine_args
        .iter()
        .chain(&input.extra_args)
        .cloned()
        .collect();
    let stated: Vec<String> = parse_options(&pass_through)
        .map_err(|error| LlamacppArgsError::Malformed(error.to_string()))?
        .into_iter()
        .map(|option| option.name)
        .collect();
    if input.draft_model_file.is_some() {
        if let Some(conflict) = stated
            .iter()
            .find(|name| matches!(name.as_str(), "--model-draft" | "--spec-draft-model"))
        {
            return Err(LlamacppArgsError::Reserved(conflict.clone()));
        }
    }
    let mut argv = vec![input.engine_bin.clone()];
    argv.extend(reserved_block(input, ctx_size, window, &stated));
    argv.extend(pass_through);
    recheck_rendered(&argv, input.api)?;
    let mut env = BTreeMap::from([
        ("XDG_CONFIG_HOME".to_owned(), input.config_dir.clone()),
        ("LLAMA_CACHE".to_owned(), input.cache_dir.clone()),
    ]);
    if !input.cuda_namespaces.is_empty() {
        for (name, value) in
            keystone_config::effective::CudaNamespace::environment_of(&input.cuda_namespaces)
        {
            env.insert(name.into(), value);
        }
    }
    if several {
        env.insert(NCCL_SOCKET_IFNAME.into(), "lo".into());
    }
    Ok(RenderedCommand { argv, env })
}

/// The reserved options [`reserved_block`] renders on every launch, by the
/// first spelling of their row in `RESERVED_RENDERED`.
const RENDERED_ONCE: &[&str] = &[
    "--host",
    "--port",
    "--model",
    "--alias",
    "--ctx-size",
    "--parallel",
    "--kv-unified",
    "--gpu-layers",
    "--cache-type-k",
    "--cache-type-v",
    "--fit",
    "--cache-ram",
    "--context-shift",
    "--metrics",
    "--slots",
    "--offline",
    "--ui",
    "--cors-origins",
    "--cors-credentials",
];
/// Rendered when the deployment names a projector or an external PLE shard.
const RENDERED_AT_MOST_ONCE: &[&str] = &["--mmproj", "--ple"];
/// ADR 0035 §4: rendered together on a launch on several GPUs, never alone.
const RENDERED_SPLIT: &[&str] = &["--split-mode", "--tensor-split", "--main-gpu"];
/// ADR 0036 §2: the deployment's own option on an embeddings deployment.
const POOLING: &str = "--pooling";

/// ADR 0029 §6, SPEC §8.2: the rendered-argument recheck. There is no
/// in-process parser to ask, so the final vector (`argv[0]` the binary) is
/// read as llama-server reads it: every option Keystone renders appears
/// exactly once (`--mmproj` at most once; the split options all once or not
/// at all, `--split-mode` only `layer`), no other reserved option and no
/// `--name=value` spelling appears at all. ADR 0036 §2: for `api`
/// `embeddings`, `--embeddings` appears exactly once (in either spelling)
/// and `--pooling` at most once, never `none`; for any other API neither
/// appears.
pub fn recheck_rendered(argv: &[String], api: DeploymentApi) -> Result<(), LlamacppArgsError> {
    let embeddings = api == DeploymentApi::Embeddings;
    let embedding_row = RESERVED_NEVER_RENDERED
        .iter()
        .find(|row| row.contains(&EMBEDDINGS_OPTION))
        .copied()
        .unwrap_or_default();
    let args = argv.get(1..).unwrap_or_default();
    if let Some(token) = args
        .iter()
        .find(|token| token.starts_with("--") && token.contains('='))
    {
        return Err(LlamacppArgsError::RenderedReserved(token.clone()));
    }
    let options =
        parse_options(args).map_err(|error| LlamacppArgsError::Malformed(error.to_string()))?;
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for option in &options {
        if !is_reserved(&option.name) {
            continue;
        }
        if embeddings && embedding_row.contains(&option.name.as_str()) {
            *counts.entry(EMBEDDINGS_OPTION).or_default() += 1;
            continue;
        }
        if embeddings && is_pooling(&option.name) {
            if option.value.as_deref() == Some("none") {
                return Err(LlamacppArgsError::RenderedReserved(option.name.clone()));
            }
            *counts.entry(POOLING).or_default() += 1;
            continue;
        }
        let rendered = RESERVED_RENDERED
            .iter()
            .find(|row| row.contains(&option.name.as_str()))
            .map(|row| row[0])
            .filter(|head| {
                RENDERED_ONCE.contains(head)
                    || RENDERED_AT_MOST_ONCE.contains(head)
                    || RENDERED_SPLIT.contains(head)
            });
        let Some(head) = rendered else {
            return Err(LlamacppArgsError::RenderedReserved(option.name.clone()));
        };
        if head == "--split-mode" && option.value.as_deref() != Some(SPLIT_MODE_LAYER) {
            return Err(LlamacppArgsError::RenderedReserved(option.name.clone()));
        }
        *counts.entry(head).or_default() += 1;
    }
    let count = |head: &str| counts.get(head).copied().unwrap_or(0);
    if let Some(head) = RENDERED_ONCE.iter().find(|head| count(head) != 1) {
        return Err(LlamacppArgsError::RenderedReserved((*head).to_owned()));
    }
    if embeddings && count(EMBEDDINGS_OPTION) != 1 {
        return Err(LlamacppArgsError::RenderedReserved(
            EMBEDDINGS_OPTION.to_owned(),
        ));
    }
    if count(POOLING) > 1 {
        return Err(LlamacppArgsError::RenderedReserved(POOLING.to_owned()));
    }
    if let Some(head) = RENDERED_AT_MOST_ONCE.iter().find(|head| count(head) > 1) {
        return Err(LlamacppArgsError::RenderedReserved((*head).to_owned()));
    }
    let split = count(RENDERED_SPLIT[0]);
    if let Some(head) = RENDERED_SPLIT
        .iter()
        .find(|head| count(head) > 1 || count(head) != split)
    {
        return Err(LlamacppArgsError::RenderedReserved((*head).to_owned()));
    }
    Ok(())
}

/// The closed environment one launch starts with (SPEC §13.3, ADR 0029 §6):
/// the rendered variables, the closed PATH, the resolved engine environment
/// and `CUDA_VISIBLE_DEVICES` from the agent, and, unless the host allows
/// usage reporting, `DO_NOT_TRACK=1`. No `LLAMA_*` variable reaches the
/// engine but the rendered `LLAMA_CACHE`, and `XDG_CONFIG_HOME` is always
/// Keystone's.
pub fn engine_environment(
    rendered: &BTreeMap<String, String>,
    plan: &PlanInputLlamacpp,
    inherited: &dyn Fn(&str) -> Option<String>,
    telemetry: crate::engine_telemetry::EngineTelemetry,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in PASS_THROUGH {
        if let Some(value) = inherited(name) {
            env.insert((*name).to_owned(), value);
        }
    }
    // ADR 0028 §2.1: the resolved engine env comes before everything Keystone
    // renders, so a rendered value is never replaced. Resolution refused the
    // names llama-server reads in place of a reserved option, the listener,
    // the device choice or the directories (ADR 0029 §6); they are dropped
    // here again.
    env.extend(
        plan.build_env
            .iter()
            .filter(|(name, _)| !refused_env_name(name))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    env.extend(rendered.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.insert(
        "PATH".into(),
        crate::engine_env::tool_path(
            plan.engine_path_extra.as_deref(),
            plan.cuda_home.as_deref(),
            crate::engine_env::SYSTEM_PATH,
        ),
    );
    if let Some(log) = &plan.engine_log {
        env.insert("KEYSTONE_ENGINE_LOG".into(), log.clone());
    }
    // Owner decision 2026-10-22: llama-server has no usage reporting; the
    // convention is set all the same, as for every engine.
    crate::engine_telemetry::apply(&mut env, crate::engine_telemetry::DO_NOT_TRACK, telemetry);
    // ADR 0035 §4: `NCCL_SOCKET_IFNAME=lo` only as rendered for a launch on
    // several GPUs.
    env.retain(|name, _| {
        ENGINE_ENV_ALLOWLIST.contains(&name.as_str())
            || (plan.build_env.contains_key(name) && !refused_env_name(name))
            || (name == NCCL_SOCKET_IFNAME
                && plan.tensor_split.len() > 1
                && rendered.get(name).is_some_and(|value| value == "lo"))
    });
    env
}
