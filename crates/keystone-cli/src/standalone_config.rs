//! The host policy and deployment document standalone publishes.
//!
//! The profile is ADR 0008's engine installation, and it is now the installation the
//! provider actually found rather than a shape invented here. Limits derive from
//! observed capacity rather than a configured guess, because an invented ceiling is
//! how a host gets overcommitted. An operator may state the host-memory limits
//! as a size or a share of that capacity ([`apply_stated_memory`], ADR 0025).

use crate::device_inventory::InventoryPublication;
use keystone_agent::gpu_memory::{GpuMemory, HostShape};
use keystone_config::effective::ModelSource;
use keystone_controller::engine_provider::NamedInstallation;
use keystone_controller::EngineInstallation;
use serde_json::{json, Value};

/// The profile an environment variable's installation is published under when
/// only one is set (ADR 0018 §5).
pub const STANDALONE_PROFILE: &str = "local";

/// Unified: on this hardware device and host memory are one physical pool.
const DOMAIN: &str = "unified";

/// Conservative: admission must fail before the host does.
const MANAGED_FRACTION: i64 = 50;
const FREE_RESERVE_FRACTION: i64 = 20;
const PARKED_FRACTION: i64 = 25;
const HOST_KV_FRACTION: i64 = 10;
/// ADR 0014 §5: the default KV cache, below the Ready allocation (15%).
const KV_CACHE_FRACTION: i64 = 10;
/// The most engines the host keeps parked at once.
const MAX_PARKED: i64 = 4;

/// A discrete device domain's limits (design §2, "Standalone defaults").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceLimits {
    pub managed_limit: i64,
    pub free_reserve: i64,
    pub parked_limit: i64,
}

/// ADR 0019: the device reserve absorbs a display server's use — the larger of
/// 1 GiB and 8 % of the card — and everything above it is managed. Parked
/// engines leave a CUDA context on the card, bounded at 2 GiB for each engine
/// that may be parked and at most a quarter of the card.
pub fn device_limits(memory: &GpuMemory, max_parked: i64) -> DeviceLimits {
    const GIB: i64 = 1 << 30;
    let total = memory.total_bytes;
    let free_reserve = (total / 100 * 8).max(GIB);
    DeviceLimits {
        managed_limit: total - free_reserve,
        free_reserve,
        parked_limit: (2 * GIB * max_parked).min(total / 100 * 25),
    }
}

