//! Private normalization shared by the ordinary deployment paths.

use super::*;

pub(super) struct NormalizedProfile {
    pub(super) engine: Engine,
    pub(super) revision: u64,
    pub(super) executable: String,
    pub(super) build_fingerprint: String,
    pub(super) install_receipt: Option<crate::registration::InstallReceipt>,
    pub(super) args: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    pub(super) cuda_home: Option<String>,
    pub(super) security: Security,
    pub(super) log_policy: LogPolicy,
    pub(super) custom: Option<crate::custom::CustomProfile>,
    /// ADR 0033 §1: the LMCache package `engine add` registered.
    pub(super) lmcache: Option<LmcacheRegistration>,
    /// ADR 0039 §1: the TensorFold line; `python` for every other engine.
    pub(super) line: TensorfoldLine,
    pub(super) native: Option<NativeRegistration>,
}

pub(super) struct NormalizedRecipe {
    /// ADR 0030 §1: the API the revision serves, part of its identity.
    pub(super) api: DeploymentApi,
    pub(super) speculation: Option<Speculation>,
    /// ADR 0033 §6, §9, §10 (contract decision 1): the declared LMCache
    /// settings, part of the revision's identity when not the default.
    pub(super) lmcache: LmcacheMode,
    pub(super) lmcache_pool_bytes: Option<u64>,
    pub(super) retention: Retention,
    pub(super) model: ModelIdentity,
    pub(super) recipe: String,
    pub(super) residency: Residency,
    pub(super) recovery: Recovery,
    pub(super) devices: Vec<DeviceClaim>,
    pub(super) resources: RecipeFootprints,
    pub(super) request_deadline_ms: i64,
}

