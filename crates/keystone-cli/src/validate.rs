//! `keystone validate config --file <FILE> [--host <HOST>]`.
//!
//! SPEC §14 / §15.3: validate syntax and schema before side effects. The checks
//! are the ones the product runs on the same documents, so a file this command
//! accepts is not refused later for a reason it could have named:
//!
//! - server: `ServerConfig::parse`;
//! - host: `HostConfig::parse`, then the resource policy normalized exactly as
//!   host publication does (`local_host_document` + `normalize_host_policy`);
//! - standalone: the strict standalone schema and its `shutdown.drain_timeout`;
//! - deployment: the strict deployment schema, the instance declaration
//!   (ADR 0013 §2), the declared `timeouts` (ADR 0014 amendment A1) and a
//!   declared startup peak (owner decision 2026-09-23), then,
//!   when `--host` names a host document, the effective resolution the host
//!   agent performs before launch; for a group deployment, one `--host` per
//!   host it names and the group checks deploy runs across them (ADR 0028
//!   §2, §3; design §15, decided 2026-10-06).
//!
//! Owner decision 2026-09-25: `--set path=value` (and `KEYSTONE_SET__…` in the
//! environment) change a role document's settings before these checks, as the
//! role start applies them, and the result lists the overrides applied.
//!
//! Nothing is written, created, or contacted: the command reads the named files
//! and reports.

use std::path::{Path, PathBuf};

use keystone_config::{parse_strict, ConfigError, ConfigErrorCode, ConfigKind};
use serde_json::{json, Value};

use crate::output::StructuredError;

/// Bound on a configuration file read, matching `deploy model --file`.
const MAX_BYTES: u64 = 1024 * 1024;

/// `hosts` are the `--host` documents: none, one, or for a group deployment
/// one per name in `placement.hosts` (ADR 0028, design §15, decided
/// 2026-10-06).
pub fn validate_config(file: &Path, hosts: &[PathBuf]) -> Result<Value, StructuredError> {
    validate_config_with(file, hosts, &[])
}

/// As [`validate_config`], with `--set` overrides (`sets`) and the
/// environment's `KEYSTONE_SET__…` applied to a role document first.
pub fn validate_config_with(
    file: &Path,
    hosts: &[PathBuf],
    sets: &[String],
) -> Result<Value, StructuredError> {
    validate_config_at(file, hosts, sets, None)
}

