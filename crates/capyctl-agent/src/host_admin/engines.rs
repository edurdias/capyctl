//! ADR 0018 §1–§4: engine detection, built-in engine add and engine remove.
//! Detection reads metadata only; an installation runs only after the
//! operator named or picked it, or (ADR 0040 §10) after a remote add named a
//! detected candidate or confirmed a previewed digest.
use super::{
    closed, confirmation_digest, custom_engines, declared_by_operator, error, host_document,
    publish, refuse_existing, registered_in, registered_or_declared, service_owner, start_command,
    write_without, HostAdminError, RoleChannel, Target, ADD_REPLY, CONFIRMATION_REQUIRED,
    CONFIRMATION_STALE, REMOVE_REPLY,
};
use crate::control_socket::{ClientError, ControlRequest};
use crate::engines::{
    check_version, detect, resolve, Candidate, Resolved, ScanBounds, ScanRoots,
    VERSION_CHECK_TIMEOUT,
};
use crate::installation::{InstallationFingerprint, InstallationMeasurer, UNMEASURED};
use capyctl_config::effective::InstallationDrift;
use capyctl_config::engine_policy::Engine;
use capyctl_config::registration::{
    check_profile, lock_engines_for, profile_document, put_companions, valid_profile_name,
    write_engines, EnginesFile, ProfileSpec, ENVIRONMENT_PROFILES,
};
use capyctl_config::tensorfold_native::{NativeRegistration, TensorfoldLine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

// ADR 0044 §5 / ADR 0040 §10: share the remote add's 180-second total
// budget across approval, probes and the single locked output hash pass.
#[derive(Clone)]
struct RegistrationBudget {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}
impl RegistrationBudget {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(180),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
    fn check(&self) -> std::io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::other("registration_verification_cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::other("registration_verification_timeout"));
        }
        Ok(())
    }
}
// The future owns this guard; dropping it also stops detached blocking hashes.
struct CancelRegistration(Arc<AtomicBool>);
impl Drop for CancelRegistration {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
fn registration_error(error_value: impl std::fmt::Display) -> HostAdminError {
    let reason = error_value.to_string();
    match reason.as_str() {
        "installation I/O: registration_verification_timeout"
        | "registration_verification_timeout" => error(
            "registration_verification_timeout",
            "registration deadline elapsed",
        ),
        "installation I/O: registration_verification_cancelled"
        | "registration_verification_cancelled" => error(
            "registration_verification_cancelled",
            "registration cancelled",
        ),
        _ => error(
            "invalid_install_receipt",
            "installation completion verification failed",
        ),
    }
}

#[cfg(test)]
fn install_receipt(
    target: &Target,
    root: Option<&Path>,
    executable: &Path,
) -> Result<Option<capyctl_config::registration::InstallReceipt>, HostAdminError> {
    install_receipt_checked(target, root, executable, &|| Ok(()))
}

/// ADR 0044 §§4–5 / SPEC §15.3: provenance requires host completion evidence.
/// Ordinary registration still independently measures the installation.
fn install_receipt_checked(
    target: &Target,
    root: Option<&Path>,
    executable: &Path,
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<Option<capyctl_config::registration::InstallReceipt>, HostAdminError> {
    check().map_err(registration_error)?;
    use crate::engine_install::{safe_fs::Directory, Job, Receipt, State};
    use sha2::{Digest, Sha256};
    let Some(output) = executable.ancestors().find(|path| {
        matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("venv" | "prefix")
        )
    }) else {
        return Ok(None);
    };
    let Some(parent) = output.parent() else {
        return Ok(None);
    };
    let marker = parent.join("receipt.complete.json");
    match std::fs::symlink_metadata(&marker) {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && root.is_none_or(|root| !parent.starts_with(root)) =>
        {
            return Ok(None);
        }
        Err(_) => {
            return Err(error(
                "invalid_install_receipt",
                "cannot inspect completion receipt",
            ))
        }
        Ok(_) => {}
    }
    let invalid = || {
        error(
            "invalid_install_receipt",
            "completion receipt does not match the selected installation",
        )
    };
    let root = root.ok_or_else(invalid)?;
    let directory = Directory::open(parent).map_err(|_| invalid())?;
    let bytes = directory
        .read_controlled(Path::new("receipt.complete.json"), 128 << 20, check)
        .map_err(registration_error)?;
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    check().map_err(registration_error)?;
    let job: Job = serde_json::from_slice(
        &directory
            .read(Path::new("job.json"), 1 << 20)
            .map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    let identity = capyctl_config::registration::InstallReceipt {
        operation_id: receipt.operation_id.clone(),
        directory: parent.to_path_buf(),
        spec_digest: receipt.spec_digest.clone(),
        plan_digest: receipt.plan_digest.clone(),
        receipt_sha256: hex::encode(Sha256::digest(&bytes)),
    };
    if !identity.valid()
        || receipt.schema_version != 1
        || receipt.result != State::Installed
        || receipt.manifest.is_empty()
        || job.schema_version != 1
        || job.operation_id != receipt.operation_id
        || job.spec_digest != receipt.spec_digest
        || job.plan_digest != receipt.plan_digest
        || job.directory != parent
        || job.state != State::Installed
        || job.charged
        || job.spawn_pending
        || parent != root.join(&receipt.operation_id)
    {
        return Err(invalid());
    }
    let relative = executable.strip_prefix(parent).map_err(|_| invalid())?;
    let mut names = std::collections::BTreeSet::new();
    for entry in &receipt.manifest {
        check().map_err(registration_error)?;
        let path = Path::new(&entry.path);
        if !names.insert(&entry.path)
            || path.is_absolute()
            || !path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || !path.starts_with("venv") && !path.starts_with("prefix")
        {
            return Err(invalid());
        }
    }
    // ADR 0044 §5: preflight checks only identity, paths and existence.
    // Even a single-binary prefix must have just one locked content pass.
    if !executable.is_file()
        || !receipt
            .manifest
            .iter()
            .any(|entry| Path::new(&entry.path) == relative)
    {
        return Err(invalid());
    }
    crate::engine_install::service::check_registration(target, root, &identity, output)
        .map_err(|_| invalid())?;
    Ok(Some(identity))
}

/// ADR 0044 §5: host-local registration is authoritative even before publication.
pub fn installed_usage(
    target: &Target,
    install_id: &str,
    directory: &Path,
) -> Result<Vec<String>, HostAdminError> {
    let profiles = EnginesFile::load_with_custom(&target.engines)
        .map_err(|e| error("invalid_config", e.detail))?
        .profiles;
    let declared = declared_by_operator(target)?;
    let mut names: Vec<String> = profiles
        .iter()
        .chain(declared.iter())
        .filter(|(_, profile)| {
            profile["install_receipt"]["operation_id"].as_str() == Some(install_id)
                || profile["executable"]
                    .as_str()
                    .is_some_and(|p| Path::new(p).starts_with(directory))
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// ADR 0040 §10: the domain of a built-in add's confirmation digest.
const BUILTIN_DOMAIN: &str = "capyctl/engine-add-confirmation/v1";

/// ADR 0018 §1: the installations detection finds under `roots`; ADR 0040
/// §10: `roots.extra` are the extra search directories (`engine detect
/// --path`).
pub fn candidates(roots: &ScanRoots) -> Vec<Candidate> {
    detect(roots, &ScanBounds::default())
}

/// `capyctl engine detect`'s result: `{"candidates": [...]}`.
pub fn detected(roots: &ScanRoots) -> Value {
    let rows: Vec<Value> = candidates(roots)
        .into_iter()
        .map(|c| {
            // ADR 0039 §1, §3: metadata-only discovery names the native line
            // and its uncertified-version note, without running the candidate.
            let line = (c.engine == Engine::Tensorfold).then(|| c.line.name());
            let note =
                (c.engine == Engine::Tensorfold && c.line.is_native() && c.version != "unknown")
                    .then(|| capyctl_config::tensorfold_native::version_note(&c.version))
                    .flatten();
            json!({"engine": c.engine.name(), "version": c.version, "custom": c.custom,
            "env": c.env, "entry": c.entry, "source": c.source, "line": line, "note": note})
        })
        .collect();
    json!({"candidates": rows})
}

/// What a built-in `engine add` registers: the installation, the profile
/// name, and what it writes beside the installation: host-fixed args
/// (`--arg`) and, ADR 0014 §8, what it approves (`--approve-option`,
/// `--approve-path`, `--allow-remote-code`).
#[derive(Debug, Clone)]
pub struct BuiltinAdd {
    /// ADR 0040 §11: the host the confirmation is bound to.
    pub host_id: String,
    pub path: PathBuf,
    pub name: Option<String>,
    /// `Some(true)` asks for deep park, `Some(false)` refuses it, `None`
    /// follows the probe (owner decision 2026-09-25).
    pub deep_park: Option<bool>,
    pub drift: InstallationDrift,
    pub args: Vec<String>,
    pub approved_options: Vec<String>,
    pub approved_paths: Vec<PathBuf>,
    /// ADR 0028 §2.1: the profile's `env` and `approved_env`.
    pub env: BTreeMap<String, String>,
    pub approved_env: Vec<String>,
    /// SPEC §3: `security.trust_remote_code`.
    pub remote_code: bool,
}

/// Where `engine add` looks for TensorFold's build toolchain.
pub struct Toolchain<'a> {
    pub cuda_home_env: Option<String>,
    pub search: &'a capyctl_config::toolchain::ToolchainSearch,
}

/// ADR 0018 §1, ADR 0040 §10: who approved running the named installation.
pub enum BuiltinApproval<'a> {
    /// The operator at the CLI on the box named or picked it.
    Operator,
    /// A remote add naming a candidate detection lists under these roots,
    /// without remote code.
    Detected(&'a ScanRoots),
    /// A remote add confirming [`preview_builtin`]'s digest with the profile
    /// name typed by the owner.
    Confirmed {
        digest: &'a str,
        typed_name: &'a str,
    },
}

/// ADR 0040 §10, §11: what a remote built-in add shows before it runs code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinPreview {
    pub command: Vec<String>,
    pub summary: String,
    pub digest: String,
}

/// The installation and profile a built-in add checked, before anything ran.
struct Checked {
    resolved: Resolved,
    name: String,
    cuda_home: Option<PathBuf>,
}

/// ADR 0018 §1, ADR 0023, ADR 0029: every refusal of a built-in add that
/// comes before anything runs or is written.
fn check_builtin(
    target: &Target,
    request: &BuiltinAdd,
    toolchain: &Toolchain<'_>,
) -> Result<Checked, HostAdminError> {
    let resolved = resolve(&request.path).map_err(|e| error(e.code(), e.to_string()))?;
    // SPEC R01/T49, ADR 0038 amendment: refuse the release holdout before
    // version checks, fingerprints, probes, registration writes or publication.
    if resolved.engine == Engine::TensorrtLlm {
        return Err(error(
            "engine_unavailable_in_release:tensorrt_llm",
            "TensorRT-LLM is not supported by CapyCTL; use another engine; \
             nothing was written",
        ));
    }
    // ADR 0039 §1: the line is the installation's form, fixed by resolution.
    let native = resolved.engine == Engine::Tensorfold && resolved.line.is_native();
    let name = request
        .name
        .clone()
        .unwrap_or_else(|| resolved.engine.name().to_owned());
    if !valid_profile_name(&name) {
        return Err(error(
            "invalid_config",
            format!("profile name {name:?} must be lowercase letters, digits, '-' or '_'"),
        ));
    }
    // Owner rule 2026-09-25: on a host as in standalone, these names are the
    // role's own installation (`local_engine`, `--vllm-bin`, `CAPYCTL_VLLM_BIN`).
    if ENVIRONMENT_PROFILES.contains(&name.as_str()) {
        return Err(error("profile_exists", format!("{name} is reserved for the role's own installation (--vllm-bin / --sglang-bin / --tensorfold-bin / --llamacpp-bin / --tensorrt-llm-bin, CAPYCTL_VLLM_BIN / CAPYCTL_SGLANG_BIN / CAPYCTL_TENSORFOLD_BIN / CAPYCTL_LLAMACPP_BIN / CAPYCTL_TENSORRT_LLM_BIN or local_engine); use --name")));
    }
    // ADR 0039 §2: never replace an existing TensorFold profile. ADR 0040
    // §10: preview executes nothing, so the suggestion uses discovery's
    // version; registration checks the binary's version only after approval.
    if native && request.name.is_none() && registered_or_declared(target, &name)? {
        let version = &resolved.version;
        let suggested = format!("{name}-{}", version.replace('.', "-"));
        return Err(error(
            "profile_exists",
            format!(
                "profile {name} exists (typically the TensorFold 0.6 profile); name this native \
                 release {version} with --name, for example --name {suggested}; nothing was \
                 written"
            ),
        ));
    }
    // Checked before anything runs, and again under the lock when writing.
    refuse_existing(target, &name)?;
    // ADR 0039 §5: refuse names the native line cannot carry before
    // anything runs or is written.
    if native {
        if let Some(reason) = capyctl_config::engine_env::tensorfold_native_refused(
            request.approved_env.iter().chain(request.env.keys()),
        ) {
            return Err(error(
                "invalid_config",
                format!("{reason}; nothing was written"),
            ));
        }
    }
    // #198, ADR 0008 amendment 2026-10-30: an installation the engine's
    // protected entry can never import (an editable SGLang, reached only
    // through a .pth file the entry never runs) is refused before anything
    // runs or is written; every launch refuses it too.
    if let Some(refusal) =
        crate::installation::unsupported_installation(resolved.engine, &resolved.executable)
    {
        return Err(error(
            refusal,
            format!(
                "{}: SGLang is installed in editable mode (pip install -e, as in the \
                 lmsysorg/sglang image): its package is outside the environment's \
                 site-packages, reachable only through a .pth file CapyCTL never runs. \
                 Reinstall it without -e (pip install --no-deps --force-reinstall <the \
                 source checkout's python directory>), then add it again; nothing was written",
                resolved.env.display()
            ),
        ));
    }
    // SPEC §13.3, ADR 0029 §2, ADR 0039 §2: llama.cpp and TensorFold's
    // native line compile nothing at run time and record no toolkit.
    // ADR 0038 §2: TensorRT-LLM records one, without checking its toolchain.
    let cuda_home = match resolved.engine {
        // ADR 0031 §1: `--custom` registers through its own path.
        Engine::Llamacpp | Engine::Custom => None,
        Engine::Tensorfold if native => None,
        Engine::Vllm | Engine::Sglang | Engine::Tensorfold | Engine::TensorrtLlm => {
            capyctl_config::registration::detect_cuda_home_in(
                toolchain.cuda_home_env.as_deref(),
                &toolchain.search.default_cuda_home,
                |nvcc| nvcc.is_file(),
            )
        }
    };
    // ADR 0023 §4, ADR 0029 §5: TensorFold and llama.cpp have no remote-code
    // option, so a deployment on them may never set trust_remote_code: true;
    // allowing it would approve nothing.
    if request.remote_code {
        if let Some(family) = match resolved.engine {
            Engine::Tensorfold => Some("TensorFold"),
            Engine::Llamacpp => Some("llama.cpp"),
            Engine::Vllm | Engine::Sglang | Engine::TensorrtLlm => None,
            // ADR 0031 §1: `--custom` registers through its own path.
            Engine::Custom => Some("a custom engine"),
        } {
            return Err(error(
                "capability_missing",
                format!(
                    "{family} runs no code shipped with a checkpoint, so --allow-remote-code \
                     is refused and nothing was written"
                ),
            ));
        }
    }
    if resolved.engine == Engine::Tensorfold {
        // ADR 0023 §2, ADR 0039 §12: neither line has a park path.
        if request.deep_park == Some(true) {
            return Err(error(
                "capability_missing",
                if native {
                    "TensorFold native has no park path; it runs restart_only, so \
                     --deep-park enabled is refused and nothing was written"
                } else {
                    "TensorFold has no sleep or release API; it runs restart_only, so \
                     --deep-park enabled is refused and nothing was written"
                },
            ));
        }
        // ADR 0039 §2: the native release needs no build toolchain.
        if !native {
            let bin = resolved.executable.parent().unwrap_or(&resolved.env);
            capyctl_config::toolchain::check(bin, cuda_home.as_deref(), &toolchain.search.system)
                .map_err(|missing| {
                error(
                    "toolchain_missing",
                    format!("{}; nothing was written", missing.for_engine_add()),
                )
            })?;
        }
    }
    if resolved.engine == Engine::Llamacpp {
        // ADR 0029 §2: llama.cpp has no deep-park capability, and a
        // machine-wide config.ini would set options CapyCTL cannot see; both
        // are refused before anything runs or is written.
        if request.deep_park == Some(true) {
            return Err(error(
                "capability_missing",
                "llama.cpp has no on-demand sleep or wake; it runs restart_only, so \
                 --deep-park enabled is refused and nothing was written",
            ));
        }
        if let Some(refusal) =
            capyctl_config::llamacpp::system_config_refusal(&toolchain.search.system_root)
        {
            return Err(error(
                "engine_unsupported",
                format!("{refusal}; nothing was written"),
            ));
        }
    }
    // ADR 0038 §2, §8: TensorRT-LLM is restart-only; no toolchain check.
    if resolved.engine == Engine::TensorrtLlm && request.deep_park == Some(true) {
        return Err(error(
            "capability_missing",
            "TensorRT-LLM's sleep mode is a prototype its server does not expose; it runs \
             restart_only, so --deep-park enabled is refused and nothing was written",
        ));
    }
    Ok(Checked {
        resolved,
        name,
        cuda_home,
    })
}

/// The installation measured from its files (nothing runs).
async fn measure_files(
    measurer: &Arc<InstallationMeasurer>,
    resolved: &Resolved,
) -> Result<Result<InstallationFingerprint, ()>, HostAdminError> {
    let (measurer, engine, line, executable) = (
        measurer.clone(),
        resolved.engine,
        resolved.line,
        resolved.executable.clone(),
    );
    tokio::task::spawn_blocking(move || {
        measurer
            .measure_profile(engine, line, &executable, None)
            .map_err(|_| ())
    })
    .await
    .map_err(|_| error("internal", "measuring the installation failed"))
}

/// ADR 0040 §10, §11: what a built-in add's confirmation covers.
fn builtin_fields(
    request: &BuiltinAdd,
    checked: &Checked,
    measured: &Result<InstallationFingerprint, ()>,
) -> Value {
    let executable = std::fs::canonicalize(&checked.resolved.executable)
        .unwrap_or_else(|_| checked.resolved.executable.clone());
    json!({
        "operation": "add",
        "host_id": request.host_id,
        "profile": checked.name,
        "engine": checked.resolved.engine.name(),
        "line": checked.resolved.line,
        "version": checked.resolved.version,
        "executable": executable,
        "args": request.args,
        "env": request.env,
        "approved_env": request.approved_env,
        "approved_options": request.approved_options,
        "approved_paths": request.approved_paths,
        "trust_remote_code": request.remote_code,
        "installation_drift": drift_name(request.drift),
        "deep_park": request.deep_park,
        "cuda_home": checked.cuda_home,
        "installation": match measured {
            Ok(f) => json!({"digest": f.digest, "files": f.files, "bytes": f.bytes}),
            Err(()) => json!(UNMEASURED),
        },
    })
}

pub(super) fn drift_name(drift: InstallationDrift) -> &'static str {
    match drift {
        InstallationDrift::Warn => "warn",
        InstallationDrift::Refuse => "refuse",
    }
}

/// ADR 0040 §10, §11: the command a built-in add would register, the
/// summary the owner approves, and the digest the add must carry. Executes
/// nothing; refuses as the add would.
pub async fn preview_builtin(
    target: &Target,
    request: &BuiltinAdd,
    toolchain: &Toolchain<'_>,
    measurer: &Arc<InstallationMeasurer>,
) -> Result<BuiltinPreview, HostAdminError> {
    let checked = check_builtin(target, request, toolchain)?;
    let measured = measure_files(measurer, &checked.resolved).await?;
    let digest = confirmation_digest(
        BUILTIN_DOMAIN,
        &builtin_fields(request, &checked, &measured),
    );
    let resolved = &checked.resolved;
    let command: Vec<String> = std::iter::once(resolved.executable.display().to_string())
        .chain(request.args.iter().cloned())
        .collect();
    let list = |items: &[String]| {
        if items.is_empty() {
            "none".to_owned()
        } else {
            items.join(", ")
        }
    };
    let summary = format!(
        "engine {}\n  engine:        {} {}\n  executable:    {}\n  arguments:     {}\n  environment:   {}\n  approved env:  {}\n  options:       {}\n  paths:         {}\n  remote code:   {}\n  installation:  {}\n  drift:         {}\n",
        checked.name,
        resolved.engine.name(),
        resolved.version,
        resolved.executable.display(),
        if request.args.is_empty() { "none".into() } else { request.args.join(" ") },
        list(&request.env.keys().cloned().collect::<Vec<_>>()),
        list(&request.approved_env),
        list(&request.approved_options),
        list(
            &request
                .approved_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
        ),
        if request.remote_code { "allowed" } else { "refused" },
        match &measured {
            Ok(f) => format!("{} ({} files, {} bytes)", f.digest, f.files, f.bytes),
            Err(()) => UNMEASURED.to_owned(),
        },
        drift_name(request.drift),
    );
    Ok(BuiltinPreview {
        command,
        summary,
        digest,
    })
}

/// ADR 0040 §10: a remote add runs code only on a detected candidate
/// without remote code, or against the digest it previewed.
async fn check_approval(
    approval: &BuiltinApproval<'_>,
    request: &BuiltinAdd,
    checked: &Checked,
    measurer: &Arc<InstallationMeasurer>,
) -> Result<(), HostAdminError> {
    match approval {
        BuiltinApproval::Operator => Ok(()),
        BuiltinApproval::Detected(roots) => {
            // ADR 0040 §10 / KTD11: extra directories are for discovery,
            // never an execution grant supplied by the remote caller.
            if !roots.extra.is_empty() {
                return Err(error(
                    CONFIRMATION_REQUIRED,
                    "extra search directories require a preview digest and typed name; nothing was written",
                ));
            }
            let named =
                |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let wanted = named(&request.path);
            let listed = candidates(roots)
                .iter()
                .any(|c| named(&c.env) == wanted || named(&c.entry) == wanted);
            if listed && !request.remote_code {
                return Ok(());
            }
            Err(error(
                CONFIRMATION_REQUIRED,
                format!(
                    "{} {}; preview it and confirm the digest with the profile name; nothing was written",
                    request.path.display(),
                    if listed {
                        "is added with remote code allowed, which runs code a checkpoint ships"
                    } else {
                        "is not a detected installation"
                    }
                ),
            ))
        }
        BuiltinApproval::Confirmed { digest, typed_name } => {
            if *typed_name != checked.name {
                return Err(stale_name(&checked.name));
            }
            let measured = measure_files(measurer, &checked.resolved).await?;
            let now =
                confirmation_digest(BUILTIN_DOMAIN, &builtin_fields(request, checked, &measured));
            if now != *digest {
                return Err(error(
                    CONFIRMATION_STALE,
                    "the installation or the request changed since the preview; preview it \
                     again; nothing was written",
                ));
            }
            Ok(())
        }
    }
}

pub(super) fn stale_name(name: &str) -> HostAdminError {
    error(
        CONFIRMATION_STALE,
        format!("the confirmation must be the profile name, {name}; nothing was written"),
    )
}

struct Registration {
    reported: crate::engines::ReportedVersion,
    fingerprint: Option<InstallationFingerprint>,
    deep_park_missing: Option<bool>,
    /// ADR 0033 §1: the LMCache of a vLLM or SGLang environment.
    lmcache: Option<crate::lmcache_install::LmcacheMeasurement>,
    /// ADR 0039 §2, §7: native capabilities and checksum evidence.
    native: Option<NativeRegistration>,
}

/// ADR 0018 §1 step 3: executed only now, because the operator named it.
/// ADR 0039 §2: a native release checks SHA256SUMS and capabilities
/// instead of running a Python probe.
fn register(
    resolved: &Resolved,
    state_dir: &Path,
    cuda_home: Option<&Path>,
) -> Result<Registration, HostAdminError> {
    let reported = check_version(resolved, VERSION_CHECK_TIMEOUT).map_err(|e| {
        error(
            e.code(),
            format!(
                "{}: {e}; nothing was written",
                resolved.executable.display()
            ),
        )
    })?;
    let measurer = InstallationMeasurer::new();
    if resolved.engine == Engine::Tensorfold && resolved.line.is_native() {
        let native = crate::installation::check_native_release(
            &resolved.executable,
            &reported.version,
            VERSION_CHECK_TIMEOUT,
        )
        .map_err(|e| {
            error(
                e.code(),
                format!("{}: {e}; nothing was written", resolved.env.display()),
            )
        })?;
        let fingerprint = measurer
            .measure_profile(
                Engine::Tensorfold,
                TensorfoldLine::Native,
                &resolved.executable,
                None,
            )
            .ok();
        return Ok(Registration {
            reported,
            fingerprint,
            deep_park_missing: None,
            lmcache: None,
            native: Some(native),
        });
    }
    let fingerprint = measurer.measure(resolved.engine, &resolved.executable).ok();
    // ADR 0033 §1: LMCache's version and digest, read from the environment's
    // files (nothing runs); recorded only when found and measurable, and
    // never installed by capyctl.
    let lmcache = match resolved.engine {
        Engine::Vllm | Engine::Sglang => {
            crate::lmcache_install::measure_lmcache(&measurer, &resolved.executable)
                .ok()
                .flatten()
        }
        Engine::Tensorfold | Engine::Llamacpp | Engine::TensorrtLlm | Engine::Custom => None,
    };
    // review decision 2026-09-25: `engine add` before any role has started
    // is the first run. The state root the role will use is created
    // owner-only, as the role creates it, so the probe has somewhere private
    // to work; engines.yaml is written and the role picks it up at start.
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)
            .map_err(|e| {
                error(
                    "internal",
                    format!("state directory {}: {e}", state_dir.display()),
                )
            })?;
    }
    let scratch = tempfile::tempdir_in(state_dir)
        .map_err(|e| error("internal", format!("probe directory: {e}")))?;
    let runtime = scratch.path().join("runtime");
    // SPEC §3.3 / ADR 0001: the probe runs from the runtime helpers compiled
    // into this binary; a refresh or restore is reported, never file contents.
    let materialized = crate::embedded_runtime::materialize(&runtime)
        .map_err(|e| error("invalid_config", format!("managed runtime directory: {e}")))?;
    if let Some(notice) = materialized.notice(&runtime) {
        capyctl_domain::role_log::notice(capyctl_domain::role_log::Level::Warning, &notice);
    }
    let report = crate::installation::probe_capabilities(
        resolved.engine,
        &resolved.executable,
        &runtime,
        cuda_home,
        crate::installation::PROBE_TIMEOUT,
    );
    Ok(Registration {
        reported,
        fingerprint,
        deep_park_missing: report.and_then(|r| r.available("deep_park")).map(|a| !a),
        lmcache,
        native: None,
    })
}