pub(super) fn normalize_profile(
    raw_profile: &RawProfile,
    revision: u64,
    residency: Residency,
) -> Result<NormalizedProfile, ConfigError> {
    if raw_profile.revision != revision {
        return Err(invalid(
            "runtime_profile_revision",
            "profile revision mismatch",
        ));
    }
    if !Path::new(&raw_profile.executable).is_absolute() {
        return Err(invalid("runtime_profiles.executable", "must be absolute"));
    }
    // ADR 0044 §4: malformed provenance cannot be published as receipt identity.
    if raw_profile
        .install_receipt
        .as_ref()
        .is_some_and(|receipt| !receipt.valid())
    {
        return Err(invalid(
            "runtime_profiles.install_receipt",
            "invalid installation receipt identity",
        ));
    }
    if raw_profile.build_fingerprint.is_empty()
        || matches!(raw_profile.engine, Engine::Vllm | Engine::Sglang)
            && raw_profile
                .security
                .credential_ref
                .as_ref()
                .is_none_or(String::is_empty)
    {
        return Err(invalid(
            "runtime_profiles",
            "fingerprints, qualification reference, and runtime credential reference are required",
        ));
    }
    if raw_profile.engine == Engine::Sglang
        && raw_profile
            .security
            .admin_credential_ref
            .as_ref()
            .is_none_or(String::is_empty)
    {
        return Err(invalid(
            "runtime_profiles.security.admin_credential_ref",
            "SGLang requires a distinct admin credential reference",
        ));
    }
    if raw_profile.security.admin_credential_ref.is_some()
        && raw_profile.security.admin_credential_ref.as_ref()
            == raw_profile.security.credential_ref.as_ref()
    {
        return Err(invalid(
            "runtime_profiles.security",
            "runtime and admin credential references must differ",
        ));
    }
    // ADR 0014 §1, §3: host-fixed arguments are the installation's own; they
    // are free of the approved-flag list but never of the reserved one. ADR
    // 0039 §4: a native TensorFold profile's are checked by exact name.
    let sleep_mode = raw_profile.security.deep_park.is_enabled() && residency.parks();
    validate_profile_args(
        raw_profile.engine,
        raw_profile.line,
        &raw_profile.args,
        sleep_mode,
    )
    .map_err(|e| invalid("runtime_profiles.args", e.to_string()))?;
    // ADR 0039 §5: a native TensorFold profile names neither what the native
    // line renders nor what it never carries, in its env or its approvals.
    if raw_profile.engine == Engine::Tensorfold && raw_profile.line.is_native() {
        if let Some(reason) =
            crate::engine_env::tensorfold_native_refused(&raw_profile.security.approved_env)
        {
            return Err(invalid("runtime_profiles.security.approved_env", reason));
        }
        if let Some(reason) = crate::engine_env::tensorfold_native_refused(raw_profile.env.keys()) {
            return Err(invalid("runtime_profiles.env", reason));
        }
    }
    // ADR 0028 §2.1: a malformed or owned-only approval entry is refused when
    // the profile is written, not at every deployment that uses it.
    crate::engine_env::ApprovedEnv::parse(&raw_profile.security.approved_env)
        .map_err(|e| invalid("runtime_profiles.security.approved_env", e.code()))?;
    // ADR 0028 §2.1: a profile's own env needs no approval; owned names and
    // malformed entries are refused with the closed reason.
    validate_profile_env(&raw_profile.env)
        .map_err(|reason| invalid("runtime_profiles.env", reason))?;
    // ADR 0029 §6: llama-server reads options and its configuration and cache
    // directories from these names, so a llama.cpp profile may not set them.
    if raw_profile.engine == Engine::Llamacpp {
        if let Some(reason) = crate::llamacpp::refused_env(raw_profile.env.keys()) {
            return Err(invalid("runtime_profiles.env", reason));
        }
    }
    // ADR 0038 §3: TensorRT-LLM, its MPI runtime and its libraries read these
    // names, so a TensorRT-LLM profile may not set them, whatever it approves.
    if raw_profile.engine == Engine::TensorrtLlm {
        if let Some(reason) = crate::tensorrt_llm::refused_env(raw_profile.env.keys()) {
            return Err(invalid("runtime_profiles.env", reason));
        }
    }
    // ADR 0038 §2: the companion versions a TensorRT-LLM profile records.
    crate::registration::check_companions(raw_profile.engine, &raw_profile.companions)
        .map_err(|reason| invalid("runtime_profiles.companions", reason))?;
    // Spec §3: `--trust-remote-code` makes the engine execute Python that arrived
    // with the checkpoint. There are models that need it, but a profile may only
    // pass it where the host has said so in as many words.
    if !raw_profile.security.trust_remote_code
        && raw_profile
            .args
            .iter()
            .any(|argument| normalize_option_name(argument) == "--trust-remote-code")
    {
        return Err(invalid(
            "runtime_profiles.security.trust_remote_code",
            "`--trust-remote-code` executes code shipped with the checkpoint; it \
             requires security.trust_remote_code: true on this profile (`capyctl \
             engine add --allow-remote-code`)",
        ));
    }
    // ADR 0023 §6, SPEC §9.3: TensorFold has no park path whatever its
    // profile says.
    if raw_profile.engine == Engine::Tensorfold && residency.parks() {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            "capability_missing: TensorFold supports restart_only only",
        ));
    }
    // ADR 0029 §1, §2: llama.cpp has no deep-park capability either.
    if raw_profile.engine == Engine::Llamacpp && residency.parks() {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            "capability_missing: llama.cpp supports restart_only only",
        ));
    }
    // ADR 0038 §1, §8: TensorRT-LLM's sleep is a prototype its server cannot
    // reach, so it is restart-only.
    if raw_profile.engine == Engine::TensorrtLlm && residency.parks() {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "residency",
            "capability_missing:deep_park: TensorRT-LLM supports restart_only only (its sleep \
             mode is a prototype the server does not expose); declare `residency: \
             restart_only` or leave it out",
        ));
    }
    // SPEC §9.1 / T21 / ADR 0012: deep park is on unless the host opts out. A
    // deployment that asks to park on an opted-out profile is refused here rather
    // than launched and then found unable to park, which would surface only under
    // memory pressure.
    if raw_profile.security.deep_park == DeepPark::Disabled && residency.parks() {
        return Err(invalid(
            "runtime_profiles.security.deep_park",
            "a parking deployment cannot run on a profile that opts out of deep park \
             (deep_park: disabled); use residency: restart_only or remove the opt-out",
        ));
    }
    // SPEC §13.3 amendment (owner decision 2026-09-25): the CUDA toolkit root
    // is host-approved like the executable: absolute and normalized.
    if let Some(cuda_home) = &raw_profile.cuda_home {
        if !Path::new(cuda_home).is_absolute()
            || Path::new(cuda_home).components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
        {
            return Err(invalid(
                "runtime_profiles.cuda_home",
                "must be an absolute, normalized directory",
            ));
        }
    }
    for path in &raw_profile.security.approved_paths {
        if !Path::new(path).is_absolute()
            || Path::new(path).components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
        {
            return Err(invalid(
                "runtime_profiles.security.approved_paths",
                "every approved path must be an absolute, normalized directory",
            ));
        }
    }
    if raw_profile
        .security
        .approved_options
        .iter()
        .any(|name| !name.starts_with("--") || name.len() <= 2 || name.contains('='))
    {
        return Err(invalid(
            "runtime_profiles.security.approved_options",
            "every approved option is a long option name such as `--tool-parser-plugin`",
        ));
    }
    // ADR 0031 §1, §2: a custom engine's profile carries its manifest, which
    // is validated again here (and its digest recomputed); no other kind
    // carries one.
    let custom = match (raw_profile.engine, &raw_profile.custom) {
        (Engine::Custom, Some(block)) => {
            let custom = crate::custom::CustomProfile::from_value(block)
                .map_err(|e| e.at("runtime_profiles.custom"))?;
            // ADR 0031 Amendment A1: every custom profile, a hand-written one
            // too, names its engine-key reference; the launch path seals a
            // key for every engine and could never start one without it.
            if raw_profile
                .security
                .credential_ref
                .as_deref()
                .is_none_or(|reference| reference.trim().is_empty())
            {
                return Err(ConfigError::new(
                    ConfigErrorCode::MissingRequired,
                    "runtime_profiles.security.credential_ref",
                    "custom_credential_ref_missing: a custom engine's profile names its \
                     engine-key reference (`capyctl engine add --custom` writes \
                     `secret://engine-key`)",
                ));
            }
            Some(custom)
        }
        (Engine::Custom, None) => {
            return Err(ConfigError::new(
                ConfigErrorCode::MissingRequired,
                "runtime_profiles.custom",
                "custom_manifest_invalid: a custom engine's profile carries its manifest \
                 (`capyctl engine add --custom` writes it)",
            ))
        }
        (_, Some(_)) => {
            return Err(invalid(
                "runtime_profiles.custom",
                "only a profile of engine `custom` carries a manifest",
            ))
        }
        (_, None) => None,
    };
    // ADR 0033 §1: a registration names its version and an ADR 0008 digest.
    if let Some(lmcache) = &raw_profile.lmcache {
        lmcache
            .check()
            .map_err(|detail| invalid("runtime_profiles.lmcache", detail))?;
    }
    // ADR 0039 §1, §2: only a TensorFold profile names a line, and only a
    // native one carries what `engine add` recorded from the release.
    if raw_profile.line.is_native() && raw_profile.engine != Engine::Tensorfold {
        return Err(invalid(
            "runtime_profiles.line",
            "only a profile of engine `tensorfold` names a line",
        ));
    }
    if raw_profile.native.is_some() && !raw_profile.line.is_native() {
        return Err(invalid(
            "runtime_profiles.native",
            "only a TensorFold profile of `line: native` carries a native registration",
        ));
    }
    let profile = NormalizedProfile {
        engine: raw_profile.engine,
        revision: raw_profile.revision,
        executable: raw_profile.executable.clone(),
        build_fingerprint: raw_profile.build_fingerprint.clone(),
        install_receipt: raw_profile.install_receipt.clone(),
        args: raw_profile.args.clone(),
        env: raw_profile.env.clone(),
        cuda_home: raw_profile.cuda_home.clone(),
        security: raw_profile.security.clone(),
        log_policy: LogPolicy {
            max_file_bytes: parse_bytes(&raw_profile.log_policy.max_file_bytes)?,
            retained_files: raw_profile.log_policy.retained_files,
        },
        custom,
        lmcache: raw_profile.lmcache.clone(),
        line: raw_profile.line,
        native: raw_profile.native.clone(),
    };
    Ok(profile)
}

