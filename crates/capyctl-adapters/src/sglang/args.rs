//! Secret-free input to the protected Python entrypoint, not native engine argv.
//!
//! ADR 0014 §2, §6: the descriptor carries the deployment's typed settings, its
//! memory request and its extra arguments. The wrapper maps them onto the
//! installed ServerArgs (`runtime/sglang_server_args.py`), parses extra arguments
//! with SGLang's own parser, renders the reserved subset itself and rechecks it
//! after SGLang's resolution. Native flag spellings are deliberately not inferred
//! here. The final launcher owns the
//! private launch/root descriptor and the two credential descriptors; this module
//! never resolves references, reads descriptors, or starts a process.

use crate::sglang::pinned::NATIVE_SGLANG_CONTRACT;
use crate::traits::{RenderedCommand, RuntimeError};
use capyctl_config::engine_policy::{validate_rendered_args, Engine};
use capyctl_domain::group::GroupMemberArgs;
use capyctl_domain::launch::{NativeLaunch, SglangLaunchSettings};
use serde_json::{json, Value};
use std::{fmt, net::SocketAddr, path::Path};

/// Inherited descriptor numbers selected by the final launcher. This validates
/// numeric shape only; protection, inheritance, ownership, and contents remain
/// launcher obligations. Numbers and rendering are not proof of an armed send.
#[derive(Debug)]
pub struct ProtectedDescriptorFds {
    launch: i32,
    /// The inference and admin credential descriptors; `None` for a group
    /// worker, which is handed no API credential (ADR 0012, ADR 0028 §10).
    credentials: Option<(i32, i32)>,
    /// A deep group worker's observation credential descriptor (ADR 0028
    /// §12); `None` for every other launch.
    observation: Option<i32>,
}

fn descriptor_number(value: i64) -> Result<i32, RuntimeError> {
    i32::try_from(value)
        .ok()
        .filter(|value| *value >= 3)
        .ok_or(RuntimeError::Unsupported)
}

impl ProtectedDescriptorFds {
    pub fn for_launcher(launch: i64, inference: i64, admin: i64) -> Result<Self, RuntimeError> {
        let (launch, inference, admin) = (
            descriptor_number(launch)?,
            descriptor_number(inference)?,
            descriptor_number(admin)?,
        );
        if launch == inference || launch == admin || inference == admin {
            return Err(RuntimeError::Unsupported);
        }
        Ok(Self {
            launch,
            credentials: Some((inference, admin)),
            observation: None,
        })
    }

    /// ADR 0028 §10, ADR 0012: a group worker (node_rank > 0): the private
    /// launch descriptor and, when its residency is deep, its observation
    /// credential descriptor (ADR 0028 §12).
    pub fn for_worker(launch: i64, observation: Option<i64>) -> Result<Self, RuntimeError> {
        let launch = descriptor_number(launch)?;
        let observation = observation.map(descriptor_number).transpose()?;
        if observation == Some(launch) {
            return Err(RuntimeError::Unsupported);
        }
        Ok(Self {
            launch,
            credentials: None,
            observation,
        })
    }
}

/// Validated public settings only. Checkpoint roots and credential references are
/// never retained in this object, including its Debug/Display/metadata surfaces.
///
/// This value cannot authenticate persistence or authorize launch. Only the
/// controller holding the current persisted `ArmResult::New` may hand the rendered
/// command to a supervised launcher; repeated rendering has no effects.
///
/// An ordinary profile/request is not a candidate descriptor:
/// ```compile_fail
/// # use capyctl_adapters::{sglang::SglangLaunch, PlanInput};
/// fn ordinary(input: &PlanInput) {
///     let _ = SglangLaunch::from_frozen(input);
/// }
/// ```
#[derive(Debug)]
pub struct SglangLaunch {
    executable: String,
    public: Value,
    /// ADR 0028 §10: a group worker (node_rank > 0), rendered without
    /// credential descriptors (ADR 0012: the key-guarded API is the head's).
    worker: bool,
    /// ADR 0028 §12 (R12): a deep group worker, whose saver observation is
    /// keyed by its own observation credential descriptor.
    worker_observes: bool,
}

