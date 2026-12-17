//! ADR 0023 §3: one TensorFold `serve` command from a resolved plan. No shell,
//! no key: keystone starts TensorFold without one (0.6.5's key options are
//! reserved), and keystone's routed path is the only way in.
use std::collections::BTreeMap;

use keystone_config::engine_policy::{
    parse_options, tensorfold_drafts, tensorfold_parallel, typed_option_of, validate_rendered_args,
    Engine, ProfileArgError, TENSORFOLD_DRAFTS_CONFLICT, TENSORFOLD_PARALLEL,
};

use keystone_config::tensorfold_native::TensorfoldLine;
use keystone_domain::group::GroupMemberArgs;

use crate::traits::RenderedCommand;

/// Every variable a TensorFold engine may start with (SPEC §13.3 / T21).
pub const ENGINE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "CUDA_VISIBLE_DEVICES",
    "CUDA_DEVICE_ORDER",
    "HF_HUB_OFFLINE",
    "TRANSFORMERS_OFFLINE",
    "TENSORFOLD_NO_UPDATE_CHECK",
    "TENSORFOLD_CUDA_MEMORY_LIMIT_GB",
    "TORCH_EXTENSIONS_DIR",
    "KEYSTONE_ENGINE_LOG",
    "CUDA_HOME",
    "MAX_JOBS",
    "FLASHINFER_NVCC_THREADS",
    // ADR 0028 §10 (found live 2026-10-15, MN3): a group member's libnccl.
    "TF_NCCL_LIB",
    // Owner decision 2026-10-22: the usage-reporting convention, under the
    // host's `engine_telemetry: off` (engine_telemetry.rs).
    "DO_NOT_TRACK",
];
/// Variables taken from the agent's own environment.
pub(super) const PASS_THROUGH: &[&str] = &["HOME", "CUDA_VISIBLE_DEVICES"];

#[derive(Clone, PartialEq, Eq, Default)]
pub struct PlanInputTensorfold {
    /// ADR 0039 §1: the installation's line, from the effective profile.
    /// The Python line (0.6.x) renders as ADR 0023 says; the native line
    /// (1.x) renders ADR 0039 §4 and §5 (`super::native`).
    pub line: TensorfoldLine,
    pub engine_bin: String,
    pub engine_path_extra: Option<String>,
    pub cuda_home: Option<String>,
    pub build_env: BTreeMap<String, String>,
    /// SPEC §7.2: the deployment's Ready charge on the compiler memory pool,
    /// which sizes the JIT compile jobs (`engine_env::build_ready_bytes`).
    pub build_ready_bytes: u64,
    /// Issue #330: the free reserve of the pool the JIT compilers draw from,
    /// held back from the compile jobs (`engine_env::build_pool_reserve_bytes`);
    /// `None` when unknown.
    pub build_reserve_bytes: Option<u64>,
    pub model_path: String,
    pub served_model_name: String,
    pub port: u16,
    /// ADR 0023 §4: required; fixes TensorFold's KV allocation.
    pub context_length: u32,
    pub kv_dtype: Option<String>,
    pub max_tokens: Option<u32>,
    pub thinking: Option<bool>,
    /// ADR 0023 §4 (amended 2026-10-03): the requests TensorFold decodes
    /// together (`--parallel`); `None` when the host-fixed or extra arguments
    /// pass it themselves.
    pub parallel: Option<u32>,
    pub engine_args: Vec<String>,
    pub extra_args: Vec<String>,
    pub extensions_dir: Option<String>,
    pub engine_log: Option<String>,
    pub cuda_namespace: Option<keystone_config::effective::CudaNamespace>,
    /// ADR 0023 §4: the bound a launch with an existing build
    /// gives up at, in milliseconds.
    pub warm_startup_ms: i64,
    /// ADR 0023 §4 (amended 2026-10-03): the deployment's declared Ready
    /// allocation on the GPU's memory, which caps TensorFold's CUDA budget
    /// (`TENSORFOLD_CUDA_MEMORY_LIMIT_GB`). `None` renders no cap.
    pub memory_limit_bytes: Option<i64>,
    /// ADR 0028 §10: this launch's member of a two-rank group; `None` for a
    /// single-rank launch, which renders exactly as before.
    pub group: Option<GroupMemberArgs>,
    /// ADR 0028 §10 (found live 2026-10-15, MN3): the installation's
    /// `libnccl.so.2`, rendered as `TF_NCCL_LIB` for a group member. The
    /// Initialize step resolves it ([`installation_nccl_lib`]) and refuses a
    /// group launch without one.
    pub nccl_lib: Option<String>,
}