/// Resolve a deployment's `model` block into its identity.
///
/// Spec §7: `path` and `source` are two spellings of the same thing and exactly
/// one may appear. `store` is the host's model store, or `None` where no host is
/// in hand — a command fingerprint is computed from the document alone, so it
/// resolves nothing and every `resolved_path` is `None` there.
///
/// An absolute local path is used as written, including one that leaves the store.
/// That is deliberate: the operator writing the host file decides where weights
/// may live, and confining paths to the store would stop a host from serving a
/// checkpoint it already has elsewhere.
/// `store` anchors a relative local path; a remote source resolves under
/// `sources` (the host's sources store, owner decision 2026-09-25), which is
/// the model store when the host names none.
pub(super) fn normalize_model(
    raw: RawModel,
    store: Option<&Path>,
    sources: Option<&Path>,
) -> Result<ModelIdentity, ConfigError> {
    let source = match (raw.path, raw.source) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "model",
                "state either `path` or `source`, not both",
            ))
        }
        (None, None) => return Err(invalid("model", "a model source is required")),
        (Some(path), None) => ModelSource::Local { path },
        (None, Some(source)) => source,
    };
    // SPEC §13.3, ADR 0008: pinned revisions and digests, HTTPS, secret refs.
    source.validate()?;
    let resolved_path = resolve_source(&source, store, sources, "model.source")?;
    // ADR 0008 amendment 2026-10-08: a drafter source is validated and
    // resolved exactly as the weights' own, and refused under its own path.
    let draft = raw
        .draft
        .map(|source| {
            source.validate().map_err(as_draft)?;
            let resolved_path = resolve_source(&source, store, sources, "model.draft")?;
            Ok::<_, ConfigError>(DraftModel {
                source,
                resolved_path,
            })
        })
        .transpose()?;
    Ok(ModelIdentity {
        source,
        resolved_path,
        content_fingerprint: raw.content_fingerprint,
        revision: raw.revision,
        draft,
    })
}

/// The local directory `source` resolves to on a host whose model store is
/// `store`, or `None` where no host is in hand. `path` names the declaration
/// in a refusal.
fn resolve_source(
    source: &ModelSource,
    store: Option<&Path>,
    sources: Option<&Path>,
    path: &str,
) -> Result<Option<String>, ConfigError> {
    match (source, store) {
        (ModelSource::Local { path: local }, Some(store)) => {
            let candidate = Path::new(local);
            let resolved = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                store.join(candidate)
            };
            resolved
                .to_str()
                .map(|resolved| Some(resolved.to_owned()))
                .ok_or_else(|| invalid(format!("{path}.path"), "must be valid UTF-8"))
        }
        // ADR 0008: a remote source resolves to its fixed directory in the
        // store; the host materializes it there before the first placement.
        (remote, Some(store)) => remote
            .store_key()
            .map(|key| {
                sources
                    .unwrap_or(store)
                    .join(key)
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("host.model_store.path", "must be valid UTF-8"))
            })
            .transpose(),
        (_, None) => Ok(None),
    }
}

/// ADR 0008 amendment 2026-10-08: a refusal of the drafter's source, which
/// `ModelSource` reports under `model.source`, named under `model.draft`.
pub(super) fn as_draft(mut error: ConfigError) -> ConfigError {
    if let Some(rest) = error.path.strip_prefix("model.source") {
        error.path = format!("model.draft{rest}");
    }
    error
}