/// As [`validate_config_with`], with the state root a start would use when
/// the invocation names one (`--state-dir` or `KEYSTONE_STATE_DIR`). A standalone
/// document's state directories are checked against it; without one, against
/// the document's own `state_dir`, else the directory its `server.state_dir`
/// names, else the document's directory.
pub fn validate_config_at(
    file: &Path,
    hosts: &[PathBuf],
    sets: &[String],
    state_root: Option<&Path>,
) -> Result<Value, StructuredError> {
    // Owner decision 2026-09-25: a `~/` model path means this user's home, as
    // `deploy model --file` reads it.
    let text = crate::deployment_file::with_home_expanded(&read(file)?);
    let kind = detect_kind(&text).map_err(|e| named(file, None, &e))?;
    let overrides = keystone_config::setting_overrides::SettingOverrides::from_process(kind, sets)
        .map_err(|e| named(file, Some(kind), &e))?;
    // Owner decision 2026-09-25: the role document with the overrides
    // applied, validated exactly as the start validates it.
    let overridden = |text: &str| -> Result<String, StructuredError> {
        if overrides.is_empty() {
            return Ok(text.to_owned());
        }
        keystone_config::parse_document(text)
            .and_then(|document| overrides.apply_and_validate(document))
            .map(|document| document.to_string())
            .map_err(|e| named(file, Some(kind), &e))
    };
    let applied: Vec<Value> = overrides
        .effective()
        .into_iter()
        .map(|item| json!({"path": item.path, "value": item.value, "source": item.source.as_str()}))
        .collect();
    if !hosts.is_empty() && kind != ConfigKind::Deployment {
        return Err(invalid(format!(
            "{}: --host applies only to a deployment document, not a {} document",
            file.display(),
            kind.as_str()
        )));
    }
    let mut standalone_ignored: Vec<String> = Vec::new();
    let resolved_against = match kind {
        ConfigKind::Server => {
            keystone_config::remote_roles::ServerConfig::parse(&overridden(&text)?)
                .map_err(|e| named(file, Some(kind), &overrides.annotate(e)))?;
            Value::Null
        }
        ConfigKind::Host => {
            host_policy_document(file, &overrides, None)
                .map_err(|e| named(file, Some(kind), &overrides.annotate(e)))?;
            Value::Null
        }
        ConfigKind::Standalone => {
            let document =
                parse_strict(kind, &overridden(&text)?).map_err(|e| named(file, Some(kind), &e))?;
            keystone_config::remote_roles::drain_timeout(&document)
                .map_err(|e| named(file, Some(kind), &e))?;
            // Final review I10: the checks `start standalone` runs before any
            // side effect (listeners, management on loopback, state
            // directories, TLS, model and engine settings), so a document this
            // command accepts is not refused by the start.
            let config_dir = crate::engine::absolute(file.parent().unwrap_or(Path::new(".")));
            let root = state_root.map(Path::to_path_buf).unwrap_or_else(|| {
                let resolve = |dir: &str| {
                    let dir = Path::new(dir);
                    if dir.is_relative() {
                        config_dir.join(dir)
                    } else {
                        dir.to_path_buf()
                    }
                };
                document["state_dir"]
                    .as_str()
                    .map(resolve)
                    .or_else(|| {
                        document["server"]["state_dir"]
                            .as_str()
                            .map(resolve)
                            .and_then(|dir| dir.parent().map(Path::to_path_buf))
                    })
                    .unwrap_or_else(|| config_dir.clone())
            });
            let ignored =
                keystone_config::standalone::check_honoured(&document, &config_dir, &root)
                    .map_err(|e| named(file, Some(kind), &overrides.annotate(e)))?;
            if !ignored.is_empty() {
                standalone_ignored = ignored.iter().map(ToString::to_string).collect();
            }
            Value::Null
        }
        // ADR 0018 §2: `engines.yaml` validates like any other document kind;
        // ADR 0031 amendment A1: so does `custom-engines.yaml`.
        ConfigKind::Engines | ConfigKind::CustomEngines => {
            keystone_config::registration::EnginesFile::parse_as(kind, file, &text)
                .map_err(|e| named(file, Some(kind), &e))?;
            Value::Null
        }
        ConfigKind::Deployment => {
            let deployment = parse_strict(kind, &text).map_err(|e| named(file, Some(kind), &e))?;
            return validate_deployment_value(file, &deployment, hosts);
        }
    };
    let mut out = json!({
        "valid": true,
        "kind": kind.as_str(),
        "file": file.display().to_string(),
        "resolved_against": resolved_against,
    });
    if !applied.is_empty() {
        out["overrides"] = Value::Array(applied);
    }
    if !standalone_ignored.is_empty() {
        out["ignored"] = json!(standalone_ignored);
    }
    Ok(out)
}

/// SPEC §§8.2, 15.3: a catalog selection uses exactly the ordinary deployment
/// checks, without writing a temporary file or submitting deployment intent.
pub fn validate_deployment_value(
    file: &Path,
    deployment: &Value,
    hosts: &[PathBuf],
) -> Result<Value, StructuredError> {
    let kind = ConfigKind::Deployment;
    let instances = keystone_config::instances::parse_instance_spec(deployment)
        .map_err(|e| named(file, Some(kind), &e))?;
    keystone_config::effective::validate_declared_timeouts(deployment)
        .map_err(|e| named(file, Some(kind), &e))?;
    keystone_config::effective::validate_declared_startup(deployment)
        .map_err(|e| named(file, Some(kind), &e))?;
    keystone_config::effective::validate_declared_resources(deployment)
        .map_err(|e| named(file, Some(kind), &e))?;
    match (hosts, instances.group.as_ref()) {
        ([], _) => {
            let mut unchecked = vec![
                "resolution against a host: pass --host <host.yaml> to check the runtime profile, placement, the host's devices and capacity, and timeouts, and to see the host's defaults; named profiles (including their engine family and fixed arguments) are recognised only there",
            ];
            unchecked.extend_from_slice(REQUIRES_SERVER);
            let mut out = json!({
                "valid": true,
                "kind": kind.as_str(),
                "file": file.display().to_string(),
                "resolved_against": Value::Null,
                "document": deployment,
                "requires_server": unchecked,
            });
            if let Some(phases) =
                keystone_config::short_resources::offline_phases(&deployment["resources"])
            {
                out["resources"] = phases;
            }
            // Without a host only a literal engine family is known. Named
            // profiles and their fixed arguments require --host.
            if let Some(engine) = deployment["runtime_profile"]
                .as_str()
                .and_then(keystone_config::engine_policy::Engine::from_name)
            {
                keystone_config::llamacpp::check_split_memory(deployment, engine, &[])
                    .map_err(|e| named(file, Some(kind), &e))?;
                if let Some(note) =
                    keystone_config::llamacpp::split_memory_warning(deployment, engine, &[])
                {
                    out["notes"] = json!([note]);
                }
            }
            Ok(out)
        }
        ([host_file], None) => {
            let (name, host_document) = host_file_document(host_file, deployment)?;
            resolve_on_host(file, deployment, &instances, host_file, &name, &host_document)
                .map(|(report, _)| report)
        }
        (_, None) => Err(invalid(format!(
            "{}: deployment document: it declares no group, so --host names one host document, not {}",
            file.display(),
            hosts.len()
        ))),
        (_, Some(shape)) => resolve_group(file, deployment, &instances, shape, hosts),
    }
}