impl SglangLaunch {
    pub fn from_frozen(frozen: &NativeLaunch) -> Result<Self, RuntimeError> {
        let m = frozen.metadata();
        let s = frozen.settings();
        let valid_reference = |value: &str| {
            !value.is_empty()
                && value.len() <= 4096
                && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        };
        if m.engine != "sglang"
            || m.recipe != NATIVE_SGLANG_CONTRACT
            || !served_name_token(&m.checkpoint_revision)
            || !ulid(&m.binding_id)
            || !ulid(&m.incarnation)
            || !served_name_token(&m.served_name)
            || !private_endpoint(&m.endpoint)
            || m.rendered_settings_digest.len() != 64
            || !m
                .rendered_settings_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !absolute_path(frozen.checkpoint_root())
            || !absolute_path(frozen.executable())
            || !valid_reference(frozen.inference_credential_ref())
            || !valid_reference(frozen.admin_credential_ref())
            || frozen.inference_credential_ref() == frozen.admin_credential_ref()
            || !valid_selection(&m.device)
            || !valid_devices(m, frozen.group().is_some())
        {
            return Err(RuntimeError::Unsupported);
        }
        let mut settings = public_settings(s)?;
        // ADR 0008 amendment 2026-10-08: the declared drafter's directory,
        // which the entry renders as `speculative_draft_model_path`. Present
        // only with a drafter, so every other descriptor is unchanged.
        if let Some(draft) = frozen.draft_model_path() {
            if !absolute_path(draft) {
                return Err(RuntimeError::Unsupported);
            }
            settings["draft_model_path"] = json!(draft);
        }
        // ADR 0028 §10: a group member's descriptor carries its group, and a
        // worker answers on its loopback worker port, never a peer address.
        let mut endpoint = m.endpoint.clone();
        if let Some(group) = frozen.group() {
            settings["group"] = public_group(group)?;
            if let Some(port) = group.worker_port.filter(|_| !group.is_head()) {
                endpoint = format!("http://127.0.0.1:{port}");
            }
        }
        // The checkpoint revision stays out of the public descriptor: the
        // entry no longer pins a checkpoint (ADR 0014 §9; WE3 verifies a digest).
        let mut public = json!({
            "schema_version": 2,
            "kind": "sglang_launch",
            "engine": m.engine,
            "binding_id": m.binding_id,
            "incarnation": m.incarnation,
            "endpoint": endpoint,
            "served_name": m.served_name,
            "rendered_settings_digest": m.rendered_settings_digest,
            "device": m.device,
            "settings": settings,
        });
        // ADR 0035 §4: a launch on several GPUs names each one, in rank
        // order; the entry runs `tp_size` = their count. Absent on one GPU,
        // whose descriptor is unchanged.
        if !m.devices.is_empty() {
            public["devices"] = json!(m.devices);
        }
        let worker = frozen.group().is_some_and(|group| !group.is_head());
        Ok(Self {
            executable: frozen.executable().into(),
            public,
            worker,
            worker_observes: worker && s.memory_saver,
        })
    }

    /// Public, secret-free serialized command metadata. Mutating a returned copy
    /// cannot change the immutable settings rendered for the launcher.
    pub fn public_metadata(&self) -> &Value {
        &self.public
    }

    /// ADR 0033 §4: the launch's LMCache connector configuration, a public
    /// setting (`lmcache_config_file`) the entry validates and renders as the
    /// reserved `enable_lmcache=True, lmcache_config_file=<path>`, pinned after
    /// SGLang resolved its arguments. Absent, the entry keeps LMCache off as
    /// before. A group member never uses LMCache (`group_unsupported`).
    pub fn with_lmcache_config_file(mut self, path: &Path) -> Result<Self, RuntimeError> {
        let path = path
            .to_str()
            .filter(|path| absolute_path(path) && !path.split('/').any(|p| p == "." || p == ".."))
            .ok_or(RuntimeError::Unsupported)?;
        if self.public["settings"].get("group").is_some() {
            return Err(RuntimeError::Unsupported);
        }
        self.public["settings"]["lmcache_config_file"] = json!(path);
        Ok(self)
    }