/// ADR 0018 §2: lock engines.yaml, re-check the name against both files,
/// validate, write. The role document is never written. The revision written.
/// ADR 0038 §2: companions are the versions the metadata-only check read.
fn write_profile(
    target: &Target,
    root: Option<&Path>,
    name: &str,
    spec: &ProfileSpec,
    companions: &BTreeMap<String, String>,
    receipt: Option<&capyctl_config::registration::InstallReceipt>,
    check: &dyn Fn() -> std::io::Result<()>,
) -> Result<u64, HostAdminError> {
    check().map_err(registration_error)?;
    let lock = lock_engines_for(&target.engines, service_owner(target))
        .map_err(|e| error("internal", format!("{}: {}", e.path, e.detail)))?;
    check().map_err(registration_error)?;
    // ADR 0044 §5 / SPEC §15.3: uninstall holds this same lock. Measurements
    // made before it are not evidence that the selected output still exists.
    if !spec.executable.is_file() {
        return Err(error(
            "invalid_install_receipt",
            "selected executable disappeared",
        ));
    }
    let current_receipt = install_receipt_checked(target, root, &spec.executable, check)?;
    if current_receipt.as_ref() != receipt {
        return Err(error(
            "invalid_install_receipt",
            "installation receipt changed",
        ));
    }
    if let Some(receipt) = receipt {
        let root = root.ok_or_else(|| registration_error("missing installation root"))?;
        let output = spec
            .executable
            .ancestors()
            .find(|path| path.parent() == Some(receipt.directory.as_path()))
            .ok_or_else(|| registration_error("missing installation output"))?;
        crate::engine_install::service::verify_registration(target, root, receipt, output, check)
            .map_err(registration_error)?;
    }
    let mut engines =
        EnginesFile::load(&target.engines).map_err(|e| error("invalid_config", e.detail))?;
    refuse_existing(target, name)?;
    let mut profile = profile_document(spec);
    if let Some(receipt) = receipt {
        profile["install_receipt"] = json!(receipt);
    }
    put_companions(&mut profile, companions);
    check_profile(name, &profile)
        .map_err(|e| error("invalid_config", format!("{}: {}", e.path, e.detail)))?;
    check().map_err(registration_error)?;
    engines.profiles.insert(name.to_owned(), profile);
    let host = host_document(target)?;
    write_engines(&engines, &lock, host.as_ref())
        .map_err(|e| error("invalid_config", format!("{}: {}", e.path, e.detail)))
}