/// A `--host` document as host publication reads it: its name and its policy
/// document.
fn host_file_document(
    host_file: &Path,
    deployment: &Value,
) -> Result<(String, Value), StructuredError> {
    read(host_file)?;
    host_policy_document(
        host_file,
        &keystone_config::setting_overrides::SettingOverrides::none(ConfigKind::Host),
        deployment["runtime_profile"].as_str(),
    )
    .map_err(|e| named(host_file, Some(ConfigKind::Host), &e))
}

/// The deployment resolved against one host document, as the server's deploy
/// resolves it on that host: the report and the host-local resolution. For a
/// group member, a profile that does not resolve there is the group's
/// refusal (`keystone_config::topology::member_resolution_error`), as deploy
/// names it.
fn resolve_on_host(
    file: &Path,
    deployment: &Value,
    instances: &keystone_config::instances::InstanceSpec,
    host_file: &Path,
    name: &str,
    host_document: &Value,
) -> Result<
    (
        Value,
        Option<keystone_config::effective::EffectiveDeployment>,
    ),
    StructuredError,
> {
    let kind = ConfigKind::Deployment;
    let group = instances.group.is_some();
    // ADR 0028 §2: a named host of a group that cannot resolve refuses the
    // group with deploy's reason.
    let refused = |error: ConfigError| {
        let error = if group {
            keystone_config::topology::member_resolution_error(name, error)
        } else {
            error
        };
        named(file, Some(kind), &error)
    };
    // ADR 0013 §2, §3, ADR 0018 §7: the checks the server's deploy runs
    // against this host's publication, in its order (`registry_targets`), so
    // a file validate accepts is not refused by deploy for a reason it could
    // name. A host outside the allowed set is no candidate.
    if !instances.placement.allows(name) {
        return Err(invalid(format!(
            "{}: deployment document: its placement does not allow host `{name}`",
            file.display()
        )));
    }
    let labels = keystone_config::instances::host_labels(host_document)
        .map_err(|e| named(host_file, Some(ConfigKind::Host), &e))?;
    if !instances.placement.selector_matches(&labels) {
        return Err(invalid(format!(
            "{}: deployment document: its placement.selector does not match the labels of host `{name}` (deploy refuses it: selector_mismatch)",
            file.display()
        )));
    }
    let profiles = host_document["runtime_profiles"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let profile = deployment["runtime_profile"].as_str().unwrap_or_default();
    let published = !profiles.is_empty()
        && keystone_config::deployment_defaults::profile_on_host(profile, host_document).is_some();
    if !published && group {
        return Err(refused(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "runtime_profile",
            format!("runtime profile `{profile}` is not declared by host `{name}`"),
        )));
    }
    if profiles.is_empty() {
        return Err(invalid(format!(
            "{}: host `{name}` declares no runtime profile, in its document or in {}; register one with `keystone engine add` (deploy refuses it: no_runtime_profiles)",
            host_file.display(),
            host_engines_path(host_file, &keystone_config::setting_overrides::SettingOverrides::none(ConfigKind::Host))
                .map_err(|e| named(host_file, Some(ConfigKind::Host), &e))?.display()
        )));
    }
    // Owner decision 2026-09-25: an engine family names the host's one
    // profile of that family.
    if !published {
        let names: Vec<&str> = profiles.keys().map(String::as_str).collect();
        return Err(StructuredError {
            code: "profile_not_published",
            message: format!(
                "{}: deployment document: runtime profile `{profile}` is not declared by host `{name}` (it declares {}); register it with `keystone engine add`, or name one of those",
                file.display(),
                names.join(", ")
            ),
            retry_after_ms: None,
        });
    }
    keystone_config::llamacpp::check_split_memory_on_host(deployment, host_document)
        .map_err(refused)?;
    // Unnamed device claims take this host's devices, and the per-host recipe
    // carries no deployment-level field. ADR 0028 §2: a group member's recipe
    // keeps its rank-ordered host list, so it resolves as the group it is (as
    // the server's deploy resolves each named host).
    let strip = |mut source: Value| {
        if let Some(object) = source.as_object_mut() {
            for field in ["instances", "placement", "host"] {
                if field == "placement" && group {
                    continue;
                }
                object.remove(field);
            }
        }
        source
    };
    // As the server resolves it: both documents scoped to the host's ledger
    // keys, and the host's resource policy composed as the current controls
    // (its first publication stores exactly these).
    let scoped = scoped_resolution(name, deployment, host_document).map_err(refused)?;
    resolve_for_acceptance(&strip(scoped.0), &scoped.1).map_err(refused)?;
    // The host-local view the operator reads (device and domain names as the
    // host document writes them).
    let source = strip(
        keystone_config::instances::assign_devices(deployment, host_document).map_err(refused)?,
    );
    let (effective, provisional) =
        resolve_for_acceptance(&source, host_document).map_err(refused)?;
    let Some(effective) = effective else {
        // SPEC §15.3 / ADR 0014 A25: a host document is not a memory
        // observation. Never substitute this CLI machine's total, or a policy
        // budget, and never show fabricated resource charges.
        let mut remaining = REQUIRES_SERVER.to_vec();
        remaining.push("at deploy: observe the host's memory total and cgroup ceiling, derive the fixed-share charge, and check the declared startup peak, managed limit, free reserve and current availability");
        return Ok((
            json!({
                "valid": true,
                "kind": kind.as_str(),
                "file": file.display().to_string(),
                "resolved_against": name,
                "provisional": true,
                "document": source,
                "effective": {
                    "memory_fit": "not checked here: needs the host's memory total",
                    "memory": source["engine_config"]["memory"],
                },
                "requires_server": remaining,
            }),
            None,
        ));
    };
    let mut out = json!({
        "valid": true,
        "kind": kind.as_str(),
        "file": file.display().to_string(),
        "resolved_against": name,
        "requires_server": REQUIRES_SERVER,
        "provisional": provisional,
        // Owner decision 2026-09-25: the document as this host runs it, with
        // every default filled.
        "document": source,
        "effective": {
            "name": effective.name,
            "routes": effective.routes,
            // ADR 0030 §1: the API the deployment serves.
            "api": effective.api,
            "runtime_profile": source["runtime_profile"],
            "runtime_profile_revision": effective.profile.revision,
            "selected_devices": effective.selected_devices,
            "memory": effective.engine_config.memory(),
            "provenance": serde_json::to_value(&effective.engine_config)
                .ok()
                .map(|config| config["provenance"].clone()),
            "residency": effective.residency,
            "recipe": effective.recipe,
            "recipe_fingerprint": effective.recipe_fingerprint,
            "resources": effective.resources,
            "request_deadline_ms": effective.request_deadline_ms,
            "timeouts": effective.timeouts,
            // Owner decision 2026-09-23: what admission reserves from arm
            // until Ready, before any measurement on the host; #219: and the
            // card it is above the managed limit of, when it can never start.
            "startup": startup_view(&effective),
            // ADR 0014 §5 (owner decision 2026-09-25): the context the launch
            // passes, fitted to the KV grant when undeclared, read from the
            // checkpoint as this machine sees it (a remote host fits it again
            // from its own copy at launch).
            "context": keystone_config::context_fit::fit_for_effective(&effective),
            // ADR 0024: the parsers the launch passes, chosen from the
            // checkpoint as this machine sees it.
            "parsers": keystone_config::parsers::parsers_for_effective(&effective),
        },
    });
    // ADR 0035 §1, §1a: the GPUs, the per-GPU charge and, under `auto`, the
    // candidate table and the size this host would choose now (offline, no
    // measured peak).
    if let Some(view) = keystone_config::effective::topology_view(&effective, &|_| None) {
        out["effective"]["topology"] = view;
    }
    if provisional {
        unknown_until_measured(&mut out["effective"], &effective);
    }
    // ADR 0039 §3, §7: a native TensorFold deployment that is not the
    // certified version and checkpoint runs as an uncertified setup, said
    // here as notes, never as a refusal.
    let mut notes = keystone_config::tensorfold_native::deployment_notes(&effective, true);
    // SPEC §7.2 / T26: declaring a budget preserves acceptance, with a note
    // explaining the built-in engine's unchanged whole-model accounting.
    if let Some(note) = keystone_config::llamacpp::split_memory_warning(
        deployment,
        effective.profile.engine,
        &effective.profile.args,
    ) {
        notes.push(note);
    }
    if !notes.is_empty() {
        out["notes"] = json!(notes);
    }
    Ok((out, Some(effective)))
}