/// One installation's published runtime profile.
///
/// SPEC §13.3, §9.1 / T21, ADR 0012: every launch seals two per-launch keys
/// under distinct roles, inference and admin, so the profile names both
/// references; the coordinator resolves them per launch, never from the
/// profile itself. A vLLM launch keys its development and control routes with
/// the admin key, apart from the inference key ingress holds.
///
/// ADR 0018 §2, owner rule (standalone is a server and one host): a
/// registered installation starts from its engines.yaml profile, whole, as a
/// host's merge keeps it, so every field the operator stated (`env`,
/// `log_policy`, `security.extra_args`, `security.approved_*`, ...) is
/// published. Only what the installation itself states is written over it.
fn runtime_profile(installation: &EngineInstallation) -> Value {
    let mut profile = installation
        .registered
        .clone()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let defaults = json!({
        "revision": 1,
        "env": {},
        "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
        "security": {},
    });
    for (key, value) in defaults.as_object().expect("an object") {
        profile
            .as_object_mut()
            .expect("an object")
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    profile["engine"] = json!(installation.engine.name());
    profile["executable"] = json!(installation.executable.to_string_lossy());
    profile["build_fingerprint"] = json!(installation.build_fingerprint);
    profile["args"] = json!(installation.args);
    // SPEC §13.3 amendment (owner decision 2026-09-25): stated only when the
    // installation names one, so a default document is unchanged.
    match &installation.cuda_home {
        Some(cuda_home) => profile["cuda_home"] = json!(cuda_home.to_string_lossy()),
        None => {
            profile
                .as_object_mut()
                .expect("an object")
                .remove("cuda_home");
        }
    }
    // ADR 0039 §1, §2: stated only for TensorFold's native line, whose
    // executable is the release's `tensorfold-native` (resolution names no
    // other), so a Python-line document is unchanged. A registered native
    // profile keeps the `native` record `engine add` wrote; any other
    // profile states neither.
    let object = profile.as_object_mut().expect("an object");
    if keystone_config::registration::executable_line(installation.engine, &installation.executable)
        .is_native()
    {
        object.insert(
            "line".into(),
            json!(keystone_config::tensorfold_native::TensorfoldLine::Native.name()),
        );
    } else {
        object.remove("line");
        object.remove("native");
    }
    let security = profile["security"]
        .as_object_mut()
        .expect("security is a mapping");
    security.insert(
        "deep_park".into(),
        json!(if installation.deep_park {
            "enabled"
        } else {
            "disabled"
        }),
    );
    security.insert(
        "trust_remote_code".into(),
        json!(installation.trust_remote_code),
    );
    security
        .entry("credential_ref")
        .or_insert_with(|| json!("secret://engine-key"));
    security
        .entry("admin_credential_ref")
        .or_insert_with(|| json!("secret://admin-key"));
    // ADR 0008 (owner decision 2026-09-23): stated only when the host refuses
    // drift, so a default document is unchanged.
    if installation.installation_drift == keystone_config::effective::InstallationDrift::Refuse {
        security.insert("installation_drift".into(), json!("refuse"));
    } else {
        security.remove("installation_drift");
    }
    profile
}

/// The host policy standalone publishes: the engine installations it offers (ADR
/// 0018 §5: the environment's and the registered ones, one profile each), the
/// store its weights live under, and the limits it will admit against.
///
/// Spec §7: the published table states the flags the installation's profile
/// passes, whether deep park is available on it, and where models are kept. ADR
/// 0014 §1: engine tuning is the deployment's, so no launch settings are published. Every one of those comes from the installation the provider found, so
/// what is published and what would be launched cannot disagree.
///
/// `environment_fingerprint` names the surrounding environment the installation was
/// found in; `capacity_bytes` is the host's observed total, not a configured guess.
///
/// `inventory` is the host's NVIDIA device publication, observed at boot by the
/// bounded collector (`crate::device_inventory`). The digest rides the host
/// document as `device_inventory_digest`; each device's corroborated physical
/// UUID rides its `gpuN` entry, which is what the guarded launcher sets the
/// engine child's `CUDA_VISIBLE_DEVICES` from. A host with no inventory
/// publishes neither — placement then fails closed at the native gate,
/// honestly, rather than here.
///
/// `shape` is the host's GPU shape, sampled once at boot (design §1). A unified
/// host, and a host with no GPU, publish the single `unified` domain exactly as
/// before. ADR 0019: a discrete host publishes a `system` domain for host RAM
/// and one `device` domain per GPU, named after its device `gpuN`.
pub fn host_policy(
    installations: &[NamedInstallation],
    environment_fingerprint: &str,
    capacity_bytes: i64,
    inventory: Option<&InventoryPublication>,
    shape: &HostShape,
    engine_ports: (u16, u16),
) -> Value {
    // ADR 0018 §5: role-level fields (model store, ports, hardware
    // fingerprint) come from the first installation; every installation is
    // one profile. SPEC §8 (amended 2026-10-01): a role with none publishes no
    // profile, and its configured port range leases nothing.
    let first = installations.first().map(|named| &named.installation);
    let profiles: serde_json::Map<String, Value> = installations
        .iter()
        .map(|named| (named.profile.clone(), runtime_profile(&named.installation)))
        .collect();
    json!({
        "schema_version": 1,
        "kind": "host",
        "name": inventory.map_or("standalone", |published| published.host_id.as_str()),
        "hardware_fingerprint": format!("standalone-{}", first.map_or("none", |i| i.engine.name())),
        "environment_fingerprint": environment_fingerprint,
        // SPEC §3: the versioned NVIDIA inventory digest is placement evidence
        // the native launch asserts against. Absent (null) when the host
        // observed no inventory, which normalizes back to `None`.
        "device_inventory_digest": inventory.map(|published| published.digest.clone()),
        // Spec §7: a relative model path resolves against this, so the host states
        // it rather than having a directory guessed for it.
        "model_store": {"path": first.map(|i| i.models_root.to_string_lossy())},
        "runtime_profiles": profiles,
        "resource_policy": resource_policy(
            capacity_bytes,
            inventory,
            shape,
            first.map_or(engine_ports, |i| i.engine_ports),
        ),
    })
}

/// The resource policy a host derives from what it observes: its memory
/// capacity and GPU shape (the conservative fractions above), the engines'
/// port range and the default queue. Standalone publishes it at every start;
/// `init host` writes it into a new host document (standalone is a server
/// plus one host, with the same defaults).
pub fn resource_policy(
    capacity_bytes: i64,
    inventory: Option<&InventoryPublication>,
    shape: &HostShape,
    engine_ports: (u16, u16),
) -> Value {
    let share = |percent: i64| format!("{}B", capacity_bytes / 100 * percent);
    let (domains, devices) = match shape {
        HostShape::Unified | HostShape::NoGpu => {
            let mut gpu0 = json!({"domain": DOMAIN, "sharing": "shared"});
            // The single entry names the inventory's one device, whatever
            // index the driver gave it.
            if let Some(published) = inventory {
                if let [uuid] = published.physical_gpu_uuids.values().collect::<Vec<_>>()[..] {
                    gpu0["physical_gpu_uuid"] = json!(uuid);
                }
                // ADR 0033 §7 (amendment A12): the one device's product name.
                if let [name] = published.product_names.values().collect::<Vec<_>>()[..] {
                    gpu0["product_name"] = json!(name);
                }
            }
            let domains = json!({
                DOMAIN: {
                    "managed_limit": share(MANAGED_FRACTION),
                    "free_reserve": share(FREE_RESERVE_FRACTION),
                    "parked_limit": share(PARKED_FRACTION),
                    "host_kv_limit": share(HOST_KV_FRACTION),
                    // One physical pool: a weight backup "in host RAM" would
                    // allocate from the memory it is meant to free.
                    "memory": "unified"
                }
            });
            (domains, json!({"gpu0": gpu0}))
        }
        HostShape::Discrete(gpus) => {
            let mut domains = serde_json::Map::new();
            domains.insert(
                "system".into(),
                json!({
                    "managed_limit": share(MANAGED_FRACTION),
                    "free_reserve": share(FREE_RESERVE_FRACTION),
                    "parked_limit": share(PARKED_FRACTION),
                    "host_kv_limit": share(HOST_KV_FRACTION),
                    // ADR 0019: host RAM only; the GPU has its own domain.
                    "memory": "distinct"
                }),
            );
            let mut devices = serde_json::Map::new();
            for gpu in gpus {
                let id = format!("gpu{}", gpu.index);
                // `HostShape::Discrete` holds only devices with memory of their own.
                let memory = gpu
                    .memory
                    .as_ref()
                    .expect("a discrete device reports its memory");
                let limits = device_limits(memory, MAX_PARKED);
                domains.insert(
                    id.clone(),
                    json!({
                        // ADR 0019: this device's VRAM; host-KV lives in RAM,
                        // so a device domain states no `host_kv_limit`.
                        "memory": "device",
                        "device": id,
                        "managed_limit": format!("{}B", limits.managed_limit),
                        "free_reserve": format!("{}B", limits.free_reserve),
                        "parked_limit": format!("{}B", limits.parked_limit)
                    }),
                );
                let mut entry = json!({"domain": id, "sharing": "shared"});
                if let Some(uuid) =
                    inventory.and_then(|published| published.physical_gpu_uuids.get(&gpu.index))
                {
                    entry["physical_gpu_uuid"] = json!(uuid);
                }
                // ADR 0033 §7 (amendment A12): its product name likewise.
                if let Some(name) =
                    inventory.and_then(|published| published.product_names.get(&gpu.index))
                {
                    entry["product_name"] = json!(name);
                }
                devices.insert(id, entry);
            }
            (Value::Object(domains), Value::Object(devices))
        }
    };
    json!({
            "domains": domains,
            "devices": devices,
            "device_sharing": "shared",
            "max_parked": MAX_PARKED,
            "observation_ttl": "2s",
            "endpoint_port_range": {
                "start": engine_ports.0,
                "end": engine_ports.1
            },
            "planner_max_states": 4096,
            "queue": {
                "admission_window": "2s",
                "max_pending_per_deployment": 64,
                "max_pending_total": 256,
                "max_buffered_bytes_total": "64MiB",
                "request_deadline": "1800s"
            }
    })
}

/// SPEC §10, §16.2 (owner rule 2026-09-25: standalone is a server and one
/// host): each queue bound the standalone document states under
/// `host.resource_policy.queue` (after `--set` and `KEYSTONE_SET__…`) replaces
/// the derived default in the embedded host's policy, as a host document's
/// would. The values are checked when the policy is normalized.
pub fn apply_stated_queue(host: &mut Value, stated_host: &Value) {
    let Some(stated) = stated_host["resource_policy"]["queue"].as_object() else {
        return;
    };
    if let Some(queue) = host["resource_policy"]["queue"].as_object_mut() {
        for (bound, value) in stated {
            queue.insert(bound.clone(), value.clone());
        }
    }
}

/// Owner decision 2026-10-03 (standalone is a server and one host, every
/// setting three ways): the memory limits the standalone document states under
/// `host.resource_policy.memory.system` (after `--set` and `KEYSTONE_SET__…`)
/// replace the derived ones in the embedded host's policy. They apply to the
/// one host-memory domain: `unified` on a unified machine, `system` (host
/// RAM) on a discrete one; a card's own domain keeps its derived limits.
///
/// A size is taken as stated; a percentage is of `capacity_bytes`, the memory
/// observed at this start. The managed limit and the free reserve are
/// simultaneous constraints on one memory (SPEC §16), so together they must
/// fit `capacity_bytes`, as the derived pair does. A stated parked limit is a
/// category sub-limit of the managed ceiling (SPEC §7.1, §6.5 bounded parked
/// sets), so one above the managed limit is refused; the derived
/// parked and host-KV sub-limits are lowered to a managed limit below them.
/// ADR 0025 amendment of 2026-10-23: a stated host-KV limit is published as
/// stated, as an enrolled host's `host_kv_limit` is (any size of zero or
/// more, never compared with the managed limit, which bounds the same
/// allocations anyway).
/// Forms and ranges were checked when the document was read
/// ([`keystone_config::standalone::check_honoured`]).
///
/// ADR 0014 amendment A19: the parked growth bound the document states under
/// `host.resource_policy.parked_growth_limit` is carried as stated; `auto` is
/// left out, so the published policy is the one published before it existed.
pub fn apply_stated_memory(
    host: &mut Value,
    stated_host: &Value,
    capacity_bytes: i64,
) -> Result<(), String> {
    use keystone_config::standalone::{MemoryShare, STATED_MEMORY_LIMITS};
    if let Some(text) = stated_host["resource_policy"]["parked_growth_limit"]
        .as_str()
        .filter(|text| *text != "auto")
    {
        host["resource_policy"]["parked_growth_limit"] = json!(text);
    }
    let stated = &stated_host["resource_policy"]["memory"]["system"];
    let mut shares = Vec::new();
    for field in STATED_MEMORY_LIMITS {
        let path = format!("host.resource_policy.memory.system.{field}");
        if let Some(text) = stated[*field].as_str() {
            if let Some(share) = MemoryShare::parse(text).map_err(|e| format!("{path}: {e}"))? {
                shares.push((*field, share.of(capacity_bytes)));
            }
        }
    }
    if shares.is_empty() {
        return Ok(());
    }
    let Some((domain_id, domain)) =
        host["resource_policy"]["domains"]
            .as_object_mut()
            .and_then(|domains| {
                domains
                    .iter_mut()
                    .find(|(_, domain)| domain["memory"] != "device")
            })
    else {
        return Ok(());
    };
    let bytes = |domain: &Value, field: &str| -> i64 {
        domain[field]
            .as_str()
            .and_then(|text| keystone_config::effective::parse_bytes(text).ok())
            .unwrap_or(0)
    };
    for (field, value) in &shares {
        domain[*field] = json!(format!("{value}B"));
    }
    let managed = bytes(domain, "managed_limit");
    let reserve = bytes(domain, "free_reserve");
    // SPEC §16.5 / ADR 0025 §1: exact bytes make small boot-to-boot
    // shortfalls visible; GiB rounding alone hid the cause of #275.
    let sum = i128::from(managed) + i128::from(reserve);
    if sum > i128::from(capacity_bytes) {
        return Err(format!(
            "host.resource_policy.memory.system: resource policy domain `{domain_id}`: \
             managed_limit {managed} bytes ({}) + free_reserve {reserve} bytes \
             ({}) exceeds observed capacity {capacity_bytes} bytes ({}) \
             by {} bytes",
            keystone_domain::resources::gib(managed),
            keystone_domain::resources::gib(reserve),
            keystone_domain::resources::gib(capacity_bytes),
            sum - i128::from(capacity_bytes),
        ));
    }
    if let Some((_, parked)) = shares.iter().find(|(field, _)| *field == "parked_limit") {
        if *parked > managed {
            return Err(format!(
                "host.resource_policy.memory.system.parked_limit: the parked limit ({}) \
                 is above the managed limit ({}); raise the managed limit or lower the \
                 parked limit",
                keystone_domain::resources::gib(*parked),
                keystone_domain::resources::gib(managed),
            ));
        }
    }
    for sub_limit in ["parked_limit", "host_kv_limit"] {
        let stated = shares.iter().any(|(field, _)| *field == sub_limit);
        if !stated && domain.get(sub_limit).is_some() && bytes(domain, sub_limit) > managed {
            domain[sub_limit] = json!(format!("{managed}B"));
        }
    }
    Ok(())
}

/// The request deadline a deployment carries unless its caller names another.
///
/// It bounds how far ahead an operation's deadline may be set, so it has to be at
/// least the window the coordinator gives an activation; a shorter one makes a start
/// inadmissible rather than merely impatient.
pub const DEFAULT_REQUEST_DEADLINE: &str = "900s";

/// The deployment document, naming the installation it runs on and where its
/// weights come from.
///
/// Spec §7: the model is stated as a source rather than a bare path, so a fetched
/// checkpoint is expressible in the same document that a local one is.
///
/// Phase footprints are declared because admission compares a transition's peak
/// against the ceiling, not its steady state.
///
/// ADR 0014 §2, §5: on a unified host ([`TemplateMemory::Unified`]) the
/// document carries an `engine_config` whose KV cache is a tenth of capacity,
/// inside the Ready allocation that is its memory request. Standalone replaces
/// it with the installation's configured block
/// ([`EngineInstallation::engine_config`]) when it deploys. That document is
/// byte-identical to the one before discrete hosts had a template.
///
/// Design §3: on a discrete host ([`TemplateMemory::Device`]) the document
/// states a device memory request sized from the checkpoint's weights
/// ([`device_request`]) and omits `resources:`, so its phases derive on the GPU
/// the picker chooses; the residency is [`default_residency`]. A request the
/// device domain cannot hold is refused
/// ([`TemplateError::InsufficientDeviceMemory`]).
///
/// `request_deadline` is a parameter rather than a constant because the deadline is
/// a property of the deployment an operator asks for, and the live suite has to be
/// able to state a short one to see what the bound does. Ordinary callers pass
/// [`DEFAULT_REQUEST_DEADLINE`].
///
/// `deep_park` is the host's switch ([`EngineInstallation::deep_park`]). ADR 0012:
/// deep parking is on by default and a host opts out, so the generated residency
/// has to follow that switch rather than state a tier the host's profile refuses.
/// The residency does not depend on the engine (vLLM sleeps, SGLang uses its
/// memory saver).
///
/// `profile` is the runtime profile the deployment runs on (ADR 0018 §5: the
/// host may publish several; [`STANDALONE_PROFILE`] is the environment's).
pub fn deployment_document(
    name: &str,
    route: &str,
    source: &ModelSource,
    memory: &TemplateMemory,
    request_deadline: &str,
    deep_park: bool,
    profile: &str,
) -> Result<Value, TemplateError> {
    let capacity_bytes = match *memory {
        TemplateMemory::Unified { capacity_bytes } => capacity_bytes,
        TemplateMemory::Device {
            managed_limit,
            weights_bytes,
            system_parked_limit,
            kv_cache_bytes,
        } => {
            return discrete_document(
                name,
                route,
                source,
                DiscreteTemplate {
                    managed_limit,
                    weights_bytes,
                    system_parked_limit,
                    kv_cache_bytes,
                },
                request_deadline,
                deep_park,
                profile,
            )
        }
    };
    let share = |percent: i64| format!("{}B", capacity_bytes / 100 * percent);
    let devices = json!([{"id": "gpu0", "sharing": "shared"}]);
    // ADR 0012: deep parking is on by default and a host opts out, and the
    // generated residency follows that switch for every engine, so standalone
    // parks exactly as server mode does. SPEC §6.2: a deep-parking host
    // declares `deep`; engine configuration resolution then derives vLLM's
    // sleep mode and SGLang's memory saver from the declared residency (ADR
    // 0014 §4). A restart_only vLLM deployment would launch without sleep mode
    // and never park, so idle eviction and switching would stop it cold.
    // SPEC §6.2: restart_only is a first-class residency, not a failure mode;
    // an opted-out host declares it, launches without sleep mode or the memory
    // saver, and its park is refused `unchanged`. A `deep` deployment on an
    // opted-out host would be refused at resolution (T21). ADR 0008: a build
    // whose probe finds deep parking missing refuses the deep launch
    // `capability_missing:deep_park`, and the host falls back by opting out
    // (KEYSTONE_DEEP_PARK=off), which declares restart_only here.
    let residency = if deep_park { "deep" } else { "restart_only" };
    let allocation = |percent: i64, kv: i64| json!([{"domain": DOMAIN, "bytes": share(percent), "host_kv_bytes": share(kv)}]);
    Ok(json!({
        "schema_version": 1,
        "kind": "deployment",
        "name": name,
        "routes": [route],
        // ADR 0008 calls this an engine installation; the schema key still says
        // runtime_profile, and the rename is tracked there.
        "runtime_profile": profile,
        "runtime_profile_revision": 1,
        "recipe": "standalone",
        // ADR 0010 makes the residency declarable; the template states the tier
        // the host's profile can deliver (see `residency` above).
        "residency": residency,
        "recovery": "reconcile",
        // Ordered: activation window <= deployment deadline <= host ceiling.
        "request_deadline": request_deadline,
        "model": {
            "source": source,
            "content_fingerprint": format!("sha256:{name}"),
            "revision": "r1"
        },
        "devices": devices,
        "engine_config": {"memory": {"kv_cache": share(KV_CACHE_FRACTION)}},
        "resources": {
            "cold":    {"allocations": allocation(20, 2), "devices": devices},
            "ready":   {"allocations": allocation(15, 2), "devices": devices},
            "parking": {"allocations": allocation(15, 2), "devices": devices},
            "parked":  {"allocations": allocation(2, 0),  "devices": []},
            "wake":    {"allocations": allocation(20, 2), "devices": devices}
        }
    }))
}

/// What the deployment template is sized from.
///
/// Design §3: a unified host states fixed shares of its observed capacity; a
/// discrete host states a memory request sized from the checkpoint's weights,
/// and its phases derive from it. There is no device id: the picker chooses the
/// GPU (discrete GPU design §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateMemory {
    Unified {
        capacity_bytes: i64,
    },
    Device {
        /// The device domain's managed limit ([`device_limits`]).
        managed_limit: i64,
        /// ADR 0014 §5: the sum of the checkpoint's weight-file sizes. `None`
        /// for a Hugging Face or HTTP source, whose weights are known only once
        /// downloaded (review decision): the template then states the KV
        /// cache alone and resolution sizes the request once the checkpoint
        /// digest measures the weights (ADR 0014 §7).
        weights_bytes: Option<i64>,
        /// What the system domain holds parked: the smaller of its
        /// `parked_limit` and `managed_limit`.
        system_parked_limit: i64,
        /// The KV cache the operator stated (`KEYSTONE_KV_CACHE_BYTES`), honoured
        /// within the card or refused (review decision). `None`: sized from
        /// the card.
        kv_cache_bytes: Option<i64>,
    },
}