    /// ADR 0036 §2: an embeddings deployment's launch, a public setting
    /// (`is_embedding`, always `true`) the entry validates and renders as the
    /// reserved `is_embedding=True`, pinned after SGLang resolved its
    /// arguments. Absent, SGLang chooses its native mode (including embedding
    /// mode for decision heads); extra arguments may never select it.
    pub fn with_embedding(mut self) -> Self {
        self.public["settings"]["is_embedding"] = json!(true);
        self
    }

    /// ADR 0037 §7: the launch's engine tracing, a public setting
    /// (`trace_endpoint`, the collector's OTLP/HTTP traces URL) the entry
    /// validates and renders as the reserved `enable_trace=True,
    /// otlp_traces_endpoint=<endpoint>, otlp_service_name="sglang"`, pinned
    /// after SGLang resolved its arguments. Absent, the entry renders none of
    /// them. A group member never traces (`group`).
    pub fn with_trace_endpoint(mut self, endpoint: &str) -> Result<Self, RuntimeError> {
        if self.public["settings"].get("group").is_some()
            || endpoint.is_empty()
            || endpoint.len() > 4096
            || !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
            || endpoint
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(RuntimeError::Unsupported);
        }
        self.public["settings"]["trace_endpoint"] = json!(endpoint);
        Ok(self)
    }

    /// The final launcher substitutes three distinct protected descriptor numbers
    /// (for a group worker, the private launch descriptor and, when deep, its
    /// observation credential) only after resolving the private frozen inputs
    /// outside this renderer.
    pub fn render_for_launcher(
        &self,
        inherited: &dyn Fn(&str) -> Option<String>,
        fds: ProtectedDescriptorFds,
        wrapper: &Path,
    ) -> Result<RenderedCommand, RuntimeError> {
        Self::validate_wrapper_path(wrapper)?;
        // ADR 0012, ADR 0028 §10, §12: credentials go to every launch that
        // serves the API and to no worker; an observation credential to a deep
        // worker only.
        if self.worker != fds.credentials.is_none()
            || self.worker_observes != fds.observation.is_some()
        {
            return Err(RuntimeError::Unsupported);
        }
        let public = serde_json::to_string(&self.public).map_err(|_| RuntimeError::Unsupported)?;
        let mut argv = vec![
            self.executable.clone(),
            // Installed .pth/sitecustomize hooks otherwise run before our
            // protected entry, even in isolated mode. Trusted package paths
            // must be composed explicitly without invoking site processing.
            // SPEC §9.1 / T21: -B, so no bytecode is written beside the
            // checked source for a later import to prefer.
            "-BIS".into(),
            wrapper.to_str().ok_or(RuntimeError::Unsupported)?.into(),
            "--public-settings-json".into(),
            public,
            "--launch-descriptor-fd".into(),
            fds.launch.to_string(),
        ];
        if let Some((inference, admin)) = fds.credentials {
            argv.extend([
                "--inference-credential-fd".into(),
                inference.to_string(),
                "--admin-credential-fd".into(),
                admin.to_string(),
            ]);
        }
        if let Some(observation) = fds.observation {
            argv.extend([
                "--observation-credential-fd".into(),
                observation.to_string(),
            ]);
        }
        // ADR 0008 amendment 2026-10-17, SPEC §13.3 / T21: a plugin selection
        // naming no entry point, so SGLang loads none of the plugins its own
        // dependencies install (0.5.22: smg-grpc-servicer); spawned ranks
        // inherit it, and the entry's guard refuses any other value.
        let mut env: std::collections::BTreeMap<String, String> = [(
            capyctl_config::engine_env::SGLANG_PLUGINS.to_owned(),
            capyctl_config::engine_env::SGLANG_NO_PLUGINS.to_owned(),
        )]
        .into();
        crate::engine_env::forward_offline_switches(&mut env, inherited);
        // ADR 0033 §3 (A7): LMCache's connector runs in the engine; its usage
        // telemetry is off there too, whatever `engine_telemetry` says.
        if self.public["settings"].get("lmcache_config_file").is_some() {
            for (name, value) in crate::lmcache::NO_USAGE_TRACKING {
                env.insert(name.into(), value.into());
            }
        }
        // ADR 0037 §7: a traced launch's protocol and span level; never
        // `SGLANG_TRACE_ASYNC`.
        if self.public["settings"].get("trace_endpoint").is_some() {
            crate::engine_tracing::render_sglang_env(&mut env);
        }
        Ok(RenderedCommand { argv, env })
    }

    /// ADR 0028 §10: whether this launch is a group worker (node_rank > 0),
    /// which is handed no API credential and serves no API.
    pub fn is_group_worker(&self) -> bool {
        self.worker
    }

    /// ADR 0028 §12 (R12): whether this launch is a deep group worker, handed
    /// its own observation credential.
    pub fn worker_observes(&self) -> bool {
        self.worker_observes
    }

    /// Service configuration supplies this path, never a candidate or HTTP request.
    /// The file and its directory chain are capyctl's own runtime helpers, so they
    /// follow the owner-only rule (owner decision 2026-09-23,
    /// `crate::owner_only`): owned by root or the service user, never writable
    /// by other, and group-writable only through the owner's private group.
    /// Owner writes remain inside the service trust boundary. Recheck
    /// immediately before passing protected descriptors to a child.
    pub fn validate_wrapper_path(path: &Path) -> Result<(), RuntimeError> {
        Self::validate_wrapper_path_with(path, &crate::owner_only::system_private_group)
    }

    /// `validate_wrapper_path` with the private-group lookup supplied, so the
    /// rule is testable without editing the account database.
    #[doc(hidden)]
    pub fn validate_wrapper_path_with(
        path: &Path,
        private_group: &crate::owner_only::PrivateGroup,
    ) -> Result<(), RuntimeError> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let reject = || RuntimeError::Unsupported;
            if !path.to_str().is_some_and(absolute_path)
                || path.canonicalize().map_err(|_| reject())? != path
            {
                return Err(reject());
            }
            let service_uid = std::fs::metadata("/proc/self").map_err(|_| reject())?.uid();
            for (index, component) in path.ancestors().enumerate() {
                let metadata = std::fs::symlink_metadata(component).map_err(|_| reject())?;
                if (index == 0 && !metadata.is_file()) || (index != 0 && !metadata.is_dir()) {
                    return Err(reject());
                }
                crate::owner_only::check(&metadata, &[0, service_uid], private_group)
                    .map_err(|_| reject())?;
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, private_group);
            Err(RuntimeError::Unsupported)
        }
    }
}