/// What a group's offline validation cannot judge: whether each host's model
/// path is the one the engine needs (`group_model_path_mismatch`, ADR 0028
/// OD2) is known only once every host has materialized the model, so the
/// activation decides it.
const GROUP_REQUIRES_ACTIVATION: &str = "the model path on each host (group_model_path_mismatch): known only once every host has materialized the model, so the activation checks it";

/// ADR 0028, design §15, decided 2026-10-06: a group deployment checked as
/// the server's deploy checks it, against one host document per name in
/// `placement.hosts` (matched by the document's `name`): every named host
/// declares its peer address, the deployment resolves on each with deploy's
/// per-host checks (profile, engine shape and support, engine environment
/// approvals), and the members agree on one build and pass the capability
/// gate. The first refusal is reported with deploy's code; on success each
/// host's resolution is listed under `hosts`, the head first.
fn resolve_group(
    file: &Path,
    deployment: &Value,
    instances: &keystone_config::instances::InstanceSpec,
    shape: &keystone_config::topology::GroupShape,
    hosts: &[PathBuf],
) -> Result<Value, StructuredError> {
    let mut documents: Vec<(&Path, String, Value)> = Vec::with_capacity(hosts.len());
    for host_file in hosts {
        let (name, document) = host_file_document(host_file, deployment)?;
        if !shape.hosts.contains(&name) {
            return Err(invalid(format!(
                "{}: host `{name}` is not named in the group's placement.hosts ({}) of {}",
                host_file.display(),
                shape.hosts.join(", "),
                file.display()
            )));
        }
        if documents.iter().any(|(_, seen, _)| *seen == name) {
            return Err(invalid(format!(
                "{}: a second document for host `{name}`; pass one --host per named host",
                host_file.display()
            )));
        }
        documents.push((host_file, name, document));
    }
    // Rank order, the head first, as deploy resolves the members.
    let mut members = Vec::with_capacity(shape.hosts.len());
    for name in &shape.hosts {
        let Some(member) = documents.iter().find(|(_, seen, _)| seen == name) else {
            return Err(invalid(format!(
                "{}: deployment document: the group names host `{name}`, but no --host document is named `{name}`; pass one --host per host in placement.hosts",
                file.display()
            )));
        };
        members.push(member);
    }
    for (_, name, document) in &members {
        keystone_config::topology::check_member_peer_address(name, document)
            .map_err(|e| named(file, Some(ConfigKind::Deployment), &e))?;
    }
    let mut resolved = Vec::with_capacity(members.len());
    for (host_file, name, document) in &members {
        resolved.push(resolve_on_host(
            file, deployment, instances, host_file, name, document,
        )?);
    }
    let checked: Vec<(&str, &keystone_config::effective::EffectiveDeployment)> = members
        .iter()
        .zip(&resolved)
        .filter_map(|((_, name, _), (_, effective))| {
            effective
                .as_ref()
                .map(|effective| (name.as_str(), effective))
        })
        .collect();
    keystone_config::topology::check_group_members(&checked)
        .map_err(|e| named(file, Some(ConfigKind::Deployment), &e))?;
    let mut requires_server: Vec<&str> = REQUIRES_SERVER.to_vec();
    requires_server.push(GROUP_REQUIRES_ACTIVATION);
    // ADR 0028 §2: build agreement is knowable even when no member's
    // fixed-share charge can be sized offline.
    if checked.len() != members.len() {
        let mut head_profile = None;
        for ((_, name, document), (report, _)) in members.iter().zip(&resolved) {
            let requested = report["document"]["runtime_profile"]
                .as_str()
                .unwrap_or_default();
            let profile_name =
                keystone_config::deployment_defaults::profile_on_host(requested, document)
                    .expect("successful option validation selected a published profile");
            let profile = &document["runtime_profiles"][profile_name];
            let key = (&profile["engine"], &profile["build_fingerprint"]);
            if let Some(head) = head_profile {
                if head != key {
                    return Err(invalid(format!(
                    "group_profile_mismatch: runtime profile build on host `{name}` differs from the head"
                )));
                }
            } else {
                head_profile = Some(key);
            }
        }
    }
    Ok(json!({
        "valid": true,
        "kind": ConfigKind::Deployment.as_str(),
        "file": file.display().to_string(),
        "resolved_against": shape.hosts,
        "requires_server": requires_server,
        "hosts": resolved.into_iter().map(|(out, _)| out).collect::<Vec<_>>(),
    }))
}