/// Why no deployment template could be generated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    /// Spec §3, §11: the device request exceeds the device domain's managed
    /// limit, so no placement could ever hold it.
    #[error(
        "insufficient_device_memory: the deployment needs a device memory request of {request} \
         bytes (weights x 1.10 plus the KV cache), above the {limit} bytes the device domain \
         manages; use a smaller or quantized checkpoint"
    )]
    InsufficientDeviceMemory { request: i64, limit: i64 },
    /// Review decision: the KV cache the operator stated cannot fit the card
    /// with the checkpoint's weights (or alone), so it is refused rather than
    /// silently replaced.
    #[error(
        "insufficient_device_memory: KEYSTONE_KV_CACHE_BYTES asks for a {kv}-byte KV cache, which \
         makes a device memory request of {request} bytes, above the {limit} bytes the device \
         domain manages; lower KEYSTONE_KV_CACHE_BYTES or unset it to size the KV cache from the card"
    )]
    DeclaredKvCacheTooLarge { kv: i64, request: i64, limit: i64 },
}

impl TemplateError {
    /// The structured error code the refusal is reported under.
    pub fn code(&self) -> &'static str {
        match self {
            TemplateError::InsufficientDeviceMemory { .. }
            | TemplateError::DeclaredKvCacheTooLarge { .. } => "insufficient_device_memory",
        }
    }
}