pub(super) fn normalize_host(h: HostInput) -> Result<HostPolicy, ConfigError> {
    if h.schema_version != 1 || h.kind != "host" {
        return Err(invalid("host", "schema version 1 and host kind required"));
    }
    for (path, value) in [
        ("host.name", &h.name),
        ("hardware_fingerprint", &h.hardware_fingerprint),
        ("environment_fingerprint", &h.environment_fingerprint),
    ] {
        if value.is_empty() {
            return Err(invalid(path, "must not be empty"));
        }
    }
    // The inventory digest is the host's published claim about its own NVIDIA
    // device inventory (sglang_device's `capyctl-nvidia-inventory-v1` material). It
    // is versioned evidence the native placement gate asserts against, never a
    // reinterpretation of the opaque hardware fingerprint, so it must be a
    // lowercase hex digest exactly as the collector computes it.
    if let Some(digest) = h.device_inventory_digest.as_ref() {
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid(
                "host.device_inventory_digest",
                "must be 64 lowercase hexadecimal characters",
            ));
        }
    }
    // Spec §7: the store anchors every relative model path, so it has to be a
    // place, not a fragment that means something different per working directory.
    let model_store = PathBuf::from(h.model_store.path);
    if !model_store.is_absolute() {
        return Err(invalid("host.model_store.path", "must be absolute"));
    }
    // ADR 0008: remote sources are denied unless this host opts in.
    let model_sources = crate::model_source::ModelSourcePolicy::from_raw(h.model_sources)?;
    if let Some(labels) = &h.resource_policy.labels {
        crate::instances::validate_labels(labels)?;
    }
    let mut domains = BTreeMap::new();
    for (name, raw) in h.resource_policy.domains {
        let parse_domain_bytes = |field: &str, value: &str| {
            parse_bytes(value).map_err(|mut error| {
                let name = capyctl_domain::resources::local_domain(&name);
                error.path = format!("resource_policy.domains.{name}.{field}");
                error
            })
        };
        let value = DomainPolicy {
            managed_limit: parse_domain_bytes("managed_limit", &raw.managed_limit)?,
            free_reserve: parse_domain_bytes("free_reserve", &raw.free_reserve)?,
            host_kv_limit: raw
                .host_kv_limit
                .as_deref()
                .map(|value| parse_domain_bytes("host_kv_limit", value))
                .transpose()?,
            parked_limit: raw
                .parked_limit
                .as_deref()
                .map(|value| parse_domain_bytes("parked_limit", value))
                .transpose()?,
            memory: raw.memory,
            device: raw.device,
        };
        domains.insert(name, value);
    }
    let queue = normalize_queue(h.resource_policy.queue)?;
    let max_parked = h.resource_policy.max_parked.unwrap_or(DEFAULT_MAX_PARKED);
    let observation_ttl_ms = h
        .resource_policy
        .observation_ttl
        .as_deref()
        .map(parse_duration_ms)
        .transpose()
        .map_err(|mut error| {
            error.path = "resource_policy.observation_ttl".into();
            error
        })?
        .unwrap_or(DEFAULT_OBSERVATION_TTL_MS);
    let planner_max_states = h
        .resource_policy
        .planner_max_states
        .unwrap_or(DEFAULT_PLANNER_STATES);
    // ADR 0014 amendment A19: absent is `auto`.
    let parked_growth_limit = h
        .resource_policy
        .parked_growth_limit
        .as_deref()
        .map(ParkedGrowthLimit::parse)
        .transpose()
        .map_err(|detail| invalid("resource_policy.parked_growth_limit", detail))?
        .unwrap_or_default();
    // A published physical UUID is placement evidence the launcher sets the
    // child's CUDA namespace from, so it must be the exact shape the inventory
    // collector validates (`runtime/sglang_device.py`), not any opaque token.
    for (name, device) in &h.resource_policy.devices {
        if let Some(uuid) = device.physical_gpu_uuid.as_ref() {
            if !is_physical_gpu_uuid(uuid) {
                return Err(invalid(
                    format!("resource_policy.devices.{name}.physical_gpu_uuid"),
                    "must be a GPU- prefixed lowercase physical UUID",
                ));
            }
        }
        // ADR 0033 §7 (amendment A12): a published product name is a table
        // key exactly as the qualified table compares it.
        if let Some(product) = device.product_name.as_deref() {
            if crate::lmcache::table_key(product) != Some(product) {
                return Err(invalid(
                    format!("resource_policy.devices.{name}.product_name"),
                    "must be printable ASCII without surrounding spaces, at most 128 bytes",
                ));
            }
        }
    }
    check_domain_shape(&domains, &h.resource_policy.devices)?;
    let host = HostPolicy {
        name: h.name,
        hardware_fingerprint: h.hardware_fingerprint,
        environment_fingerprint: h.environment_fingerprint,
        device_inventory_digest: h.device_inventory_digest,
        model_store,
        domains,
        devices: h.resource_policy.devices,
        max_parked,
        observation_ttl_ms,
        device_sharing: h.resource_policy.device_sharing,
        endpoint_port_range: h.resource_policy.endpoint_port_range,
        planner_max_states,
        queue,
        model_sources,
        parked_growth_limit,
        lmcache: h.lmcache,
        retention: h.retention,
    };
    ResourceControls::from_host(&host).validate(&ResourceContext::from_host(&host))?;
    Ok(host)
}