/// Owner decision 2026-09-23: the startup reservation and its provenance.
/// ADR 0019 §3: on a discrete GPU also the card's part (`device_bytes`, per
/// GPU) and host RAM's (`host_bytes`), as status shows them. #219: and,
/// when a card's part is above its managed limit, that card, its charge and
/// its limit (`over_limit`): such a deployment can never start.
fn startup_view(effective: &keystone_config::effective::EffectiveDeployment) -> Value {
    let mut view = json!(keystone_config::effective::startup_budget(effective));
    let devices = keystone_config::effective::startup_device_domains(effective);
    if !devices.is_empty() {
        let (device, host) = effective.resources.cold.allocations.iter().fold(
            (0_i64, 0_i64),
            |(device, host), allocation| {
                if devices.contains(&allocation.domain) {
                    (device.max(allocation.bytes), host)
                } else {
                    (device, host.saturating_add(allocation.bytes))
                }
            },
        );
        view["device_bytes"] = json!(device);
        view["host_bytes"] = json!(host);
    }
    if let Some(over) = keystone_config::effective::startup_over_limit(effective) {
        view["over_limit"] = json!(over);
    }
    view
}

/// Final review I10 (ADR 0014 §5, §7): a provisional resolution is sized
/// with zero weights, a placeholder nothing may reserve. Offline validation
/// does not know the weights, so every figure derived from them is reported
/// as unknown rather than rendered from zero, and a residency keystone would
/// choose from the weights (a `host_backed` copy of zero bytes) is not
/// claimed. A declared value is still shown.
fn unknown_until_measured(
    view: &mut Value,
    effective: &keystone_config::effective::EffectiveDeployment,
) {
    const UNKNOWN: &str = "unknown until the checkpoint is measured (after deploy)";
    let provenance = serde_json::to_value(&effective.engine_config)
        .ok()
        .map(|config| config["provenance"].clone())
        .unwrap_or(Value::Null);
    // Provenance names only what keystone derived or defaulted.
    let derived = |field: &str| provenance.get(field).is_some();
    let memory = &mut view["memory"];
    if derived("memory.request") {
        memory["request_bytes"] = json!(UNKNOWN);
    }
    if derived("memory.startup") {
        memory["startup_bytes"] = json!(UNKNOWN);
    }
    memory["weights_bytes"] = json!(UNKNOWN);
    for field in ["resources", "startup", "context", "timeouts"] {
        view[field] = json!(UNKNOWN);
    }
    // On a discrete host the tier is chosen from the weights (whether their
    // host-RAM copy fits); elsewhere it does not depend on them.
    if derived("residency") && effective.ready_device_allocation().is_some() {
        view["residency"] = json!(UNKNOWN);
    }
}