/// ADR 0028 §10 (found live 2026-10-15, MN3): TensorFold 0.6.5 and 0.6.6
/// (`tensorfold/cuda/comm.py` `_library`) load libnccl from the file named by
/// `TF_NCCL_LIB`, else `ctypes.util.find_library("nccl")`, system
/// `/usr/lib/*` and `/usr/local/lib/python3*/dist-packages`, else torch's own
/// `lib`. A pip venv keeps it in neither: it is in the `nvidia-nccl` wheel,
/// `<venv>/lib/python3*/site-packages/nvidia/nccl/lib/libnccl.so.2`. The venv
/// is the directory above the executable's `bin`; the executable's path is not
/// resolved through symlinks, which would leave the venv. The first match in
/// name order wins; torch's `lib` is the fallback, as in TensorFold.
pub fn installation_nccl_lib(engine_bin: &str) -> Option<String> {
    let venv = std::path::Path::new(engine_bin).parent()?.parent()?;
    let mut pythons: Vec<std::path::PathBuf> = std::fs::read_dir(venv.join("lib"))
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("python3"))
        .map(|entry| entry.path().join("site-packages"))
        .collect();
    pythons.sort();
    let wheel = pythons
        .iter()
        .map(|site| site.join("nvidia/nccl/lib/libnccl.so.2"))
        .find(|lib| lib.is_file());
    let torch = || {
        pythons.iter().find_map(|site| {
            let mut libs: Vec<_> = std::fs::read_dir(site.join("torch/lib"))
                .ok()?
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("libnccl"))
                        && path.to_string_lossy().contains(".so")
                })
                .collect();
            libs.sort();
            libs.into_iter().next()
        })
    };
    wheel
        .or_else(torch)
        .map(|lib| lib.to_string_lossy().into_owned())
}

/// ADR 0028 §2.1: `build_env` values may hold tokens, so Debug prints its names only.
impl std::fmt::Debug for PlanInputTensorfold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanInputTensorfold")
            .field("line", &self.line)
            .field("engine_bin", &self.engine_bin)
            .field("engine_path_extra", &self.engine_path_extra)
            .field("cuda_home", &self.cuda_home)
            .field("build_env", &self.build_env.keys().collect::<Vec<_>>())
            .field("build_ready_bytes", &self.build_ready_bytes)
            .field("build_reserve_bytes", &self.build_reserve_bytes)
            .field("model_path", &self.model_path)
            .field("served_model_name", &self.served_model_name)
            .field("port", &self.port)
            .field("context_length", &self.context_length)
            .field("kv_dtype", &self.kv_dtype)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("parallel", &self.parallel)
            .field("engine_args", &self.engine_args)
            .field("extra_args", &self.extra_args)
            .field("extensions_dir", &self.extensions_dir)
            .field("engine_log", &self.engine_log)
            .field("cuda_namespace", &self.cuda_namespace)
            .field("warm_startup_ms", &self.warm_startup_ms)
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("group", &self.group)
            .field("nccl_lib", &self.nccl_lib)
            .finish()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TensorfoldArgsError {
    #[error("reserved option {0} conflicts with a keystone-owned setting")]
    Reserved(String),
    #[error("duplicate option {0}")]
    Duplicate(String),
    #[error("malformed engine arguments: {0}")]
    Malformed(String),
    #[error("a TensorFold launch needs a context length")]
    NoContext,
    #[error("{}", TENSORFOLD_DRAFTS_CONFLICT)]
    DraftsConflict,
    #[error("TensorFold runs a group only as TP 2, PP 1 on exactly two hosts")]
    GroupShape,
    /// ADR 0039 §4, §6, §13: what the native line never renders (a drafter,
    /// a KV cache type, a group member), with the refusal's own text.
    #[error("{0}")]
    NativeRefused(String),
}

/// ADR 0028 §2, §10: TensorFold 0.6.5 serves a group only as two ranks, one GPU
/// each (`--tp 2`, no pipeline). The member must be one of those two ranks;
/// a follower has no listener, and the head's own address is the rendezvous.
fn check_group(group: &GroupMemberArgs) -> Result<(), TensorfoldArgsError> {
    let shape = group.tensor_parallel == 2
        && group.pipeline_parallel == 1
        && group.nnodes == 2
        && group.node_rank < 2
        && group.rendezvous_port != 0
        && group.worker_port.is_none()
        && (!group.is_head() || group.own_address == group.head_address);
    if shape {
        Ok(())
    } else {
        Err(TensorfoldArgsError::GroupShape)
    }
}

/// The typed flags, in TensorFold's own spelling (`tensorfold/cli_args.py`).
fn typed_args(input: &PlanInputTensorfold) -> Vec<String> {
    let mut argv = vec!["--context".to_owned(), input.context_length.to_string()];
    if let Some(parallel) = input.parallel {
        argv.extend(["--parallel".to_owned(), parallel.to_string()]);
    }
    if let Some(dtype) = &input.kv_dtype {
        argv.extend(["--kv-dtype".to_owned(), dtype.clone()]);
    }
    if let Some(tokens) = input.max_tokens {
        argv.extend(["--max-tokens".to_owned(), tokens.to_string()]);
    }
    match input.thinking {
        Some(true) => argv.push("--thinking".to_owned()),
        Some(false) => argv.push("--no-thinking".to_owned()),
        None => {}
    }
    argv
}