impl fmt::Display for SglangLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SGLang launch {}", self.public)
    }
}

/// Most extra arguments the entry accepts (`runtime/sglang_entry.py`).
const MAX_EXTRA_ARGS: usize = 256;

/// ADR 0014 §2: the dtypes capyctl accepts by name, as the entry does.
const DTYPES: &[&str] = &["auto", "bfloat16", "float16", "float32"];

/// An engine-spelled value (quantization method, KV dtype): a short ASCII token.
fn engine_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn positive_i32(value: Option<u32>) -> bool {
    value.is_none_or(|value| value >= 1 && i32::try_from(value).is_ok())
}

/// ADR 0014 §2, §5, §6: the closed typed settings object the entry validates.
/// capyctl checks type, range and closure; whether the engine supports a value on
/// this checkpoint is the user's responsibility (ADR 0011). Reserved settings
/// are absent: the entry renders them from the binding, placement and grant.
fn public_settings(s: &SglangLaunchSettings) -> Result<Value, RuntimeError> {
    let common = &s.common;
    let memory = &s.memory;
    // ADR 0014 §5: SGLang's static pool (weights plus KV) is the request minus
    // the overhead margin; the entry turns it into `mem_fraction_static`. An
    // explicit request smaller than KV plus the placeholder margin (a declared
    // `resources:` Ready phase) cannot honour the margin: the static pool then
    // gets the declared KV cache, and never more than the whole request.
    if memory.request_bytes <= 0
        || memory.kv_cache_bytes <= 0
        || memory.kv_cache_bytes > memory.request_bytes
        || memory.margin_bytes < 0
        || memory.device_total_bytes.is_some_and(|total| total <= 0)
    {
        return Err(RuntimeError::Unsupported);
    }
    // Discrete GPU design §3, §6: a device request is `weights x 1.10 + kv`,
    // so on a discrete device the margin is a tenth of the weights share
    // (`(request - kv) / 11`) and the static pool holds the weights and the
    // KV cache. The unified placeholder margin (8 GiB) would leave a card's
    // static pool smaller than the weights it must load.
    let declared_peak = memory
        .startup_bytes
        .filter(|_| memory.share.is_some() && !s.provenance.contains_key("memory.startup"));
    // ADR 0014 A25 / T52: the declaration already covers the whole charged
    // pool, on a card too. Do not re-derive a byte-grant margin from its KV
    // bound. Undeclared descriptors retain their previous byte encoding.
    let (margin_bytes, static_bytes) = if declared_peak.is_some() {
        (memory.margin_bytes, memory.request_bytes)
    } else {
        capyctl_config::context_fit::static_pool_bytes(memory)
    };
    let expected_restore = if s.cpu_weight_backup {
        "cpu_backup"
    } else {
        "disk_reload"
    };
    if common
        .dtype
        .as_deref()
        .is_some_and(|dtype| !DTYPES.contains(&dtype))
        || common
            .quantization
            .as_deref()
            .is_some_and(|q| !engine_token(q))
        || common
            .kv_cache_dtype
            .as_deref()
            .is_some_and(|k| !engine_token(k))
        || !positive_i32(common.context_length)
        || !positive_i32(common.max_concurrent_requests)
        || !positive_i32(s.max_total_tokens)
        || !positive_i32(s.max_mamba_cache_size)
        || s.chunked_prefill_size
            .is_some_and(|size| size == 0 || size < -1)
        || !(1..=1024).contains(&s.tokenizer_workers)
        || [&s.tool_call_parser, &s.reasoning_parser]
            .into_iter()
            .flatten()
            .any(|name| !capyctl_config::parsers::valid_value(name))
        // ADR 0014 A17: `resident` needs the memory saver and no backup.
        || (s.weight_restore != expected_restore
            && !(s.weight_restore == "resident" && s.memory_saver && !s.cpu_weight_backup))
        || s.extra_args.len() > MAX_EXTRA_ARGS
        || s.extra_args.iter().any(|token| {
            token.is_empty() || token.len() > 4096 || token.chars().any(char::is_control)
        })
    {
        return Err(RuntimeError::Unsupported);
    }
    // SPEC §8.2 / ADR 0014 §3: reserved names, configuration files and
    // duplicates are refused again at render; the entry rechecks after parsing.
    validate_rendered_args(Engine::Sglang, &s.extra_args, false)
        .map_err(|_| RuntimeError::Unsupported)?;
    let mut rendered = json!({
        "dtype": common.dtype,
        "quantization": common.quantization,
        "kv_cache_dtype": common.kv_cache_dtype,
        "context_length": common.context_length,
        "max_running_requests": common.max_concurrent_requests,
        "cuda_graphs": common.cuda_graphs,
        "language_model_only": common.language_model_only,
        "trust_remote_code": common.trust_remote_code,
        "max_total_tokens": s.max_total_tokens,
        "chunked_prefill_size": s.chunked_prefill_size,
        "tokenizer_workers": s.tokenizer_workers,
        "memory_saver": s.memory_saver,
        "cpu_weight_backup": s.cpu_weight_backup,
        "weight_restore": s.weight_restore,
        "memory": public_memory(memory, margin_bytes, static_bytes, s.static_allowance_bytes),
        "extra_args": s.extra_args,
    });
    // ADR 0014 A25 / T52: the frozen settings already distinguish a declared
    // startup peak from a derived placeholder by provenance. Carry that fact
    // explicitly to Python, without changing any snapshot or no-peak digest.
    if let Some(peak) = declared_peak {
        if peak <= 0
            || peak != memory.request_bytes
            || memory.margin_bytes != 0
            || !memory.share.is_some_and(|share| peak <= share.total_bytes)
            || memory.device_total_bytes.is_some_and(|total| peak > total)
        {
            return Err(RuntimeError::Unsupported);
        }
        rendered["memory"]["declared_peak_bytes"] = json!(peak);
    }
    // ADR 0014 amendment A14: present only when CapyCTL sized a hybrid
    // model's recurrent-state pool, so every other launch renders as before.
    if let Some(slots) = s.max_mamba_cache_size {
        rendered["max_mamba_cache_size"] = json!(slots);
    }
    // ADR 0024: present only when a parser was chosen, so every earlier launch
    // renders exactly as before. `none` is the deployment's switch, never a name.
    for (key, value) in [
        ("tool_call_parser", &s.tool_call_parser),
        ("reasoning_parser", &s.reasoning_parser),
    ] {
        if let Some(name) = value
            .as_deref()
            .filter(|name| *name != capyctl_config::parsers::OFF)
        {
            rendered[key] = json!(name);
        }
    }
    Ok(rendered)
}