/// ADR 0019, SPEC §7.2: a discrete GPU's memory is its own domain. A `device`
/// domain names exactly one device, that device maps to it and no other does, and
/// it carries no `host_kv_limit` (host-KV lives in host RAM). A host declares at
/// most one `unified` domain and never mixes one with a `device` domain.
fn check_domain_shape(
    domains: &BTreeMap<String, DomainPolicy>,
    devices: &BTreeMap<String, DevicePolicy>,
) -> Result<(), ConfigError> {
    let path = "resource_policy.domains";
    let unified = domains
        .values()
        .filter(|d| d.memory == DomainMemory::Unified)
        .count();
    let device = domains
        .values()
        .filter(|d| d.memory == DomainMemory::Device)
        .count();
    if unified > 1 || (unified == 1 && device > 0) {
        return Err(invalid(
            path,
            "unsupported_gpu_topology: a unified domain cannot be combined with another unified or a device domain",
        ));
    }
    for (name, domain) in domains {
        let here = format!("{path}.{name}");
        match (domain.memory, domain.device.as_deref()) {
            (DomainMemory::Device, Some(id)) => {
                if domain.host_kv_limit.is_some() {
                    return Err(invalid(
                        &here,
                        "device_policy_mismatch: host_kv_limit belongs to the system domain",
                    ));
                }
                if devices.get(id).map(|d| d.domain.as_str()) != Some(name.as_str()) {
                    return Err(invalid(
                        &here,
                        "device_policy_mismatch: the named device must map to this domain",
                    ));
                }
                if devices
                    .iter()
                    .any(|(other, d)| other != id && d.domain == *name)
                {
                    return Err(invalid(
                        &here,
                        "device_policy_mismatch: only its own device may map to a device domain",
                    ));
                }
            }
            (DomainMemory::Device, None) => {
                return Err(invalid(
                    &here,
                    "device_policy_mismatch: a device domain names its device",
                ));
            }
            (_, Some(_)) => {
                return Err(invalid(
                    &here,
                    "device_policy_mismatch: only a device domain names a device",
                ));
            }
            (_, None) => {}
        }
    }
    Ok(())
}

/// Discrete GPU design §7: one GPU per model on a machine unless the
/// deployment asks for several. ADR 0035 §1 (narrowing ADR 0019 §6): on a
/// host with a device domain, a deployment claiming more devices than its
/// `topology.tensor_parallel` (none: one) is refused before any phase is
/// resolved, with the hint to state the size. A group's `topology` spreads
/// ranks over machines, with one device per host (ADR 0028).
pub(super) fn check_single_device(
    devices: &[DeviceClaim],
    host: &HostPolicy,
    ranks: u32,
) -> Result<(), ConfigError> {
    let discrete = host
        .domains
        .values()
        .any(|d| d.memory == DomainMemory::Device);
    if discrete && ranks == 1 && devices.len() > 1 {
        return Err(invalid(
            "devices",
            format!(
                "multi_gpu_unsupported: the deployment names {n} devices without a `topology`; \
                 to run one model on {n} GPUs of this host add `topology: {{tensor_parallel: \
                 {n}}}`; to spread one model over machines, give it a `topology` and \
                 `placement.hosts`",
                n = devices.len()
            ),
        ));
    }
    Ok(())
}

/// Review decision (discrete GPU design §3): the device domain a deployment
/// without explicit resources derives its phases on, when it is a discrete
/// GPU's. `None` on a unified host or when the selected devices do not all
/// name device domains (derivation refuses that shape on its own). ADR 0035
/// §3: on several identical GPUs each rank sizes from one GPU, the smallest
/// figures of the set, and carries the communication allowance.
pub(super) fn derived_device_sizing(
    devices: &[DeviceClaim],
    host: &HostPolicy,
    communication: i64,
    limits: super::Limits,
) -> Option<super::engine_config::DeviceSizing> {
    let domains = devices
        .iter()
        .map(|claim| {
            let domain = host.domains.get(&host.devices.get(&claim.id)?.domain)?;
            (domain.memory == DomainMemory::Device).then_some(domain)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(super::engine_config::DeviceSizing {
        managed_limit: domains.iter().map(|domain| domain.managed_limit).min()?,
        declared_total: domains
            .iter()
            .map(|domain| domain.managed_limit.saturating_add(domain.free_reserve))
            .min()?,
        communication,
        enforce_limit: limits == super::Limits::Enforce,
    })
}

/// Owner decision 2026-09-25: the memory domain the selected devices share,
/// when they name exactly one (the domain a derived deployment runs in).
pub(super) fn single_domain<'a>(
    devices: &[DeviceClaim],
    host: &'a HostPolicy,
) -> Option<&'a DomainPolicy> {
    let mut domains = devices
        .iter()
        .map(|claim| host.devices.get(&claim.id).map(|device| &device.domain));
    let first = domains.next()??;
    domains
        .all(|domain| domain == Some(first))
        .then(|| host.domains.get(first))
        .flatten()
}

/// Discrete GPU design §5 (Task 6's `host_backed_unavailable` bound): what
/// the one `distinct` system domain holds parked, the smaller of its parked
/// and managed limits. Zero when the host has no single system domain.
pub(super) fn system_parked_limit(host: &HostPolicy) -> i64 {
    let mut systems = host
        .domains
        .values()
        .filter(|domain| domain.memory == DomainMemory::Distinct);
    match (systems.next(), systems.next()) {
        (Some(system), None) => system
            .parked_limit
            .unwrap_or(system.managed_limit)
            .min(system.managed_limit),
        _ => 0,
    }
}