fn option_names(args: &[String]) -> Result<Vec<String>, TensorfoldArgsError> {
    parse_options(args)
        .map(|options| options.into_iter().map(|option| option.name).collect())
        .map_err(|error| TensorfoldArgsError::Malformed(error.to_string()))
}

/// ADR 0023 §4: a typed option in any spelling is refused in the extra
/// arguments, and in the host-fixed arguments when the typed field is set.
fn check_typed(input: &PlanInputTensorfold, typed: &[String]) -> Result<(), TensorfoldArgsError> {
    let rendered: Vec<&str> = typed
        .iter()
        .filter(|token| token.starts_with("--"))
        .filter_map(|token| typed_option_of(Engine::Tensorfold, token))
        .map(|(native, _)| native)
        .collect();
    for name in option_names(&input.engine_args)? {
        if typed_option_of(Engine::Tensorfold, &name)
            .is_some_and(|(native, _)| rendered.contains(&native))
        {
            return Err(TensorfoldArgsError::Duplicate(name));
        }
    }
    for name in option_names(&input.extra_args)? {
        if typed_option_of(Engine::Tensorfold, &name).is_some() {
            return Err(TensorfoldArgsError::Duplicate(name));
        }
    }
    Ok(())
}

pub fn render_command(input: &PlanInputTensorfold) -> Result<RenderedCommand, TensorfoldArgsError> {
    // ADR 0039 §1: only the rendering and the environment branch on the line.
    if input.line.is_native() {
        return super::native::render_command(input);
    }
    if input.context_length == 0 {
        return Err(TensorfoldArgsError::NoContext);
    }
    if let Some(group) = &input.group {
        check_group(group)?;
    }
    // ADR 0023 §3: no protected entry, so the shared policy's
    // prefix rule is the second check of the complete pass-through vector.
    let pass_through: Vec<String> = input
        .engine_args
        .iter()
        .chain(&input.extra_args)
        .cloned()
        .collect();
    validate_rendered_args(Engine::Tensorfold, &pass_through, false).map_err(
        |error| match error {
            ProfileArgError::Reserved(name) | ProfileArgError::ConfigFile(name) => {
                TensorfoldArgsError::Reserved(name)
            }
            ProfileArgError::Duplicate(name) => TensorfoldArgsError::Duplicate(name),
            other => TensorfoldArgsError::Malformed(other.to_string()),
        },
    )?;
    let typed = typed_args(input);
    check_typed(input, &typed)?;
    // ADR 0023 §4 (amended 2026-10-03): a rendered `--parallel` and a passed
    // one never both reach TensorFold.
    if input.parallel.is_some()
        && tensorfold_parallel(&pass_through)
            .map_err(|error| TensorfoldArgsError::Malformed(error.to_string()))?
            .is_some()
    {
        return Err(TensorfoldArgsError::Duplicate(
            TENSORFOLD_PARALLEL.to_owned(),
        ));
    }
    let mut argv = vec![
        input.engine_bin.clone(),
        "serve".into(),
        input.model_path.clone(),
    ];
    // ADR 0028 §10: both ranks name the two-rank world and the head's peer
    // address as TensorFold's TCP store; `--tp`, `--rank`, `--master` and
    // `--master-port` stay reserved for the user (ADR 0023 §3).
    if let Some(group) = &input.group {
        argv.extend([
            "--tp".to_owned(),
            group.tensor_parallel.to_string(),
            "--rank".to_owned(),
            group.node_rank.to_string(),
            "--master".to_owned(),
            group.head_address.to_string(),
            "--master-port".to_owned(),
            group.rendezvous_port.to_string(),
        ]);
    }
    // ADR 0028 §10: rank 0 serves HTTP, rank 1 follows it and serves nothing,
    // so the follower renders no served name and no listener.
    if input.group.as_ref().is_none_or(GroupMemberArgs::is_head) {
        argv.extend([
            // ADR 0023 §3: keystone owns the served name and the loopback listener.
            "--name".into(),
            input.served_model_name.clone(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            input.port.to_string(),
        ]);
    }
    argv.extend([
        "--no-update-check".into(),
        // ADR 0023 §3: NVIDIA only; prefix snapshots stay in memory.
        "--backend".into(),
        "cuda".into(),
        "--snapshot-dir".into(),
        "none".into(),
    ]);
    // ADR 0028 §10: the typed arguments, the drafter choice and the
    // pass-through arguments come from the same input on both ranks, so
    // context, `--parallel`, KV dtype and drafting agree, as TensorFold requires.
    argv.extend(typed);
    // ADR 0023 §3, §5: TensorFold's default `--drafter auto` would read the
    // Hugging Face cache; without an approved `--drafter` or `--no-drafts` it
    // is `none`. Some families refuse `none` on CUDA (Qwen3.8 dense), so drafts
    // turned off render `--no-drafts` alone.
    let drafts = tensorfold_drafts(&pass_through)
        .map_err(|error| TensorfoldArgsError::Malformed(error.to_string()))?;
    if drafts.names_drafter && drafts.drafts_off {
        return Err(TensorfoldArgsError::DraftsConflict);
    }
    if !drafts.names_drafter && !drafts.drafts_off {
        argv.extend(["--drafter".to_owned(), "none".to_owned()]);
    }
    argv.extend(pass_through);
    // ADR 0028 §10: TensorFold has no own-address variable, so a group member
    // renders nothing `NCCL_*`, `GLOO_*`, `MASTER_*` or `TF_COMM*` (decision 4).
    // Its NCCL is not built in, though (found live 2026-10-15, MN3): it loads
    // libnccl at run time, so a member renders the installation's library.
    let mut env = BTreeMap::new();
    env.insert("TENSORFOLD_NO_UPDATE_CHECK".into(), "1".into());
    if input.group.is_some() {
        if let Some(lib) = &input.nccl_lib {
            env.insert("TF_NCCL_LIB".into(), lib.clone());
        }
    }
    // ADR 0023 §3: the engine fetches nothing; keystone's model store does.
    env.insert("HF_HUB_OFFLINE".into(), "1".into());
    env.insert("TRANSFORMERS_OFFLINE".into(), "1".into());
    if let Some(dir) = &input.extensions_dir {
        env.insert("TORCH_EXTENSIONS_DIR".into(), dir.clone());
    }
    // ADR 0023 §4 (amended 2026-10-03, found live): without a cap TensorFold
    // grants itself the machine's free memory less a floor, and its streams'
    // caches grow into it past the declaration. TensorFold 0.6.3 and later cap that
    // grant with this variable; earlier versions ignore it.
    if let Some(bytes) = input.memory_limit_bytes.filter(|bytes| *bytes > 0) {
        env.insert("TENSORFOLD_CUDA_MEMORY_LIMIT_GB".into(), gib_text(bytes));
    }
    if let Some(namespace) = &input.cuda_namespace {
        for (name, value) in namespace.environment() {
            env.insert(name.into(), value);
        }
    }
    Ok(RenderedCommand { argv, env })
}

/// `bytes` in GiB, rounded down to a whole MiB, written exactly (a MiB is
/// 1/1024 GiB, a finite decimal): `58`, `58.5`.
pub(super) fn gib_text(bytes: i64) -> String {
    let mib = bytes >> 20;
    let (whole, rest) = (mib / 1024, mib % 1024);
    if rest == 0 {
        return whole.to_string();
    }
    // rest / 1024 = rest * 9765625 / 10^10, exactly.
    let fraction = format!("{:010}", rest * 9_765_625);
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

/// The closed environment one launch starts with (SPEC §13.3): the rendered
/// variables, the closed PATH, the toolchain limits, a few pass-throughs and,
/// unless the host allows usage reporting, `DO_NOT_TRACK=1`. A native-line
/// plan gets ADR 0039 §5's environment instead, which builds nothing and so
/// takes no `toolchain`.
pub fn engine_environment(
    rendered: &BTreeMap<String, String>,
    plan: &PlanInputTensorfold,
    inherited: &dyn Fn(&str) -> Option<String>,
    toolchain: &BTreeMap<String, String>,
    telemetry: crate::engine_telemetry::EngineTelemetry,
) -> BTreeMap<String, String> {
    if plan.line.is_native() {
        return super::native::engine_environment(rendered, plan, inherited, telemetry);
    }
    let mut env = BTreeMap::new();
    for name in PASS_THROUGH {
        if let Some(value) = inherited(name) {
            env.insert((*name).to_owned(), value);
        }
    }
    // ADR 0028 §2.1: the resolved engine env and the toolchain come before
    // everything Keystone renders, so a rendered or fixed value is never replaced.
    env.extend(toolchain.iter().map(|(k, v)| (k.clone(), v.clone())));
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
    // Owner decision 2026-10-22: TensorFold has no usage reporting of its
    // own (its release check is off on every launch, above); the convention
    // covers what it imports.
    crate::engine_telemetry::apply(&mut env, crate::engine_telemetry::DO_NOT_TRACK, telemetry);
    // ADR 0028 §2.1: the resolved engine env's names join the fixed list.
    env.retain(|name, _| {
        ENGINE_ENV_ALLOWLIST.contains(&name.as_str()) || plan.build_env.contains_key(name)
    });
    env
}