/// The closed memory object. `device_total_bytes` is present only on a
/// discrete device (design §6): the entry then sizes `mem_fraction_static`
/// against the card's total instead of `MemAvailable`, and a unified launch
/// renders exactly as before.
///
/// ADR 0014, note on amendment A14 (found live 2026-10-04): on a discrete
/// device whose pools CapyCTL fixed, `static_allowance_bytes` is what the
/// fraction carries beyond the static pool, because SGLang takes its fraction
/// of the GPU memory free when it starts rather than of the card's total.
fn public_memory(
    memory: &capyctl_domain::launch::MemoryRequest,
    margin_bytes: i64,
    static_bytes: i64,
    static_allowance_bytes: Option<i64>,
) -> Value {
    let mut rendered = json!({
        "request_bytes": memory.request_bytes,
        "kv_cache_bytes": memory.kv_cache_bytes,
        "margin_bytes": margin_bytes,
        "static_bytes": static_bytes,
    });
    if let Some(total) = memory.device_total_bytes {
        rendered["device_total_bytes"] = json!(total);
        if let Some(allowance) = static_allowance_bytes.filter(|bytes| *bytes > 0) {
            rendered["static_allowance_bytes"] = json!(allowance);
        }
    }
    if let Some(share) = memory.share {
        rendered["share"] = json!(share);
    }
    rendered
}