/// ADR 0018 §1–§3: `capyctl engine add <path>`. Refuses before anything
/// runs; once `approval` holds, checks the installation's version and
/// capabilities (this runs it), writes the profile into engines.yaml and
/// asks the role to publish it through `channel`.
pub async fn add_builtin(
    target: &Target,
    request: &BuiltinAdd,
    toolchain: &Toolchain<'_>,
    approval: BuiltinApproval<'_>,
    measurer: &Arc<InstallationMeasurer>,
    channel: &impl RoleChannel,
) -> Result<Value, HostAdminError> {
    let budget = RegistrationBudget::new();
    let _cancel = CancelRegistration(budget.cancelled.clone());
    let checked = check_builtin(target, request, toolchain)?;
    check_approval(&approval, request, &checked, measurer).await?;
    budget.check().map_err(registration_error)?;
    let Checked {
        resolved,
        name,
        cuda_home,
    } = checked;
    let (r, registration_target) = (resolved.clone(), target.clone());
    let registration_budget = budget.clone();
    let (registration, cuda_home, receipt, root) = tokio::task::spawn_blocking(move || {
        registration_budget.check().map_err(registration_error)?;
        // ADR 0018 §1: an unavailable installer destination cannot disable
        // ordinary registration. Any completion marker still requires a root.
        let root = crate::engine_install::service::registration_root().ok();
        let receipt = install_receipt_checked(
            &registration_target,
            root.as_deref(),
            &r.executable,
            &|| registration_budget.check(),
        )?;
        let registration = register(&r, &registration_target.state_dir, cuda_home.as_deref())?;
        registration_budget.check().map_err(registration_error)?;
        Ok::<_, HostAdminError>((registration, cuda_home, receipt, root))
    })
    .await
    .map_err(|_| error("internal", "registration failed"))??;
    let probe = match registration.deep_park_missing {
        Some(true) => "capability_missing",
        Some(false) => "available",
        None => "unknown",
    };
    // Owner decision 2026-09-25: missing deep park is recorded as disabled unless asked.
    let deep = match request.deep_park {
        Some(asked) => asked,
        // ADR 0023 §2, ADR 0029 §2, ADR 0038 §2: restart-only engines
        // remain disabled even when the probe could not run.
        None => {
            !matches!(
                resolved.engine,
                Engine::Tensorfold | Engine::Llamacpp | Engine::TensorrtLlm
            ) && registration.deep_park_missing != Some(true)
        }
    };
    let spec = ProfileSpec {
        engine: resolved.engine,
        executable: resolved.executable.clone(),
        // ADR 0029 §2: llama.cpp's is `<version>+<commit>`. ADR 0039 §2:
        // a native release's is the checked version.
        build_fingerprint: registration.reported.build_fingerprint.clone(),
        deep_park: deep,
        installation_drift: request.drift,
        args: request.args.clone(),
        env: request.env.clone(),
        approved_env: request.approved_env.clone(),
        cuda_home,
        approved_options: request.approved_options.clone(),
        approved_paths: request
            .approved_paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        trust_remote_code: request.remote_code,
        lmcache: registration
            .lmcache
            .as_ref()
            .map(crate::lmcache_install::LmcacheMeasurement::registration),
        line: resolved.line,
        native: registration.native.clone(),
    };
    let write_target = target.clone();
    let (revision, name, spec, registration, receipt) = tokio::task::spawn_blocking(move || {
        let revision = write_profile(
            &write_target,
            root.as_deref(),
            &name,
            &spec,
            &registration.reported.companions,
            receipt.as_ref(),
            &|| budget.check(),
        )?;
        Ok::<_, HostAdminError>((revision, name, spec, registration, receipt))
    })
    .await
    .map_err(|_| error("internal", "registration failed"))??;
    let companions = &registration.reported.companions;
    let mut out = json!({
        "profile": name, "engine": resolved.engine.name(),
        "version": registration.reported.version,
        "build_fingerprint": spec.build_fingerprint,
        "custom": !capyctl_config::registration::is_verified_profile(
            resolved.engine,
            resolved.line,
            &spec.build_fingerprint,
            companions
                .get(capyctl_config::tensorrt_llm::TORCH)
                .map(String::as_str),
        ),
        "executable": resolved.executable,
        "fingerprint": registration.fingerprint.map(|f| json!({"version": f.version, "digest": f.digest})),
        "deep_park": if deep { "enabled" } else { "disabled" }, "deep_park_probe": probe,
        "engines_file": target.engines, "revision": revision,
        "cuda_home": spec.cuda_home,
        "trust_remote_code": spec.trust_remote_code,
        // ADR 0033 §1: what was recorded, or null when LMCache was not found.
        "lmcache": spec.lmcache,
    });
    if let Some(receipt) = receipt {
        out["install_receipt"] = json!(receipt);
    }
    // ADR 0039 §3: native registration reports its checked capabilities,
    // uncertified-version note and absent checksum list, not the 0.6 set.
    if resolved.engine == Engine::Tensorfold {
        out["line"] = json!(resolved.line.name());
        if resolved.line.is_native() {
            let note = capyctl_config::tensorfold_native::version_note(&spec.build_fingerprint);
            let checksums_verified = spec.native.as_ref().map(|n| n.checksums_verified);
            let mut notes: Vec<String> = note.iter().cloned().collect();
            if checksums_verified == Some(false) {
                notes.push(
                    "the publisher's checksum list (SHA256SUMS) was absent, so the \
                     release's files were not checked against it at registration"
                        .to_owned(),
                );
            }
            out["note"] = json!(note);
            out["checksums_verified"] = json!(checksums_verified);
            out["families"] = json!(spec.native.as_ref().map(|n| &n.families));
            out["notes"] = json!(notes);
        }
    }
    // ADR 0038 §2: show the recorded companion versions.
    if resolved.engine == Engine::TensorrtLlm {
        out["companions"] = json!(companions);
    }
    publish(channel, target, out, revision, &target.engines).await
}