/// Spec §3: the device memory request and KV cache of a discrete deployment.
///
/// The KV cache is `min(4 GiB, managed_limit / 4)` and the request is
/// `weights x 1.10 + kv` for every engine (ADR 0019 §3, #225).
pub fn device_request(weights_bytes: i64, managed_limit: i64) -> (i64, i64) {
    device_request_with_kv(weights_bytes, managed_limit, None)
}

/// The default KV cache of a discrete template: `min(4 GiB, managed_limit / 4)`,
/// the rule every deployment that states no memory gets (owner decision
/// 2026-09-25, `keystone_config::deployment_defaults::default_kv_cache`).
pub fn default_device_kv(managed_limit: i64) -> i64 {
    keystone_config::deployment_defaults::default_kv_cache(managed_limit)
}

/// [`device_request`] with the KV cache the operator stated, when stated.
pub fn device_request_with_kv(
    weights_bytes: i64,
    managed_limit: i64,
    kv_cache_bytes: Option<i64>,
) -> (i64, i64) {
    let kv = kv_cache_bytes.unwrap_or_else(|| default_device_kv(managed_limit));
    let request = (weights_bytes / 100).saturating_mul(110).saturating_add(kv);
    // ADR 0019 §3, #225: the derived request follows weights and explicit KV,
    // without reserving a minimum fraction of the card.
    (request, kv)
}