/// ADR 0028 §10: one member's closed group object, which the entry maps onto
/// the five reserved ServerArgs fields it takes from the group (`tp_size`,
/// `pp_size`, `nnodes`, `node_rank`, `dist_init_addr`) and checks again after
/// SGLang's resolution (`group_drift:<field>`). `host_ip` is the member's own
/// peer address (`SGLANG_HOST_IP`), and `gloo_socket_ifname` is present only
/// when the host resolved the interface holding it (R11). The same shape is
/// validated by `runtime/sglang_entry.py::_validate_group`.
fn public_group(group: &GroupMemberArgs) -> Result<Value, RuntimeError> {
    let ranks = group.tensor_parallel.checked_mul(group.pipeline_parallel);
    // The head is its own rendezvous address and has no worker port; a
    // worker answers on its loopback worker port.
    let ports = if group.is_head() {
        group.worker_port.is_none() && group.own_address == group.head_address
    } else {
        group.worker_port.is_some_and(|port| port != 0)
    };
    if !(1..=1024).contains(&group.tensor_parallel)
        || !(1..=1024).contains(&group.pipeline_parallel)
        || !(2..=1024).contains(&group.nnodes)
        || group.node_rank >= group.nnodes
        // ADR 0028 §2: the members split the ranks evenly.
        || ranks.is_none_or(|ranks| ranks % group.nnodes != 0)
        || group.rendezvous_port == 0
        || !ports
        || group
            .own_interface
            .as_deref()
            .is_some_and(|name| !interface_name(name))
    {
        return Err(RuntimeError::Unsupported);
    }
    let mut rendered = json!({
        "tp_size": group.tensor_parallel,
        "pp_size": group.pipeline_parallel,
        "nnodes": group.nnodes,
        "node_rank": group.node_rank,
        // An IPv6 head address is bracketed: `[addr]:port`.
        "dist_init_addr": SocketAddr::new(group.head_address, group.rendezvous_port).to_string(),
        "host_ip": group.own_address.to_string(),
    });
    if let Some(name) = &group.own_interface {
        rendered["gloo_socket_ifname"] = json!(name);
    }
    Ok(rendered)
}