/// Discrete GPU design §3, SPEC §16 (omission is not unlimited): explicit
/// resources on a discrete host name the system domain wherever they charge a
/// device domain. A phase that charges a device domain but no `distinct` system
/// domain would leave the engine's host RAM unaccounted, so it is refused.
pub(super) fn check_system_allocation(
    resources: &RecipeFootprints,
    host: &HostPolicy,
) -> Result<(), ConfigError> {
    let memory = |name: &str| host.domains.get(name).map(|d| d.memory);
    for (name, phase) in [
        ("cold", &resources.cold),
        ("ready", &resources.ready),
        ("parking", &resources.parking),
        ("parked", &resources.parked),
        ("wake", &resources.wake),
    ] {
        let charges_device = phase
            .allocations
            .iter()
            .any(|a| a.bytes > 0 && memory(&a.domain) == Some(DomainMemory::Device));
        let names_system = phase
            .allocations
            .iter()
            .any(|a| memory(&a.domain) == Some(DomainMemory::Distinct));
        if charges_device && !names_system {
            return Err(invalid(
                format!("resources.{name}.allocations"),
                "missing_system_allocation: a phase that charges a device domain also \
                 names the host's system domain",
            ));
        }
    }
    Ok(())
}

/// Discrete GPU design §3 and §5: the host-RAM tier on a discrete host is allowed
/// only when the system domain has room for the weights copy. The parked phase
/// carries the copy on the system domain; if that allocation alone exceeds the
/// system domain's `parked_limit` or `managed_limit`, no park could ever be
/// admitted, and every release would silently become a stop. On a unified domain
/// the tier is refused outright (ADR 0010 decision 5, checked above), and on a
/// host without a device domain the rule is unchanged.
fn check_host_backed_room(d: &NormalizedRecipe, host: &HostPolicy) -> Result<(), ConfigError> {
    if d.residency != Residency::HostBacked {
        return Ok(());
    }
    let parked = &d.resources.parked.allocations;
    let on_device = parked.iter().any(|a| {
        host.domains
            .get(&a.domain)
            .is_some_and(|p| p.memory == DomainMemory::Device)
    });
    if !on_device {
        return Ok(());
    }
    let mut system_charged = false;
    for a in parked {
        let Some(policy) = host.domains.get(&a.domain) else {
            continue;
        };
        if policy.memory != DomainMemory::Distinct {
            continue;
        }
        system_charged |= a.bytes > 0;
        let limit = policy
            .parked_limit
            .map_or(policy.managed_limit, |p| p.min(policy.managed_limit));
        if a.bytes > limit {
            return Err(invalid(
                "residency",
                format!(
                    "host_backed_unavailable: the parked weights copy needs {} bytes on \
                     system domain '{}', which holds at most {limit} parked bytes; use deep \
                     or restart_only",
                    a.bytes, a.domain
                ),
            ));
        }
    }
    if !system_charged {
        return Err(invalid(
            "residency",
            "host_backed_unavailable: the parked phase charges no weights copy on the \
             system domain",
        ));
    }
    Ok(())
}

fn domain_phase(
    public: &PhaseFootprint,
    expected: domain::ResourcePhase,
) -> domain::PhaseFootprint {
    domain::PhaseFootprint {
        phase: expected,
        allocations: public
            .allocations
            .iter()
            .map(|a| domain::Allocation {
                domain: a.domain.clone(),
                bytes: a.bytes,
                host_kv_bytes: a.host_kv_bytes,
            })
            .collect(),
        devices: public
            .devices
            .iter()
            .map(|d| domain::DeviceClaim {
                device: d.id.clone(),
                sharing: match d.sharing {
                    Sharing::Shared => domain::Sharing::Shared,
                    Sharing::Exclusive => domain::Sharing::Exclusive,
                },
            })
            .collect(),
    }
}

pub(super) fn validate_recipe_resources(
    d: &NormalizedRecipe,
    host: &HostPolicy,
) -> Result<(), ConfigError> {
    validate_resources_intrinsic(&d.resources, &d.devices)?;
    let resources = &d.resources;
    for p in [
        &resources.cold,
        &resources.ready,
        &resources.parking,
        &resources.parked,
        &resources.wake,
    ] {
        for a in &p.allocations {
            let domain = host
                .domains
                .get(&a.domain)
                .ok_or_else(|| invalid("resources.allocations.domain", "unknown domain"))?;
            // SPEC §6.2's host-backed park retains a weight backup in host RAM. Where a
            // domain's device and host memory are one pool, that allocates from the
            // pool it is supposed to free, so the park succeeds and releases nothing.
            // The failure is otherwise silent, which is why it is refused here rather
            // than at first park. Every phase is checked, not just one, because this
            // check should not depend on another validator's guarantee (elsewhere in
            // this module) that every phase names the same domain set.
            if d.residency == Residency::HostBacked && domain.memory == DomainMemory::Unified {
                return Err(invalid(
                    "residency",
                    format!(
                        "host_backed_unavailable: host_backed retains weights in host memory, but domain \
                         '{}' declares device and host memory as one pool, so it \
                         would free nothing; use deep or restart_only",
                        a.domain
                    ),
                ));
            }
        }
    }
    check_host_backed_room(d, host)?;
    Ok(())
}