/// The residency the generated template declares.
///
/// ADR 0012: `restart_only` when the host opted out of deep parking. Spec §5
/// (owner decision 2): on a discrete host a wake from host RAM is the default
/// when the copy fits what the system domain holds parked; otherwise `deep`.
/// `deep` on a unified host, where a copy in host RAM frees nothing (ADR 0010).
///
/// `discrete` is `(weights, system parked limit)`. The parked system
/// allocation is the engine's host overhead plus the copy (design §3), which is
/// what resolution holds to the limit (`host_backed_unavailable`), so the
/// overhead is counted here too: the template never states a tier its own
/// resolution refuses.
///
/// The rule is the one every deployment that states no residency gets (owner
/// decision 2026-09-25, `keystone_config::deployment_defaults::default_residency`).
pub fn default_residency(deep_park: bool, discrete: Option<(i64, i64)>) -> &'static str {
    use keystone_config::effective::Residency;
    match keystone_config::deployment_defaults::default_residency(
        deep_park,
        discrete.map(|(weights, parked_limit)| (Some(weights), parked_limit)),
    ) {
        Residency::RestartOnly => "restart_only",
        Residency::HostBacked => "host_backed",
        Residency::Deep => "deep",
    }
}

/// Design §3: the template memory of a discrete host, sized on its largest GPU
/// (the one most likely to hold the deployment; the picker still chooses) and
/// the parked room of the system domain `host` publishes. `None` when there
/// is no GPU.
pub fn discrete_template_memory(
    gpus: &[keystone_agent::gpu_memory::GpuDevice],
    host: &Value,
    weights_bytes: Option<i64>,
    kv_cache_bytes: Option<i64>,
) -> Option<TemplateMemory> {
    let largest = gpus
        .iter()
        .filter_map(|gpu| gpu.memory.as_ref())
        .max_by_key(|memory| memory.total_bytes)?;
    let limits = device_limits(largest, MAX_PARKED);
    Some(TemplateMemory::Device {
        managed_limit: limits.managed_limit,
        weights_bytes,
        system_parked_limit: system_parked_limit(host),
        kv_cache_bytes,
    })
}