/// SPEC §15.3: the deploy checks that need the server's live state, which an
/// offline validation cannot run. `deploy model` runs them and names any that
/// refuses.
const REQUIRES_SERVER: &[&str] = &[
    "whether each allowed host is enrolled, online and has published (host_unpublished)",
    "which runtime profiles the host's role accepted and published after measuring each installation (profile_not_published)",
    "the host's current resource policy as the server stores it (resource_policy_unavailable)",
    "route and deployment-name conflicts with existing deployments (route_conflict)",
    "a new checkpoint's digest, measured on the host after acceptance (checkpoint_digest_pending)",
];

/// ADR 0013 §3: the deployment and host documents exactly as the server
/// resolves them for a registry host: scoped to the host's ledger keys, with
/// the host's resource policy composed as the current controls, and unnamed
/// device claims assigned from the scoped host.
fn scoped_resolution(
    name: &str,
    deployment: &Value,
    host: &Value,
) -> Result<(Value, Value), ConfigError> {
    use keystone_config::effective::{compose_current_resource_controls, normalize_host_policy};
    use keystone_config::remote_resources::{scope_deployment_document, scope_host_document};
    let trusted = scope_host_document(name, host)?;
    let policy = normalize_host_policy(&trusted)?;
    let host = compose_current_resource_controls(
        &trusted,
        &keystone_config::resource_controls::ResourceContext::from_host(&policy),
        &keystone_config::resource_controls::ResourceControls::from_host(&policy),
    )?;
    let command = scope_deployment_document(name, deployment)?;
    let source = keystone_config::instances::assign_devices(&command, &host)?;
    Ok((source, host))
}