/// SPEC §7 / §15.3: device and residency policy is independent of sizing.
pub(super) fn validate_device_policy(
    devices: &[DeviceClaim],
    residency: Residency,
    host: &HostPolicy,
) -> Result<(), ConfigError> {
    for claim in devices {
        let policy = host
            .devices
            .get(&claim.id)
            .ok_or_else(|| invalid("devices", "unknown device"))?;
        if (host.device_sharing == Sharing::Exclusive || policy.sharing == Sharing::Exclusive)
            && claim.sharing == Sharing::Shared
        {
            return Err(invalid("devices", "sharing claim exceeds policy"));
        }
        if residency == Residency::HostBacked
            && host
                .domains
                .get(&policy.domain)
                .is_some_and(|domain| domain.memory == DomainMemory::Unified)
        {
            return Err(invalid(
                "residency",
                format!("host_backed_unavailable: host_backed retains weights in host memory, but domain '{}' declares device and host memory as one pool, so it would free nothing; use deep or restart_only", policy.domain),
            ));
        }
    }
    Ok(())
}

/// The intrinsic rules that do not depend on resource phases. ADR 0014 §5: a
/// deployment may omit `resources:`, and its command identity is then checked
/// without them.
pub(super) fn validate_identity_intrinsic(
    model: &ModelIdentity,
    recipe: &str,
    devices: &[DeviceClaim],
    request_deadline_ms: i64,
) -> Result<(), ConfigError> {
    for (path, value) in [
        (
            "model.content_fingerprint",
            model.content_fingerprint.as_str(),
        ),
        ("model.revision", model.revision.as_str()),
        ("recipe", recipe),
    ] {
        if value.is_empty() {
            return Err(invalid(path, "must not be empty"));
        }
    }
    // The model source itself is checked by `normalize_model`, which is the only
    // way a `ModelIdentity` is built; there is no absolute-path rule left here
    // because a relative local path is legal and resolves against the host store.
    let selected: BTreeMap<_, _> = devices.iter().map(|x| (x.id.as_str(), x.sharing)).collect();
    if selected.len() != devices.len() {
        return Err(invalid("devices", "device IDs must be unique"));
    }
    if request_deadline_ms <= 0 {
        return Err(invalid(
            "request_deadline",
            "deployment deadline may only shorten host limit",
        ));
    }
    Ok(())
}

pub(super) fn validate_resources_intrinsic(
    resources: &RecipeFootprints,
    devices: &[DeviceClaim],
) -> Result<(), ConfigError> {
    domain::validate_recipe(&domain_recipe(resources))
        .map_err(|e| invalid("resources", e.to_string()))?;
    let selected: BTreeMap<_, _> = devices.iter().map(|x| (x.id.as_str(), x.sharing)).collect();
    for p in [
        &resources.cold,
        &resources.ready,
        &resources.parking,
        &resources.parked,
        &resources.wake,
    ] {
        for claim in &p.devices {
            if selected.get(claim.id.as_str()) != Some(&claim.sharing) {
                return Err(invalid(
                    "resources.devices",
                    "phase device claim must match selected deployment claim",
                ));
            }
        }
    }
    Ok(())
}

/// SPEC §7.3: a revision being written may not give a phase a device claim
/// its larger neighbouring phase does not hold as strongly. A start's or a
/// wake's completion writes the Ready footprint without admission, so such a
/// claim would enter the ledger unchecked. Not applied to a revision accepted
/// before the rule (`CheckpointFacts::accepted_revision`).
pub(super) fn validate_device_coverage(resources: &RecipeFootprints) -> Result<(), ConfigError> {
    domain::validate_device_coverage(&domain_recipe(resources)).map_err(|_| {
        invalid(
            "resources.devices",
            "a phase claims a device that its larger neighbouring phase (cold, parking or wake) does not claim as strongly",
        )
    })
}

fn domain_recipe(resources: &RecipeFootprints) -> domain::RecipeFootprints {
    domain::RecipeFootprints {
        cold: domain_phase(&resources.cold, domain::ResourcePhase::Cold),
        ready: domain_phase(&resources.ready, domain::ResourcePhase::Ready),
        parking: domain_phase(&resources.parking, domain::ResourcePhase::Parking),
        parked: domain_phase(&resources.parked, domain::ResourcePhase::Parked),
        wake: domain_phase(&resources.wake, domain::ResourcePhase::Wake),
    }
}