/// What the published system domain holds parked: the smaller of its parked
/// and managed limits, so a parked limit the operator stated
/// ([`apply_stated_memory`]) sizes the template's residency as it sizes
/// admission. Zero when `host` publishes no system domain.
fn system_parked_limit(host: &Value) -> i64 {
    let bytes = |domain: &Value, field: &str| {
        domain[field]
            .as_str()
            .and_then(|text| keystone_config::effective::parse_bytes(text).ok())
    };
    host["resource_policy"]["domains"]
        .as_object()
        .and_then(|domains| {
            domains
                .values()
                .find(|domain| domain["memory"] == "distinct")
        })
        .and_then(|system| {
            let managed = bytes(system, "managed_limit")?;
            Some(
                bytes(system, "parked_limit")
                    .unwrap_or(managed)
                    .min(managed),
            )
        })
        .unwrap_or(0)
}

struct DiscreteTemplate {
    managed_limit: i64,
    weights_bytes: Option<i64>,
    system_parked_limit: i64,
    kv_cache_bytes: Option<i64>,
}

/// Design §3: the discrete template states the device memory request and omits
/// `resources:`, so every phase derives from the request as `[device, system]`
/// allocations on the GPU the picker chooses.
// Each argument is a separate field of the document.
#[allow(clippy::too_many_arguments)]
fn discrete_document(
    name: &str,
    route: &str,
    source: &ModelSource,
    sizing: DiscreteTemplate,
    request_deadline: &str,
    deep_park: bool,
    profile: &str,
) -> Result<Value, TemplateError> {
    let too_large = |request: i64| match sizing.kv_cache_bytes {
        Some(kv) => TemplateError::DeclaredKvCacheTooLarge {
            kv,
            request,
            limit: sizing.managed_limit,
        },
        None => TemplateError::InsufficientDeviceMemory {
            request,
            limit: sizing.managed_limit,
        },
    };
    let Some(weights_bytes) = sizing.weights_bytes else {
        // Review decision: a Hugging Face or HTTP source. Its weights are
        // known only once downloaded, so the template states the KV cache alone
        // and resolution sizes the request (and the startup peak) from the
        // weights the checkpoint digest measures: acceptance freezes the
        // revision provisional until then (ADR 0014 §7). Without the weights
        // no host-RAM copy can be sized, so it parks deep.
        let kv = sizing
            .kv_cache_bytes
            .unwrap_or_else(|| default_device_kv(sizing.managed_limit));
        if kv > sizing.managed_limit {
            return Err(too_large(kv));
        }
        let residency = default_residency(deep_park, None);
        return Ok(discrete_json(
            name,
            route,
            source,
            profile,
            residency,
            request_deadline,
            json!({"kv_cache": format!("{kv}B")}),
        ));
    };
    let (request, kv) =
        device_request_with_kv(weights_bytes, sizing.managed_limit, sizing.kv_cache_bytes);
    // Spec §3: a request the device domain can never hold is refused at
    // deploy, with the numbers, before anything is stored. A KV cache the
    // operator stated is named in the refusal (review decision).
    // ADR 0019: the device domain is charged the request and the engine's
    // CUDA context and graphs, so the template refuses what resolution would.
    let charged = request
        .saturating_add(keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES);
    if charged > sizing.managed_limit {
        return Err(too_large(charged));
    }
    let residency = default_residency(deep_park, Some((weights_bytes, sizing.system_parked_limit)));
    Ok(discrete_json(
        name,
        route,
        source,
        profile,
        residency,
        request_deadline,
        json!({
            "request": format!("{request}B"),
            "kv_cache": format!("{kv}B"),
            // Design §3: the device holds the startup peak in the cold phase.
            // The engine's use of the card is bounded by the fraction keystone
            // renders from this request, so the device peak is the request; the
            // unified placeholder (weights x 2.25 plus a margin) models load
            // buffers in the one pool, which on a discrete host sit in host RAM,
            // and would size a 4B model beyond a 16 GB card.
            "startup": format!("{request}B")
        }),
    ))
}