/// A kernel interface name: at most 15 bytes (IFNAMSIZ less its terminator)
/// of the characters interface names use, never a path or an address.
fn interface_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn selector(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

/// The physical UUID shape `runtime/sglang_device.py` validates (`GPU-` +
/// 8-4-4-4 lowercase hex). The launcher sets the child's `CUDA_VISIBLE_DEVICES`
/// from this value, so a UUID the collector would not have observed is refused
/// before it can name a namespace.
fn physical_gpu_uuid(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("GPU-") else {
        return false;
    };
    rest.len() == 36
        && rest.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// The four reviewed selectors of one device, and its physical UUID (a
/// launch parameter) in the shape the collector observes.
fn valid_selection(device: &capyctl_domain::launch::NativeDeviceSelection) -> bool {
    selector(&device.host_id)
        && selector(&device.device_id)
        && selector(&device.memory_domain)
        && selector(&device.hardware_fingerprint)
        && device
            .physical_gpu_uuid
            .as_deref()
            .is_none_or(physical_gpu_uuid)
}

/// ADR 0035 §4: a launch's device list is empty (one GPU), or names 2 to 64
/// distinct GPUs of one host in rank order, the first being `device`, each
/// with a valid UUID, or every one by its index (ADR 0019 §6). A group
/// member runs on one device per host (ADR 0028, ADR 0035 §12).
fn valid_devices(m: &capyctl_domain::launch::NativeLaunchMetadata, group: bool) -> bool {
    let devices = &m.devices;
    if devices.is_empty() {
        return true;
    }
    let ids: std::collections::BTreeSet<&str> =
        devices.iter().map(|d| d.device_id.as_str()).collect();
    let by_uuid = devices.iter().all(|d| d.physical_gpu_uuid.is_some());
    let by_index = devices
        .iter()
        .all(|d| d.physical_gpu_uuid.is_none() && d.cuda_pci_index.is_some());
    !group
        && (2..=64).contains(&devices.len())
        && devices[0] == m.device
        && ids.len() == devices.len()
        && (by_uuid || by_index)
        && devices.iter().all(|d| {
            valid_selection(d)
                && d.host_id == m.device.host_id
                && d.hardware_fingerprint == m.device.hardware_fingerprint
        })
}

fn ulid(value: &str) -> bool {
    value.len() == 26
        && matches!(value.as_bytes()[0], b'0'..=b'7')
        && value
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

/// The served name is the deployment's route (Spec §3), not a derived binding
/// artifact. The rule is ASCII printable only: a non-empty token of at most
/// 256 bytes whose characters are all in 0x21..=0x7E (no space, no control
/// characters, no non-ASCII code points). This mirrors the entry's check in
/// `runtime/sglang_entry.py`, which also requires `str.isascii()` and
/// `str.isprintable()`, so both validators refuse exactly the same inputs.
/// Shapes produced by the retired `candidate-{binding_id}` derivation are now
/// ordinary valid tokens: the rule is gone, not deprecated, and no special
/// case remains for it.
pub(crate) fn served_name_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.chars().all(|c| matches!(c, '\u{21}'..='\u{7E}'))
}

fn private_endpoint(value: &str) -> bool {
    let Some(port) = value.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    port.parse::<u16>()
        .is_ok_and(|number| number != 0 && number.to_string() == port)
}

fn absolute_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value != "/"
        && Path::new(value).is_absolute()
        && !value.chars().any(char::is_control)
        && !value.split('/').any(|part| matches!(part, "." | ".."))
}