/// ADR 0018 §4, amendment A4: CLI and role administration share this writer.
/// With no role running it edits the file (amendment A3).
/// Otherwise remove asks the running role to retire the profile, waits
/// for the confirmation, then writes engines.yaml without it and asks the
/// role to reload, which publishes the removal. A retry after any failure
/// resumes the same retirement (review decision I1), so a crash between the
/// confirmation and the write is finished by running remove again.
pub async fn remove(
    target: &Target,
    name: &str,
    drain: bool,
    channel: &impl RoleChannel,
) -> Result<Value, HostAdminError> {
    if ENVIRONMENT_PROFILES.contains(&name) && !registered_or_declared(target, name)? {
        return Err(error("invalid_config", format!(
            "{name} comes from the role's own installation (--vllm-bin / --sglang-bin / --tensorfold-bin / --llamacpp-bin / --tensorrt-llm-bin, CAPYCTL_VLLM_BIN / CAPYCTL_SGLANG_BIN / CAPYCTL_TENSORFOLD_BIN / CAPYCTL_LLAMACPP_BIN / CAPYCTL_TENSORRT_LLM_BIN or local_engine); unset it and restart the role instead"
        )));
    }
    // ADR 0031 amendment A1: the profile is in engines.yaml or in
    // custom-engines.yaml; the one that holds it is rewritten.
    let holder = registered_in(target, name)?;
    let registered = holder.is_some();
    let (file, file_revision) = match &holder {
        Some(file) => (file.path.clone(), file.revision),
        None => (
            target.engines.clone(),
            EnginesFile::load(&target.engines)
                .map_err(|e| error("invalid_config", e.detail))?
                .revision,
        ),
    };
    // ADR 0018 §2: a profile declared in the role document is the operator's.
    if !registered && declared_by_operator(target)?.contains_key(name) {
        return Err(error(
            "invalid_config",
            format!(
                "{name} is declared in {}; edit that file and restart the role",
                target.role_document.display()
            ),
        ));
    }
    let not_registered = || {
        error(
            "invalid_config",
            format!(
                "neither {} nor {} has a profile named {name}",
                target.engines.display(),
                custom_engines(target).display()
            ),
        )
    };
    let retired = match channel
        .ask(
            ControlRequest::Remove {
                profile: name.into(),
                drain,
            },
            REMOVE_REPLY,
        )
        .await
    {
        Ok(reply) if reply["ok"] == true => reply["retired"] == true,
        Ok(reply) => {
            let mut message = reply["message"].as_str().unwrap_or("refused").to_owned();
            if let Some(names) = reply["deployments"].as_array().filter(|n| !n.is_empty()) {
                let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
                message = format!("{message}: {}", names.join(", "));
            }
            return Err(error(closed(reply["code"].as_str().unwrap_or("")), message));
        }
        // review decision I4: the role took the request and may have
        // acted on it; only `engine list` can say what happened.
        Err(ClientError::Unanswered(e)) => return Err(unknown_outcome(&e, name)),
        Err(_) if !registered => return Err(not_registered()),
        // ADR 0018 amendment A3 (owner decision 2026-10-02): no role is
        // running, so nothing is published from this file and nothing runs
        // on it. The file is edited under its lock, as `engine add` does
        // offline; the role publishes the removal when it starts.
        Err(ClientError::NotRunning(_)) => return remove_offline(target, &file, name),
        // Owner decision 2026-09-25: a published profile is never removed unconfirmed.
        Err(e) => {
            return Err(error(
                "agent_unreachable",
                format!("{e}; nothing was removed; start the role and retry"),
            ))
        }
    };
    // Neither registered nor published by the role: there is nothing to remove.
    if !registered && !retired {
        return Err(not_registered());
    }
    let revision = if registered {
        write_without(target, &file, name).map_err(|e| {
            error(
                "internal",
                format!(
                    "{}: {}; {}. Run `capyctl engine remove {name}` again to finish",
                    e.path,
                    e.detail,
                    if retired {
                        format!("{name} is retired, so nothing new is placed on it")
                    } else {
                        "nothing was removed".into()
                    }
                ),
            )
        })?
    } else {
        file_revision
    };
    let mut out = json!({"removed": name, "engines_file": file, "revision": revision});
    match channel.ask(ControlRequest::Add, ADD_REPLY).await {
        Ok(reply) if reply["ok"] == true => {
            out["published"] = reply["published"].clone();
            Ok(out)
        }
        Ok(reply) => Err(error(
            closed(reply["code"].as_str().unwrap_or("")),
            format!(
                "{}; {name} is out of {} (revision {revision}) but the role has not published its removal; run `capyctl engine remove {name}` again to finish",
                reply["message"].as_str().unwrap_or("refused"),
                file.display()
            ),
        )),
        Err(e) => Err(error(
            "agent_unreachable",
            format!(
                "{e}; {name} is out of {} (revision {revision}) but its removal may not be published; run `capyctl engine list`, and `capyctl engine remove {name}` again to finish",
                file.display()
            ),
        )),
    }
}