/// ADR 0014 §5, §7: acceptance resolves a deployment whose memory is derived
/// from weights not yet measured as `provisional`, exactly as the management
/// API does; any other resolution failure is a refusal.
fn resolve_for_acceptance(
    deployment: &Value,
    host: &Value,
) -> Result<
    (
        Option<keystone_config::effective::EffectiveDeployment>,
        bool,
    ),
    ConfigError,
> {
    match keystone_config::effective::resolve_effective(deployment, host) {
        Ok(effective) => Ok((Some(effective), false)),
        Err(error)
            if error.code == ConfigErrorCode::NotMaterializable
                && error.path == "engine_config.memory.share" =>
        {
            Ok((None, true))
        }
        Err(error)
            if error.code == ConfigErrorCode::NotMaterializable
                && error.path.starts_with("engine_config.memory") =>
        {
            keystone_config::effective::resolve_effective_with_checkpoint(
                deployment,
                host,
                keystone_config::effective::CheckpointFacts::provisional(),
            )
            .map(|effective| (Some(effective), true))
        }
        Err(error) => Err(error),
    }
}

/// The host document as host publication and the agent resolve against it:
/// merged with the state-local `engines.yaml` (ADR 0018 amendment A4), the
/// role-local settings removed and the resource policy
/// normalized.
fn host_policy_document(
    path: &Path,
    overrides: &keystone_config::setting_overrides::SettingOverrides,
    requested: Option<&str>,
) -> Result<(String, Value), ConfigError> {
    let engines = host_engines_path(path, overrides)?;
    // Owner decision 2026-09-25: the models directory and the model-source
    // policy as the host role resolves them (without its run's flags).
    let config =
        keystone_config::remote_roles::HostConfig::load_with_overrides(path, &engines, overrides)?
            .with_models(
                &Default::default(),
                &keystone_config::model_settings::ModelOverrides::from_process_env()?,
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .as_deref(),
            )?
            // Owner rule 2026-09-25: the engine settings too (`local_engine` and
            // its variables). Validation never runs an engine, so an unstated
            // fingerprint is a placeholder here; the role reads the real one.
            .with_engines(
                &Default::default(),
                &keystone_config::engine_settings::EngineOverrides::from_process_env()?,
                &|_, _| Ok("unknown (validate does not run the engine)".into()),
            )?;
    if let Some(requested) = requested.filter(|_| !config.held_out_profiles.is_empty()) {
        if config.held_out_profiles.contains_key(requested) {
            return Err(keystone_config::registration::removed_engine(requested));
        }
        if requested == keystone_config::registration::RETIRED_ENGINE
            && !config.profiles.contains_key(requested)
            && config.held_out_profiles.len() == 1
        {
            if let Some(name) = config.held_out_profiles.keys().next() {
                return Err(keystone_config::registration::removed_engine(name));
            }
        }
    }
    let local = keystone_config::remote_resources::local_host_document(&config.document)?;
    keystone_config::effective::normalize_host_policy(&local)?;
    Ok((config.name, local))
}

/// ADR 0018 amendment A4: the engines file the role will load, which is the
/// state directory's, or before the role's first start after the upgrade the
/// file beside the host document that the start brings over.
fn host_engines_path(
    path: &Path,
    overrides: &keystone_config::setting_overrides::SettingOverrides,
) -> Result<std::path::PathBuf, ConfigError> {
    let source = std::fs::read_to_string(path).map_err(|e| {
        ConfigError::new(
            ConfigErrorCode::Io,
            path.display().to_string(),
            e.to_string(),
        )
    })?;
    let document = overrides.apply_and_validate(keystone_config::parse_document(&source)?)?;
    let host = keystone_config::remote_roles::HostConfig::parse(&document.to_string())?;
    let current = keystone_config::registration::engines_path(&host.state_dir);
    if current.exists() {
        return Ok(current);
    }
    Ok(
        keystone_config::registration::legacy_engines_path(Some(path), None)
            .filter(|legacy| legacy.exists())
            .unwrap_or(current),
    )
}