/// The discrete deployment document around its `engine_config.memory` block.
fn discrete_json(
    name: &str,
    route: &str,
    source: &ModelSource,
    profile: &str,
    residency: &str,
    request_deadline: &str,
    memory: Value,
) -> Value {
    json!({
        "schema_version": 1,
        "kind": "deployment",
        "name": name,
        "routes": [route],
        "runtime_profile": profile,
        "runtime_profile_revision": 1,
        "recipe": "standalone",
        "residency": residency,
        "recovery": "reconcile",
        "request_deadline": request_deadline,
        "model": {
            "source": source,
            "content_fingerprint": format!("sha256:{name}"),
            "revision": "r1"
        },
        // Discrete GPU design §7: no device is pinned; placement picks the GPU.
        // The key is required by the deployment schema.
        "devices": [],
        "engine_config": {"memory": memory}
    })
}

/// T52 — SPEC §§7.2, 8.2; ADR 0014 A25. Re-accept a persisted source
/// against a changed unified physical pool. The stopped-only configuration
/// transaction owns revision identity and accounting; no frozen plan is edited.
pub(crate) async fn rebase_fixed_shares(
    commands: &keystone_controller::coordinator::CoordinatorCommands,
    configuration: &dyn keystone_management::configuration::ConfigurationSource,
    host: &keystone_config::effective::HostPolicy,
    stop_bound: std::time::Duration,
    memory: &crate::host_observation::MemoryReader,
) -> Result<Vec<String>, crate::roles::StartError> {
    use keystone_management::configuration::{ConfigurationCommand, ConfigurationFailure};
    use std::time::Instant;

    let failed = |message: String| crate::roles::StartError::Deploy(message);
    if !host.domains.contains_key("unified") {
        return Ok(Vec::new());
    }
    let candidates = {
        let owner = commands
            .owner_for_read()
            .map_err(|error| failed(error.to_string()))?;
        let store = owner.store();
        let deployments = store
            .snapshot()
            .map_err(|error| failed(error.to_string()))?
            .deployments;
        let mut candidates = Vec::new();
        for deployment in deployments {
            let Some(effective) = store
                .effective_configuration(&deployment.id)
                .map_err(|error| failed(error.to_string()))?
            else {
                continue;
            };
            let Some(total) = effective
                .effective
                .pointer("/engine_config/memory/share/total_bytes")
                .and_then(Value::as_i64)
            else {
                continue;
            };
            if !effective
                .hosts
                .iter()
                .any(|entry| entry.host_id == host.name)
            {
                continue;
            }
            if let Some((id, revision, mut config)) = store
                .deployment_source(&deployment.id)
                .map_err(|error| failed(error.to_string()))?
            {
                let spec = store
                    .revision_instances(&id, revision)
                    .map_err(|error| failed(error.to_string()))?
                    .ok_or_else(|| {
                        failed(format!(
                            "fixed-share instance specification missing for {}",
                            deployment.name
                        ))
                    })?;
                config["instances"] = json!(spec.instances);
                config["placement"] = serde_json::to_value(spec.placement)
                    .map_err(|error| failed(error.to_string()))?;
                // Source syntax uses absence, not JSON null, for optional
                // placement constraints.
                if let Some(placement) = config["placement"].as_object_mut() {
                    placement.retain(|_, value| !value.is_null());
                }
                candidates.push((id, deployment.name, revision, config, total));
            }
        }
        candidates
    };
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // The cgroup ceiling is deliberately not the rebase trigger. The ordinary
    // observed acceptance below still refuses a share that cannot fit it.
    let physical_total = memory()
        .map_err(|error| {
            failed(format!(
                "fixed-share physical capacity unavailable: {error}"
            ))
        })?
        .physical_capacity_bytes;
    let mut notices = Vec::new();
    for (id, name, revision, config, previous_total) in candidates {
        if previous_total == physical_total {
            continue;
        }
        let key = format!("fixed-share-rebase-{id}-{revision}-{physical_total}");
        let config_json = config.to_string();
        let deadline = Instant::now() + stop_bound;
        let mut stop_requested = false;
        loop {
            let command = ConfigurationCommand::Replace {
                deployment_id: id.clone(),
                expected_revision: revision,
                config_json: config_json.clone(),
            };
            let observations = configuration
                .observe(&key, &command)
                .await
                .map_err(|error| failed(format!("fixed-share rebase for {name}: {error:?}")))?;
            let now = commands
                .now_ms()
                .map_err(|error| failed(error.to_string()))?;
            let mut matching = observations
                .get(&host.name)
                .into_iter()
                .flatten()
                .filter(|sample| sample.domain == "unified");
            let sample = matching.next().filter(|sample| {
                sample.capacity_bytes > 0
                    && sample.available_bytes >= 0
                    && sample.available_bytes <= sample.capacity_bytes
                    && sample.sampled_at_ms >= 0
                    && sample.sampled_at_ms <= now
                    && now.saturating_sub(sample.sampled_at_ms) <= host.observation_ttl_ms
                    && matching.next().is_none()
            }).ok_or_else(|| failed(format!(
                "fixed_share_capacity_unobserved: a fresh unified memory observation is required to re-size {name}"
            )))?;
            if sample.capacity_bytes < physical_total {
                return Err(failed(format!(
                    "fixed_share_total_exceeds_ceiling: {name} sees physical total {physical_total} bytes above the current ceiling {} bytes; raise the ceiling before redeploying",
                    sample.capacity_bytes
                )));
            }
            if sample.capacity_bytes != physical_total {
                return Err(failed(format!(
                    "fixed_share_capacity_unobserved: physical and admission totals disagree for {name}; retry after capacity is stable"
                )));
            }
            match configuration.accept_observed(&key, command, observations) {
                Ok(_) => {
                    notices.push(format!(
                        "re-sized {name} from physical total {previous_total} to {physical_total} bytes as a new deployment revision"
                    ));
                    break;
                }
                Err(ConfigurationFailure::RuntimeRetained | ConfigurationFailure::ReconciliationRequired)
                    if Instant::now() < deadline =>
                {
                    // A reboot can leave retained ownership until the ordinary
                    // coordinator adoption/Stop path proves every process gone.
                    if !stop_requested {
                        let now = commands.now_ms().map_err(|error| failed(error.to_string()))?;
                        stop_requested = commands.stop(
                            "standalone", &id, revision, &format!("{key}-stop"),
                            now.saturating_add(i64::try_from(stop_bound.as_millis()).unwrap_or(i64::MAX)),
                        ).is_ok();
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Err(error) => return Err(failed(format!(
                    "fixed-share rebase for {name} from {previous_total} to {physical_total} bytes was refused ({error:?}); stop the deployment and redeploy its configuration"
                ))),
            }
        }
    }
    Ok(notices)
}

#[cfg(test)]
mod tests;