pub(super) fn recipe_fingerprint(
    d: &NormalizedRecipe,
    profile: &NormalizedProfile,
    engine_config: &LaunchSettings,
    engine_env: &ResolvedEnv,
    host: &HostPolicy,
) -> Result<String, ConfigError> {
    let resources = &d.resources;
    #[derive(Serialize)]
    struct Recipe<'a> {
        model: &'a ModelIdentity,
        // ADR 0030 §1: the same checkpoint served as chat and as decisions
        // are two revisions. Absent while `chat`, so every existing
        // fingerprint keeps its identity.
        #[serde(skip_serializing_if = "DeploymentApi::is_chat")]
        api: DeploymentApi,
        #[serde(skip_serializing_if = "Option::is_none")]
        speculation: Option<Speculation>,
        // ADR 0033 (contract decision 1): the declared LMCache settings,
        // absent at their defaults so every existing fingerprint keeps its
        // identity.
        #[serde(skip_serializing_if = "LmcacheMode::is_auto")]
        lmcache: LmcacheMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        lmcache_pool_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Retention::is_standard")]
        retention: Retention,
        recipe: &'a str,
        residency: Residency,
        recovery: Recovery,
        devices: &'a [DeviceClaim],
        resources: &'a RecipeFootprints,
        host_devices: &'a BTreeMap<String, DevicePolicy>,
        device_sharing: Sharing,
        engine: Engine,
        revision: u64,
        executable: &'a str,
        build_fingerprint: &'a str,
        args: &'a [String],
        engine_config: &'a LaunchSettings,
        env: &'a BTreeMap<String, String>,
        // Absent leaves every existing fingerprint unchanged.
        #[serde(skip_serializing_if = "Option::is_none")]
        cuda_home: Option<&'a str>,
        deep_park: DeepPark,
        trust_remote_code: bool,
        extra_args_policy: ExtraArgsPolicy,
        approved_options: &'a [String],
        approved_paths: &'a [String],
        // ADR 0028 §2.1: shown only when declared, so every earlier
        // fingerprint keeps its identity.
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        approved_env: &'a [String],
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        deployment_env: BTreeMap<String, String>,
        runtime_auth: bool,
        admin_auth: bool,
        log_policy: &'a LogPolicy,
        hardware_fingerprint: &'a str,
        environment_fingerprint: &'a str,
        // ADR 0031 §3: a custom engine's manifest is part of its recipe.
        // Absent for every other engine, so their fingerprints keep their
        // identity.
        #[serde(skip_serializing_if = "Option::is_none")]
        manifest_digest: Option<&'a str>,
        // ADR 0033 §1: the LMCache package is part of the installation, as
        // its build is. Absent without one, so existing fingerprints keep
        // their identity.
        #[serde(skip_serializing_if = "Option::is_none")]
        lmcache_registration: Option<&'a LmcacheRegistration>,
    }
    let material = Recipe {
        api: d.api,
        speculation: d.speculation,
        lmcache: d.lmcache,
        lmcache_pool_bytes: d.lmcache_pool_bytes,
        retention: d.retention,
        model: &d.model,
        recipe: &d.recipe,
        residency: d.residency,
        recovery: d.recovery,
        devices: &d.devices,
        resources,
        host_devices: &host.devices,
        device_sharing: host.device_sharing,
        engine: profile.engine,
        revision: profile.revision,
        executable: &profile.executable,
        build_fingerprint: &profile.build_fingerprint,
        args: &profile.args,
        engine_config,
        env: &profile.env,
        cuda_home: profile.cuda_home.as_deref(),
        deep_park: profile.security.deep_park,
        trust_remote_code: profile.security.trust_remote_code,
        extra_args_policy: profile.security.extra_args,
        approved_options: &profile.security.approved_options,
        approved_paths: &profile.security.approved_paths,
        approved_env: &profile.security.approved_env,
        deployment_env: engine_env.deployment_values(),
        runtime_auth: profile.security.credential_ref.is_some(),
        admin_auth: profile.security.admin_credential_ref.is_some(),
        log_policy: &profile.log_policy,
        hardware_fingerprint: &host.hardware_fingerprint,
        environment_fingerprint: &host.environment_fingerprint,
        manifest_digest: profile.custom.as_ref().map(|c| c.manifest_digest.as_str()),
        lmcache_registration: profile.lmcache.as_ref(),
    };
    let recipe_fingerprint = hex::encode(Sha256::digest(
        serde_json::to_vec(&material).map_err(|e| invalid("fingerprint", e.to_string()))?,
    ));
    Ok(recipe_fingerprint)
}

/// The physical UUID shape `runtime/sglang_device.py` validates
/// (`GPU-` + 8-4-4-4 lowercase hex, 32 hex digits in all). Both sides refuse
/// exactly the same inputs, so a policy UUID the collector would not have
/// observed never reaches the launcher.
pub(super) fn is_physical_gpu_uuid(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("GPU-") else {
        return false;
    };
    rest.len() == 36
        && rest.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

pub(super) fn normalize_queue(raw_queue: Option<RawQueue>) -> Result<QueuePolicy, ConfigError> {
    let raw_queue = raw_queue.unwrap_or_default();
    Ok(QueuePolicy {
        max_pending_per_deployment: raw_queue
            .max_pending_per_deployment
            .unwrap_or(DEFAULT_PENDING_PER_DEPLOYMENT),
        max_pending_total: raw_queue.max_pending_total.unwrap_or(DEFAULT_PENDING_TOTAL),
        max_buffered_bytes_total: raw_queue
            .max_buffered_bytes_total
            .as_deref()
            .map(parse_bytes)
            .transpose()
            .map_err(|mut error| {
                error.path = "resource_policy.queue.max_buffered_bytes_total".into();
                error
            })?
            .unwrap_or(DEFAULT_QUEUED_BYTES),
        request_deadline_ms: raw_queue
            .request_deadline
            .as_deref()
            .map(parse_duration_ms)
            .transpose()
            .map_err(|mut error| {
                error.path = "resource_policy.queue.request_deadline".into();
                error
            })?
            .unwrap_or(DEFAULT_REQUEST_DEADLINE_MS),
        admission_window_ms: raw_queue
            .admission_window
            .as_deref()
            .map(parse_duration_ms)
            .transpose()
            .map_err(|mut error| {
                error.path = "resource_policy.queue.admission_window".into();
                error
            })?
            .unwrap_or(DEFAULT_ADMISSION_WINDOW_MS),
        stream_idle_ms: raw_queue
            .stream_idle_timeout
            .as_deref()
            .map(parse_duration_ms)
            .transpose()
            .map_err(|mut error| {
                error.path = "resource_policy.queue.stream_idle_timeout".into();
                error
            })?
            .unwrap_or(DEFAULT_STREAM_IDLE_MS),
    })
}