/// The document kind, taken from the strict parse of each known kind. A kind
/// that parses settles it; otherwise the kind is the one whose failure is not
/// a kind mismatch. A failure every kind shares (a duplicate key, a missing
/// `kind`) is reported without a kind, since the document never said one.
fn detect_kind(text: &str) -> Result<ConfigKind, ConfigError> {
    // Owner decision 2026-09-25: a deployment is the one kind a document may
    // leave implied, so a document without `kind` is a deployment.
    if keystone_config::parse_document(text)?
        .as_object()
        .is_some_and(|document| !document.contains_key("kind"))
    {
        return Ok(ConfigKind::Deployment);
    }
    let kinds = [
        ConfigKind::Server,
        ConfigKind::Host,
        ConfigKind::Deployment,
        ConfigKind::Standalone,
        ConfigKind::Engines,
        ConfigKind::CustomEngines,
    ];
    let mut failures = Vec::new();
    for kind in kinds {
        match parse_strict(kind, text) {
            Ok(_) => return Ok(kind),
            Err(e) if e.code == ConfigErrorCode::SchemaVersion && e.path == "kind" => {}
            Err(e) => failures.push((kind, e)),
        }
    }
    match failures.as_slice() {
        [] => Err(ConfigError::new(
            ConfigErrorCode::SchemaVersion,
            "kind",
            "document kind is not one of server, host, deployment, standalone, engines",
        )),
        [(kind, _)] => Ok(*kind),
        [(_, first), ..] => Err(first.clone()),
    }
}

pub(crate) fn read(file: &Path) -> Result<String, StructuredError> {
    use std::io::Read;
    let source = std::fs::File::open(file).map_err(|_| {
        invalid(format!(
            "{}: cannot read configuration file",
            file.display()
        ))
    })?;
    let mut text = String::new();
    source
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| {
            invalid(format!(
                "{}: cannot read configuration file",
                file.display()
            ))
        })?;
    if text.len() as u64 > MAX_BYTES {
        return Err(invalid(format!(
            "{}: configuration file is too large",
            file.display()
        )));
    }
    Ok(text)
}

/// The stable name of a configuration error, as reported to the operator.
fn error_name(code: ConfigErrorCode) -> &'static str {
    match code {
        ConfigErrorCode::UnknownField => "unknown_field",
        ConfigErrorCode::DuplicateKey => "duplicate_key",
        ConfigErrorCode::InvalidUnit => "invalid_unit",
        ConfigErrorCode::InvalidValue => "invalid_value",
        ConfigErrorCode::MissingRequired => "missing_required",
        ConfigErrorCode::UnsupportedCombination => "unsupported_combination",
        // SPEC R01/T68, ADR 0038 amendment: stable release refusal.
        ConfigErrorCode::EngineUnavailableInRelease => {
            keystone_config::registration::RETIRED_ENGINE_CODE
        }
        // SPEC §7.2 / T26, issue #337: the stable split-accounting refusal.
        ConfigErrorCode::LlamacppSplitMemoryUnsupported => "llamacpp_split_memory_unsupported",
        ConfigErrorCode::ConflictingArgs => "conflicting_args",
        ConfigErrorCode::InvalidCacheRef => "invalid_cache_ref",
        ConfigErrorCode::ContradictoryConnection => "contradictory_connection",
        ConfigErrorCode::SchemaVersion => "schema_version",
        ConfigErrorCode::NotMaterializable => "not_materializable",
        ConfigErrorCode::ModelSourceDenied => "model_source_denied",
        ConfigErrorCode::Io => "io",
    }
}

fn named(file: &Path, kind: Option<ConfigKind>, error: &ConfigError) -> StructuredError {
    let kind = kind.map(|k| format!("{} ", k.as_str())).unwrap_or_default();
    StructuredError {
        code: if error.code == ConfigErrorCode::EngineUnavailableInRelease {
            keystone_config::registration::RETIRED_ENGINE_CODE
        } else {
            "invalid_config"
        },
        message: format!(
            "{}: {kind}document: {} at `{}`: {}",
            file.display(),
            error_name(error.code),
            error.path,
            error.detail
        ),
        retry_after_ms: None,
    }
}

fn invalid(message: String) -> StructuredError {
    StructuredError {
        code: "invalid_config",
        message,
        retry_after_ms: None,
    }
}