/// ADR 0018 amendment A3: `engine remove` with no role listening. The
/// profile leaves `file` (engines.yaml or custom-engines.yaml); a deployment
/// that names it is refused as an unpublished profile once the role starts.
fn remove_offline(target: &Target, file: &Path, name: &str) -> Result<Value, HostAdminError> {
    let revision = write_without(target, file, name).map_err(|e| {
        error(
            "internal",
            format!("{}: {}; nothing was removed", e.path, e.detail),
        )
    })?;
    Ok(json!({
        "removed": name, "engines_file": file, "revision": revision,
        "published": "role_not_running",
        "notice": format!(
            "removed from {} (revision {revision}); no capyctl answered on {}, so the \
             change takes effect when it starts (`{}`). If it is already running with \
             another --state-dir or --config, restart it, and pass the same option to \
             `capyctl engine`",
            file.display(),
            target.socket.display(),
            start_command(target),
        ),
    }))
}

/// review decision I4: a remove the role took but never answered.
fn unknown_outcome(cause: &str, name: &str) -> HostAdminError {
    error(
        "agent_unreachable",
        format!(
            "{cause}; the outcome is unknown: the role may still be retiring {name}. \
             Run `capyctl engine list` to see whether it is still published, and run \
             `capyctl engine remove {name}` again to finish; a retry resumes the same removal"
        ),
    )
}

#[cfg(test)]
mod install_receipt_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    // T58 / ADR 0044 §5: timeout/cancellation receives the add's original
    // deadline rather than a fresh hash-only budget.
    #[test]
    fn t58_registration_budget_stops_and_reports_closed_reasons() {
        let budget = RegistrationBudget {
            deadline: Instant::now() - Duration::from_secs(1),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(
            registration_error(budget.check().unwrap_err()).code,
            "registration_verification_timeout"
        );
        budget.cancelled.store(true, Ordering::Release);
        assert_eq!(
            registration_error(budget.check().unwrap_err()).code,
            "registration_verification_cancelled"
        );
        let budget = RegistrationBudget::new();
        let guard = CancelRegistration(budget.cancelled.clone());
        assert!(budget.check().is_ok());
        drop(guard);
        assert_eq!(
            registration_error(budget.check().unwrap_err()).code,
            "registration_verification_cancelled"
        );
    }

    fn target(home: &Path) -> Target {
        Target {
            role_document: home.join("host.yaml"),
            kind: super::super::RoleKind::Standalone,
            engines: home.join("engines.yaml"),
            state_dir: home.join("state"),
            socket: home.join("role.sock"),
        }
    }

    fn profile(executable: PathBuf) -> ProfileSpec {
        ProfileSpec {
            engine: Engine::Llamacpp,
            executable,
            build_fingerprint: "v0.7.0+fixture".into(),
            deep_park: false,
            installation_drift: InstallationDrift::Warn,
            args: vec![],
            cuda_home: None,
            approved_options: vec![],
            approved_paths: vec![],
            env: BTreeMap::new(),
            approved_env: vec![],
            trust_remote_code: false,
            lmcache: None,
            line: Default::default(),
            native: None,
        }
    }

    // T58 / ADR 0044 §5: copied/self-asserted receipts are never host evidence.
    #[test]
    fn t58_forged_receipt_outside_root_and_missing_managed_receipt_refuse() {
        let home = tempfile::tempdir().unwrap();
        let target = target(home.path());
        let root = home.path().join("managed");
        for parent in [home.path().join("copied"), root.join("install-a")] {
            std::fs::create_dir_all(parent.join("prefix/bin")).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            let executable = parent.join("prefix/bin/llama-server");
            std::fs::write(&executable, b"selected executable").unwrap();
            std::fs::write(parent.join("receipt.complete.json"), b"{}").unwrap();
            assert_eq!(
                install_receipt(&target, Some(&root), &executable)
                    .unwrap_err()
                    .code,
                "invalid_install_receipt"
            );
        }
        std::fs::remove_file(root.join("install-a/receipt.complete.json")).unwrap();
        assert!(install_receipt(
            &target,
            Some(&root),
            &root.join("install-a/prefix/bin/llama-server")
        )
        .is_err());
        let manual = home.path().join("manual/prefix/bin/llama-server");
        std::fs::create_dir_all(manual.parent().unwrap()).unwrap();
        std::fs::write(&manual, b"manual").unwrap();
        assert!(install_receipt(&target, Some(&root), &manual)
            .unwrap()
            .is_none());
        assert!(install_receipt(&target, None, &manual).unwrap().is_none());
        write_profile(
            &target,
            Some(&root),
            "manual",
            &profile(manual),
            &BTreeMap::new(),
            None,
            &|| Ok(()),
        )
        .unwrap();
        assert!(
            EnginesFile::load(&target.engines).unwrap().profiles["manual"]
                .get("install_receipt")
                .is_none()
        );
    }

    // T58 / SPEC §15.3: only a true live service completion can register provenance.
    #[tokio::test]
    async fn t58_service_completion_registers_and_tampering_or_missing_preview_refuses() {
        let (target, host, operation, home) =
            crate::engine_install::service::tests::completed_fixture().await;
        let directory = host.install_root.join(&operation);
        let executable = directory.join("prefix/bin/fixture");
        let receipt = install_receipt(&target, Some(&host.install_root), &executable)
            .unwrap()
            .unwrap();
        assert!(install_receipt(&target, None, &executable).is_err());
        let spec = profile(executable.clone());
        for reason in [
            "registration_verification_timeout",
            "registration_verification_cancelled",
        ] {
            let checks = std::sync::atomic::AtomicUsize::new(0);
            let error = write_profile(
                &target,
                Some(&host.install_root),
                "interrupted",
                &spec,
                &BTreeMap::new(),
                Some(&receipt),
                &|| {
                    if checks.fetch_add(1, Ordering::Relaxed) >= 5 {
                        Err(std::io::Error::other(reason))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
            assert_eq!(error.code, reason);
            assert!(!target.engines.exists());
        }
        write_profile(
            &target,
            Some(&host.install_root),
            "installed",
            &spec,
            &BTreeMap::new(),
            Some(&receipt),
            &|| Ok(()),
        )
        .unwrap();
        let profiles = EnginesFile::load(&target.engines).unwrap().profiles;
        assert_eq!(profiles["installed"]["build_fingerprint"], "v0.7.0+fixture");
        assert_eq!(
            profiles["installed"]["install_receipt"]["operation_id"],
            operation
        );
        assert_eq!(
            installed_usage(&target, &operation, &directory).unwrap(),
            ["installed"]
        );
        remove_offline(&target, &target.engines, "installed").unwrap();
        assert!(executable.is_file());

        // Copying even a genuine receipt/output outside the exact root fails.
        let copied = home.path().join("copied");
        std::fs::create_dir_all(copied.join("prefix/bin")).unwrap();
        std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o700)).unwrap();
        for path in ["receipt.complete.json", "job.json", "prefix/bin/fixture"] {
            std::fs::copy(directory.join(path), copied.join(path)).unwrap();
        }
        assert!(install_receipt(
            &target,
            Some(&host.install_root),
            &copied.join("prefix/bin/fixture")
        )
        .is_err());
        symlink(&directory, home.path().join("alias")).unwrap();
        assert!(install_receipt(
            &target,
            Some(&host.install_root),
            &home.path().join("alias/prefix/bin/fixture")
        )
        .is_err());

        // A non-entry output change must fail too, not just executable mutation.
        std::fs::write(directory.join("prefix/extra"), b"changed output").unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_ok());
        assert!(write_profile(
            &target,
            Some(&host.install_root),
            "tampered",
            &spec,
            &BTreeMap::new(),
            Some(&receipt),
            &|| Ok(()),
        )
        .is_err());
        std::fs::remove_file(directory.join("prefix/extra")).unwrap();
        let receipt_path = directory.join("receipt.complete.json");
        let bytes = std::fs::read(&receipt_path).unwrap();
        let mut body: Value = serde_json::from_slice(&bytes).unwrap();
        body["warnings"] = json!(["forged"]);
        std::fs::write(&receipt_path, body.to_string()).unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_err());
        std::fs::write(&receipt_path, &bytes).unwrap();
        let receipt_other = directory.join("receipt.saved.json");
        std::fs::rename(&receipt_path, &receipt_other).unwrap();
        symlink(&receipt_other, &receipt_path).unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_err());
        std::fs::remove_file(&receipt_path).unwrap();
        std::fs::rename(&receipt_other, &receipt_path).unwrap();
        std::fs::write(&executable, b"mutated executable").unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_ok());
        assert!(write_profile(
            &target,
            Some(&host.install_root),
            "executable-tampered",
            &spec,
            &BTreeMap::new(),
            Some(&receipt),
            &|| Ok(()),
        )
        .is_err());
        std::fs::write(&executable, b"ok\n").unwrap();
        std::fs::remove_file(&executable).unwrap();
        assert_eq!(
            write_profile(
                &target,
                Some(&host.install_root),
                "disappeared",
                &spec,
                &BTreeMap::new(),
                Some(&receipt),
                &|| Ok(()),
            )
            .unwrap_err()
            .code,
            "invalid_install_receipt"
        );
        std::fs::write(&executable, b"ok\n").unwrap();

        let snapshot = target
            .state_dir
            .join("engine-install-service/previews")
            .join(&operation);
        let preview_path = snapshot.join("preview.json");
        let preview_bytes = std::fs::read(&preview_path).unwrap();
        let mut preview: Value = serde_json::from_slice(&preview_bytes).unwrap();
        preview["host_id"] = json!("different-host");
        std::fs::write(&preview_path, preview.to_string()).unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_err());
        std::fs::write(&preview_path, &preview_bytes).unwrap();
        // Expiring source payloads must not invalidate retained completion evidence.
        std::fs::remove_dir_all(snapshot.join("inputs")).unwrap();
        assert!(
            install_receipt(&target, Some(&host.install_root), &executable)
                .unwrap()
                .is_some()
        );
        for marker in [
            snapshot.join("uninstall-intent"),
            target
                .state_dir
                .join("engine-install-service/tombstones")
                .join(format!("{operation}.json")),
        ] {
            std::fs::write(&marker, b"pending").unwrap();
            assert!(write_profile(
                &target,
                Some(&host.install_root),
                "pending",
                &spec,
                &BTreeMap::new(),
                Some(&receipt),
                &|| Ok(()),
            )
            .is_err());
            std::fs::remove_file(marker).unwrap();
        }
        let completion_path = snapshot.join("completion.json");
        let completion = std::fs::read(&completion_path).unwrap();
        std::fs::remove_file(&completion_path).unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_err());
        std::fs::write(&completion_path, completion).unwrap();
        std::fs::remove_file(snapshot.join("preview.json")).unwrap();
        assert!(install_receipt(&target, Some(&host.install_root), &executable).is_err());
    }
}
